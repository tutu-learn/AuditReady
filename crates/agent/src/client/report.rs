use super::file_scan::{ChangedFile, DeletedFile, FolderWrite, RenamedFile};
use super::outbox::SendResult;
use super::sensitive::SensitiveFinding;
use crate::models::DiskEntry;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::time::Duration;

/// Report payload sent to the AuditReady server.
///
/// Matches the schema expected by `POST /audit_ready/client-report`.
#[derive(Debug, Serialize)]
pub struct ClientReport {
    pub hostname: String,
    pub username: String,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    /// Mounted disks with total/available space at report time.
    pub disks: Vec<DiskEntry>,
    pub changed_files: Vec<ChangedFile>,
    /// Files that disappeared since the previous report (not paired to a
    /// rename). Empty on the first report after startup.
    pub deleted_files: Vec<DeletedFile>,
    /// Files moved or renamed since the previous report.
    pub renamed_files: Vec<RenamedFile>,
    pub clipboard_events: Vec<ClipboardEventReport>,
    /// Processes running at report time, busiest by CPU first (capped).
    pub running_processes: Vec<RunningProcessReport>,
    /// Per-folder write activity over the period, busiest first.
    pub folder_writes: Vec<FolderWrite>,
    pub total_copy_bytes: u64,
    pub sensitive_hits: u64,
    /// Mouse-movement events counted during the period (throttled); an
    /// activity signal like the clipboard counters. 0 on platforms without
    /// mouse support.
    pub mouse_event_count: u64,
}

/// One running process in the wire format. `cpu_percent`/`memory_bytes` are
/// null when the platform cannot provide them.
#[derive(Debug, Serialize)]
pub struct RunningProcessReport {
    pub name: String,
    pub pid: u32,
    pub cpu_percent: Option<f64>,
    pub memory_bytes: Option<u64>,
}

/// One clipboard event in the wire format. The clipboard text itself is never
/// sent; `large` is true when the event was at or above the configured size
/// threshold.
#[derive(Debug, Serialize)]
pub struct ClipboardEventReport {
    pub ts: DateTime<Utc>,
    pub kind: String,
    pub app: Option<String>,
    pub size_bytes: u64,
    pub sensitive: Vec<SensitiveFinding>,
    pub large: bool,
}

/// POST an already-serialized report to
/// `{scheme}://{domain}/audit_ready/client-report`.
///
/// If `token` is supplied, it is sent as `Authorization: Bearer <token>`.
/// 2xx is [`SendResult::Sent`]. 400/413/422 mean this exact payload can never
/// be accepted ([`SendResult::Rejected`]); everything else (network errors,
/// 401/403 while the token is being fixed, 404 before the server is deployed,
/// 5xx) is [`SendResult::Retry`], so the on-disk outbox keeps the report.
pub fn post_body(endpoint: &str, token: Option<&str>, body: &str) -> SendResult {
    let mut request = ureq::post(endpoint)
        .timeout(Duration::from_secs(60))
        .set("Content-Type", "application/json")
        .set("User-Agent", "AuditReady/0.1");

    if let Some(t) = token.filter(|t| !t.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {}", t));
    }

    match request.send_string(body) {
        Ok(response) if (200..300).contains(&response.status()) => SendResult::Sent,
        Ok(response) => SendResult::Retry(format!("endpoint returned HTTP {}", response.status())),
        Err(ureq::Error::Status(code, _)) if matches!(code, 400 | 413 | 422) => {
            SendResult::Rejected(format!("endpoint returned HTTP {}", code))
        }
        Err(ureq::Error::Status(code, _)) => {
            SendResult::Retry(format!("endpoint returned HTTP {}", code))
        }
        Err(e) => SendResult::Retry(e.to_string()),
    }
}

/// Same scheme/local rules as `publisher::build_endpoint` (kept as a small
/// local copy; publisher's stays private): HTTP for localhost/loopback,
/// HTTPS otherwise, path appended.
pub fn build_endpoint(domain: &str) -> String {
    let domain = domain.trim();
    if domain.starts_with("http://") || domain.starts_with("https://") {
        let base = domain.trim_end_matches('/');
        format!("{}/audit_ready/client-report", base)
    } else {
        let is_local =
            domain.starts_with("localhost") || domain.starts_with("127.") || domain == "::1";
        let scheme = if is_local { "http" } else { "https" };
        format!("{}://{}/audit_ready/client-report", scheme, domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_endpoint_from_domain() {
        assert_eq!(
            build_endpoint("localhost:8000"),
            "http://localhost:8000/audit_ready/client-report"
        );
        assert_eq!(
            build_endpoint("api.example.com"),
            "https://api.example.com/audit_ready/client-report"
        );
        assert_eq!(
            build_endpoint("https://api.example.com/"),
            "https://api.example.com/audit_ready/client-report"
        );
    }

    #[test]
    fn payload_serializes_wire_format() {
        let period_start = DateTime::parse_from_rfc3339("2026-08-21T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let period_end = DateTime::parse_from_rfc3339("2026-08-21T08:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let event_ts = DateTime::parse_from_rfc3339("2026-08-21T08:05:12Z")
            .unwrap()
            .with_timezone(&Utc);

        let payload = ClientReport {
            hostname: "DESKTOP-ABC123".to_string(),
            username: "johann".to_string(),
            period_start,
            period_end,
            disks: vec![DiskEntry {
                mount_point: "C:\\".to_string(),
                name: "Windows".to_string(),
                total_bytes: 512_110_190_592,
                available_bytes: 220_200_960_000,
            }],
            changed_files: vec![ChangedFile {
                path: "C:\\Users\\johann\\Documents\\report.docx".to_string(),
                size_bytes: 48211,
                modified_at: event_ts,
            }],
            deleted_files: vec![DeletedFile {
                path: "C:\\Users\\johann\\Documents\\old.docx".to_string(),
                size_bytes: 1024,
                last_modified_at: event_ts,
                detected_at: period_end,
            }],
            renamed_files: vec![RenamedFile {
                old_path: "C:\\Users\\johann\\Documents\\a.docx".to_string(),
                new_path: "C:\\Users\\johann\\Documents\\b.docx".to_string(),
                size_bytes: 2048,
                detected_at: period_end,
            }],
            clipboard_events: vec![
                // Below the threshold: not large.
                ClipboardEventReport {
                    ts: event_ts,
                    kind: "copy".to_string(),
                    app: Some("chrome.exe".to_string()),
                    size_bytes: 342,
                    sensitive: vec![SensitiveFinding {
                        kind: "credit_card".to_string(),
                        masked: "41**********11".to_string(),
                    }],
                    large: false,
                },
                // Above the threshold: flagged large, still no content.
                ClipboardEventReport {
                    ts: event_ts,
                    kind: "copy".to_string(),
                    app: Some("EXCEL.EXE".to_string()),
                    size_bytes: 61204,
                    sensitive: vec![],
                    large: true,
                },
            ],
            total_copy_bytes: 61546,
            sensitive_hits: 1,
            mouse_event_count: 12,
            running_processes: vec![RunningProcessReport {
                name: "chrome.exe".to_string(),
                pid: 1234,
                cpu_percent: Some(2.5),
                memory_bytes: Some(524_288_000),
            }],
            folder_writes: vec![FolderWrite {
                folder: "C:\\Users\\johann\\Documents".to_string(),
                write_count: 42,
                last_write_at: event_ts,
            }],
        };

        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["hostname"], "DESKTOP-ABC123");
        assert_eq!(json["username"], "johann");
        assert_eq!(json["period_start"], "2026-08-21T08:00:00Z");
        assert_eq!(json["period_end"], "2026-08-21T08:30:00Z");
        assert_eq!(json["disks"][0]["mount_point"], "C:\\");
        assert_eq!(json["disks"][0]["total_bytes"], 512_110_190_592i64);
        assert_eq!(json["disks"][0]["available_bytes"], 220_200_960_000i64);
        assert_eq!(json["changed_files"][0]["size_bytes"], 48211);
        assert_eq!(
            json["changed_files"][0]["modified_at"],
            "2026-08-21T08:05:12Z"
        );

        assert_eq!(json["deleted_files"][0]["size_bytes"], 1024);
        assert_eq!(
            json["deleted_files"][0]["path"],
            "C:\\Users\\johann\\Documents\\old.docx"
        );
        assert_eq!(
            json["renamed_files"][0]["old_path"],
            "C:\\Users\\johann\\Documents\\a.docx"
        );
        assert_eq!(
            json["renamed_files"][0]["new_path"],
            "C:\\Users\\johann\\Documents\\b.docx"
        );

        let small = &json["clipboard_events"][0];
        assert_eq!(small["kind"], "copy");
        assert_eq!(small["app"], "chrome.exe");
        assert_eq!(small["sensitive"][0]["kind"], "credit_card");
        assert_eq!(small["sensitive"][0]["masked"], "41**********11");
        assert_eq!(small["large"], false);
        // Clipboard text is never part of the wire format.
        assert!(small.get("content").is_none());

        let big = &json["clipboard_events"][1];
        assert_eq!(big["large"], true);
        assert!(big.get("content").is_none());

        assert_eq!(json["total_copy_bytes"], 61546);
        assert_eq!(json["sensitive_hits"], 1);
        assert_eq!(json["mouse_event_count"], 12);

        assert_eq!(json["running_processes"][0]["name"], "chrome.exe");
        assert_eq!(json["running_processes"][0]["pid"], 1234);
        assert_eq!(json["running_processes"][0]["cpu_percent"], 2.5);
        assert_eq!(json["running_processes"][0]["memory_bytes"], 524_288_000i64);
        assert_eq!(
            json["folder_writes"][0]["folder"],
            "C:\\Users\\johann\\Documents"
        );
        assert_eq!(json["folder_writes"][0]["write_count"], 42);
        assert_eq!(
            json["folder_writes"][0]["last_write_at"],
            "2026-08-21T08:05:12Z"
        );
    }
}
