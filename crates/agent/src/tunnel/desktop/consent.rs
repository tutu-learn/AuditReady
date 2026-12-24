//! Local-user consent prompt shown before a remote desktop session starts.
//!
//! Runs on a blocking thread (`spawn_blocking`) because every platform's
//! dialog call waits for the user to answer. Returns `Ok(true)` when the user
//! accepts, `Ok(false)` when they deny or dismiss the dialog, and `Err` when
//! no dialog could be shown (for example, a headless service session).

use std::process::Command;

/// Prompt the local user to accept a remote desktop session requested by
/// `requested_by` (the operator's display name, if known).
pub fn prompt(requested_by: &str) -> Result<bool, String> {
    let name = sanitize_name(requested_by);
    let message = format!(
        "{name} is requesting remote control of this computer. Allow the remote desktop session?"
    );

    #[cfg(target_os = "macos")]
    {
        prompt_macos(&message)
    }
    #[cfg(windows)]
    {
        prompt_windows(&message)
    }
    #[cfg(target_os = "linux")]
    {
        prompt_linux(&message)
    }
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    let name = if trimmed.is_empty() {
        "An operator"
    } else {
        trimmed
    };
    name.chars().take(120).collect()
}

#[cfg(target_os = "macos")]
fn prompt_macos(message: &str) -> Result<bool, String> {
    let escaped = message.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display dialog \"{escaped}\" with title \"AuditReady Remote Support\" \
         buttons {{\"Deny\", \"Accept\"}} default button \"Accept\" \
         cancel button \"Deny\" with icon caution"
    );
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|e| format!("failed to run osascript: {e}"))?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Ok(stdout.contains("button returned:Accept"));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("User canceled") || stderr.contains("-128") {
        Ok(false)
    } else {
        Err(format!("osascript failed: {}", stderr.trim()))
    }
}

#[cfg(windows)]
fn prompt_windows(message: &str) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let escaped = message.replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $r = [System.Windows.Forms.MessageBox]::Show('{escaped}', \
         'AuditReady Remote Support', \
         [System.Windows.Forms.MessageBoxButtons]::YesNo, \
         [System.Windows.Forms.MessageBoxIcon]::Question, \
         [System.Windows.Forms.MessageBoxDefaultButton]::Button2); \
         Write-Output $r"
    );
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to run powershell: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("powershell dialog failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.trim().eq_ignore_ascii_case("Yes"))
}

#[cfg(target_os = "linux")]
fn prompt_linux(message: &str) -> Result<bool, String> {
    match Command::new("zenity")
        .args([
            "--question",
            "--title",
            "AuditReady Remote Support",
            "--text",
            message,
            "--ok-label",
            "Accept",
            "--cancel-label",
            "Deny",
            "--default-cancel",
            "--no-markup",
        ])
        .status()
    {
        Ok(status) => {
            return match status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(format!("zenity exited with status {status}")),
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("failed to run zenity: {e}")),
    }

    match Command::new("kdialog")
        .args(["--title", "AuditReady Remote Support", "--yesno", message])
        .status()
    {
        Ok(status) => match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!("kdialog exited with status {status}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err("no consent dialog available (install zenity or kdialog)".to_string())
        }
        Err(e) => Err(format!("failed to run kdialog: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_name;

    #[test]
    fn sanitizes_operator_name() {
        assert_eq!(sanitize_name(""), "An operator");
        assert_eq!(sanitize_name("  \n\t "), "An operator");
        assert_eq!(sanitize_name("Alice\nSmith"), "Alice Smith");
        assert!(sanitize_name(&"x".repeat(500)).len() <= 120);
    }
}
