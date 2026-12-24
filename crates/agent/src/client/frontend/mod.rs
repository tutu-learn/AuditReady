//! Tray icon + stats dashboard window for client mode.
//!
//! Runs on the process's main thread (required for the tray icon on macOS,
//! and simplest cross-platform). Background report loops run on their own
//! threads/tasks and publish into `stats::SharedStats`, which this UI polls
//! on a timer — there is no other coupling between the two.
//!
//! The tray icon alone answers "is it running"; clicking it (or its "Open
//! Dashboard" item) opens a small window with connection status and the
//! activity counters from `stats::ClientStats`.
//!
//! Supported on Windows, macOS and (glibc) Linux. On Linux the tray uses
//! GTK + libayatana-appindicator on its own thread while the iced dashboard
//! uses winit; the static-musl Linux build still runs headless because those
//! libraries are not available in a static musl build.

#[cfg(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
))]
pub use dashboard::run;

#[cfg(not(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
)))]
pub fn run(
    _stats: super::stats::SharedStats,
    _actions: super::actions::SharedActions,
    _domain: String,
    _token: String,
) -> anyhow::Result<()> {
    tracing::warn!(
        "client tray/dashboard UI is not supported on this platform (Windows, macOS, or glibc Linux); running headless"
    );
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

#[cfg(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
))]
mod dashboard;
#[cfg(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
))]
mod document;
#[cfg(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
))]
mod icon;
#[cfg(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
))]
mod theme;
#[cfg(any(
    target_os = "macos",
    windows,
    all(target_os = "linux", target_env = "gnu")
))]
mod tray;
