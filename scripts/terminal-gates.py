#!/usr/bin/env python3
"""Show which Claude Code features depend on the terminal's name.

Runs `claude` in a pty that answers terminal queries, once as each NAME, and sweeps the mouse over
the screen. Prints the escapes it sends back and the capabilities it logs. A Rex tab answers as
"rex <version>", a plain tab as "ghostty <version>", so a difference between those two runs is a
feature switched off in Rex tabs. No prompt is sent, so a run costs nothing.

    scripts/terminal-gates.py "ghostty 1.4.0" "rex 1.0.1"

Run it from a folder Claude Code already trusts. VAR=value arguments are set for every run.
"""
import collections
import fcntl
import os
import pty
import re
import select
import signal
import struct
import sys
import tempfile
import termios
import time

ROWS, COLS, CELL_W, CELL_H = 45, 130, 8, 16
ST = rb"(?:\x07|\x1b\\)"
# A session's own variables would make the child report to the pane this runs in.
INHERITED = re.compile(r"REX_|WARDEN|TMUX|CLAUDECODE|CLAUDE_CODE_|CLAUDE_PID|OSC7577|AI_AGENT")


def replies(name):
    def graphics(m):
        i = re.search(rb"i=(\d+)", m[0])
        return b"\x1b_Gi=" + (i[1] if i else b"31") + b";OK\x1b\\"

    return [
        (rb"\x1b\[>0?q", lambda m: b"\x1bP>|" + name.encode() + b"\x1b\\"),
        (rb"\x1b\[c", lambda m: b"\x1b[?62;22;52c"),
        (rb"\x1b\[\?(\d+)\$p", lambda m: b"\x1b[?" + m[1] + b";2$y"),
        (rb"\x1b\[\?u", lambda m: b"\x1b[?0u"),
        (rb"\x1b\[14t", lambda m: b"\x1b[4;%d;%dt" % (ROWS * CELL_H, COLS * CELL_W)),
        (rb"\x1b\[16t", lambda m: b"\x1b[6;%d;%dt" % (CELL_H, CELL_W)),
        (rb"\x1b\[\?996n", lambda m: b"\x1b[?997;1n"),
        (rb"\x1b\]1([01]);\?" + ST, lambda m: b"\x1b]1" + m[1] + b";rgb:2020/2020/2020\x1b\\"),
        (rb"\x1b\]7501;\?" + ST, lambda m: b"\x1b]7501;?\x1b\\"),
        (rb"\x1b\]22;\?[^\x07\x1b]*" + ST, lambda m: b"\x1b]22;1\x1b\\"),
        (rb"\x1b_G[^;\x1b]*a=q[^\x1b]*\x1b\\", graphics),
    ]


def run(name, extra):
    env = {k: v for k, v in os.environ.items() if not INHERITED.match(k)}
    env.update(TERM="xterm-256color", TERM_PROGRAM="ghostty", COLORTERM="truecolor", **extra)
    log = tempfile.NamedTemporaryFile(suffix=".log", delete=False).name
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe("claude", ["claude", "--debug-file", log], env)
    size = struct.pack("HHHH", ROWS, COLS, COLS * CELL_W, ROWS * CELL_H)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, size)
    os.kill(pid, signal.SIGWINCH)
    out, answered, table = b"", 0, replies(name)

    def pump(seconds):
        nonlocal out, answered
        end = time.time() + seconds
        while time.time() < end:
            if select.select([fd], [], [], 0.05)[0]:
                try:
                    out += os.read(fd, 65536)
                except OSError:
                    return
            found = [(m.start(), m.end(), reply(m)) for p, reply in table for m in re.finditer(p, out[answered:])]
            for _, _, reply in sorted(found):
                os.write(fd, reply)
            if found:
                answered += max(end_at for _, end_at, _ in found)

    pump(12)
    started = len(out)
    for y in range(1, ROWS + 1):
        for x in range(1, COLS, 6):
            os.write(fd, b"\x1b[<35;%d;%dM" % (x, y))
        pump(0.12)
    pump(1)
    # Keep reading while it quits: a child writing its last screen to an unread pty never exits.
    os.kill(pid, signal.SIGTERM)
    pump(1)
    os.kill(pid, signal.SIGKILL)
    os.close(fd)
    os.waitpid(pid, 0)

    def kinds(b):
        found = re.findall(rb"\x1b(\]\d+(?:;[a-z]+)?|_G)", b)
        return dict(sorted(collections.Counter(k.decode() for k in found).items()))

    print(f"## {name}\nstart: {kinds(out[:started])}\nhover: {kinds(out[started:])}")
    with open(log, errors="replace") as f:
        print("".join(line for line in f if "Terminal capabilities" in line) or "no capabilities line logged\n")
    os.unlink(log)


if __name__ == "__main__":
    names = [a for a in sys.argv[1:] if "=" not in a]
    if not names:
        sys.exit(__doc__)
    for n in names:
        run(n, dict(a.split("=", 1) for a in sys.argv[1:] if "=" in a))
