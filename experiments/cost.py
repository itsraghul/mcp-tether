#!/usr/bin/env python3
"""What the wrapper costs: start-up time, CPU while idle and while messages flow, memory.

Run: cargo build --release --offline && python3 experiments/cost.py
"""
import os
import re
import statistics
import subprocess
import time

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.realpath(os.path.join(HERE, "..", "target", "release", "sweepup-mcp"))
ROUNDS = 150


def start(cmd):
    return subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)


def first_reply(cmd) -> float:
    """From starting the command to the first answer, in ms. `cat` stands in for the server."""
    t = time.perf_counter()
    p = start(cmd)
    p.stdin.write(b"x\n")
    p.stdin.flush()
    p.stdout.readline()
    t = time.perf_counter() - t
    p.stdin.close()
    p.wait()
    return t * 1000


def round_trips(cmd, n=20000) -> float:
    """One request and its answer, in microseconds."""
    p = start(cmd)
    p.stdin.write(b"x\n"); p.stdin.flush(); p.stdout.readline()
    t = time.perf_counter()
    for _ in range(n):
        p.stdin.write(b"x\n"); p.stdin.flush(); p.stdout.readline()
    t = time.perf_counter() - t
    p.stdin.close(); p.wait()
    return t / n * 1e6


def cpu_ms(pid: int) -> float:
    out = subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout
    m, s = re.match(r"\s*(\d+):([\d.]+)", out).groups()
    return (int(m) * 60 + float(s)) * 1000


bare, wrapped = ["/bin/cat", "-u"], [TOOL, "--", "/bin/cat", "-u"]
idle = [start(wrapped) for _ in range(20)]       # several at once: ps counts in steps of 10 ms
time.sleep(1)
before, t0 = sum(cpu_ms(p.pid) for p in idle), time.time()

pairs = [(first_reply(bare), first_reply(wrapped)) for _ in range(ROUNDS)]  # interleaved: same load
a, b = (statistics.median(x) for x in zip(*pairs))
print(f"start to first reply, median of {ROUNDS}: {a:.2f} ms without, {b:.2f} ms with: {b - a:+.2f} ms")
trips = [(round_trips(bare), round_trips(wrapped)) for _ in range(5)]
a, b = (statistics.median(x) for x in zip(*trips))
print(f"request and reply: {a:.1f} us without, {b:.1f} us with")

forks = [TOOL, "--", "/bin/sh", "-c", "i=0; while [ $i -lt 1500 ]; do /usr/bin/true; i=$((i+1)); done; echo done; read x"]
p = start(forks)
t = time.time()
p.stdout.readline()
t = time.time() - t
used = cpu_ms(p.pid)
p.stdin.close(); p.wait()
print(f"a server that starts 1500 commands in {t:.1f} s: {used:.0f} ms of CPU in the wrapper, {used / 1500:.2f} ms each, {used / t / 10:.0f}% of one core")

time.sleep(max(0, 35 - (time.time() - t0)))
seconds = time.time() - t0
used = sum(cpu_ms(p.pid) for p in idle) - before
rss = subprocess.run(["ps", "-o", "rss=", "-p", str(idle[0].pid)], capture_output=True, text=True).stdout
print(f"idle: {used:.0f} ms of CPU for 20 wrappers in {seconds:.0f} s, {used / 20 / seconds / 10:.4f}% of one core each")
print(f"memory: {int(rss) / 1024:.1f} MB resident")
for p in idle:
    p.stdin.close()
    p.wait()
