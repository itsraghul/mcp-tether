//! macOS: libproc for the process table, kqueue for events, posix_spawn to start the server.

use super::{Event, Lineage, Pid, Process};
use std::ffi::{CString, OsString, c_char, c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::ptr;
use std::time::Duration;

// ---------------------------------------------------------------- process table

/// `struct proc_uniqidentifierinfo` from the published xnu source. Apple's public headers leave
/// it out, so `lineage` checks the size the kernel returns and [`check_support`] runs first.
#[repr(C)]
#[derive(Default)]
struct UniqueIds {
    uuid: [u8; 16],
    id: u64,
    parent_id: u64,
    /// Which program run this is: changes with every fork and exec.
    version: i32,
    /// The version of the process that started this one, as it was then.
    parent_version: i32,
    reserved: [u64; 2],
}
const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;

/// Asks `proc_pidinfo` for processes that have exited but are not reaped yet as well. The middle
/// process of a double fork is often already in that state when we get to look at it.
const INCLUDE_EXITED: u64 = 1;

/// `pbi_status` of a process that has exited but is not reaped (`SZOMB` in `sys/proc.h`).
const SZOMB: u32 = 5;

fn pidinfo<T>(pid: Pid, flavor: c_int, info: &mut T) -> bool {
    let size = size_of::<T>() as c_int;
    let info: *mut T = info;
    unsafe { libc::proc_pidinfo(pid, flavor, INCLUDE_EXITED, info.cast(), size) == size }
}

/// Works for every user's processes. `None` when there is no such process.
pub fn lineage(pid: Pid) -> Option<Lineage> {
    let mut ids = UniqueIds::default();
    pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, &mut ids).then_some(Lineage {
        id: ids.id,
        parent_id: ids.parent_id,
    })
}

/// Whether launchd is the parent only because the real one has exited. False for what launchd
/// started itself, which includes every app opened through `open` or the Finder.
///
/// The parent's unique id cannot tell: an exec after re-parenting replaces it with launchd's.
/// The parent's version is kept.
pub fn is_orphan(pid: Pid) -> bool {
    let (mut own, mut launchd) = (UniqueIds::default(), UniqueIds::default());
    process(pid).is_some_and(|p| p.parent == 1)
        && pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, &mut own)
        && pidinfo(1, PROC_PIDUNIQIDENTIFIERINFO, &mut launchd)
        && own.parent_version != launchd.version
}

/// `None` when there is no such process, or when it runs as another user.
pub fn process(pid: Pid) -> Option<Process> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    if !pidinfo(pid, libc::PROC_PIDTBSDINFO, &mut info) {
        return None;
    }
    let name = if info.pbi_name[0] != 0 {
        &info.pbi_name[..]
    } else {
        &info.pbi_comm[..]
    };
    let name: Vec<u8> = name
        .iter()
        .map(|c| *c as u8)
        .take_while(|c| *c != 0)
        .collect();
    Some(Process {
        pid: info.pbi_pid as Pid,
        parent: info.pbi_ppid as Pid,
        group: info.pbi_pgid as Pid,
        session: unsafe { libc::getsid(pid) },
        started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        command: String::from_utf8_lossy(&name).into_owned(),
        exited: info.pbi_status == SZOMB,
    })
}

pub fn all_pids() -> Vec<Pid> {
    list(|buf, bytes| unsafe { libc::proc_listallpids(buf, bytes) })
}

/// The current children of a process, including exited ones it has not reaped.
pub fn child_pids(parent: Pid) -> Vec<Pid> {
    list(|buf, bytes| unsafe { libc::proc_listchildpids(parent, buf, bytes) })
}

/// Both calls fill what fits and return how many that was, so a full buffer means "ask again".
fn list(call: impl Fn(*mut c_void, c_int) -> c_int) -> Vec<Pid> {
    let mut buf: Vec<Pid> = vec![0; 4096];
    loop {
        let bytes = buf.len() * size_of::<Pid>();
        let n = call(buf.as_mut_ptr().cast(), bytes as c_int).max(0) as usize;
        if n < buf.len() {
            buf.truncate(n);
            return buf;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

pub fn own_pid() -> Pid {
    std::process::id() as Pid
}

pub fn parent_pid() -> Pid {
    unsafe { libc::getppid() }
}

/// The tracker cannot work without the ids above, and they are not a documented interface.
/// Better to say so at the start than to leave processes behind quietly.
pub fn check_support() -> Result<(), String> {
    match lineage(own_pid()) {
        Some(own) if own.id > own.parent_id => Ok(()),
        _ => Err("this version of macOS does not report process lineage as expected".into()),
    }
}

// ---------------------------------------------------------------- signals

/// The bare system call. Use `signal::deliver`, which checks the target first.
pub(crate) fn kill(pid: Pid, signal: i32) -> io::Result<()> {
    check(unsafe { libc::kill(pid, signal) }).map(drop)
}

fn check(result: c_int) -> io::Result<c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

extern "C" fn ignore(_: c_int) {}

/// Keeps `signal` from ending this process, so the event queue can report it instead. Returns
/// false when it was already ignored, as `nohup` does with SIGHUP.
///
/// This installs a handler that does nothing. Setting `SIG_IGN` would be simpler, but the server
/// would inherit it, and `sigaction` handlers are reset when it is started.
pub fn catch(signal: i32) -> bool {
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, ptr::null(), &mut old);
        if old.sa_sigaction == libc::SIG_IGN {
            return false;
        }
        let mut new: libc::sigaction = std::mem::zeroed();
        new.sa_sigaction = ignore as extern "C" fn(c_int) as usize;
        new.sa_flags = libc::SA_RESTART;
        libc::sigaction(signal, &new, ptr::null_mut());
    }
    true
}

// ---------------------------------------------------------------- event queue

pub struct Events {
    queue: OwnedFd,
}

impl Events {
    pub fn new() -> io::Result<Events> {
        // A kqueue is not inherited across fork, so the server never sees this descriptor.
        let fd = check(unsafe { libc::kqueue() })?;
        Ok(Events {
            queue: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn add(&self, ident: usize, filter: i16, fflags: u32, data: isize) -> io::Result<()> {
        let change = libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags,
            data,
            udata: ptr::null_mut(),
        };
        let fd = self.queue.as_raw_fd();
        check(unsafe { libc::kevent(fd, &change, 1, ptr::null_mut(), 0, ptr::null()) }).map(drop)
    }

    /// Reports forks and the exit of any process, related to us or not.
    pub fn watch_process(&self, pid: Pid) -> io::Result<()> {
        let what = libc::NOTE_FORK | libc::NOTE_EXIT;
        self.add(pid as usize, libc::EVFILT_PROC, what, 0)
    }

    /// Reports only the exit, so that a busy client does not wake us with every fork.
    pub fn watch_exit(&self, pid: Pid) -> io::Result<()> {
        self.add(pid as usize, libc::EVFILT_PROC, libc::NOTE_EXIT, 0)
    }

    pub fn watch_signal(&self, signal: i32) -> io::Result<()> {
        self.add(signal as usize, libc::EVFILT_SIGNAL, 0, 0)
    }

    /// Reports when the last writer has closed our stdin, without reading from it. The low-water
    /// mark keeps ordinary messages from waking us: they are the server's, not ours.
    pub fn watch_stdin(&self) -> io::Result<()> {
        let never = i32::MAX as isize;
        self.add(0, libc::EVFILT_READ, libc::NOTE_LOWAT, never)
    }

    /// Waits for events, or until `timeout`. An interrupted wait returns no events.
    pub fn wait(&self, timeout: Duration) -> Vec<Event> {
        let mut raw: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
        let limit = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        let fd = self.queue.as_raw_fd();
        let n = unsafe { libc::kevent(fd, ptr::null(), 0, raw.as_mut_ptr(), 64, &limit) };
        let mut events = Vec::new();
        for ev in &raw[..n.max(0) as usize] {
            let pid = ev.ident as Pid;
            match ev.filter {
                libc::EVFILT_PROC => {
                    if ev.fflags & libc::NOTE_FORK != 0 {
                        events.push(Event::Forked(pid));
                    }
                    if ev.fflags & libc::NOTE_EXIT != 0 {
                        events.push(Event::Exited(pid));
                    }
                }
                libc::EVFILT_SIGNAL => events.push(Event::Signal(ev.ident as i32)),
                // Without the flag, the buffer is merely full.
                libc::EVFILT_READ if ev.flags & libc::EV_EOF != 0 => {
                    events.push(Event::StdinClosed);
                }
                _ => {}
            }
        }
        events
    }
}

// ---------------------------------------------------------------- the server

/// The server process: our only child.
pub struct Server {
    pub pid: Pid,
}

impl Server {
    /// Starts the command, found through `PATH`, suspended before its first instruction. It
    /// inherits every descriptor, the environment, the directory and the process group.
    ///
    /// Suspended, because a server that forks at once could otherwise do so before it is
    /// being watched. Call [`Server::resume`] when it is.
    pub fn spawn_suspended(command: &[OsString]) -> io::Result<Server> {
        let args = command
            .iter()
            .map(|a| CString::new(a.clone().into_vec()))
            .collect::<Result<Vec<CString>, _>>()?;
        let mut argv: Vec<*mut c_char> = args.iter().map(|a| a.as_ptr().cast_mut()).collect();
        argv.push(ptr::null_mut());
        let mut pid: Pid = 0;
        let error = unsafe {
            let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
            libc::posix_spawnattr_init(&mut attr);
            // Rust programs ignore SIGPIPE, and an ignored signal is inherited.
            let mut defaults: libc::sigset_t = 0;
            libc::sigemptyset(&mut defaults);
            libc::sigaddset(&mut defaults, libc::SIGPIPE);
            libc::posix_spawnattr_setsigdefault(&mut attr, &defaults);
            let flags = libc::POSIX_SPAWN_START_SUSPENDED | libc::POSIX_SPAWN_SETSIGDEF;
            libc::posix_spawnattr_setflags(&mut attr, flags as libc::c_short);
            let env = *libc::_NSGetEnviron();
            let e = libc::posix_spawnp(&mut pid, argv[0], ptr::null(), &attr, argv.as_ptr(), env);
            libc::posix_spawnattr_destroy(&mut attr);
            e
        };
        match error {
            0 => Ok(Server { pid }),
            e => Err(io::Error::from_raw_os_error(e)),
        }
    }

    pub fn resume(&self) -> io::Result<()> {
        kill(self.pid, libc::SIGCONT)
    }

    /// The exit code once the server has exited: its own, or 128 plus the signal that ended it.
    pub fn exit_code(&self) -> Option<u8> {
        let mut status = 0;
        let got = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
        if got != self.pid {
            None
        } else if libc::WIFSIGNALED(status) {
            Some(128 + libc::WTERMSIG(status) as u8)
        } else {
            Some(libc::WEXITSTATUS(status) as u8)
        }
    }
}

/// Asks for real-time scheduling for this thread, as audio programs do. No privileges needed.
///
/// The middle process of a double fork may live for a tenth of a millisecond, and on a busy
/// machine an ordinary thread waits longer than that for a processor. In the experiment this
/// took the share of detached processes caught under load from as low as 22% to 100%. It costs
/// nothing while there is nothing to do, and the kernel takes it away from a thread that uses
/// more than it asked for.
#[allow(deprecated)] // libc points to the mach2 crate; one dependency is enough
pub fn react_fast() -> bool {
    unsafe {
        let mut ratio = libc::mach_timebase_info { numer: 1, denom: 1 };
        libc::mach_timebase_info(&mut ratio);
        let micros = |n: u64| (n * 1000 * ratio.denom as u64 / ratio.numer as u64) as u32;
        let mut policy = libc::thread_time_constraint_policy_data_t {
            period: 0,
            computation: micros(500),
            constraint: micros(1000),
            preemptible: 1,
        };
        let thread = libc::pthread_mach_thread_np(libc::pthread_self());
        libc::thread_policy_set(
            thread,
            libc::THREAD_TIME_CONSTRAINT_POLICY as u32,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        ) == libc::KERN_SUCCESS
    }
}

// ---------------------------------------------------------------- descriptors

/// Points our stdout at `/dev/null`. The server has its own copy of the real one, and the client
/// should see it close when the server and its helpers are gone, not when we are.
pub fn let_go_of_stdout() {
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if null >= 0 {
            libc::dup2(null, 1);
            libc::close(null);
        }
    }
}

/// Writes to stderr if that cannot block, and otherwise does nothing.
///
/// Setting `O_NONBLOCK` instead would not do: that belongs to the open pipe, not to our
/// descriptor, so the server would find its own stderr non-blocking.
pub fn write_stderr_if_ready(bytes: &[u8]) {
    let mut fd = libc::pollfd {
        fd: 2,
        events: libc::POLLOUT,
        revents: 0,
    };
    unsafe {
        if libc::poll(&mut fd, 1, 0) == 1 && fd.revents & libc::POLLOUT != 0 {
            libc::write(2, bytes.as_ptr().cast(), bytes.len());
        }
    }
}

// ---------------------------------------------------------------- environments

/// Whether the process was started with exactly `variable` (`NAME=value`) in its environment.
/// The kernel hides the environment of Apple's own programs and of other users' processes.
pub fn has_variable(pid: Pid, variable: &str) -> bool {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // The kernel's limit for arguments and environment together (`ARG_MAX`).
    let mut buf = vec![0u8; 1024 * 1024];
    let mut size = buf.len();
    let got = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    got == 0 && environment(&buf[..size]).any(|v| v == variable.as_bytes())
}

/// The variables in what `KERN_PROCARGS2` returns: the number of arguments, the program's path,
/// some NULs, the arguments and then the environment, each ended by a NUL.
fn environment(raw: &[u8]) -> impl Iterator<Item = &[u8]> {
    let (count, rest) = raw.split_first_chunk::<4>().unwrap_or((&[0; 4], &[]));
    let count = i32::from_ne_bytes(*count).max(0) as usize;
    let path = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
    let rest = &rest[path..];
    let start = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    rest[start..].split(|b| *b == 0).skip(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argument_is_not_a_variable() {
        let raw = |count: i32, rest: &[u8]| [&count.to_ne_bytes()[..], rest].concat();
        let all = raw(2, b"/bin/x\0\0\0\0x\0A=1\0B=2\0C=3\0\0");
        let found: Vec<&[u8]> = environment(&all).filter(|v| !v.is_empty()).collect();
        assert_eq!(found, [b"B=2", b"C=3"]);
        for broken in [&b""[..], b"\x01", &raw(9, b"/x\0\0a\0"), &raw(-1, b"")] {
            assert!(!environment(broken).any(|v| v == b"a"));
        }
    }

    #[test]
    fn a_variable_is_found_in_a_running_process() {
        // This test program: started by cargo, which sets this for it.
        let cargo = std::env::var("CARGO_PKG_NAME").unwrap();
        assert!(has_variable(own_pid(), &format!("CARGO_PKG_NAME={cargo}")));
        assert!(!has_variable(own_pid(), "CARGO_PKG_NAME=other"));
        assert!(!has_variable(own_pid(), "CARGO_PKG_NAME="));
    }
}
