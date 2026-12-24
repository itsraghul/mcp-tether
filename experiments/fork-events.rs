//! Experiment: what can a macOS process learn about processes it did not start?
//!
//! Part 1: does kqueue report fork, exec and exit for a grandchild, and for a process that has
//!         been re-parented to launchd?
//! Part 2: does the kernel remember a process's original parent after re-parenting?
//! Part 3: how often is a fast double fork plus `setsid` caught by rescanning when a fork is
//!         reported, compared with polling alone?
//!
//! Run: cargo run --release --offline --example fork-events
//!
//! It stands alone on purpose: it shares no code with `src/`, so its result does not change
//! when the tool does. It only signals processes it started itself.

use std::collections::{HashMap, HashSet};
use std::ptr;
use std::time::{Duration, Instant};

type Pid = libc::pid_t;

// ---------------------------------------------------------------- kernel calls

/// `struct proc_uniqidentifierinfo`, returned by `proc_pidinfo` flavor 17. Apple's public
/// headers leave it out; the layout is from the published xnu source (`proc_info_private.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UniqInfo {
    uuid: [u8; 16],
    /// Never reused while the machine is up, unlike a pid.
    unique_id: u64,
    /// The unique id of the process that forked this one. Supposed to survive re-parenting.
    parent_unique_id: u64,
    id_version: i32,
    orig_ppid_version: i32,
    reserved: [u64; 2],
}
const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;

/// `arg` 1 asks for processes that have exited but are not reaped yet as well.
fn uniq(pid: Pid) -> Option<UniqInfo> {
    uniq_arg(pid, 1)
}

fn uniq_arg(pid: Pid, arg: u64) -> Option<UniqInfo> {
    let mut info = UniqInfo::default();
    let size = size_of::<UniqInfo>() as libc::c_int;
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDUNIQIDENTIFIERINFO,
            arg,
            (&raw mut info).cast(),
            size,
        )
    };
    (got == size).then_some(info)
}

fn ppid_of(pid: Pid) -> Option<Pid> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (got == size).then_some(info.pbi_ppid as Pid)
}

fn all_pids() -> Vec<Pid> {
    let mut buf = vec![0 as Pid; 8192];
    let bytes = (buf.len() * size_of::<Pid>()) as libc::c_int;
    let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
    buf.truncate(n.max(0) as usize);
    buf
}

fn child_pids(parent: Pid) -> Vec<Pid> {
    let mut buf = vec![0 as Pid; 1024];
    let bytes = (buf.len() * size_of::<Pid>()) as libc::c_int;
    let n = unsafe { libc::proc_listchildpids(parent, buf.as_mut_ptr().cast(), bytes) };
    buf.truncate(n.max(0) as usize);
    buf
}

fn event(ident: usize, filter: i16, flags: u16, fflags: u32) -> libc::kevent {
    libc::kevent {
        ident,
        filter,
        flags,
        fflags,
        data: 0,
        udata: ptr::null_mut(),
    }
}

fn watch_proc(kq: i32, pid: Pid) -> Result<(), i32> {
    let change = event(
        pid as usize,
        libc::EVFILT_PROC,
        libc::EV_ADD | libc::EV_CLEAR,
        libc::NOTE_FORK | libc::NOTE_EXEC | libc::NOTE_EXIT,
    );
    let r = unsafe { libc::kevent(kq, &change, 1, ptr::null_mut(), 0, ptr::null()) };
    if r == -1 { Err(errno()) } else { Ok(()) }
}

fn wait_events(kq: i32, timeout: Duration) -> Vec<libc::kevent> {
    let mut out = vec![event(0, 0, 0, 0); 64];
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as i64,
        tv_nsec: timeout.subsec_nanos() as i64,
    };
    let n = unsafe { libc::kevent(kq, ptr::null(), 0, out.as_mut_ptr(), 64, &ts) };
    out.truncate(n.max(0) as usize);
    out
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn pipe() -> (i32, i32) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    (fds[0], fds[1])
}

fn send_pid(fd: i32, pid: Pid) {
    let b = pid.to_ne_bytes();
    unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
}

fn recv_pid(fd: i32) -> Option<Pid> {
    let mut b = [0u8; 4];
    let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), 4) };
    (n == 4).then(|| Pid::from_ne_bytes(b))
}

/// Forks. The child runs `f` and exits. `f` may only make system calls.
fn fork(f: impl FnOnce()) -> Pid {
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed: {}", errno());
    if pid == 0 {
        f();
        unsafe { libc::_exit(0) };
    }
    pid
}

/// The only place this program signals anything. `kill(0)` and `kill(-1)` reach far beyond one
/// process, and an earlier version of this file got a 0 from a pid that was read in two halves.
/// So: a real pid only, and only a process created after this experiment started.
fn kill_started(pid: Pid) {
    assert!(pid > 1, "refusing to signal pid {pid}");
    let first = *FIRST_ID.get().unwrap();
    if let Some(u) = uniq_arg(pid, 0) {
        assert!(u.unique_id > first, "refusing to signal older pid {pid}");
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

static FIRST_ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

fn reap(pid: Pid) {
    unsafe { libc::waitpid(pid, ptr::null_mut(), 0) };
}

fn sleep_ms(ms: u64) {
    unsafe { libc::usleep((ms * 1000) as u32) };
}

fn pause_forever() {
    // A bound instead of a real pause, so a crashed experiment cannot leave these running.
    unsafe { libc::sleep(60) };
}

/// Times are in units of 41.67 ns on Apple silicon: 0.5 ms of work, to be done within 1 ms.
#[allow(deprecated)] // libc points to the mach2 crate; this file sticks to one dependency
fn set_realtime(on: bool) {
    const HALF_MS: u32 = 12_000;
    unsafe {
        let thread = libc::pthread_mach_thread_np(libc::pthread_self());
        if on {
            let mut p = libc::thread_time_constraint_policy_data_t {
                period: 0,
                computation: HALF_MS,
                constraint: 2 * HALF_MS,
                preemptible: 1,
            };
            libc::thread_policy_set(
                thread,
                libc::THREAD_TIME_CONSTRAINT_POLICY as u32,
                (&raw mut p).cast(),
                4,
            );
        } else {
            let mut none = 0i32;
            libc::thread_policy_set(
                thread,
                libc::THREAD_STANDARD_POLICY as u32,
                &raw mut none,
                0,
            );
        }
    }
}

fn exec_sh(script: &std::ffi::CStr) {
    let argv = [c"sh".as_ptr(), c"-c".as_ptr(), script.as_ptr(), ptr::null()];
    unsafe { libc::execv(c"/bin/sh".as_ptr(), argv.as_ptr()) };
}

// ---------------------------------------------------------------- part 1

/// What every subject does once the watcher is ready: fork, then exec an Apple binary, which
/// forks again, then exit. Expected events: at least 2 forks, 1 exec, 1 exit.
fn subject_script(go: i32) {
    recv_pid(go);
    let c = fork(|| {});
    reap(c);
    sleep_ms(50);
    exec_sh(c"/bin/sleep 0.05; /bin/sleep 0.05; exit 0");
}

fn part1() {
    println!("== Part 1: events for processes that are not the watcher's children ==");
    for relation in ["direct child", "grandchild", "re-parented to launchd"] {
        let (go_r, go_w) = pipe();
        let (rep_r, rep_w) = pipe();
        let direct = match relation {
            "direct child" => fork(|| {
                send_pid(rep_w, unsafe { libc::getpid() });
                subject_script(go_r);
            }),
            "grandchild" => fork(|| {
                let c = fork(|| {
                    send_pid(rep_w, unsafe { libc::getpid() });
                    subject_script(go_r);
                });
                reap(c);
            }),
            _ => fork(|| {
                unsafe { libc::setsid() };
                fork(|| {
                    sleep_ms(50); // until the parent is gone
                    send_pid(rep_w, unsafe { libc::getpid() });
                    subject_script(go_r);
                });
            }),
        };
        let subject = recv_pid(rep_r).unwrap();
        let ppid = ppid_of(subject);
        let kq = unsafe { libc::kqueue() };
        let registered = watch_proc(kq, subject);
        send_pid(go_w, 1);
        let (mut forks, mut execs, mut exits, mut data) = (0, 0, 0, HashSet::new());
        let end = Instant::now() + Duration::from_millis(1500);
        while exits == 0 && Instant::now() < end {
            for ev in wait_events(kq, Duration::from_millis(100)) {
                if ev.fflags & libc::NOTE_FORK != 0 {
                    forks += 1;
                    data.insert(ev.data);
                }
                execs += (ev.fflags & libc::NOTE_EXEC != 0) as u32;
                exits += (ev.fflags & libc::NOTE_EXIT != 0) as u32;
            }
        }
        let who = match ppid {
            Some(1) => "1 (launchd)".into(),
            Some(p) if p == std::process::id() as Pid => "the watcher".into(),
            Some(p) => format!("{p} (another process)"),
            None => "unknown".into(),
        };
        let ok = registered.is_ok() && forks >= 2 && execs >= 1 && exits == 1;
        println!(
            "{}  {relation}: parent is {who}; register {registered:?}, fork events {forks}, exec {execs}, exit {exits}, fork data {data:?}",
            if ok { "PASS" } else { "FAIL" }
        );
        reap(direct);
        for fd in [go_r, go_w, rep_r, rep_w, kq] {
            unsafe { libc::close(fd) };
        }
    }
}

// ---------------------------------------------------------------- part 2

fn part2() {
    println!("\n== Part 2: does the kernel remember the original parent? ==");
    for exec in [false, true] {
        let (rep_r, rep_w) = pipe();
        let mid = fork(|| {
            unsafe { libc::setsid() };
            fork(|| {
                send_pid(rep_w, unsafe { libc::getpid() });
                if exec {
                    exec_sh(c"exec /bin/sleep 5");
                }
                pause_forever();
            });
            sleep_ms(200);
        });
        let mid_uid = uniq(mid).map(|u| u.unique_id);
        let daemon = recv_pid(rep_r).unwrap();
        sleep_ms(300); // mid has exited now, and is a zombie until we reap it
        let zombie_plain = uniq_arg(mid, 0).is_some();
        let zombie_visible = uniq_arg(mid, 1).is_some();
        let zombie_listed = child_pids(std::process::id() as Pid).contains(&mid);
        reap(mid);
        sleep_ms(50);
        let now = uniq(daemon);
        let ok = ppid_of(daemon) == Some(1)
            && mid_uid.is_some()
            && now.map(|u| u.parent_unique_id) == mid_uid;
        println!(
            "{}  daemon{}: ppid is {:?}, original parent's unique id {:?}, daemon reports {:?}",
            if ok { "PASS" } else { "FAIL" },
            if exec { " that exec'd /bin/sleep" } else { "" },
            ppid_of(daemon),
            mid_uid,
            now.map(|u| u.parent_unique_id),
        );
        println!(
            "NOTE  an exited but unreaped process: unique id readable {zombie_plain}, with arg 1 {zombie_visible}, listed as a child {zombie_listed}"
        );
        kill_started(daemon);
        for fd in [rep_r, rep_w] {
            unsafe { libc::close(fd) };
        }
    }
    exec_and_ids();
    let pids = all_pids();
    let readable = pids.iter().filter(|p| uniq(**p).is_some()).count();
    let t = Instant::now();
    for _ in 0..200 {
        for p in all_pids() {
            std::hint::black_box(uniq(p));
        }
    }
    println!(
        "NOTE  readable for {readable} of {} processes, including pid 1: {}; one scan of all of them takes {:.2} ms",
        pids.len(),
        uniq(1).is_some(),
        t.elapsed().as_secs_f64() * 1000.0 / 200.0
    );
}

/// What exec does to the two ids, before and after the process has been re-parented.
fn exec_and_ids() {
    for orphan in [false, true] {
        let (rep_r, rep_w) = pipe();
        let (go_r, go_w) = pipe();
        let subject = || {
            send_pid(rep_w, unsafe { libc::getpid() });
            recv_pid(go_r);
            exec_sh(c"exec /bin/sleep 5");
        };
        let direct = fork(|| {
            if orphan {
                fork(subject);
            } else {
                subject();
            }
        });
        let pid = recv_pid(rep_r).unwrap();
        if orphan {
            reap(direct);
        }
        sleep_ms(50);
        let before = uniq(pid).unwrap();
        send_pid(go_w, 1);
        sleep_ms(200);
        let after = uniq(pid).unwrap();
        println!(
            "NOTE  exec {}: own id {}, original parent's id {} (now {})",
            if orphan {
                "after re-parenting"
            } else {
                "while the parent is alive"
            },
            if before.unique_id == after.unique_id {
                "kept"
            } else {
                "CHANGED"
            },
            if before.parent_unique_id == after.parent_unique_id {
                "kept"
            } else {
                "CHANGED"
            },
            after.parent_unique_id,
        );
        kill_started(pid);
        if !orphan {
            reap(direct);
        }
        for fd in [rep_r, rep_w, go_r, go_w] {
            unsafe { libc::close(fd) };
        }
    }
}

// ---------------------------------------------------------------- part 3

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    /// fork, setsid, fork, middle process exits at once.
    Double,
    /// The same with two middle processes, both exiting at once.
    Triple,
    /// 20 double forks back to back, so fork events coalesce. Each of the 20 is counted.
    Burst,
    /// The middle process is a shell: what a wrapper script or `npx` does.
    Shell,
}

const SHAPES: [(Shape, &str); 4] = [
    (Shape::Double, "double fork"),
    (Shape::Triple, "triple fork"),
    (Shape::Burst, "burst of 20"),
    (Shape::Shell, "via /bin/sh"),
];

#[derive(Clone, Copy)]
struct Strategy {
    name: &'static str,
    events: bool,
    /// Follow the original parent's unique id as well as the current parent pid.
    lineage: bool,
    /// On a fork event, look at the children of the process that forked before anything else.
    forker_first: bool,
    /// Ask for real-time scheduling, as audio programs do. It needs no privileges.
    realtime: bool,
    poll_ms: u64,
}

const STRATEGIES: [Strategy; 7] = [
    Strategy {
        name: "poll every 2 s",
        events: false,
        lineage: true,
        forker_first: false,
        realtime: false,
        poll_ms: 2000,
    },
    Strategy {
        name: "poll every 100 ms",
        events: false,
        lineage: true,
        forker_first: false,
        realtime: false,
        poll_ms: 100,
    },
    Strategy {
        name: "poll every 10 ms",
        events: false,
        lineage: true,
        forker_first: false,
        realtime: false,
        poll_ms: 10,
    },
    Strategy {
        name: "fork events, current parent",
        events: true,
        lineage: false,
        forker_first: false,
        realtime: false,
        poll_ms: 2000,
    },
    Strategy {
        name: "fork events, original parent",
        events: true,
        lineage: true,
        forker_first: false,
        realtime: false,
        poll_ms: 2000,
    },
    Strategy {
        name: "  + forker's children first",
        events: true,
        lineage: true,
        forker_first: true,
        realtime: false,
        poll_ms: 2000,
    },
    Strategy {
        name: "  + real-time scheduling",
        events: true,
        lineage: true,
        forker_first: true,
        realtime: true,
        poll_ms: 2000,
    },
];

struct Tracker {
    kq: i32,
    strategy: Strategy,
    /// unique id -> pid, for everything ever seen as a descendant
    known: HashMap<u64, Pid>,
}

impl Tracker {
    fn new(root: Pid, strategy: Strategy) -> Tracker {
        let kq = unsafe { libc::kqueue() };
        let mut t = Tracker {
            kq,
            strategy,
            known: HashMap::new(),
        };
        t.add(root, uniq(root).unwrap().unique_id);
        t
    }

    fn add(&mut self, pid: Pid, uid: u64) -> bool {
        if self.known.insert(uid, pid).is_some() {
            return false;
        }
        if self.strategy.events {
            let _ = watch_proc(self.kq, pid); // fails if it has already exited
        }
        true
    }

    /// Reads only the children of the processes that just forked: two or three system calls,
    /// against several hundred for a full rescan.
    fn quick_scan(&mut self, mut forked: Vec<Pid>) {
        loop {
            let mut grew = false;
            for parent in forked.clone() {
                for child in child_pids(parent) {
                    if let Some(u) = uniq(child)
                        && self.known.contains_key(&u.parent_unique_id)
                        && self.add(child, u.unique_id)
                    {
                        grew = true;
                        forked.push(child);
                    }
                }
            }
            if !grew {
                return;
            }
        }
    }

    /// Rescans until nothing new turns up, because a process found now may have forked before
    /// it was being watched.
    fn rescan(&mut self) {
        loop {
            let mut grew = false;
            let parents: Vec<(u64, Pid)> = self.known.iter().map(|(u, p)| (*u, *p)).collect();
            for (uid, pid) in &parents {
                for child in child_pids(*pid) {
                    if let Some(u) = uniq(child)
                        && u.parent_unique_id == *uid
                    {
                        grew |= self.add(child, u.unique_id);
                    }
                }
            }
            if self.strategy.lineage {
                for pid in all_pids() {
                    if let Some(u) = uniq(pid)
                        && self.known.contains_key(&u.parent_unique_id)
                    {
                        grew |= self.add(pid, u.unique_id);
                    }
                }
            }
            if !grew {
                return;
            }
        }
    }
}

fn double_fork(rep_w: i32, levels: u32) {
    let mid = fork(|| {
        unsafe { libc::setsid() };
        nest(rep_w, levels - 1);
    });
    reap(mid);
}

fn nest(rep_w: i32, middles_left: u32) {
    fork(|| {
        if middles_left > 0 {
            nest(rep_w, middles_left - 1);
        } else {
            send_pid(rep_w, unsafe { libc::getpid() });
            pause_forever();
        }
    });
    // Returning lets the caller `_exit` at once, which is the hard case.
}

fn trial(shape: Shape, strategy: Strategy, phase: Duration) -> i32 {
    let (go_r, go_w) = pipe();
    let (rep_r, rep_w) = pipe();
    // The fixture is forked at normal priority, or it would share the watcher's advantage.
    set_realtime(false);
    let expected = if shape == Shape::Burst { 20 } else { 1 };
    let root = fork(|| {
        recv_pid(go_r);
        match shape {
            Shape::Double => double_fork(rep_w, 1),
            Shape::Triple => double_fork(rep_w, 2),
            Shape::Burst => (0..20).for_each(|_| double_fork(rep_w, 1)),
            Shape::Shell => {
                let sh = fork(|| {
                    unsafe { libc::dup2(rep_w, 3) };
                    exec_sh(c"(/bin/sleep 60 & echo $! >&3)");
                });
                reap(sh);
            }
        }
        pause_forever();
    });
    set_realtime(strategy.realtime);
    let mut tracker = Tracker::new(root, strategy);
    // A poll has no reason to line up with the fork, so start it at a random point.
    let started = Instant::now();
    let poll = Duration::from_millis(strategy.poll_ms);
    let mut next_poll = started + poll;
    let go_at = started + phase;
    let mut gone = false;
    let mut end = started + phase + Duration::from_secs(5);
    let mut daemons: Vec<Pid> = Vec::new();
    let mut text = String::new();
    unsafe { libc::fcntl(rep_r, libc::F_SETFL, libc::O_NONBLOCK) };
    while Instant::now() < end {
        let now = Instant::now();
        if !gone && now >= go_at {
            send_pid(go_w, 1);
            gone = true;
        }
        let mut until = next_poll.min(end);
        if !gone {
            until = until.min(go_at);
        } else if daemons.len() < expected {
            until = until.min(now + Duration::from_millis(1));
        }
        let events = wait_events(tracker.kq, until.saturating_duration_since(Instant::now()));
        if !events.is_empty() {
            if strategy.forker_first {
                let forked: Vec<Pid> = events
                    .iter()
                    .filter(|e| e.fflags & libc::NOTE_FORK != 0)
                    .map(|e| e.ident as Pid)
                    .collect();
                tracker.quick_scan(forked);
            }
            tracker.rescan();
        }
        if Instant::now() >= next_poll {
            tracker.rescan();
            next_poll += poll;
        }
        if daemons.len() < expected && gone {
            if shape == Shape::Shell {
                let mut b = [0u8; 16];
                let n = unsafe { libc::read(rep_r, b.as_mut_ptr().cast(), 16) };
                text.push_str(&String::from_utf8_lossy(&b[..n.max(0) as usize]));
                if let Some(line) = text.strip_suffix('\n') {
                    daemons.push(line.parse().unwrap()); // only once the whole line is here
                }
            } else {
                while let Some(p) = recv_pid(rep_r) {
                    daemons.push(p);
                }
            }
            if daemons.len() == expected {
                // One more poll period, so that polling gets its full chance.
                let settle = if strategy.events {
                    Duration::ZERO
                } else {
                    poll
                };
                end = Instant::now() + settle + Duration::from_millis(5);
            }
        }
    }
    assert_eq!(daemons.len(), expected, "the fixture did not report");
    let tracked: HashSet<Pid> = tracker.known.values().copied().collect();
    let caught = daemons.iter().filter(|d| tracked.contains(d)).count() as i32;
    for d in &daemons {
        kill_started(*d);
    }
    kill_started(root);
    reap(root);
    for fd in [go_r, go_w, rep_r, rep_w, tracker.kq] {
        unsafe { libc::close(fd) };
    }
    caught
}

/// Runs trials in `workers` processes at once until the time is up. Each worker reports how
/// many detached processes there were and how many of them were caught.
fn start(shape: Shape, strategy: Strategy, workers: u32, budget: Duration) -> (i32, Vec<Pid>) {
    let (r, w) = pipe();
    let end = Instant::now() + budget;
    let pids = (0..workers)
        .map(|n| {
            fork(|| {
                let mut seed = 0x9e37_79b9u32.wrapping_mul(n + 1) ^ std::process::id();
                let (mut caught, mut total) = (0u32, 0u32);
                while total == 0 || Instant::now() < end {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let span = if strategy.events { 1 } else { strategy.poll_ms };
                    let phase = Duration::from_micros(seed as u64 % (span * 1000));
                    caught += trial(shape, strategy, phase) as u32;
                    total += if shape == Shape::Burst { 20 } else { 1 };
                }
                // One write of four bytes per worker cannot interleave with another's.
                send_pid(w, ((total << 16) | caught) as Pid);
            })
        })
        .collect();
    unsafe { libc::close(w) };
    (r, pids)
}

fn finish((r, pids): (i32, Vec<Pid>)) -> String {
    let (mut caught, mut total) = (0, 0);
    for _ in &pids {
        let both = recv_pid(r).expect("a worker died") as u32;
        caught += both & 0xffff;
        total += both >> 16;
    }
    pids.into_iter().for_each(reap);
    unsafe { libc::close(r) };
    format!(
        "{caught}/{total} {:.1}%",
        caught as f64 * 100.0 / total as f64
    )
}

fn part3(title: &str, strategies: &[Strategy]) {
    println!("\n== Part 3: detached processes caught, {title} ==");
    print!("{:<30}", "");
    SHAPES.iter().for_each(|(_, n)| print!("{n:>19}"));
    println!();
    for s in strategies {
        let budget = Duration::from_millis(1000);
        let cells: Vec<String> = if s.poll_ms >= 100 && !s.events {
            // Slow polls spend their time asleep, so the four shapes can share the machine.
            SHAPES
                .map(|(h, _)| start(h, *s, 20, budget))
                .map(finish)
                .to_vec()
        } else {
            SHAPES
                .map(|(h, _)| finish(start(h, *s, 4, budget)))
                .to_vec()
        };
        print!("{:<30}", s.name);
        cells.iter().for_each(|c| print!("{c:>19}"));
        println!();
    }
}

fn main() {
    let me = uniq(std::process::id() as Pid).expect("proc_pidinfo flavor 17 is not available");
    FIRST_ID.set(me.unique_id).unwrap();
    part1();
    part2();
    part3("normal load", &STRATEGIES);
    let cores = std::thread::available_parallelism().map_or(8, |n| n.get());
    let busy: Vec<Pid> = (0..cores * 2)
        .map(|_| {
            fork(|| {
                let end = unsafe { libc::time(ptr::null_mut()) } + 60;
                while unsafe { libc::time(ptr::null_mut()) } < end {}
            })
        })
        .collect();
    part3(
        &format!("{} busy loops on {cores} cores", cores * 2),
        &STRATEGIES[3..],
    );
    for p in busy {
        kill_started(p);
        reap(p);
    }
}
