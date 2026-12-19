use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const LABEL: &str = "com.auditready.client";

fn plist_path() -> Result<PathBuf> {
    Ok(super::home()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", LABEL)))
}

fn uid() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("failed to run id -u")?;
    if !output.status.success() {
        bail!("could not determine the current user id");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn launchctl(args: &[&str]) -> Result<()> {
    let output = Command::new("launchctl")
        .args(args)
        .output()
        .context("failed to run launchctl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("launchctl {:?} failed: {}", args, stderr.trim());
    }
    Ok(())
}

pub fn install(exe: &Path, config_path: &Path) -> Result<()> {
    let plist = plist_path()?;
    if let Some(parent) = plist.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let config_dir = config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let log = config_dir.join("auditready-client.log");
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--config</string>
        <string>{config}</string>
        <string>--mode</string>
        <string>client</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{working}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = LABEL,
        exe = xml_escape(&exe.display().to_string()),
        config = xml_escape(&config_path.display().to_string()),
        working = xml_escape(&config_dir.display().to_string()),
        log = xml_escape(&log.display().to_string()),
    );
    std::fs::write(&plist, body).with_context(|| format!("failed to write {}", plist.display()))?;

    let user = uid()?;
    let domain = format!("gui/{}", user);
    let target = format!("{}/{}", domain, LABEL);
    // A previous install may still be loaded — possibly from a different
    // plist path (for example the old system-wide /Library/LaunchAgents copy
    // that used the same label). Boot out by service target and by plist;
    // otherwise bootstrap fails with EIO while a stale job owns the label.
    let _ = Command::new("launchctl")
        .args(["bootout", &target])
        .output();
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, &plist.display().to_string()])
        .output();
    launchctl(&["bootstrap", &domain, &plist.display().to_string()])?;
    let _ = Command::new("launchctl")
        .args(["enable", &target])
        .output();
    let _ = Command::new("launchctl")
        .args(["kickstart", "-k", &target])
        .output();
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let plist = plist_path()?;
    let user = uid()?;
    let domain = format!("gui/{}", user);
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, &plist.display().to_string()])
        .output();
    let _ = std::fs::remove_file(&plist);
    Ok(())
}

pub fn start() -> Result<()> {
    let plist = plist_path()?;
    let user = uid()?;
    let domain = format!("gui/{}", user);
    let target = format!("{}/{}", domain, LABEL);
    // `stop` boots the job out of the GUI session (`KeepAlive` would otherwise
    // restart it before an update could replace the binary), so put it back
    // first. bootstrap fails harmlessly when the job is already loaded.
    let _ = Command::new("launchctl")
        .args(["bootstrap", &domain, &plist.display().to_string()])
        .output();
    let _ = Command::new("launchctl").args(["enable", &target]).output();
    let output = Command::new("launchctl")
        .args(["kickstart", "-k", &target])
        .output()
        .context("failed to run launchctl")?;
    if !output.status.success() {
        bail!(
            "could not start the client service: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn stop() -> Result<()> {
    let plist = plist_path()?;
    let user = uid()?;
    let domain = format!("gui/{}", user);
    // A plain SIGTERM is not enough: the plist has KeepAlive=true, so launchd
    // restarts the agent immediately and an update can never safely replace
    // the running binary (the same reason the Windows updater stops its task).
    // bootout unloads the job; `start` bootstraps it again.
    let _ = Command::new("launchctl")
        .args(["bootout", &domain, &plist.display().to_string()])
        .output();
    let target = format!("{}/{}", domain, LABEL);
    let _ = Command::new("launchctl")
        .args(["kill", "SIGTERM", &target])
        .output();
    Ok(())
}
