"""Checks that the terminal is restored however the live view ends.

Runs `spica run` inside a pseudo-terminal and ends it three ways (the q key,
Ctrl-C, SIGTERM). For each it checks that the output leaves the alternate
screen, shows the cursor again, and that the process exits. A target must be
listening on the URL given (for example `spica serve`).

With a third argument, the path of the `panic_probe` example, it also checks a
panic: the probe enters the terminal mode of the live view and panics, and the
terminal must be restored before the panic message is printed.

    python3 -I scripts/tui-restore-check.py target/release/spica http://127.0.0.1:41500/ \\
        target/release/examples/panic_probe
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
        if how == "panic":
            os.execv(binary, [binary])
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
        if not sent and how != "panic" and time.time() - start > 2:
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
    if how == "panic":
        # The hook restores the terminal first; unwinding then restores it a second time, after the message.
        first_off = out.find(b"\x1b[?1049l", alt_on)
        message = out.find(b"deliberate panic")
        ok = ok and 0 <= first_off < message and os.waitstatus_to_exitcode(status) == 101
    return ok, f"exit {os.waitstatus_to_exitcode(status)}, left alternate screen: {alt_off > alt_on}, cursor shown: {cursor_on > alt_on}"


failed = False
cases = [("q", sys.argv[1]), ("ctrl-c", sys.argv[1]), ("sigterm", sys.argv[1])]
if len(sys.argv) > 3:
    cases.append(("panic", sys.argv[3]))
for how, binary in cases:
    ok, detail = run(binary, sys.argv[2], how)
    print(f"{how:8} {'ok  ' if ok else 'FAIL'} {detail}")
    failed |= not ok
sys.exit(1 if failed else 0)
