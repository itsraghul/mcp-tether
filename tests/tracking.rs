//! The tracker, at moments chosen by the test instead of by the scheduler.

mod common;

use common::*;
use std::process::Command;
use std::time::Duration;
use sweepup_mcp::platform::{self, Events, Pid, Server};
use sweepup_mcp::tracker::Tracker;

/// The middle process of a double fork has exited and is waiting to be reaped, and the daemon
/// already belongs to launchd. The link between the two is still there to be read.
#[test]
fn a_daemon_whose_middle_process_has_exited() {
    let sb = Sandbox::new();
    let mut cmd = Command::new(fixture());
    cmd.args(sb.expand("detach-unreaped @daemon linger"));
    let server = sb.start(cmd);
    let daemon = sb.process("daemon");
    wait_for("the daemon to be re-parented to launchd", || {
        (platform::process(daemon.pid)?.parent == 1).then_some(())
    });

    let events = Events::new().unwrap();
    let mut tracker = Tracker::new(server.pid(), &events).unwrap();
    tracker.forked(vec![server.pid()], &events);
    tracker.scan(&events);

    let found: Vec<Pid> = tracker.running().iter().map(|p| p.pid).collect();
    assert_eq!(found, [server.pid(), daemon.pid]);
}

/// Otherwise it could fork before anyone is watching.
#[test]
fn the_server_does_not_run_until_it_is_resumed() {
    let sb = Sandbox::new();
    let command = ["/usr/bin/touch".into(), sb.file("ran").into()];
    let server = Server::spawn_suspended(&command).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!sb.exists("ran"));
    server.resume().unwrap();
    assert_eq!(wait_for("touch to finish", || server.exit_code()), 0);
    assert!(sb.exists("ran"));
}

#[test]
fn real_time_scheduling_is_granted() {
    // On a thread of its own, so that the other tests are not affected.
    assert!(std::thread::spawn(platform::react_fast).join().unwrap());
}
