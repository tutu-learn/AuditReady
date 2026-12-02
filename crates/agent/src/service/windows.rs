use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

const TASK: &str = "AuditReady-Client";

fn schtasks(args: &[&str]) -> Result<()> {
    let output = Command::new("schtasks")
        .args(args)
        .output()
        .context("failed to run schtasks")?;
    if !output.status.success() {
        bail!(
            "schtasks {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn install(exe: &Path, config_path: &Path) -> Result<()> {
    let action = format!(
        "\"{}\" --config \"{}\" --mode client",
        exe.display(),
        config_path.display()
    );
    // Recreate so a repaired install always points at the current binary.
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK, "/F"])
        .output();
    schtasks(&[
        "/Create", "/F", "/SC", "ONLOGON", "/TN", TASK, "/TR", &action, "/RL", "LIMITED",
    ])?;
    let _ = Command::new("schtasks")
        .args(["/Run", "/TN", TASK])
        .output();
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _ = Command::new("schtasks")
        .args(["/End", "/TN", TASK])
        .output();
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK, "/F"])
        .output();
    Ok(())
}

pub fn start() -> Result<()> {
    schtasks(&["/Run", "/TN", TASK])
}

pub fn stop() -> Result<()> {
    let _ = Command::new("schtasks")
        .args(["/End", "/TN", TASK])
        .output();
    Ok(())
}
