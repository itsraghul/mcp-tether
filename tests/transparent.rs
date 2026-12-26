//! With the tool in between, client and server see what they would have seen without it.

mod common;

use common::*;
use std::io::{Read, Write};
use std::process::Command;
use sweepup_mcp::platform::Pid;

/// 8 MB both ways at once, far more than any pipe holds, then an immediate hang-up. Every byte
/// must arrive, including those still in the pipe when the client closes its end.
#[test]
fn bytes_pass_unchanged() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("10s", "echo exit 0"));
    let mut state = 1u32;
    let mut sent: Vec<u8> = Vec::with_capacity(8 << 20);
    while sent.len() < 8 << 20 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        sent.extend(state.to_le_bytes());
    }
    let mut stdin = tool.child.stdin.take().unwrap();
    let mut stdout = tool.child.stdout.take().unwrap();
    let copy = sent.clone();
    let writer = std::thread::spawn(move || stdin.write_all(&copy).unwrap());
    let mut got = Vec::new();
    stdout.read_to_end(&mut got).unwrap();
    writer.join().unwrap();
    assert_eq!(got.len(), sent.len());
    assert!(got == sent, "the bytes were changed");
    assert_eq!(tool.wait().code(), Some(0));
}

fn context_switches(pid: Pid) -> i32 {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_taskinfo>() as i32;
    let flavor = libc::PROC_PIDTASKINFO;
    let got = unsafe { libc::proc_pidinfo(pid, flavor, 0, (&raw mut info).cast(), size) };
    assert_eq!(got, size);
    info.pti_csw
}

/// One small message at a time, as the protocol does it.
#[test]
fn request_and_response() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("10s", "echo exit 0"));
    let mut stdin = tool.child.stdin.take().unwrap();
    let mut stdout = tool.child.stdout.take().unwrap();
    let mut before = 0;
    for n in 0..200 {
        if n == 1 {
            before = context_switches(tool.pid());
        }
        let message = format!("{{\"jsonrpc\":\"2.0\",\"id\":{n},\"method\":\"ping\"}}\n");
        stdin.write_all(message.as_bytes()).unwrap();
        let mut reply = vec![0; message.len()];
        stdout.read_exact(&mut reply).unwrap();
        assert_eq!(reply, message.as_bytes());
    }
    // The wrapper slept through all of it: messages are the server's business.
    let switches = context_switches(tool.pid()) - before;
    assert!(switches < 50, "woke up {switches} times for 200 messages");
    drop(stdin);
    let mut rest = Vec::new();
    stdout.read_to_end(&mut rest).unwrap();
    assert!(
        rest.is_empty(),
        "something was added to the protocol stream"
    );
}

#[test]
fn exit_codes() {
    let sb = Sandbox::new();
    let code = |args: &[&str]| {
        let mut cmd = Command::new(TOOL);
        cmd.arg("--").args(args);
        cmd.stdin(std::process::Stdio::piped());
        sb.start(cmd).wait().code()
    };
    assert_eq!(code(&["/bin/sh", "-c", "exit 0"]), Some(0));
    assert_eq!(code(&["/bin/sh", "-c", "exit 42"]), Some(42));
    assert_eq!(code(&["/bin/sh", "-c", "kill -KILL $$"]), Some(137));
    // Also shows that the server does not inherit an ignored SIGPIPE from us.
    assert_eq!(code(&["/bin/sh", "-c", "kill -PIPE $$; exit 1"]), Some(141));
    assert_eq!(code(&["no-such-command-here"]), Some(127));
    assert_eq!(code(&["/etc/hosts"]), Some(126));
}

/// The client learns that the server closed its output when the server does so, although the
/// tool is still running.
#[test]
fn stdout_closes_with_the_server() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("0s", "say hello pid @server close-stdout linger"));
    let (send, receive) = std::sync::mpsc::channel();
    let mut stdout = tool.child.stdout.take().unwrap();
    std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).unwrap();
        let _ = send.send(text);
    });
    let text = receive.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(text.as_deref(), Ok("hello\n"));
    assert!(alive(&sb.process("server")));
    tool.close_stdin();
    tool.wait();
}

/// The server stays in the client's process group: a client that kills the whole group must
/// reach it, as it would without the tool.
#[test]
fn the_server_keeps_the_process_group() {
    let sb = Sandbox::new();
    let mut tool = sb.start(sb.wrapped("0s", "pid @server linger"));
    let server = sb.process("server");
    let own = sweepup_mcp::platform::process(std::process::id() as Pid).unwrap();
    assert_eq!(server.group, own.group);
    assert_eq!(server.session, own.session);
    assert_eq!(server.parent, tool.pid());
    tool.close_stdin();
    tool.wait();
}
