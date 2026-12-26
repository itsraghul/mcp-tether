//! Test harness: real processes, started by the test and cleaned up by it.

#![allow(dead_code)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use sweepup_mcp::platform::{self, Pid, Process};
use sweepup_mcp::signal;

/// The one place in the tests that knows the tool's name.
pub const TOOL: &str = env!("CARGO_BIN_EXE_sweepup-mcp");

/// Longer than anything should take, even on a busy machine. macOS checks a program that was just
/// built when it first runs, and has held one up for more than 15 seconds. Less than the minute
/// after which the helpers end by themselves, or that would pass for being stopped.
const PATIENCE: Duration = Duration::from_secs(40);

static NEXT: AtomicU32 = AtomicU32::new(0);

pub fn fixture() -> String {
    let dir = PathBuf::from(TOOL).parent().unwrap().join("examples");
    dir.join("fixture").to_str().unwrap().into()
}

/// A directory for pid files, and a list of processes to kill at the end if they are still
/// there. They are identified by pid and start time, as in the tool itself.
pub struct Sandbox {
    dir: PathBuf,
    seen: Mutex<Vec<Process>>,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("sweepup-mcp-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Sandbox {
            dir,
            seen: Mutex::default(),
        }
    }

    pub fn file(&self, name: &str) -> String {
        self.dir.join(name).to_str().unwrap().into()
    }

    pub fn exists(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }

    /// Waits for a fixture to report its pid, and returns the process.
    pub fn process(&self, name: &str) -> Process {
        let pid = wait_for(&format!("{name} to report its pid"), || {
            fs::read_to_string(self.dir.join(name)).ok()
        });
        self.adopt(pid.trim().parse().unwrap())
    }

    pub fn adopt(&self, pid: Pid) -> Process {
        assert!(pid > 1);
        let process = platform::process(pid).unwrap_or_else(|| panic!("pid {pid} is not there"));
        self.seen.lock().unwrap().push(process.clone());
        process
    }

    /// The tool, wrapping the fixture. `actions` are separated by spaces, and `@name` is
    /// a file in the sandbox.
    pub fn wrapped(&self, grace: &str, actions: &str) -> Command {
        let mut cmd = Command::new(TOOL);
        cmd.args(["--grace", grace, "--", &fixture()]);
        cmd.args(self.expand(actions));
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    pub fn expand(&self, actions: &str) -> Vec<String> {
        let one = |a: &str| match a.strip_prefix('@') {
            Some(name) => self.file(name),
            None => a.into(),
        };
        actions.split_whitespace().map(one).collect()
    }

    /// Starts it with default signal handling, however the tests themselves were started: a shell
    /// starts background jobs with SIGINT ignored, and the tool respects that.
    pub fn start(&self, mut cmd: Command) -> Running {
        unsafe {
            cmd.pre_exec(|| {
                for sig in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        self.adopt(child.id() as Pid);
        Running { child }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        for p in self.seen.lock().unwrap().iter() {
            signal::deliver(p, libc::SIGKILL);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub struct Running {
    pub child: Child,
}

impl Running {
    pub fn pid(&self) -> Pid {
        self.child.id() as Pid
    }

    /// Hangs up, as a client does that ends in the normal way.
    pub fn close_stdin(&mut self) {
        drop(self.child.stdin.take());
    }

    pub fn kill(&self, sig: i32) {
        let me = platform::process(self.pid()).expect("it is our child and not reaped");
        assert_eq!(signal::deliver(&me, sig), signal::Outcome::Sent);
    }

    pub fn wait(&mut self) -> ExitStatus {
        wait_for("the process to exit", || self.child.try_wait().unwrap())
    }

    pub fn stderr(&mut self) -> String {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut text).unwrap();
        text
    }
}

pub fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + PATIENCE;
    loop {
        if let Some(t) = check() {
            return t;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn alive(p: &Process) -> bool {
    platform::process(p.pid).is_some_and(|now| now.started == p.started && !now.exited)
}

/// Once the tool has exited, everything must be gone already: nobody is left to finish the job.
pub fn assert_gone(processes: &[&Process]) {
    for p in processes {
        assert!(!alive(p), "{} ({}) was left behind", p.command, p.pid);
    }
}

pub fn wait_gone(p: &Process) {
    wait_for(&format!("{} ({}) to go away", p.command, p.pid), || {
        (!alive(p)).then_some(())
    });
}
