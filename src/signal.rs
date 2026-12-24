//! The only place that signals anything.

use crate::platform::{self, Pid, Process};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Sent,
    /// The recorded process has exited, or its pid now belongs to a different process.
    Gone,
    /// A pid this tool must never signal, whatever the record says.
    Refused,
    /// The system would not allow it.
    Failed(String),
}

/// Sends `signal` to a recorded process, if it is still that process.
///
/// The check and the signal are two system calls. For the wrong process to be hit, the recorded
/// one would have to exit and its pid be handed out again in the microseconds between them.
/// macOS hands out pids in order, so that takes a full round of the pid range.
pub fn deliver(recorded: &Process, signal: i32) -> Outcome {
    if off_limits(recorded.pid) {
        return Outcome::Refused;
    }
    match platform::process(recorded.pid) {
        Some(now) if !now.exited && same(recorded, &now) => {}
        _ => return Outcome::Gone,
    }
    match platform::kill(recorded.pid, signal) {
        Ok(()) => Outcome::Sent,
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

/// 0 and negative numbers mean process groups to `kill`, and -1 means everything. None of these
/// can be a descendant of the server, so getting here with one is a bug; this contains it.
fn off_limits(pid: Pid) -> bool {
    pid <= 1 || pid == platform::own_pid() || pid == platform::parent_pid()
}

fn same(recorded: &Process, now: &Process) -> bool {
    recorded.pid == now.pid && recorded.started == now.started
}
