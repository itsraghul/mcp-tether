# Experiments

These decided how the tool works. Each one runs on its own and shares no code with `src/`. All results are from one Mac: Apple M4, macOS 26.6 (Darwin 25.6.0), 25 December 2026.

| Program | Question | Takes |
|---|---|---|
| `fork-events.rs` | Can we follow processes that are not our children, and how often does a fast detach get away? | 45 to 65 s |
| `hangup.py` | Can we notice the client hanging up without waking for every message? | 1 s |
| `cost.py` | What does the tool cost? | 45 s |
| `real-client.py` | Does it work with Claude Code and a real MCP server? | 15 s, needs a signed-in `claude` |

```bash
cargo run --release --offline --example fork-events
```

```bash
python3 experiments/hangup.py
```

The recorded output is in the `results-*` files.

## Following processes that are not our children

**kqueue reports them.** `EVFILT_PROC` with `NOTE_FORK`, `NOTE_EXEC` and `NOTE_EXIT` worked for a direct child, a grandchild and a process that had been re-parented to launchd, including forks made by Apple's own `/bin/sh`. The event does not say which process was created, so every fork needs a look at the process table.

**The kernel remembers the original parent, with one exception.** `proc_pidinfo` flavor 17 gives each process a unique id that is never reused, and the unique id of the process that forked it.

| | Own id | Original parent's id | Original parent's version |
|---|---|---|---|
| Re-parented to launchd | kept | kept | not checked |
| Exec while the parent is alive | kept | kept | not checked |
| Exec after re-parenting | kept | **overwritten with launchd's** | kept |

The version is a number that changes with every fork and exec. An app started through `open` has launchd's id and launchd's version, although it inherits the caller's environment. That is how the tool tells an orphan it missed from an app the server opened. This was checked by hand on 25 December 2026 and is guarded by tests, not by `fork-events.rs`.

So a process that has been recorded once stays known, but one that has detached and then exec'd can no longer be connected to the server afterwards. The flavor is in Apple's published kernel source but not in the public headers.

**An exited process can still be read until it is reaped**, if `proc_pidinfo` gets 1 as its third argument. That widens the time in which a middle process can be caught.

## How often a fast detach is caught

The test program forks, calls `setsid`, forks again, and the middle process exits at once. "Burst" is 20 of those back to back, counted one by one. From the recorded run:

| Method | Double fork | Triple fork | Burst of 20 | Through `/bin/sh` |
|---|---|---|---|---|
| Poll every 2 s | 0% | 0% | 0% | 0% |
| Poll every 100 ms | 9.4% | 5.0% | 9.8% | 3.6% |
| Poll every 10 ms | 3.4% | 4.5% | 39.3% | 11.6% |
| Fork events, current parent only | 100% | 98.4% | 58.5% | 100% |
| Fork events, original parent | 100% | 94.9% | 92.9% | 100% |
| + children of the forking process first | 100% | 89.1% | 87.7% | 100% |
| **+ real-time scheduling** | **100%** | **100%** | **100%** | **100%** |

With 20 busy loops on the 10 cores:

| Method | Double fork | Triple fork | Burst of 20 | Through `/bin/sh` |
|---|---|---|---|---|
| Fork events, original parent | 66.4% | 48.1% | 21.6% | 49.5% |
| + children of the forking process first | 66.5% | 48.6% | 21.9% | 55.2% |
| **+ real-time scheduling** | **100%** | **100%** | **100%** | **100%** |

The last row is 2,077 of 2,077 without the busy loops and 1,609 of 1,609 with them. The other rows move by several points between runs, and by far more under load: earlier runs of the same methods under the same busy loops gave 36 to 100%. This recorded run also shared the machine with a compiler. Reading the children of the forking process first made no clear difference by itself. It is kept because it is cheap and was not separated from real-time scheduling in the test.

**What this decided:** fork events drive the tracker, the original parent's id decides who belongs to the server, and the wrapper's one thread asks for real-time scheduling. Polling alone is useless for this; it stays as a fallback every 2 seconds.

## Hang-up

With `NOTE_LOWAT` set to its maximum, 100 messages caused no wake-ups, against 100 without it. The hang-up was still reported in every case: pipe closed, socket closed, socket half-closed as Node's `stdin.end()` does, with unread data in the buffer, and with the client gone before the watch began. `/dev/null` cannot be watched, and a regular file never reports a hang-up.
