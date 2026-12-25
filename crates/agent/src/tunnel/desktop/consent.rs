//! Local-user consent prompt shown before a remote desktop session starts.
//!
//! Runs on a blocking thread (`spawn_blocking`) because every platform's
//! dialog call waits for the user to answer. Returns `Ok(true)` when the user
//! accepts, `Ok(false)` when they deny or dismiss the dialog, and `Err` when
//! no dialog could be shown (for example, a headless service session).

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Prompt the local user to accept a remote desktop session requested by
/// `requested_by` (the operator's display name, if known).
///
/// If `cancel` becomes true while the dialog is open, the dialog process is
/// killed and `Ok(false)` is returned. This prevents an abandoned prompt from
/// remaining on screen after the broker times out or the operator disconnects.
pub fn prompt(requested_by: &str, cancel: &AtomicBool) -> Result<bool, String> {
    let name = sanitize_name(requested_by);
    let message = format!(
        "{name} is requesting remote control of this computer. Allow the remote desktop session?"
    );

    #[cfg(target_os = "macos")]
    {
        prompt_macos(&message, cancel)
    }
    #[cfg(windows)]
    {
        prompt_windows(&message, cancel)
    }
    #[cfg(target_os = "linux")]
    {
        prompt_linux(&message, cancel)
    }
}

struct PromptOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

enum PromptFinish {
    Exited(PromptOutput),
    Cancelled,
}

/// Run a dialog command while polling for cancellation. Pipes are drained on
/// helper threads so a child producing output cannot block on a full pipe.
fn run_cancellable(mut command: Command, cancel: &AtomicBool) -> std::io::Result<PromptFinish> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_thread = thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut output);
        }
        output
    });
    let stderr_thread = thread::spawn(move || {
        let mut output = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut output);
        }
        output
    });

    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            return Ok(PromptFinish::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(e);
            }
        }
    };

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    Ok(PromptFinish::Exited(PromptOutput {
        status,
        stdout,
        stderr,
    }))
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
fn prompt_macos(message: &str, cancel: &AtomicBool) -> Result<bool, String> {
    let escaped = message.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display dialog \"{escaped}\" with title \"AuditReady Remote Support\" \
         buttons {{\"Deny\", \"Accept\"}} default button \"Accept\" \
         cancel button \"Deny\" with icon caution"
    );
    let mut command = Command::new("osascript");
    command.arg("-e").arg(script);
    let output = match run_cancellable(command, cancel)
        .map_err(|e| format!("failed to run osascript: {e}"))?
    {
        PromptFinish::Exited(output) => output,
        PromptFinish::Cancelled => return Ok(false),
    };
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
fn prompt_windows(message: &str, cancel: &AtomicBool) -> Result<bool, String> {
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
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW);
    let output = match run_cancellable(command, cancel)
        .map_err(|e| format!("failed to run powershell: {e}"))?
    {
        PromptFinish::Exited(output) => output,
        PromptFinish::Cancelled => return Ok(false),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("powershell dialog failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.trim().eq_ignore_ascii_case("Yes"))
}

#[cfg(target_os = "linux")]
fn prompt_linux(message: &str, cancel: &AtomicBool) -> Result<bool, String> {
    let mut zenity = Command::new("zenity");
    zenity.args([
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
    ]);
    match run_cancellable(zenity, cancel) {
        Ok(PromptFinish::Cancelled) => return Ok(false),
        Ok(PromptFinish::Exited(output)) => {
            return match output.status.code() {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(format!("zenity exited with status {}", output.status)),
            };
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("failed to run zenity: {e}")),
    }

    let mut kdialog = Command::new("kdialog");
    kdialog.args(["--title", "AuditReady Remote Support", "--yesno", message]);
    match run_cancellable(kdialog, cancel) {
        Ok(PromptFinish::Cancelled) => Ok(false),
        Ok(PromptFinish::Exited(output)) => match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!("kdialog exited with status {}", output.status)),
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
