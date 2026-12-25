//! Runs the server, notices when it is time to stop, and stops everything it started.

use crate::brand;
use crate::log::say;
use crate::platform::{self, Event, Events, Pid, Process, Server};
use crate::signal::{self, Outcome};
use crate::tracker::Tracker;
use std::collections::HashSet;
use std::ffi::OsString;
use std::time::{Duration, Instant};

/// Full scan when nothing happens. Only a fallback for a missed event, and cheap: about 0.3 ms.
const POLL: Duration = Duration::from_secs(2);

/// Between SIGTERM and SIGKILL when the client is gone and nobody is waiting.
const TERM_WAIT: Duration = Duration::from_secs(2);

/// Between SIGTERM and SIGKILL when we were told to stop. Claude Code 2.1.334 sends SIGINT,
/// SIGTERM 100 ms later and SIGKILL 400 ms after that. If the SIGKILL arrives before we are
/// done, whatever is left stays behind, so this has to fit well inside 500 ms.
const TERM_WAIT_URGENT: Duration = Duration::from_millis(300);

/// Helpers normally notice that the server has exited and follow. They get this long.
const LEFTOVER_WAIT: Duration = Duration::from_millis(250);

/// After this long of repeated SIGKILL, what is left cannot be killed.
const GIVE_UP: Duration = Duration::from_secs(5);

/// How often to look while shutting down.
const TICK: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Running,
    /// Waiting for processes to exit by themselves.
    Grace {
        until: Instant,
    },
    Terminate {
        until: Instant,
    },
    Kill {
        until: Instant,
    },
}

/// Returns the exit code for this process.
pub fn run(command: &[OsString], grace: Duration) -> Result<u8, String> {
    let fail = |what: &str, e: std::io::Error| format!("{what}: {e}");
    platform::check_support()?;
    let events = Events::new().map_err(|e| fail("cannot create an event queue", e))?;

    // Everything is in place before the server exists, so there is no moment at which a signal
    // or a vanished client would go unnoticed.
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SIGHUP or SIGINT ignored from the start is somebody's wish, as with `nohup`. SIGTERM
        // is obeyed regardless.
        if platform::catch(sig) || sig == libc::SIGTERM {
            events
                .watch_signal(sig)
                .map_err(|e| fail("cannot watch signals", e))?;
        }
    }
    let parent = Parent::watch(&events);
    if events.watch_stdin().is_err() {
        // /dev/null, for example. The parent and signals are still watched.
        say("stdin is not a pipe or socket, so its closing cannot be noticed");
    }

    let own = platform::process(platform::own_pid()).ok_or("cannot find this process")?;
    // No two processes have both the same pid and the same start time.
    let id = format!("{}-{}", own.pid, own.started);
    // Nothing else runs in this process yet, so nobody can be reading the environment.
    unsafe { std::env::set_var(brand::MARK_VAR, &id) };

    let server = match Server::spawn_suspended(command) {
        Ok(server) => server,
        Err(e) => {
            say(&format!(
                "cannot run '{}': {e}",
                command[0].to_string_lossy()
            ));
            // The codes a shell uses.
            let missing = e.kind() == std::io::ErrorKind::NotFound;
            return Ok(if missing { 127 } else { 126 });
        }
    };
    // Only now, so that the server does not inherit it.
    if !platform::react_fast() {
        say("no real-time scheduling: on a busy machine a detached process may be missed");
    }
    let tracker =
        Tracker::new(server.pid, &events).ok_or("the server vanished before it started")?;
    platform::let_go_of_stdout();
    let supervisor = Supervisor {
        events,
        server,
        tracker,
        parent,
        grace,
        phase: Phase::Running,
        server_exiting: false,
        exit_code: None,
        asked: HashSet::new(),
        mark: format!("{}={id}", brand::MARK_VAR),
        last: None,
    };
    // Last, with nothing left to do but wait for events: the server may detach something as its
    // first act, and anything we did in between would make us late for it.
    supervisor
        .server
        .resume()
        .map_err(|e| fail("cannot start the server", e))?;
    Ok(supervisor.run())
}

/// Our parent, normally the client. It is watched as well as stdin because the hang-up never
/// comes while any other process, such as another server, holds the client's end of the pipe.
struct Parent {
    pid: Pid,
    gone_at_start: bool,
}

impl Parent {
    fn watch(events: &Events) -> Parent {
        let pid = platform::parent_pid();
        // True when whoever started us has exited since. If that happened even before our own
        // exec, macOS has already replaced the record, and we cannot tell it from having been
        // started by launchd. Ending a session that may be alive would be worse than saying so.
        let own = platform::lineage(platform::own_pid());
        let gone_at_start = platform::lineage(pid).map(|l| l.id) != own.map(|l| l.parent_id);
        if pid <= 1 && !gone_at_start {
            say("started without a parent process; only stdin can tell when the client is gone");
        }
        if pid > 1 {
            // If this fails, the parent has just exited, and `gone` sees that.
            let _ = events.watch_exit(pid);
        }
        Parent { pid, gone_at_start }
    }

    fn gone(&self) -> bool {
        self.gone_at_start || platform::parent_pid() != self.pid
    }
}

struct Supervisor {
    events: Events,
    server: Server,
    tracker: Tracker,
    parent: Parent,
    grace: Duration,
    phase: Phase,
    /// Its exit was reported. The exit code can take a moment longer to become available.
    server_exiting: bool,
    exit_code: Option<u8>,
    /// Processes that got SIGTERM, by pid and start time. Once is enough.
    asked: HashSet<(Pid, u64)>,
    /// What the environment of everything the server started has in it.
    mark: String,
    /// What was running at the last pass of the shutdown. `None` before the first one.
    last: Option<Vec<Process>>,
}

impl Supervisor {
    fn run(mut self) -> u8 {
        let mut next_poll = Instant::now() + POLL;
        loop {
            let now = Instant::now();
            if self.phase == Phase::Running && self.parent.gone() {
                self.wait_for_exit("the parent process has exited");
            }
            let shutting_down = self.phase != Phase::Running || self.exit_code.is_some();
            if shutting_down || now >= next_poll {
                self.tracker.scan(&self.events);
                next_poll = now + POLL;
            }
            if self.exit_code.is_none() {
                self.exit_code = self.server.exit_code();
                if self.exit_code.is_some() {
                    self.server_exited();
                    continue; // scan again before deciding that nothing is left
                }
            }
            if shutting_down && self.step() {
                return self.finish();
            }
            let timeout = if shutting_down || self.server_exiting {
                TICK
            } else {
                next_poll.saturating_duration_since(now)
            };
            let events = self.events.wait(timeout);
            self.handle(events);
        }
    }

    fn handle(&mut self, events: Vec<Event>) {
        let forked: Vec<Pid> = events
            .iter()
            .filter_map(|e| match e {
                Event::Forked(pid) => Some(*pid),
                _ => None,
            })
            .collect();
        // First, because a middle process may be gone in a fraction of a millisecond.
        if !forked.is_empty() {
            self.tracker.forked(forked, &self.events);
            self.tracker.scan(&self.events);
        }
        for event in events {
            match event {
                Event::StdinClosed => self.wait_for_exit("the client closed stdin"),
                Event::Signal(sig) => self.told_to_stop(sig),
                Event::Exited(pid) if pid == self.server.pid => self.server_exiting = true,
                // The loop looks at our parent every time round.
                Event::Exited(_) | Event::Forked(_) => {}
            }
        }
    }

    /// The client has gone. A server that follows the MCP rules now exits by itself.
    fn wait_for_exit(&mut self, why: &str) {
        if self.phase == Phase::Running {
            let until = Instant::now() + self.grace;
            self.phase = Phase::Grace { until };
            // Said only for the log of a client that is still there to read it.
            say(&format!("{why}, stopping"));
        }
    }

    /// Whoever sent the signal is likely to follow it with SIGKILL, so there is no grace period.
    fn told_to_stop(&mut self, sig: i32) {
        let soon = Instant::now() + TERM_WAIT_URGENT;
        match self.phase {
            Phase::Running | Phase::Grace { .. } => {
                say(&format!("received signal {sig}, stopping"));
                self.phase = Phase::Terminate { until: soon };
            }
            Phase::Terminate { until } => {
                self.phase = Phase::Terminate {
                    until: until.min(soon),
                }
            }
            Phase::Kill { .. } => {}
        }
    }

    fn server_exited(&mut self) {
        let soon = Instant::now() + LEFTOVER_WAIT;
        match self.phase {
            Phase::Running => self.phase = Phase::Grace { until: soon },
            Phase::Grace { until } => {
                self.phase = Phase::Grace {
                    until: until.min(soon),
                }
            }
            Phase::Terminate { .. } | Phase::Kill { .. } => {}
        }
    }

    /// One pass of the shutdown, right after a full scan. True when there is nothing left to do.
    ///
    /// Processes that nothing but the mark connects to the server are looked for at the start,
    /// and again whenever one has gone: it may have started another before it went, and on a
    /// busy machine we can be too late to see how.
    fn step(&mut self) -> bool {
        let mut running = self.tracker.running();
        let gone = |p: &Process| {
            let same = |now: &Process| (now.pid, now.started) == (p.pid, p.started);
            !running.iter().any(same)
        };
        if self.last.as_ref().is_none_or(|last| last.iter().any(gone)) {
            self.tracker.find_marked(&self.mark, &self.events);
            running = self.tracker.running();
        }
        self.last = Some(running.clone());
        if running.is_empty() && self.exit_code.is_some() {
            return true;
        }
        let now = Instant::now();
        match self.phase {
            Phase::Grace { until } if now >= until => {
                self.phase = Phase::Terminate {
                    until: now + TERM_WAIT,
                };
                self.terminate(&running);
            }
            Phase::Terminate { until } if now < until => self.terminate(&running),
            Phase::Terminate { .. } => {
                say(&format!(
                    "still running, sending SIGKILL: {}",
                    names(&running)
                ));
                self.phase = Phase::Kill {
                    until: now + GIVE_UP,
                };
                deliver_all(&running, libc::SIGKILL);
            }
            Phase::Kill { until } => {
                if now >= until {
                    return true;
                }
                deliver_all(&running, libc::SIGKILL);
            }
            Phase::Running | Phase::Grace { .. } => {}
        }
        false
    }

    /// SIGTERM to every process that has not had one, including any that appeared since.
    fn terminate(&mut self, running: &[Process]) {
        let new: Vec<Process> = running
            .iter()
            .filter(|p| self.asked.insert((p.pid, p.started)))
            .cloned()
            .collect();
        if !new.is_empty() {
            say(&format!("sending SIGTERM: {}", names(&new)));
            deliver_all(&new, libc::SIGTERM);
        }
    }

    fn finish(self) -> u8 {
        let left = self.tracker.running();
        if !left.is_empty() {
            say(&format!("could not be stopped: {}", names(&left)));
        }
        let foreign = self.tracker.out_of_reach();
        if !foreign.is_empty() {
            say(&format!("left running, owned by another user: {foreign:?}"));
        }
        self.exit_code.unwrap_or(128 + libc::SIGKILL as u8)
    }
}

fn deliver_all(processes: &[Process], sig: i32) {
    for p in processes {
        match signal::deliver(p, sig) {
            Outcome::Sent | Outcome::Gone => {}
            Outcome::Refused => say(&format!("bug: refused to signal pid {}", p.pid)),
            Outcome::Failed(e) => say(&format!("cannot signal {} ({}): {e}", p.command, p.pid)),
        }
    }
}

fn names(processes: &[Process]) -> String {
    let all: Vec<String> = processes
        .iter()
        .map(|p| format!("{} ({})", p.command, p.pid))
        .collect();
    all.join(", ")
}
