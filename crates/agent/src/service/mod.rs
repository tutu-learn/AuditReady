//! Per-user client-mode service management.
//!
//! Thruster installs the agent into a user-owned folder and runs
//! `auditready service install`. These helpers register a per-user service
//! (LaunchAgent / logon task / systemd user unit) without requiring admin
//! rights. Server/service-wide installs stay on the existing installers.

use anyhow::{bail, Result};
use std::path::Path;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

/// Install (or repair) the per-user client service.
pub fn install(config_path: &Path) -> Result<()> {
    if !config_path.is_file() {
        bail!(
            "config file {} does not exist — run `auditready enroll` first",
            config_path.display()
        );
    }
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "macos")]
    {
        macos::install(&exe, config_path)
    }
    #[cfg(target_os = "windows")]
    {
        windows::install(&exe, config_path)
    }
    #[cfg(target_os = "linux")]
    {
        linux::install(&exe, config_path)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = exe;
        bail!("per-user service installation is not supported on this platform")
    }
}

/// Remove the per-user client service registration.
pub fn uninstall() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::uninstall()
    }
    #[cfg(target_os = "windows")]
    {
        windows::uninstall()
    }
    #[cfg(target_os = "linux")]
    {
        linux::uninstall()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        bail!("per-user service management is not supported on this platform")
    }
}

pub fn start() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::start()
    }
    #[cfg(target_os = "windows")]
    {
        windows::start()
    }
    #[cfg(target_os = "linux")]
    {
        linux::start()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        bail!("per-user service management is not supported on this platform")
    }
}

pub fn stop() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::stop()
    }
    #[cfg(target_os = "windows")]
    {
        windows::stop()
    }
    #[cfg(target_os = "linux")]
    {
        linux::stop()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        bail!("per-user service management is not supported on this platform")
    }
}

#[cfg(unix)]
fn home() -> Result<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME is not set"))
}
