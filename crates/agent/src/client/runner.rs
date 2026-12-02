use super::alerts;
use super::clipboard::{self, EventKind};
use super::mouse;
use super::outbox::{FlushResult, Outbox, SendResult};
use super::report::{self, ClientReport, ClipboardEventReport};
use super::stats::SharedStats;
use super::{file_scan, sensitive};
use crate::cmd::CommandExtNoWindow;
use crate::config::ClientSettings;
use chrono::Utc;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, SystemTime};

/// Run client mode: monitor the clipboard, scan the user's files, and POST a
/// report every `report_interval_seconds`. The first report goes out
/// immediately at startup so the server sees this machine right away; errors
/// are logged and the loop continues. `stats` feeds the tray/dashboard UI and
/// gates the connection-lost/restored desktop notifications.
pub fn run(
    settings: &ClientSettings,
    domain: &str,
    token: &str,
    stats: SharedStats,
) -> anyhow::Result<()> {
    let events = clipboard::start();
    let mouse_events = mouse::start();
    let endpoint = report::build_endpoint(domain);
    let scan_root = settings
        .scan_root
        .as_deref()
        .map(PathBuf::from)
        .or_else(home_dir);
    if scan_root.is_none() {
        tracing::warn!("client mode: no scan_root configured and no home directory found");
    }

    // Remembers the previous file snapshot so deletions and renames can be
    // detected between reports.
    let mut scanner = file_scan::FileScanner::new();
    // Reports not yet accepted by the server live on disk, so they survive
    // failed posts, restarts and reboots.
    let outbox = Outbox::open();
    tracing::info!("client report outbox: {}", outbox.dir().display());
    let mut watermark = SystemTime::now();
    let mut period_start = Utc::now();

    loop {
        let period_end = Utc::now();

        // Drain clipboard events collected during the period.
        let mut total_copy_bytes = 0u64;
        let mut sensitive_hits = 0u64;
        let mut clipboard_events = Vec::new();
        for event in events.try_iter() {
            let findings = event
                .text
                .as_deref()
                .map(sensitive::scan)
                .unwrap_or_default();
            sensitive_hits += findings.len() as u64;
            if event.kind == EventKind::Copy {
                total_copy_bytes += event.size_bytes;
            }
            // Clipboard text never leaves the machine: large events are only
            // flagged by size.
            let large = event.size_bytes >= settings.clipboard_content_threshold_bytes;
            clipboard_events.push(ClipboardEventReport {
                ts: event.ts,
                kind: match event.kind {
                    EventKind::Copy => "copy".to_string(),
                    EventKind::Paste => "paste".to_string(),
                },
                app: event.app,
                size_bytes: event.size_bytes,
                sensitive: findings,
                large,
            });
        }

        // Files changed since the last report, plus per-folder write counts
        // aggregated over the full scan (not clipped by the file-list cap).
        let file_scan::ScanResult {
            changed: changed_files,
            folder_writes,
            deleted: deleted_files,
            renamed: renamed_files,
        } = scan_root
            .as_deref()
            .map(|root| scanner.scan(root, watermark, &settings.excluded_dirs))
            .unwrap_or_default();
        watermark = SystemTime::now();

        let mouse_event_count = mouse_events.swap(0, Ordering::Relaxed);
        let clipboard_event_count = clipboard_events.len() as u64;
        let files_scanned_count = changed_files.len() as u64;

        let payload = ClientReport {
            hostname: hostname(),
            username: username(),
            period_start,
            period_end,
            disks: crate::collector::disks(),
            changed_files,
            deleted_files,
            renamed_files,
            clipboard_events,
            running_processes: crate::process_monitor::running_list(),
            folder_writes,
            total_copy_bytes,
            sensitive_hits,
            // Swap to 0 so each report carries only this period's count.
            mouse_event_count,
        };

        let next_report_at =
            Utc::now() + chrono::Duration::seconds(settings.report_interval_seconds as i64);

        // Persist first, then deliver the whole backlog oldest-first: the
        // sources above were already drained, so this is the only copy of the
        // period. It is deleted from disk only once the server accepts it.
        let flush = match serde_json::to_string(&payload) {
            Ok(body) => {
                let send = |b: &str| report::post_body(&endpoint, Some(token), b);
                match outbox.enqueue(&body) {
                    Ok(_) => outbox.flush(send),
                    Err(e) => {
                        // Disk unavailable: deliver directly; on failure this
                        // period cannot be recovered.
                        tracing::warn!("client outbox unavailable ({}); sending directly", e);
                        match send(&body) {
                            SendResult::Sent => FlushResult::default(),
                            SendResult::Rejected(r) => {
                                tracing::warn!("client report rejected: {}", r);
                                FlushResult::default()
                            }
                            SendResult::Retry(r) => {
                                tracing::error!(
                                    "client report lost (no outbox, send failed): {}",
                                    r
                                );
                                FlushResult {
                                    error: Some(r),
                                    ..FlushResult::default()
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::error!("could not serialize client report: {}", e);
                FlushResult {
                    error: Some(format!("serialize: {}", e)),
                    ..FlushResult::default()
                }
            }
        };
        period_start = period_end;

        match flush.error {
            None => {
                println!(
                    "[{}] Client report posted{}",
                    Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
                    if flush.sent > 1 {
                        format!(" (+{} queued from earlier)", flush.sent - 1)
                    } else {
                        String::new()
                    }
                );
                let alert = super::stats::record_client_report(
                    &stats,
                    next_report_at,
                    clipboard_event_count,
                    mouse_event_count,
                    files_scanned_count,
                    sensitive_hits,
                );
                alerts::fire(alert);
            }
            Some(e) => {
                eprintln!(
                    "[{}] Client report failed: {} ({} report(s) kept on disk for retry)",
                    Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
                    e,
                    flush.remaining
                );
                alerts::fire(super::stats::record_failure(&stats, e));
            }
        }

        thread::sleep(Duration::from_secs(settings.report_interval_seconds));
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn username() -> String {
    for var in ["USER", "LOGNAME", "USERNAME"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    "unknown".to_string()
}

fn hostname() -> String {
    let mut cmd = std::process::Command::new("hostname");
    cmd.no_window();
    cmd.output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_else(|| "unknown".to_string())
        .trim()
        .to_string()
}
