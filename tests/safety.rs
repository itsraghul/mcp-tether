//! What must never be signalled.

mod common;

use common::*;
use std::process::Command;
use sweepup_mcp::platform::{self, Pid, Process};
use sweepup_mcp::signal::{Outcome, deliver};

fn sleeper(sb: &Sandbox) -> (Running, Process) {
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("60");
    let running = sb.start(cmd);
    let process = sb.adopt(running.pid());
    (running, process)
}

/// The record says one start time and the process that has the pid now says another.
#[test]
fn a_reused_pid() {
    let sb = Sandbox::new();
    let (mut child, now) = sleeper(&sb);
    for started in [now.started - 1, now.started + 1] {
        let recorded = Process {
            started,
            ..now.clone()
        };
        assert_eq!(deliver(&recorded, libc::SIGKILL), Outcome::Gone);
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(alive(&now), "a process with a reused pid was killed");
    // The record itself is fine, so with the right start time the same call does work.
    assert_eq!(deliver(&now, libc::SIGKILL), Outcome::Sent);
    child.wait();
}

#[test]
fn a_process_that_has_exited() {
    let sb = Sandbox::new();
    let (mut child, process) = sleeper(&sb);
    deliver(&process, libc::SIGKILL);
    wait_gone(&process);
    // Exited but not reaped, and then reaped.
    assert_eq!(deliver(&process, libc::SIGKILL), Outcome::Gone);
    child.wait();
    assert_eq!(deliver(&process, libc::SIGKILL), Outcome::Gone);
}

/// Signal 0 only asks whether a signal could be sent, so this is harmless if the check is broken.
#[test]
fn ourselves_our_parent_and_special_pids() {
    let own = platform::process(platform::own_pid()).unwrap();
    let parent = platform::process(platform::parent_pid()).unwrap();
    for pid in [0, 1, -1, -own.group] {
        let made_up = Process { pid, ..own.clone() };
        assert_eq!(deliver(&made_up, 0), Outcome::Refused, "pid {pid}");
    }
    assert_eq!(deliver(&own, 0), Outcome::Refused);
    assert_eq!(deliver(&parent, 0), Outcome::Refused);
}

#[test]
fn the_process_table_agrees_with_the_system() {
    let sb = Sandbox::new();
    let (child, process) = sleeper(&sb);
    assert_eq!(process.pid, child.pid());
    assert_eq!(process.parent, std::process::id() as Pid);
    assert_eq!(process.group, unsafe { libc::getpgid(child.pid()) });
    assert_eq!(process.session, unsafe { libc::getsid(0) });
    assert_eq!(process.command, "sleep");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64;
    assert!((now - 10_000_000..=now).contains(&process.started));
}
