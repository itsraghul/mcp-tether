//! The set of processes that descend from the server.
//!
//! macOS keeps, for every process, the unique id of the process that forked it. It does not
//! change when that parent exits and the process moves to launchd, so a process belongs to the
//! server exactly when its original parent does. Two things have to be caught in time. A middle
//! process may live for a fraction of a millisecond, and once it has been reaped, nothing
//! connects what it started to the server. And when a process execs after it has moved to
//! launchd, the record of its original parent is overwritten. What has been recorded here stays
//! recorded, because a process keeps its own id through both. That is why a fork
//! event is answered at once, on a real-time thread, first by looking at the children of the
//! process that forked.
//! `experiments/README.md` has the measured rates.

use crate::platform::{self, Events, Pid, Process};
use std::collections::HashMap;

/// Limits, so that a server that forks without end cannot keep us from noticing that it is time
/// to stop. What is left over is picked up on the next round.
const FORK_LIMIT: usize = 256;
const SCAN_LIMIT: usize = 5;

struct Entry {
    pid: Pid,
    /// `None` for a process that runs as another user. It cannot be checked or signalled, but
    /// what it starts can be ours again, so its id is kept.
    process: Option<Process>,
    running: bool,
}

#[derive(Default)]
pub struct Tracker {
    /// By unique id. Exited processes stay until a full scan has collected their children.
    known: HashMap<u64, Entry>,
}

impl Tracker {
    /// Starts with the server itself, which must not have run yet.
    pub fn new(server: Pid, events: &Events) -> Option<Tracker> {
        let mut tracker = Tracker::default();
        let id = platform::lineage(server)?.id;
        tracker.add(server, id, events);
        Some(tracker)
    }

    /// Records `pid` if it is a new descendant.
    fn consider(&mut self, pid: Pid, events: &Events) -> bool {
        match platform::lineage(pid) {
            Some(l) if self.known.contains_key(&l.parent_id) && !self.known.contains_key(&l.id) => {
                self.add(pid, l.id, events)
            }
            _ => false,
        }
    }

    fn add(&mut self, pid: Pid, id: u64, events: &Events) -> bool {
        // Watch first and read second: a fork in between is then reported, not missed. Watching
        // fails when the process has exited already, which the next lines find out as well.
        let _ = events.watch_process(pid);
        let process = platform::process(pid);
        // The pid could have been reused between the calls. Then this is not the process whose
        // ancestry was checked, and it must not be recorded.
        let running = platform::lineage(pid).is_some_and(|l| l.id == id)
            && !process.as_ref().is_some_and(|p| p.exited);
        let process = process.filter(|_| running);
        self.known.insert(
            id,
            Entry {
                pid,
                process,
                running,
            },
        );
        true
    }

    /// Answers fork events: reads the children of the processes that forked, then their
    /// children. A few system calls, so it usually gets there before a middle process is gone.
    pub fn forked(&mut self, mut parents: Vec<Pid>, events: &Events) {
        for _ in 0..FORK_LIMIT {
            let Some(parent) = parents.pop() else { return };
            for child in platform::child_pids(parent) {
                if self.consider(child, events) {
                    parents.push(child);
                    // It may be one of several, and more may have come since.
                    parents.push(parent);
                }
            }
        }
    }

    /// Looks at every process on the machine, usually until a pass finds nothing new. This is
    /// what finds processes that have already moved to launchd.
    pub fn scan(&mut self, events: &Events) {
        self.refresh();
        let finished: Vec<u64> = self
            .known
            .iter()
            .filter(|(_, e)| !e.running)
            .map(|(id, _)| *id)
            .collect();
        for _ in 0..SCAN_LIMIT {
            let mut found = false;
            for pid in platform::all_pids() {
                found |= self.consider(pid, events);
            }
            if !found {
                break;
            }
        }
        // These had exited before the scan began, so they cannot have children it did not see.
        // Without this, a server that keeps starting short commands would grow the map forever.
        for id in finished {
            self.known.remove(&id);
        }
    }

    /// Adds orphans that were started with `mark` in their environment. The backstop for a
    /// process whose way back to the server is lost. Apple's own programs hide their environment.
    ///
    /// The mark alone proves nothing. `open` hands the caller's environment to the app it opens,
    /// so a browser opened for a login has the mark, and an editor may hand it to a new window.
    /// Those have a parent that is still there, or were started by launchd itself. A process
    /// that was missed has lost the one that started it.
    pub fn find_marked(&mut self, mark: &str, events: &Events) {
        for pid in platform::all_pids() {
            let Some(l) = platform::lineage(pid) else {
                continue;
            };
            if !self.known.contains_key(&l.id)
                && pid != platform::own_pid()
                && platform::is_orphan(pid)
                && platform::has_variable(pid, mark)
            {
                self.add(pid, l.id, events);
            }
        }
    }

    /// Notes which processes have exited, and what the others are called now: many start as a
    /// copy of their parent and exec something else.
    pub fn refresh(&mut self) {
        for (id, entry) in self.known.iter_mut().filter(|(_, e)| e.running) {
            let now = platform::process(entry.pid);
            // Asked second, so that a match means `now` is about the same process.
            let same = platform::lineage(entry.pid).is_some_and(|l| l.id == *id);
            entry.running = same && !now.as_ref().is_some_and(|p| p.exited);
            entry.process = now.filter(|_| entry.running);
        }
    }

    /// Descendants that are running and can be signalled, oldest first, so that a parent that
    /// restarts its children is dealt with before they are.
    pub fn running(&self) -> Vec<Process> {
        let mut entries: Vec<_> = self.known.iter().filter(|(_, e)| e.running).collect();
        entries.sort_by_key(|(id, _)| **id);
        entries
            .into_iter()
            .filter_map(|(_, e)| e.process.clone())
            .collect()
    }

    /// Running descendants that belong to another user, which we have no permission to signal.
    pub fn out_of_reach(&self) -> Vec<Pid> {
        self.known
            .values()
            .filter(|e| e.running && e.process.is_none())
            .map(|e| e.pid)
            .collect()
    }

    #[cfg(test)]
    fn size(&self) -> usize {
        self.known.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Server;
    use std::time::Duration;

    fn sh(script: &str) -> (Server, Events, Tracker) {
        let events = Events::new().unwrap();
        let command = ["/bin/sh", "-c", script].map(Into::into);
        let server = Server::spawn_suspended(&command).unwrap();
        let tracker = Tracker::new(server.pid, &events).unwrap();
        (server, events, tracker)
    }

    fn follow(server: &Server, events: &Events, tracker: &mut Tracker) -> usize {
        server.resume().unwrap();
        let mut largest = 0;
        while server.exit_code().is_none() {
            let happened = events.wait(Duration::from_millis(5));
            if !happened.is_empty() {
                tracker.scan(events);
            }
            largest = largest.max(tracker.size());
        }
        largest
    }

    #[test]
    fn finished_commands_are_forgotten() {
        let (server, events, mut tracker) =
            sh("i=0; while [ $i -lt 60 ]; do /usr/bin/true; i=$((i+1)); done");
        let largest = follow(&server, &events, &mut tracker);
        assert!(largest < 20, "{largest} processes remembered at once");
        tracker.scan(&events);
        tracker.scan(&events);
        assert_eq!(tracker.size(), 0);
    }

    /// Other children of the same parent are not the server's.
    #[test]
    fn siblings_are_not_tracked() {
        let (server, events, mut tracker) = sh("exec /bin/sleep 0.2");
        let sibling = Server::spawn_suspended(&["/usr/bin/true".into()]).unwrap();
        server.resume().unwrap();
        tracker.forked(vec![platform::own_pid()], &events);
        tracker.scan(&events);
        let pids: Vec<Pid> = tracker.running().iter().map(|p| p.pid).collect();
        assert_eq!(pids, [server.pid]);
        for s in [server, sibling] {
            s.resume().unwrap();
            while s.exit_code().is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
