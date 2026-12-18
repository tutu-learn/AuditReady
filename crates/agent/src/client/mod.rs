//! Client mode: user file-change + clipboard/mouse-activity monitoring with
//! sensitive-data flagging, reported to `POST /audit_ready/client-report`.

pub(crate) mod actions;
pub(crate) mod alerts;
mod clipboard;
mod file_scan;
pub mod frontend;
pub(crate) mod llm_server;
mod mouse;
mod outbox;
pub(crate) mod report;
mod runner;
mod sensitive;
pub mod stats;

pub use runner::run;
