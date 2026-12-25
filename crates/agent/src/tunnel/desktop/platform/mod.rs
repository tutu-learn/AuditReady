//! Platform screen capture and input injection for the embedded RDP server.

mod common;

pub(crate) use common::CaptureDisplay as Display;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(test, target_os = "macos"))]
pub(crate) use macos::input_events_received;
#[cfg(target_os = "macos")]
pub(crate) use macos::{start, Input};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{start, Input};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{start, Input};

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
compile_error!("remote desktop capture/input is only implemented on macOS, Windows, and Linux");
