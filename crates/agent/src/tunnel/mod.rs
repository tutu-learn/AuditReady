//! Outbound remote shell and remote desktop tunnel.
//!
//! The agent dials the broker over a single WebSocket. The broker can open
//! multiple independent shell channels over that socket; each channel gets its
//! own PTY on the agent. Desktop channels carry an embedded IronRDP server's
//! protocol bytes over the same connection.

mod client;
mod desktop;
mod pty;

pub use client::run;
