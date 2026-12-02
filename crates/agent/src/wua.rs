//! Native Windows Update Agent (WUA) client.
//!
//! OS updates used to be driven through `powershell -Command` scripts that
//! created `Microsoft.Update.Session` via `New-Object -ComObject`. That path
//! depended on PowerShell being launchable (execution policy, constrained
//! language mode, AMSI, module availability) and flattened every WUA failure
//! into a generic non-zero exit code. This module talks to the same WUA COM
//! API in-process through the `windows` crate instead: no child process, no
//! script, structured HRESULTs in the error messages.
//!
//! WUA's installer only works from an elevated process (SYSTEM or an
//! administrator): from a limited user `Install()` fails with
//! `E_ACCESSDENIED`. [`install_kb`] checks this up front and says so, rather
//! than surfacing a bare `0x80070005`.

use anyhow::{anyhow, bail, Context};
use windows::core::{BSTR, GUID};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::UpdateAgent::{
    orcSucceeded, orcSucceededWithErrors, IUpdateCollection, IUpdateSession,
};

/// CLSID of the `Microsoft.Update.Session` COM class.
const CLSID_UPDATE_SESSION: GUID = GUID::from_u128(0x4cb43d7f_7eee_4906_8698_60da1c38f2fe);

/// Defender Security Intelligence (signature) updates ship through Defender's
/// own channel, not CBS: WUA stops offering them once Defender has
/// self-updated, and they never show as installed. They are refreshed with
/// `MpCmdRun.exe -SignatureUpdate` instead.
const DEFENDER_SIGNATURES_KB: &str = "2267602";

/// What [`install_kb`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    /// The update was downloaded and installed. `reboot_required` mirrors
    /// WUA's own flag.
    Installed { reboot_required: bool },
    /// Windows had already installed it (e.g. in the background); not an error.
    AlreadyInstalled,
}

/// Is this process elevated (running as SYSTEM or an administrator with a full
/// token)?
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let elevated = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut std::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok()
            && elevation.TokenIsElevated != 0;
        let _ = CloseHandle(token);
        elevated
    }
}

/// Initializes COM on the current thread for the lifetime of the guard.
struct ComGuard {
    needs_uninit: bool,
}

impl ComGuard {
    fn init() -> ComGuard {
        // S_OK and S_FALSE both require a matching CoUninitialize. A failure
        // (typically RPC_E_CHANGED_MODE: the thread already joined another
        // apartment) means COM is usable as-is and must not be uninitialized.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        ComGuard {
            needs_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.needs_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Normalise a KB id such as `KB5034441` / `kb5034441` / `5034441` to its
/// digits. Anything else (e.g. an update title, which has no KB) is rejected.
pub fn normalize_kb(id: &str) -> anyhow::Result<String> {
    let t = id.trim();
    let digits = t
        .strip_prefix("KB")
        .or_else(|| t.strip_prefix("kb"))
        .or_else(|| t.strip_prefix("Kb"))
        .unwrap_or(t);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        bail!(
            "'{}' is not a KB id; only KB-numbered updates can be installed",
            id
        );
    }
    Ok(digits.to_string())
}

fn session() -> anyhow::Result<IUpdateSession> {
    let session: IUpdateSession = unsafe {
        CoCreateInstance(
            &CLSID_UPDATE_SESSION,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    }
    .context(
        "could not create the Windows Update session (is the Windows Update service disabled?)",
    )?;
    unsafe { session.SetClientApplicationID(&BSTR::from("AuditReady")) }
        .context("could not set the Windows Update client id")?;
    Ok(session)
}

/// Search WUA with `criteria` and return the updates whose KB list contains
/// `kb`.
fn find_kb(
    session: &IUpdateSession,
    criteria: &str,
    kb: &str,
) -> anyhow::Result<IUpdateCollection> {
    unsafe {
        let searcher = session
            .CreateUpdateSearcher()
            .context("could not create the Windows Update searcher")?;
        let result = searcher
            .Search(&BSTR::from(criteria))
            .with_context(|| format!("Windows Update search ({}) failed", criteria))?;
        let updates = result.Updates()?;
        let matches: IUpdateCollection = CoCreateInstance(
            &UPDATE_COLLECTION_CLSID,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
        .context("could not create an update collection")?;

        for i in 0..updates.Count()? {
            let update = updates.get_Item(i)?;
            let ids = update.KBArticleIDs()?;
            for j in 0..ids.Count()? {
                if ids.get_Item(j)?.to_string() == kb {
                    matches.Add(&update)?;
                    break;
                }
            }
        }
        Ok(matches)
    }
}

/// CLSID of the `Microsoft.Update.UpdateColl` COM class.
const UPDATE_COLLECTION_CLSID: GUID = GUID::from_u128(0x13639463_00db_4646_803d_528026140d88);

fn update_count(c: &IUpdateCollection) -> anyhow::Result<i32> {
    Ok(unsafe { c.Count()? })
}

/// Refresh Defender signatures with `MpCmdRun.exe`. Used for the one KB that
/// WUA cannot install.
fn update_defender_signatures() -> anyhow::Result<()> {
    use crate::cmd::CommandExtNoWindow;
    let program_files =
        std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
    let mpcmd = std::path::Path::new(&program_files).join("Windows Defender\\MpCmdRun.exe");
    if !mpcmd.exists() {
        bail!("Windows Defender (MpCmdRun.exe) not found");
    }
    let status = std::process::Command::new(&mpcmd)
        .arg("-SignatureUpdate")
        .stdin(std::process::Stdio::null())
        .no_window()
        .status()
        .context("failed to run MpCmdRun.exe")?;
    if !status.success() {
        bail!("Defender signature update failed ({})", status);
    }
    Ok(())
}

/// Install one KB through WUA. Idempotent: a KB that is already installed
/// (e.g. Windows applied it in the background) returns
/// [`InstallOutcome::AlreadyInstalled`], so the job finishes as success.
pub fn install_kb(id: &str) -> anyhow::Result<InstallOutcome> {
    let kb = normalize_kb(id)?;
    if !is_elevated() {
        bail!(
            "installing Windows updates needs an elevated process (SYSTEM or administrator); \
             this agent is running as a limited user"
        );
    }
    let _com = ComGuard::init();
    let session = session()?;

    let to_install = find_kb(&session, "IsInstalled=0 and Type='Software'", &kb)?;
    if update_count(&to_install)? == 0 {
        let installed = find_kb(&session, "IsInstalled=1 and Type='Software'", &kb)?;
        if update_count(&installed)? > 0 {
            return Ok(InstallOutcome::AlreadyInstalled);
        }
        if kb == DEFENDER_SIGNATURES_KB {
            update_defender_signatures()?;
            return Ok(InstallOutcome::AlreadyInstalled);
        }
        // Not offered any more usually means Windows installed it already,
        // but we could not confirm that, so report it.
        bail!(
            "update KB{} is not offered by Windows Update and is not installed",
            kb
        );
    }

    unsafe {
        // Updates with a licence must have it accepted before download.
        for i in 0..to_install.Count()? {
            let update = to_install.get_Item(i)?;
            if update.EulaAccepted()?.0 == 0 {
                update
                    .AcceptEula()
                    .context("could not accept the update licence")?;
            }
        }

        let downloader = session.CreateUpdateDownloader()?;
        downloader.SetUpdates(&to_install)?;
        let downloaded = downloader
            .Download()
            .context("Windows Update download failed")?;
        let code = downloaded.ResultCode()?;
        if code != orcSucceeded && code != orcSucceededWithErrors {
            bail!(
                "download of KB{} failed: result code {}, hresult 0x{:08X}",
                kb,
                code.0,
                downloaded.HResult().unwrap_or(0) as u32
            );
        }

        let installer = session.CreateUpdateInstaller()?;
        installer.SetUpdates(&to_install)?;
        let installed = installer
            .Install()
            .map_err(|e| anyhow!("Windows Update install of KB{} failed: {}", kb, e))?;
        let code = installed.ResultCode()?;
        if code != orcSucceeded {
            bail!(
                "install of KB{} failed: result code {}, hresult 0x{:08X}",
                kb,
                code.0,
                installed.HResult().unwrap_or(0) as u32
            );
        }
        Ok(InstallOutcome::Installed {
            reboot_required: installed.RebootRequired()?.0 != 0,
        })
    }
}

/// Is the KB installed according to WUA's installed-update search?
/// Defender signature updates bypass WUA entirely, so for those a signature
/// refresh is the check.
pub fn is_kb_installed(id: &str) -> anyhow::Result<bool> {
    let kb = normalize_kb(id)?;
    if kb == DEFENDER_SIGNATURES_KB {
        return update_defender_signatures().map(|_| true);
    }
    let _com = ComGuard::init();
    let session = session()?;
    let found = find_kb(&session, "IsInstalled=1 and Type='Software'", &kb)?;
    Ok(update_count(&found)? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_kb_ids() {
        assert_eq!(normalize_kb("KB5034441").unwrap(), "5034441");
        assert_eq!(normalize_kb("kb5034441").unwrap(), "5034441");
        assert_eq!(normalize_kb(" 5034441 ").unwrap(), "5034441");
        assert!(normalize_kb("2024-01 Security Update").is_err());
        assert!(normalize_kb("KB").is_err());
        assert!(normalize_kb("").is_err());
    }
}
