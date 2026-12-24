#!/usr/bin/env python3
"""Experiment: can the wrapper watch stdin for hang-up without waking for every message?

agent-guard's E8 showed that kqueue reports the hang-up on a pipe. Two questions were open:
Node clients hand the server a unix socket, not a pipe, and a plain read filter wakes the
watcher once per message. NOTE_LOWAT asks to be woken only when a lot of data is waiting; the
hang-up should be reported regardless.

Run: python3 experiments/hangup.py
"""
import os
import select
import socket
import sys
import time

LOWAT = 1
failed = False


def check(label: str, ok: bool, detail: str = "") -> None:
    global failed
    failed |= not ok
    print(f"{'PASS' if ok else 'FAIL'}  {label}{': ' + detail if detail else ''}")


def make(kind: str):
    """Returns (read end, write end, a function that ends the client's side)."""
    if kind == "pipe":
        r, w = os.pipe()
        return r, w, lambda: os.close(w)
    a, b = socket.socketpair()
    r, w = a.detach(), b.detach()
    if kind == "socket, closed":
        return r, w, lambda: os.close(w)
    # Node's `stdin.end()` shuts down one direction and keeps the descriptor open.
    return r, w, lambda: socket.socket(fileno=os.dup(w)).shutdown(socket.SHUT_WR)


def wakeups(kq, seconds: float = 0.05):
    n, eof = 0, False
    end = time.monotonic() + seconds
    while (left := end - time.monotonic()) > 0:
        for ev in kq.control(None, 4, left):
            n += 1
            eof |= bool(ev.flags & select.KQ_EV_EOF)
    return n, eof


for kind in ("pipe", "socket, closed", "socket, half-closed"):
    for lowat in (0, 0x7FFFFFFF):
        name = f"{kind}, {'NOTE_LOWAT' if lowat else 'plain filter'}"
        r, w, hang_up = make(kind)
        kq = select.kqueue()
        kq.control([select.kevent(r, select.KQ_FILTER_READ, select.KQ_EV_ADD | select.KQ_EV_CLEAR,
                                  LOWAT if lowat else 0, lowat)], 0)
        woke = 0
        for _ in range(100):
            os.write(w, b"x" * 200)
            woke += wakeups(kq, 0.001)[0]
            os.read(r, 4096)  # what the server does
        print(f"NOTE  {name}: {woke} wake-ups for 100 messages")
        big = 0
        os.set_blocking(w, False)
        try:
            while True:
                big += os.write(w, b"x" * 65536)
        except BlockingIOError:
            pass
        full = wakeups(kq)[0]
        hang_up()
        n, eof = wakeups(kq)
        check(f"{name}: hang-up reported with {big} bytes still unread", eof)
        print(f"NOTE  {name}: {full} wake-up(s) when the client fills the buffer")

r, w, hang_up = make("pipe")
hang_up()
kq = select.kqueue()
kq.control([select.kevent(r, select.KQ_FILTER_READ, select.KQ_EV_ADD | select.KQ_EV_CLEAR, LOWAT, 0x7FFFFFFF)], 0)
check("client gone before the watch starts: still reported", wakeups(kq)[1])

for path in ("/dev/null", __file__):
    fd = os.open(path, os.O_RDONLY)
    try:
        kq.control([select.kevent(fd, select.KQ_FILTER_READ, select.KQ_EV_ADD | select.KQ_EV_CLEAR)], 0)
        print(f"NOTE  stdin is {os.path.basename(path)}: registers, hang-up reported: {wakeups(kq)[1]}")
    except OSError as e:
        print(f"NOTE  stdin is {os.path.basename(path)}: cannot be watched ({e.strerror})")
sys.exit(failed)
