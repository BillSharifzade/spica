"""Checks that the terminal is restored however the live view ends.

Runs `spica run` inside a pseudo-terminal and ends it three ways (the q key,
Ctrl-C, SIGTERM). For each it checks that the output leaves the alternate
screen, shows the cursor again, and that the process exits. A target must be
listening on the URL given (for example `spica serve`).

    python3 -I scripts/tui-restore-check.py target/release/spica http://127.0.0.1:41500/
"""
import fcntl
import os
import pty
import select
import signal
import struct
import sys
import termios
import time


def run(binary, url, how):
    pid, fd = pty.fork()
    if pid == 0:
        os.execv(binary, [binary, "run", url, "--rate", "100", "--duration", "20s"])
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    out, start, sent = b"", time.time(), False
    status = None
    eof = False
    while time.time() - start < 15 and status is None:
        if not eof:
            ready, _, _ = select.select([fd], [], [], 0.1)
            if ready:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    data = b""
                if data:
                    out += data
                else:
                    eof = True
        else:
            time.sleep(0.05)
        if not sent and time.time() - start > 2:
            sent = True
            if how == "q":
                os.write(fd, b"q")
            elif how == "ctrl-c":
                os.write(fd, b"\x03")
            else:
                os.kill(pid, signal.SIGTERM)
        done, st = os.waitpid(pid, os.WNOHANG)
        if done:
            status = st
    if status is None:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        return False, "did not exit"
    alt_on, alt_off = out.rfind(b"\x1b[?1049h"), out.rfind(b"\x1b[?1049l")
    cursor_on = out.rfind(b"\x1b[?25h")
    ok = alt_on >= 0 and alt_off > alt_on and cursor_on > alt_on
    return ok, f"exit {os.waitstatus_to_exitcode(status)}, left alternate screen: {alt_off > alt_on}, cursor shown: {cursor_on > alt_on}"


failed = False
for how in ("q", "ctrl-c", "sigterm"):
    ok, detail = run(sys.argv[1], sys.argv[2], how)
    print(f"{how:8} {'ok  ' if ok else 'FAIL'} {detail}")
    failed |= not ok
sys.exit(1 if failed else 0)
