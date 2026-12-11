use crate::cmd::CommandExtNoWindow;
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

const TASK: &str = "AuditReady-Client";

fn schtasks(args: &[&str]) -> Result<()> {
    let output = Command::new("schtasks")
        .args(args)
        // schtasks.exe is a console program: without this it flashes a
        // terminal window over the user's desktop when the tray app starts.
        .no_window()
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
    // conhost --headless: Task Scheduler gives a console program a visible
    // window; this launches the agent with no terminal at all (Windows 10
    // 1809+). Matches the action the PowerShell installers register.
    let action = format!(
        "conhost.exe --headless \"{}\" --config \"{}\" --mode client",
        exe.display(),
        config_path.display()
    );
    // Recreate so a repaired install always points at the current binary.
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK, "/F"])
        .no_window()
        .output();
    schtasks(&[
        "/Create", "/F", "/SC", "ONLOGON", "/TN", TASK, "/TR", &action, "/RL", "LIMITED",
    ])?;
    let _ = Command::new("schtasks")
        .args(["/Run", "/TN", TASK])
        .no_window()
        .output();
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _ = Command::new("schtasks")
        .args(["/End", "/TN", TASK])
        .no_window()
        .output();
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK, "/F"])
        .no_window()
        .output();
    Ok(())
}

pub fn start() -> Result<()> {
    schtasks(&["/Run", "/TN", TASK])
}

pub fn stop() -> Result<()> {
    let _ = Command::new("schtasks")
        .args(["/End", "/TN", TASK])
        .no_window()
        .output();
    Ok(())
}
