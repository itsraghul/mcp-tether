#!/usr/bin/env python3
"""End to end: Claude Code as the client, a real MCP server that starts a headless browser.

usage: python3 experiments/real-client.py [wrapped|bare] [exit|kill] [playwright|devtools]

`exit` lets the client finish; `kill` sends it SIGKILL while the browser is open. `bare` leaves
the tool out, for comparison. Needs `claude` (signed in) and the server in npx's cache;
sends one short prompt to a small model. The server is configured in a temporary file with
--strict-mcp-config, so no settings are read for it or changed.

Processes left over at the end are listed, then stopped if this run started them: they were
seen below the client, and pid and start time still match.
"""
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.join(HERE, "..", "target", "release", "sweepup-mcp")
SERVERS = {
    "playwright": (
        ["@playwright/mcp@latest", "--headless", "--isolated"],
        "Call browser_navigate with url 'data:text/html,<h1>sweepup</h1>'. Then call "
        "browser_wait_for with time {wait}. Then reply with the word done.",
        ["browser_navigate", "browser_wait_for"]),
    "devtools": (
        ["chrome-devtools-mcp@latest", "--headless", "--isolated", "--no-usage-statistics"],
        "Call new_page with url 'data:text/html,<h1>sweepup</h1>'. Then call wait_for with text "
        "['absent'] and timeout {wait}000. Then reply with the word done, whatever it returned.",
        ["new_page", "wait_for"]),
}


def table():
    """pid -> (parent, start time, command)"""
    out = subprocess.run(["ps", "-axo", "pid=,ppid=,lstart=,command="], capture_output=True, text=True).stdout
    rows = {}
    for line in out.splitlines():
        f = line.split(None, 7)
        if len(f) == 8:
            rows[int(f[0])] = (int(f[1]), " ".join(f[2:7]), f[7])
    return rows


def below(root: int, seen: dict) -> None:
    """Adds the current descendants of root, and of anything seen before, to `seen`."""
    rows = table()
    inside = {root} | {p for p, s in seen.items() if p in rows and rows[p][1] == s[1]}
    grew = True
    while grew:
        new = {p for p, r in rows.items() if r[0] in inside} - inside
        inside |= new
        grew = bool(new)
    seen.update({p: rows[p] for p in inside if p in rows and p != root})


def main() -> None:
    mode = sys.argv[1] if len(sys.argv) > 1 else "wrapped"
    ending = sys.argv[2] if len(sys.argv) > 2 else "exit"
    name = sys.argv[3] if len(sys.argv) > 3 else "playwright"
    package, prompt, tools = SERVERS[name]
    command = ([os.path.realpath(TOOL), "--"] if mode == "wrapped" else []) + ["npx", "--offline", "-y"] + package
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CLAUDE", "ANTHROPIC"))}
    with tempfile.TemporaryDirectory() as tmp:
        config = os.path.join(tmp, "mcp.json")
        with open(config, "w") as f:
            json.dump({"mcpServers": {"pw": {"command": command[0], "args": command[1:]}}}, f)
        log_file = os.path.join(tmp, "debug.log")
        log = open(log_file, "w+")
        client = subprocess.Popen(
            ["claude", "-p", prompt.format(wait=3 if ending == "exit" else 30), "--model", "haiku",
             "--mcp-config", config, "--strict-mcp-config", "--setting-sources", "", "--no-session-persistence",
             "--allowedTools", ",".join("mcp__pw__" + t for t in tools),
             "--debug-file", log_file],
            cwd=tmp, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        seen, browser_since = {}, None
        end = time.time() + 75
        while client.poll() is None and time.time() < end:
            below(client.pid, seen)
            if browser_since is None and any("--headless" in s[2] and "Chrom" in s[2] for s in seen.values()):
                browser_since = time.time()
            if ending == "kill" and browser_since and time.time() - browser_since > 4:
                break
            time.sleep(0.2)
        below(client.pid, seen)
        if client.poll() is None:
            client.send_signal(signal.SIGKILL)
        reply = client.communicate()[0].strip()
        gone_at = time.time()
        print(f"== {name}, {mode}, client {'killed with SIGKILL' if ending == 'kill' else 'exits by itself'} ==")
        print(f"client reply: {reply[-200:]!r}, exit status {client.returncode}")
        browser = sum("Chrom" in s[2] for s in seen.values())
        print(f"started below the client: {len(seen)} processes, {browser} of them the browser's")
        while True:
            rows = table()
            left = {p: s for p, s in seen.items() if p in rows and rows[p][1] == s[1] and "(" != rows[p][2][0]}
            if not left or time.time() - gone_at > 8:
                break
            time.sleep(0.1)
        took = time.time() - gone_at
        ok = bool(browser) and not left
        print(f"{'PASS' if ok else 'FAIL'}  left behind after {took:.1f} s: {len(left)}")
        for p, s in left.items():
            print(f"      {p} parent {rows[p][0]}: {s[2][:90]}")
        log.seek(0)
        for line in log:
            if re.search(r"SIG(INT|TERM|KILL)|exited cleanly|, stopping", line):
                print("  client's log:", line.strip()[25:170])
        for p, s in left.items():
            if table().get(p, (0, ""))[1] == s[1]:
                os.kill(p, signal.SIGKILL)


main()
