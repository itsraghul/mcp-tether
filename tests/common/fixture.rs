//! Plays the server, the client and the leaky helpers in the tests. The arguments are a list of
//! actions, done in order. Nothing here lives longer than a minute, whatever goes wrong.

use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static ON_TERM: OnceLock<String> = OnceLock::new();
static RESPAWN: AtomicBool = AtomicBool::new(false);

// The client is meant to be killed while its server runs.
#[allow(clippy::zombie_processes)]
fn main() {
    let mut args = std::env::args().skip(1);
    while let Some(action) = args.next() {
        let mut arg = || args.next().expect("missing argument");
        match action.as_str() {
            // Write our own pid to a file.
            "pid" => write_pid(&arg()),
            // Double fork and setsid: the grandchild ends up as a child of launchd.
            "detach" => detach(&arg(), linger),
            // The same, then exec a program that is not Apple's, once launchd is the parent.
            "detach-exec" => {
                let file = arg();
                detach(&format!("{file}.first"), || {
                    while unsafe { libc::getppid() } != 1 {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    let own = std::env::current_exe().unwrap();
                    let _ = Command::new(own).args(["pid", &file, "linger"]).exec();
                });
            }
            // The same, but never collect the exit status of the middle process.
            "detach-unreaped" => {
                double_fork(&arg(), linger);
            }
            "detach-stubborn" => detach(&arg(), || {
                ignore_term();
                linger()
            }),
            // The same, then exec /bin/sleep with this argument.
            "detach-sleep" => {
                let (file, time) = (arg(), arg());
                detach(&file, || exec_sleep(&time));
            }
            // An ordinary child.
            "child" => {
                let file = arg();
                fork(|| {
                    write_pid(&file);
                    linger()
                });
            }
            "ignore-term" => ignore_term(),
            // On SIGTERM, note it in a file and carry on.
            "note-term" => on_term(arg()),
            // On SIGTERM, start a new detached process that writes its pid there, and exit. If
            // there is a file with the same name and `.hold`, only once that is gone.
            "respawn-on-term" => {
                RESPAWN.store(true, Ordering::SeqCst);
                on_term(arg());
            }
            "sleep" => std::thread::sleep(Duration::from_millis(arg().parse().unwrap())),
            "wait-for" => {
                let file = arg();
                while !fs::exists(&file).unwrap() {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            "linger" => linger(),
            "wait-eof" => {
                std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
            }
            "echo" => echo(),
            "say" => {
                println!("{}", arg());
                std::io::stdout().flush().unwrap();
            }
            "close-stdout" => unsafe {
                libc::close(1);
            },
            "exit" => std::process::exit(arg().parse().unwrap()),
            // Start the rest suspended, with our own stdin, report its pid and exit.
            "start-suspended" => {
                let file = arg();
                let command: Vec<_> = args.map(Into::into).collect();
                let started = sweepup_mcp::platform::Server::spawn_suspended(&command).unwrap();
                write(&file, started.pid as u32);
                return;
            }
            // Start the rest of the arguments the way an MCP client starts a server, then wait
            // to be killed. With "leak", another process holds on to the server's stdin.
            "client" => {
                let mut server = Command::new(arg());
                server
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped());
                let _server = server.spawn().unwrap();
                return linger();
            }
            "client-leak" => {
                let holder = arg();
                let mut server = Command::new(arg());
                server
                    .args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped());
                let _server = server.spawn().unwrap();
                fork(|| {
                    write_pid(&holder);
                    linger()
                });
                return linger();
            }
            other => panic!("unknown action {other}"),
        }
    }
}

fn echo() {
    let (mut stdin, mut stdout) = (std::io::stdin().lock(), std::io::stdout().lock());
    let mut buf = vec![0; 65536];
    loop {
        let n = stdin.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        stdout.write_all(&buf[..n]).unwrap();
        stdout.flush().unwrap();
    }
}

fn linger() {
    std::thread::sleep(Duration::from_secs(60));
}

/// Appears in one step, so a reader never sees half a number.
fn write_pid(file: &str) {
    write(file, std::process::id());
}

fn write(file: &str, pid: u32) {
    let new = format!("{file}.new");
    fs::write(&new, pid.to_string()).unwrap();
    fs::rename(new, file).unwrap();
}

/// This program has one thread, so the child may go on using the standard library.
fn fork(f: impl FnOnce()) -> i32 {
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        f();
        unsafe { libc::_exit(0) };
    }
    pid
}

fn detach(file: &str, then: impl FnOnce()) {
    let middle = double_fork(file, then);
    unsafe { libc::waitpid(middle, std::ptr::null_mut(), 0) };
}

fn double_fork(file: &str, then: impl FnOnce()) -> i32 {
    fork(|| {
        unsafe { libc::setsid() };
        fork(|| {
            write_pid(file);
            then();
        });
    })
}

fn exec_sleep(time: &str) {
    let time = CString::new(time).unwrap();
    let argv = [c"sleep".as_ptr(), time.as_ptr(), std::ptr::null()];
    unsafe { libc::execv(c"/bin/sleep".as_ptr(), argv.as_ptr()) };
}

fn ignore_term() {
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
}

fn on_term(file: String) {
    ON_TERM.set(file).unwrap();
    let handler = term as extern "C" fn(i32) as libc::sighandler_t;
    unsafe { libc::signal(libc::SIGTERM, handler) };
}

extern "C" fn term(_: i32) {
    let file = ON_TERM.get().unwrap();
    if RESPAWN.load(Ordering::SeqCst) {
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
        write_pid(&format!("{file}.asked"));
        while fs::exists(format!("{file}.hold")).unwrap() {
            std::thread::sleep(Duration::from_millis(5));
        }
        detach(file, linger);
        unsafe { libc::_exit(0) };
    }
    write_pid(file);
}
