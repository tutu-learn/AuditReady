use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const UNIT: &str = "auditready-client.service";

fn unit_path() -> Result<PathBuf> {
    Ok(super::home()?
        .join(".config")
        .join("systemd")
        .join("user")
        .join(UNIT))
}

fn systemctl(args: &[&str]) -> Result<()> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("failed to run systemctl --user")?;
    if !output.status.success() {
        bail!(
            "systemctl --user {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn install(exe: &Path, config_path: &Path) -> Result<()> {
    let path = unit_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let body = format!(
        "[Unit]\nDescription=AuditReady client agent\nAfter=network-online.target\n\n\
         [Service]\nExecStart=\"{}\" --config \"{}\" --mode client\nRestart=always\nRestartSec=10\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display(),
        config_path.display()
    );
    std::fs::write(&path, body).with_context(|| format!("failed to write {}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", UNIT])?;
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", UNIT])
        .output();
    let _ = std::fs::remove_file(unit_path()?);
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
    Ok(())
}

pub fn start() -> Result<()> {
    systemctl(&["start", UNIT])
}

pub fn stop() -> Result<()> {
    systemctl(&["stop", UNIT])
}
