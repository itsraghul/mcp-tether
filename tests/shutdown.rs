//! Nothing is left behind, however the session ends.

mod common;

use common::*;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use sweepup_mcp::platform::Process;
use sweepup_mcp::{brand, platform, signal};

/// What `npx` and wrapper scripts do: a shell that starts the server, which starts a helper that
/// detaches. The `; exit` keeps the shell from replacing itself with the server.
fn chain(sb: &Sandbox, actions: &str) -> Vec<String> {
    let script = format!(
        "echo $$ >{0}.new; mv {0}.new {0}; \"$@\"; exit $?",
        sb.file("shell")
    );
    let mut args: Vec<String> = [
        TOOL, "--grace", "200ms", "--", "/bin/sh", "-c", &script, "sh",
    ]
    .map(String::from)
    .into();
    args.push(fixture());
    args.extend(sb.expand(actions));
    args
}

fn client(sb: &Sandbox, kind: &str, server: Vec<String>) -> Running {
    let mut cmd = Command::new(fixture());
    cmd.args(sb.expand(kind)).args(server);
    cmd.stderr(Stdio::null());
    sb.start(cmd)
}

/// A process of ours with the same command line as the one that gets cleaned up.
fn decoy(sb: &Sandbox) -> Running {
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("61.25");
    sb.start(cmd)
}

const LEAKY: &str = "pid @server detach @daemon detach-sleep @sleeper 61.25 child @child";
const LEAKS: [&str; 5] = ["shell", "server", "daemon", "sleeper", "child"];

#[test]
fn client_killed() {
    let sb = Sandbox::new();
    let decoy = decoy(&sb);
    let mut client = client(&sb, "client", chain(&sb, &format!("{LEAKY} linger")));
    let started = LEAKS.map(|name| sb.process(name));
    wait_for("the daemon to be re-parented to launchd", || {
        (platform::process(started[2].pid)?.parent == 1).then_some(())
    });
    let tool = sb.adopt(started[0].parent);

    client.kill(libc::SIGKILL);
    client.wait();

    wait_gone(&tool);
    assert_gone(&started.each_ref());
    let decoy = sb.adopt(decoy.pid());
    assert!(alive(&decoy), "the decoy was killed");
    assert_eq!(decoy.command, "sleep");
}

#[test]
fn client_exits_cleanly() {
    let sb = Sandbox::new();
    let decoy = decoy(&sb);
    let args = chain(&sb, &format!("{LEAKY} wait-eof exit 5"));
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..]).stdin(Stdio::piped());
    let mut tool = sb.start(cmd);
    let started = LEAKS.map(|name| sb.process(name));

    tool.close_stdin();

    assert_eq!(tool.wait().code(), Some(5));
    assert_gone(&started.each_ref());
    assert!(alive(&sb.adopt(decoy.pid())), "the decoy was killed");
}

/// End-of-file never comes here, because a sibling still holds the client's end of the pipe.
#[test]
fn parent_exits_while_the_pipe_stays_open() {
    let sb = Sandbox::new();
    let server = chain(&sb, &format!("{LEAKY} wait-eof"));
    let mut client = client(&sb, "client-leak @holder", server);
    let started = LEAKS.map(|name| sb.process(name));
    let holder = sb.process("holder");
    let tool = sb.adopt(started[0].parent);

    client.kill(libc::SIGKILL);
    client.wait();

    wait_gone(&tool);
    assert_gone(&started.each_ref());
    assert!(alive(&holder), "the sibling is not ours to stop");
}

/// A daemon that turns into an Apple binary hides its environment, so nothing but its ancestry
/// can identify it.
#[test]
fn server_exits_and_leaves_an_apple_binary() {
    let sb = Sandbox::new();
    let decoy = decoy(&sb);
    let mut tool = sb.start(sb.wrapped("60s", "detach-sleep @sleeper 61.25 wait-eof exit 9"));
    let sleeper = wait_for("the daemon to exec", || {
        Some(sb.process("sleeper")).filter(|p| p.command == "sleep")
    });

    tool.close_stdin();

    assert_eq!(tool.wait().code(), Some(9));
    assert_gone(&[&sleeper]);
    assert!(alive(&sb.adopt(decoy.pid())), "the decoy was killed");
}

/// The client is still there and has said nothing, but the server is gone.
#[test]
fn server_crashes_by_itself() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("60s", "detach @daemon child @child sleep 300 exit 3"));
    let started = ["daemon", "child"].map(|name| sb.process(name));
    assert_eq!(tool.wait().code(), Some(3));
    assert_gone(&started.each_ref());
}

#[test]
fn a_server_that_exits_in_time_gets_no_signal() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped(
        "10s",
        "note-term @termed pid @server wait-eof sleep 400 exit 7",
    ));
    sb.process("server");
    let start = Instant::now();
    tool.close_stdin();
    assert_eq!(tool.wait().code(), Some(7));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "waited for the whole grace period"
    );
    assert!(!sb.exists("termed"), "the server got SIGTERM");
    assert!(!tool.stderr().contains("SIG"));
}

/// SIGTERM comes when the grace period is over, not before.
#[test]
fn a_server_that_stays_gets_sigterm_after_the_grace_period() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("600ms", "pid @server linger"));
    sb.process("server");
    let start = Instant::now();
    tool.close_stdin();
    assert_eq!(tool.wait().code(), Some(128 + 15));
    assert!(start.elapsed() >= Duration::from_millis(600));
}

#[test]
fn sigkill_for_those_that_ignore_sigterm() {
    let sb = Sandbox::new();
    let actions = "detach-stubborn @daemon ignore-term pid @server linger";
    let mut tool = sb.start(sb.wrapped("0s", actions));
    let started = ["daemon", "server"].map(|name| sb.process(name));
    tool.close_stdin();
    assert_eq!(tool.wait().code(), Some(128 + 9));
    assert_gone(&started.each_ref());
}

/// Claude Code sends SIGINT and, half a second later, SIGKILL. All must be over by then.
#[test]
fn told_to_stop_by_a_signal() {
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let sb = Sandbox::new();
        let actions = "detach-stubborn @daemon ignore-term child @child pid @server linger";
        let mut tool = sb.start(sb.wrapped("60s", actions));
        let started = ["daemon", "child", "server"].map(|name| sb.process(name));
        let start = Instant::now();
        tool.kill(sig);
        tool.wait();
        let took = start.elapsed();
        assert_gone(&started.each_ref());
        assert!(
            took < Duration::from_millis(480),
            "signal {sig}: took {took:?}"
        );
    }
}

/// A signal during the grace period ends it: an SDK client sends SIGTERM two seconds after
/// closing stdin, and SIGKILL two seconds after that.
#[test]
fn a_signal_cuts_the_grace_period_short() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("60s", "pid @server linger"));
    let server = sb.process("server");
    tool.close_stdin();
    std::thread::sleep(Duration::from_millis(100));
    tool.kill(libc::SIGTERM);
    tool.wait();
    assert_gone(&[&server]);
}

#[test]
fn processes_started_during_the_shutdown_are_stopped_too() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("0s", "respawn-on-term @late pid @server linger"));
    let server = sb.process("server");
    tool.close_stdin();
    // It may already be gone by the time we look, so only its pid is known for certain.
    tool.wait();
    assert_gone(&[&server]);
    let late: i32 = std::fs::read_to_string(sb.file("late"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        platform::process(late).is_none(),
        "the process started on SIGTERM was left behind"
    );
}

/// On a busy machine the wrapper can be too late to see who started a process. Here it is
/// paused at that moment, so that it always is.
#[test]
fn a_detach_that_was_missed_is_found_at_the_end() {
    // With the server still running at the end, and with nothing left but what was missed.
    for (detach, then) in [
        ("detach", "linger"),
        ("detach", "exit 0"),
        ("detach-exec", "linger"),
    ] {
        let sb = Sandbox::new();
        let actions = format!("pid @server wait-for @go {detach} @daemon pid @done {then}");
        let mut tool = sb.start(sb.wrapped("0s", &actions));
        let server = sb.process("server");
        tool.kill(libc::SIGSTOP);
        std::fs::write(sb.file("go"), "").unwrap();
        let daemon = sb.process("daemon");
        // By now the process in between has been reaped.
        wait_for("the server to get there", || {
            sb.exists("done").then_some(())
        });
        if then == "exit 0" {
            wait_gone(&server);
        }
        tool.kill(libc::SIGCONT);
        tool.close_stdin();
        tool.wait();
        assert_gone(&[&server, &daemon]);
    }
}

/// What the tool puts in the server's environment.
fn mark(tool: &Process) -> (&'static str, String) {
    (brand::MARK_VAR, format!("{}-{}", tool.pid, tool.started))
}

/// An editor that was already running can pass on the environment of the command that asked it
/// for a new window. That window is not the server's.
#[test]
fn a_marked_process_of_a_running_program_is_left_alone() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("0s", "pid @server linger"));
    let server = sb.process("server");
    let (name, value) = mark(&sb.adopt(tool.pid()));
    let mut cmd = Command::new(fixture()); // we are the running program
    cmd.args(sb.expand("pid @window linger")).env(name, &value);
    let _window = sb.start(cmd);
    let window = sb.process("window");
    assert!(platform::has_variable(
        window.pid,
        &format!("{name}={value}")
    ));

    tool.close_stdin();
    tool.wait();

    assert_gone(&[&server]);
    assert!(alive(&window), "another program's process was killed");
}

/// `open` hands its environment to the app, as when a server opens the browser for a login. The
/// app belongs to the person, not to the server.
#[test]
fn an_app_the_server_opened_is_left_alone() {
    let sb = Sandbox::new();
    let contents = sb.file("Opened.app/Contents");
    std::fs::create_dir_all(format!("{contents}/MacOS")).unwrap();
    std::fs::copy(fixture(), format!("{contents}/MacOS/opened")).unwrap();
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
        <key>CFBundleExecutable</key><string>opened</string>
        <key>CFBundleIdentifier</key><string>invalid.sweepup-mcp.opened</string>
        <key>CFBundlePackageType</key><string>APPL</string>
        <key>LSUIElement</key><true/></dict></plist>"#;
    std::fs::write(format!("{contents}/Info.plist"), plist).unwrap();
    let script = "/usr/bin/open -g -n \"$0\" --args pid \"$1\" linger; exec /bin/sleep 60";
    let mut cmd = Command::new(TOOL);
    cmd.args(["--grace", "0s", "--", "/bin/sh", "-c", script]);
    cmd.args(sb.expand("@Opened.app @app"));
    cmd.stdin(Stdio::piped());
    let mut tool = sb.start(cmd);
    let app = sb.process("app");
    let (name, value) = mark(&sb.adopt(tool.pid()));
    assert_eq!(app.parent, 1);
    assert!(platform::has_variable(app.pid, &format!("{name}={value}")));

    tool.close_stdin();
    tool.wait();

    assert!(alive(&app), "the app was killed");
}

#[test]
fn a_detach_that_was_missed_during_the_shutdown_is_found() {
    let sb = Sandbox::new();
    std::fs::write(sb.file("late.hold"), "").unwrap();
    let mut tool = sb.start(sb.wrapped("0s", "respawn-on-term @late pid @server linger"));
    let server = sb.process("server");
    tool.close_stdin();
    sb.process("late.asked");
    tool.kill(libc::SIGSTOP);
    std::fs::remove_file(sb.file("late.hold")).unwrap();
    let late = sb.process("late");
    wait_gone(&server);
    tool.kill(libc::SIGCONT);
    tool.wait();
    assert_gone(&[&late]);
}

/// The server is held until it is being watched, so even a double fork as its first act is seen.
#[test]
fn a_server_that_detaches_at_once() {
    let runs = 25;
    std::thread::scope(|s| {
        for _ in 0..5 {
            s.spawn(|| {
                for _ in 0..runs / 5 {
                    let sb = Sandbox::new();
                    let mut tool = sb.start(sb.wrapped("0s", "detach @daemon exit 0"));
                    assert_eq!(tool.wait().code(), Some(0));
                    let pid = std::fs::read_to_string(sb.file("daemon")).unwrap();
                    let left = platform::process(pid.parse().unwrap());
                    if let Some(p) = left {
                        sb.adopt(p.pid);
                        panic!("{} ({pid}) was left behind", p.command);
                    }
                }
            });
        }
    });
}

/// `nohup` and background jobs ignore a signal on purpose.
#[test]
fn an_ignored_sighup_stays_ignored() {
    let sb = Sandbox::new();
    let mut cmd = Command::new("/bin/sh");
    let args = [
        "-c",
        "trap '' HUP; exec \"$0\" --grace 0s -- \"$@\"",
        TOOL,
        &fixture(),
    ];
    cmd.args(args).args(sb.expand("pid @server linger"));
    let mut tool = sb.start({
        cmd.stdin(Stdio::piped());
        cmd
    });
    let server = sb.process("server");
    tool.kill(libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(&server), "SIGHUP was obeyed");
    tool.close_stdin();
    tool.wait();
    assert_gone(&[&server]);
}

/// A client that no longer reads the server's log must not be able to block the cleanup.
#[test]
fn a_full_stderr_does_not_block_the_shutdown() {
    use std::os::fd::AsRawFd;
    let sb = Sandbox::new();
    let (reader, writer) = std::io::pipe().unwrap();
    unsafe {
        let fd = writer.as_raw_fd();
        libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        let junk = [b'x'; 1];
        while libc::write(fd, junk.as_ptr().cast(), 1) == 1 {}
        libc::fcntl(fd, libc::F_SETFL, 0);
    }
    let mut cmd = sb.wrapped("0s", "detach @daemon linger");
    cmd.stderr(writer);
    let mut tool = sb.start(cmd);
    let daemon = sb.process("daemon");
    tool.close_stdin();
    tool.wait();
    assert_gone(&[&daemon]);
    drop(reader);
}

/// A setuid program runs as root, out of our reach. It must be named, and not waited for. This
/// one ends by itself after about three seconds.
#[test]
fn another_users_process_is_reported() {
    let sb = Sandbox::new();
    let script = "/usr/bin/top -l 2 -s 3 >/dev/null 2>&1 & exec /bin/sleep 60";
    let mut cmd = Command::new(TOOL);
    cmd.args(["--grace", "0s", "--", "/bin/sh", "-c", script]);
    cmd.stdin(Stdio::piped()).stderr(Stdio::piped());
    let mut tool = sb.start(cmd);
    // Both have exec'd: the shell into `sleep`, and `top` into something we may not look at.
    wait_for("top to run as root", || {
        let server = *platform::child_pids(tool.pid()).first()?;
        let ready = platform::process(server)?.command == "sleep";
        let top = *platform::child_pids(server).first()?;
        (ready && platform::process(top).is_none()).then_some(())
    });
    let start = Instant::now();
    tool.close_stdin();
    tool.wait();
    assert!(start.elapsed() < Duration::from_secs(2));
    let log = tool.stderr();
    assert!(log.contains("owned by another user"), "{log}");
}

/// The parent exits after the tool was started but before it could look. Being suspended in
/// between makes that certain. Stdin stays open, so nothing else would tell.
#[test]
fn the_parent_exits_while_we_start() {
    let sb = Sandbox::new();
    let mut cmd = Command::new(fixture());
    cmd.args(sb.expand("start-suspended @tool"));
    cmd.args([TOOL, "--grace", "300ms", "--", &fixture()]);
    cmd.args(sb.expand("pid @server linger"));
    cmd.stdin(Stdio::piped()).stderr(Stdio::null());
    let mut parent = sb.start(cmd);
    // `wait` closes stdin, so keep it.
    let _stdin = parent.child.stdin.take();
    let tool = sb.process("tool");
    parent.wait();
    signal::deliver(&tool, libc::SIGCONT);
    let server = sb.process("server");
    wait_gone(&tool);
    assert_gone(&[&server]);
}

/// A server that is slow to read is not a client that has gone.
#[test]
fn a_full_stdin_is_not_a_hang_up() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("0s", "pid @server linger"));
    let server = sb.process("server");
    let stdin = tool.child.stdin.as_mut().unwrap();
    unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    while stdin.write(&[b'x'; 4096]).is_ok() {}
    std::thread::sleep(Duration::from_millis(400));
    assert!(alive(&server), "stopped although the client is there");
    tool.close_stdin();
    tool.wait();
    assert_gone(&[&server]);
}
