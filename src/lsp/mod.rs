//! Read-only, bounded language-server protocol transport.
//!
//! The adapter must obtain explicit trust for the workspace and configured
//! server before launching it. This module is a transport, not a sandbox.

pub mod client;

pub mod position;
pub mod rust;

pub mod workspace;

pub mod session;

mod watch;
mod watchdog;
