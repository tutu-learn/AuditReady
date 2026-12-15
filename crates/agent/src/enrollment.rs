//! Sebrus Apps / Thruster enrollment.
//!
//! The agent reads a short-lived enrollment ticket written next to its config,
//! exchanges it for a normal AuditReady client-machine token through Sebrus
//! Apps, then writes `appsettings.json`. The ticket never appears in logs and
//! is deleted after a successful exchange.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct EnrollmentFile {
    sebrus_url: String,
    ticket: String,
    #[serde(default)]
    app: String,
    #[serde(default)]
    machine_id: String,
    #[serde(default)]
    signature: String,
    #[serde(default = "default_mode")]
    mode: String,
}

fn default_mode() -> String {
    "client".to_string()
}

/// True when `config_path` has a pending `enrollment.json` beside it.
pub fn has_pending(config_path: &Path) -> bool {
    enrollment_path_for(config_path).is_file()
}

/// Default enrollment file location: next to the config file.
pub fn enrollment_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("enrollment.json")
}

fn read_enrollment(path: &Path) -> Result<EnrollmentFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read enrollment file {}", path.display()))?;
    let enrollment: EnrollmentFile = serde_json::from_str(&text)
        .with_context(|| format!("invalid enrollment file {}", path.display()))?;
    if enrollment.sebrus_url.trim().is_empty() {
        bail!("enrollment file is missing sebrus_url");
    }
    if enrollment.ticket.trim().is_empty() {
        bail!("enrollment file is missing ticket");
    }
    if !enrollment.mode.is_empty() && enrollment.mode != "client" {
        bail!("only client-mode enrollment is supported");
    }
    Ok(enrollment)
}

fn os_name() -> String {
    match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    }
    .to_string()
}

fn os_version() -> String {
    sysinfo::System::long_os_version().unwrap_or_default()
}

fn hostname() -> String {
    sysinfo::System::host_name()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, contents).with_context(|| format!("failed to write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to protect {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("failed to move config into {}", path.display()))?;
    Ok(())
}

fn exchange(enrollment: &EnrollmentFile) -> Result<Value> {
    let payload = json!({
        "ticket": enrollment.ticket,
        "machine_id": enrollment.machine_id,
        "signature": enrollment.signature,
        "hostname": hostname(),
        "os": os_name(),
        "os_version": os_version(),
        "arch": std::env::consts::ARCH,
        "username": username(),
        "mode": "client",
        "agent_version": env!("CARGO_PKG_VERSION"),
    });
    let base = enrollment.sebrus_url.trim_end_matches('/');
    let body = serde_json::to_string(&payload)?;
    let response = ureq::post(&format!("{}/api/agent/enroll", base))
        .set("Content-Type", "application/json")
        .send_string(&body);

    let value: Value = match response {
        Ok(response) => {
            let body = response
                .into_string()
                .context("could not read the Sebrus Apps enrollment response")?;
            serde_json::from_str(&body).context("invalid response from Sebrus Apps enrollment")?
        }
        Err(ureq::Error::Status(code, response)) => {
            let body = response.into_string().unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .or_else(|| value.get("message"))
                        .and_then(|value| value.as_str())
                        .map(str::to_string)
                })
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| format!("HTTP {}", code));
            bail!("Sebrus Apps enrollment failed: {}", message);
        }
        Err(e) => bail!("Sebrus Apps enrollment request failed: {}", e),
    };

    if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let message = value
            .get("error")
            .or_else(|| value.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("enrollment rejected");
        bail!("Sebrus Apps enrollment failed: {}", message);
    }
    Ok(value)
}

fn write_settings(config_path: &Path, response: &Value) -> Result<()> {
    let token = response
        .get("token")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .context("Sebrus Apps response did not include a token")?;
    let domain = response
        .get("audit_ready")
        .and_then(|v| v.get("domain"))
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .context("Sebrus Apps response did not include the AuditReady domain")?;

    let mut settings: Value = if config_path.is_file() {
        let text = std::fs::read_to_string(config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?;
        serde_json::from_str(&text).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !settings.is_object() {
        settings = json!({});
    }
    if !settings
        .get("server")
        .map(Value::is_object)
        .unwrap_or(false)
    {
        settings["server"] = json!({});
    }
    settings["server"]["domain"] = json!(domain);
    settings["server"]["token"] = json!(token);
    if settings["server"].get("interval_seconds").is_none() {
        settings["server"]["interval_seconds"] = json!(10);
    }
    if settings["server"].get("tunnel_enabled").is_none() {
        settings["server"]["tunnel_enabled"] = json!(true);
    }
    if settings["server"].get("deployments_enabled").is_none() {
        settings["server"]["deployments_enabled"] = json!(true);
    }
    settings["mode"] = json!("client");
    if let Some(env_vars) = response.get("env_vars").and_then(|value| value.as_object()) {
        settings["env"] = Value::Object(env_vars.clone());
    }

    let text = serde_json::to_vec_pretty(&settings)?;
    write_private(config_path, &text)
}

/// Exchange `enrollment_path` and write the resulting agent config.
pub fn enroll(config_path: &Path, enrollment_path: &Path) -> Result<()> {
    let enrollment = read_enrollment(enrollment_path)?;
    let response = exchange(&enrollment)?;
    write_settings(config_path, &response)?;
    if let Err(e) = std::fs::remove_file(enrollment_path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                path = %enrollment_path.display(),
                error = %e,
                "enrollment succeeded but the ticket file could not be removed"
            );
        }
    }
    tracing::info!(
        app = %enrollment.app,
        endpoint = response
            .get("endpoint")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
        "AuditReady agent enrolled"
    );
    Ok(())
}

/// Enroll when a pending file exists; a no-op otherwise.
pub fn enroll_if_pending(config_path: &Path) -> Result<bool> {
    let path = enrollment_path_for(config_path);
    if !path.is_file() {
        return Ok(false);
    }
    enroll(config_path, &path)?;
    Ok(true)
}
