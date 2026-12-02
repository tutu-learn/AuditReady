//! On-disk queue for client reports that have not reached the server.
//!
//! The report loop drains its sources (clipboard events, the file-scan
//! watermark, the mouse counter) *before* posting, so a failed POST used to
//! lose that whole period. Every report is now written here first and only
//! deleted once the server accepts it; a crash, a reboot or a long outage
//! leaves it on disk to be delivered later, oldest first.
//!
//! One JSON file per report: `<unix-ms>-<seq>.json`. Files are written to a
//! `.tmp` name and renamed, so a half-written report is never picked up.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Keep at most this many queued reports.
const DEFAULT_MAX_FILES: usize = 1000;
/// Keep at most this many bytes of queued reports.
const DEFAULT_MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Reports older than this are dropped rather than delivered.
const DEFAULT_MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

static SEQ: AtomicU64 = AtomicU64::new(0);

/// How the server answered one delivery attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResult {
    /// Accepted (2xx).
    Sent,
    /// Permanently refused (e.g. 400/413/422): retrying the same payload can
    /// never succeed, so it is dropped instead of blocking the queue.
    Rejected(String),
    /// Transport error or a status worth retrying later.
    Retry(String),
}

/// Result of [`Outbox::flush`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct FlushResult {
    pub sent: usize,
    pub dropped: usize,
    /// Reports still queued afterwards.
    pub remaining: usize,
    /// Set when delivery stopped on a retryable failure.
    pub error: Option<String>,
}

pub struct Outbox {
    dir: PathBuf,
    max_files: usize,
    max_bytes: u64,
    max_age_ms: i64,
}

impl Outbox {
    /// Open the queue in the per-user default location.
    pub fn open() -> Outbox {
        Outbox::with_dir(default_dir())
    }

    pub fn with_dir(dir: PathBuf) -> Outbox {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!("client outbox: cannot create {}: {}", dir.display(), e);
        }
        let outbox = Outbox {
            dir,
            max_files: DEFAULT_MAX_FILES,
            max_bytes: DEFAULT_MAX_BYTES,
            max_age_ms: DEFAULT_MAX_AGE_MS,
        };
        outbox.remove_stale_tmp();
        outbox
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Persist one serialized report.
    pub fn enqueue(&self, body: &str) -> std::io::Result<PathBuf> {
        let ms = chrono::Utc::now().timestamp_millis();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{:016}-{:06}", ms, seq);
        let tmp = self.dir.join(format!("{}.tmp", name));
        let path = self.dir.join(format!("{}.json", name));
        std::fs::write(&tmp, body)?;
        // Reports hold file paths and activity: keep them private to the user.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &path)?;
        self.prune();
        Ok(path)
    }

    /// Queued report files, oldest first.
    pub fn pending(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
                    .collect()
            })
            .unwrap_or_default();
        // Zero-padded names sort chronologically.
        files.sort();
        files
    }

    /// Deliver queued reports oldest-first through `send`, deleting each one
    /// the server accepted (or permanently refused). Stops at the first
    /// retryable failure so order is preserved.
    pub fn flush(&self, mut send: impl FnMut(&str) -> SendResult) -> FlushResult {
        let mut result = FlushResult::default();
        let files = self.pending();
        for (i, path) in files.iter().enumerate() {
            let body = match std::fs::read_to_string(path) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        "client outbox: dropping unreadable {}: {}",
                        path.display(),
                        e
                    );
                    let _ = std::fs::remove_file(path);
                    result.dropped += 1;
                    continue;
                }
            };
            match send(&body) {
                SendResult::Sent => {
                    let _ = std::fs::remove_file(path);
                    result.sent += 1;
                }
                SendResult::Rejected(reason) => {
                    tracing::warn!(
                        "client outbox: server rejected {} permanently, dropping it: {}",
                        path.display(),
                        reason
                    );
                    let _ = std::fs::remove_file(path);
                    result.dropped += 1;
                }
                SendResult::Retry(reason) => {
                    result.remaining = files.len() - i;
                    result.error = Some(reason);
                    return result;
                }
            }
        }
        result
    }

    /// Enforce the age, count and size limits, dropping the oldest first.
    fn prune(&self) {
        let now = chrono::Utc::now().timestamp_millis();
        let entries: Vec<(PathBuf, u64)> = self
            .pending()
            .into_iter()
            .map(|p| {
                let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                (p, size)
            })
            .collect();

        let mut total: u64 = entries.iter().map(|(_, s)| *s).sum();
        let mut drop_count = 0usize;
        for (i, (path, size)) in entries.iter().enumerate() {
            let too_old = file_timestamp_ms(path).is_some_and(|ts| now - ts > self.max_age_ms);
            let over = entries.len() - drop_count > self.max_files || total > self.max_bytes;
            if too_old || over {
                if std::fs::remove_file(path).is_ok() {
                    tracing::warn!("client outbox: dropping old report {}", path.display());
                }
                total = total.saturating_sub(*size);
                drop_count = i + 1;
            } else {
                // Oldest-first: once one is kept, none of the newer are too old.
                break;
            }
        }
    }

    fn remove_stale_tmp(&self) {
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                if e.path().extension().and_then(|x| x.to_str()) == Some("tmp") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Millisecond timestamp encoded in a queue file name.
fn file_timestamp_ms(path: &Path) -> Option<i64> {
    path.file_stem()?
        .to_str()?
        .split('-')
        .next()?
        .parse::<i64>()
        .ok()
}

/// Per-user queue directory. `AUDITREADY_STATE_DIR` overrides it, matching
/// the patch-job state; otherwise the user's local application data.
fn default_dir() -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("AUDITREADY_STATE_DIR") {
        if !dir.is_empty() {
            candidates.push(PathBuf::from(dir).join("client-outbox"));
        }
    }
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(p).join("AuditReady").join("outbox"));
        }
        if let Ok(p) = std::env::var("USERPROFILE") {
            candidates.push(PathBuf::from(p).join(".auditready").join("outbox"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(h) = std::env::var("HOME") {
            candidates.push(PathBuf::from(h).join("Library/Application Support/AuditReady/outbox"));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(h) = std::env::var("HOME") {
            candidates.push(PathBuf::from(h).join(".auditready").join("outbox"));
        }
    }
    candidates.push(std::env::temp_dir().join("auditready-client-outbox"));

    for dir in &candidates {
        if std::fs::create_dir_all(dir).is_ok() {
            return dir.clone();
        }
    }
    std::env::temp_dir().join("auditready-client-outbox")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_outbox(tag: &str) -> Outbox {
        let dir =
            std::env::temp_dir().join(format!("auditready-outbox-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Outbox::with_dir(dir)
    }

    #[test]
    fn delivers_oldest_first_and_deletes_on_success() {
        let ob = temp_outbox("order");
        ob.enqueue("one").unwrap();
        ob.enqueue("two").unwrap();
        ob.enqueue("three").unwrap();

        let mut seen = Vec::new();
        let r = ob.flush(|b| {
            seen.push(b.to_string());
            SendResult::Sent
        });
        assert_eq!(seen, vec!["one", "two", "three"]);
        assert_eq!((r.sent, r.dropped, r.remaining), (3, 0, 0));
        assert!(r.error.is_none());
        assert!(ob.pending().is_empty());
        std::fs::remove_dir_all(ob.dir()).ok();
    }

    #[test]
    fn retry_keeps_the_report_and_everything_after_it() {
        let ob = temp_outbox("retry");
        ob.enqueue("one").unwrap();
        ob.enqueue("two").unwrap();
        ob.enqueue("three").unwrap();

        let mut calls = 0;
        let r = ob.flush(|_| {
            calls += 1;
            if calls == 1 {
                SendResult::Sent
            } else {
                SendResult::Retry("offline".into())
            }
        });
        assert_eq!(calls, 2, "must stop at the first retryable failure");
        assert_eq!(r.sent, 1);
        assert_eq!(r.remaining, 2);
        assert_eq!(r.error.as_deref(), Some("offline"));

        // Next attempt delivers the rest, still in order.
        let mut seen = Vec::new();
        ob.flush(|b| {
            seen.push(b.to_string());
            SendResult::Sent
        });
        assert_eq!(seen, vec!["two", "three"]);
        assert!(ob.pending().is_empty());
        std::fs::remove_dir_all(ob.dir()).ok();
    }

    #[test]
    fn rejected_reports_are_dropped_not_retried_forever() {
        let ob = temp_outbox("reject");
        ob.enqueue("bad").unwrap();
        ob.enqueue("good").unwrap();
        let r = ob.flush(|b| {
            if b == "bad" {
                SendResult::Rejected("HTTP 422".into())
            } else {
                SendResult::Sent
            }
        });
        assert_eq!((r.sent, r.dropped, r.remaining), (1, 1, 0));
        assert!(ob.pending().is_empty());
        std::fs::remove_dir_all(ob.dir()).ok();
    }

    #[test]
    fn survives_a_restart() {
        let ob = temp_outbox("restart");
        ob.enqueue("kept").unwrap();
        let dir = ob.dir().to_path_buf();
        drop(ob);

        // A new process opens the same directory and still sees the report.
        let reopened = Outbox::with_dir(dir);
        let mut seen = Vec::new();
        reopened.flush(|b| {
            seen.push(b.to_string());
            SendResult::Sent
        });
        assert_eq!(seen, vec!["kept"]);
        std::fs::remove_dir_all(reopened.dir()).ok();
    }

    #[test]
    fn prunes_oldest_beyond_the_count_limit() {
        let mut ob = temp_outbox("prune");
        ob.max_files = 3;
        for i in 0..6 {
            ob.enqueue(&format!("r{}", i)).unwrap();
        }
        let mut seen = Vec::new();
        ob.flush(|b| {
            seen.push(b.to_string());
            SendResult::Sent
        });
        assert_eq!(seen, vec!["r3", "r4", "r5"]);
        std::fs::remove_dir_all(ob.dir()).ok();
    }

    #[test]
    fn ignores_half_written_tmp_files() {
        let ob = temp_outbox("tmp");
        std::fs::write(ob.dir().join("0000000000000001-000001.tmp"), "partial").unwrap();
        assert!(ob.pending().is_empty());
        std::fs::remove_dir_all(ob.dir()).ok();
    }
}
