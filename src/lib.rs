//! Wraps an MCP stdio server and leaves no processes behind when the client goes away.
//!
//! Rules every module keeps:
//! - a signal is sent only from [`signal::deliver`], only to a process the [`tracker`] recorded
//!   as a descendant of the server, and only after its pid and start time were checked again.
//!   The one exception is the SIGCONT that starts the server, which is created suspended;
//! - signals go to single processes, never to a process group;
//! - the server inherits stdin and stdout. Nothing here reads or writes either of them;
//! - everything that depends on the operating system is in [`platform`].
//!
//! The measurements behind the design are in `experiments/README.md`.

pub mod brand;
pub mod cli;
pub mod log;
pub mod platform;
pub mod signal;
pub mod supervise;
pub mod tracker;
