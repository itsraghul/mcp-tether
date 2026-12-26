# sweepup-mcp

Runs an MCP stdio server and leaves no processes behind when the client goes away. You put it in front of the server command in your MCP client's config.

When an MCP client crashes or is force-killed, the servers it started can keep running, along with the browsers and helpers those servers started. Killing the server alone does not help, because what it started survives, and killing its process group does not either, because servers often put a browser in a group of its own. This tool records every process the server starts, however it detaches, and stops exactly those.

The [guide](https://itsraghul.github.io/agent-guard/site/sweepup-mcp.html) covers setup step by step.

It was called `mcp-tether` until 26 December 2026. Its sibling [sweepup](https://itsraghul.github.io/agent-guard/site/sweepup.html) does the same for everything a coding agent starts, not only MCP servers.

## Status

Works on macOS, tested on one Mac (Apple M4, macOS 26.6). Not released. Linux is not supported: the build stops with a message.

## Use

You need a Mac and Rust 1.89 or newer:

```bash
cargo install --locked --git https://github.com/itsraghul/sweepup-mcp sweepup-mcp
```

`command -v sweepup-mcp` prints the path to use below. To build it in a clone instead, run `cargo build --release`; the binary is `target/release/sweepup-mcp`.

In an MCP config, make it the `command` and move the server command behind `--`:

```json
{
  "mcpServers": {
    "playwright": {
      "command": "/path/to/sweepup-mcp",
      "args": ["--", "npx", "@playwright/mcp@latest"]
    }
  }
}
```

This is the format Claude Code (`.mcp.json`) and Cursor (`mcp.json`) use. To try it in Claude Code without changing any settings, put it in a file of its own:

```bash
claude --mcp-config ./my-test.json --strict-mcp-config
```

`--grace 5s` before the `--` changes how long the server may take to exit by itself. The default is 3 seconds.

## What it does

The server gets the client's stdin and stdout directly. The wrapper never reads or writes either of them, so it cannot delay or damage a message. Its own messages go to stderr. The one thing the server can notice is the environment variable `SWEEPUP_MCP_SERVER`, which everything it starts inherits.

It starts to shut down when any of these happens:

| What happens | What follows |
|---|---|
| The client closes stdin or dies | The server has the grace period to exit by itself, then SIGTERM, then SIGKILL 2 s later |
| The process that started the wrapper exits | The same. Stdin is not enough: it stays open while any other process holds the client's end |
| The wrapper gets SIGTERM, SIGINT or SIGHUP | SIGTERM at once, SIGKILL 0.3 s later |
| The server exits by itself | What it left running has 0.25 s to follow, then SIGTERM, then SIGKILL 2 s later |

The third row is quick because clients do not wait long. Claude Code 2.1.334 sends SIGINT, then SIGTERM, then SIGKILL, all within half a second. If SIGKILL reaches the wrapper before it has finished, whatever is left stays.

The signals go to every recorded process, and the passes repeat until none is left. The exit code is the server's own, or 128 plus the signal number.

### What it will never signal

A signal is only sent to a process that the kernel's records trace back to the server, or to an orphan that has this wrapper's mark in its environment, and only after its pid and start time have been checked again. An orphan is a process whose own parent has exited. The mark alone is not enough, because it can reach programs that are not the server's: `open` hands it to the app it opens, such as a browser for a login. Those are left alone. Names and command lines are never used to choose a process. Process groups are never signalled. The wrapper itself, its parent, and pids 0, 1 and below are refused in any case.

## What it cannot catch

- **The wrapper itself being killed with SIGKILL.** Nobody is left to clean up. The server still sees stdin close, as it would without the wrapper.
- **A detach that is too fast on an overloaded machine, if it then becomes one of Apple's own programs.** A process that starts another and vanishes within a fraction of a millisecond has to be seen in that time. In the experiments 3,686 of 3,686 were caught, also with all processors busy. With about a hundred tests running at once next to ten busy loops, around 0.2% got away. The wrapper finds those at the end by a variable in their environment, but macOS hides the environment of its own programs, such as `sleep`, and a program can also be started without it. What such a hidden program starts is not found either while that program is running. Nothing reports the ones that are left.
- **Processes the server did not start itself.** A browser opened through `open`, a container started through Docker, a job handed to launchd, or a window in a `tmux` or editor that was already running belongs to that program and not to the server.
- **Processes of another user**, such as anything started through `sudo` or a setuid program. The wrapper has no permission to check them. It names them on stderr and leaves them.
- **A parent that was gone before the wrapper started**, if something else also holds stdin open. macOS keeps no record of it. The wrapper says on stderr that only stdin is being watched.
- **A client that is alive but has forgotten the server.** Stdin is open and the parent exists, so nothing looks wrong.

Three things that may surprise you:

- The grace period starts when the client hangs up, not when the server has read everything that was still waiting. A server that needs longer than that for its backlog is stopped. Raise `--grace` for it.
- A server that deliberately leaves a daemon running, such as a build daemon meant to be reused, loses it.
- If the server asks a running editor for a new window and the editor hands its environment on, a background job left behind by a closed terminal in that window looks like the server's orphan, and is stopped.

It depends on one interface that is in Apple's published kernel source but not in the public headers: `proc_pidinfo` flavor 17, which reports who started a process. If a macOS update changes it, the wrapper refuses to start the server and says why.

## Cost

Measured with `experiments/cost.py`, a release build, on a machine with its usual background load:

| | |
|---|---|
| Added to the server's start | 4 ms |
| Added to a request and its reply | nothing measurable (8.9 against 8.8 µs) |
| Idle | 0.03% of one core, one look at the process table every 2 seconds |
| For each command the server starts | 0.27 ms of CPU |
| Memory | 1.2 MB |

## Tests

```bash
cargo test --offline
```

About 10 seconds. The tests start real processes: a client, the wrapper, a shell, a server and helpers that detach. They signal only what they started, and every helper ends by itself within a minute. Right after a build they can take longer, because macOS checks new programs when they first run.

```bash
cargo fmt --check && cargo clippy --offline --all-targets
```

### What the tests guard

Each of 42 safeguards was removed in a copy of the project to see whether a test fails. For 35 of them one does, also when that test runs alone. No test guards these:

| Safeguard | Why not |
|---|---|
| Real-time scheduling | It changes how often a detach is caught, not whether. The experiment measures it, and a test only checks that macOS grants it |
| Looking at the children of the forking process first | The same |
| Noticing the server's exit code at once when it arrives after the exit event | Depends on timing. Without it, the wrapper can exit up to 2 s late |
| The 2-second poll | It is there for events that get lost, and none did |
| Checking a process's identity again while recording it | Would need a pid to be reused within microseconds |
| Giving up after 5 s of SIGKILL | Would need a process that cannot be killed |
| The limits on scanning while a server forks without end | Would need a fork bomb |

### With a real client and server

`experiments/real-client.py` runs Claude Code with Playwright's or Chrome DevTools' MCP server and a headless browser, using a temporary config file. It was run with the client killed by SIGKILL (both servers) and exiting by itself (Playwright). Nothing was left behind.

That shows the wrapper gets along with them. It does not show a benefit there, because current versions of both servers also cleaned up without the wrapper when the client was killed.

## How it is built

| File | Contents |
|---|---|
| `src/supervise.rs` | Notices when it is time to stop, and the order of the shutdown |
| `src/tracker.rs` | The set of processes that descend from the server |
| `src/signal.rs` | The only place that signals anything, and its checks |
| `src/platform/` | Everything that depends on macOS |
| `src/cli.rs`, `src/log.rs`, `src/brand.rs` | Arguments, messages, and every string with the tool's name |

[experiments/README.md](experiments/README.md) has the measurements behind the design. The only dependency is `libc`.

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
