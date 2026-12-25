"""Benchmark driver for spica. Run it through scripts/bench.sh."""
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

BIN = os.path.abspath("target/release/spica")
OHA = os.environ.get("OHA", "oha")
PORT = int(os.environ.get("PORT", "41500"))
CONNS = int(os.environ.get("CONNS", "64"))
SECS = int(os.environ.get("SECS", "8"))
LAG_LIMIT = os.environ.get("LAG_LIMIT", "5ms")
URL = f"http://127.0.0.1:{PORT}/"
TMP = tempfile.mkdtemp(prefix="spica-bench-")
server = None


def start_server(*args):
    global server
    stop_server()
    server = subprocess.Popen([BIN, "serve", "--addr", f"127.0.0.1:{PORT}", *args], stdout=subprocess.DEVNULL)
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", PORT), timeout=0.2).close()
            return
        except OSError:
            time.sleep(0.05)
    raise SystemExit("server did not start")


def stop_server():
    global server
    if server is not None:
        server.terminate()
        server.wait()
        server = None


def run_measured(cmd, out_path):
    """Run cmd with stdout in out_path; return (exit code, cpu seconds, peak RSS MiB) of that process alone."""
    with open(out_path, "wb") as out:
        p = subprocess.Popen(cmd, stdout=out, stderr=subprocess.DEVNULL)
        _, status, ru = os.wait4(p.pid, 0)
    p.returncode = os.waitstatus_to_exitcode(status)
    return p.returncode, ru.ru_utime + ru.ru_stime, ru.ru_maxrss / 1024


def spica(*args):
    path = os.path.join(TMP, "spica.json")
    cmd = [BIN, "run", URL, "--no-tui", "--quiet", "--lag-limit", LAG_LIMIT, "--json", path, *args]
    code, cpu, rss = run_measured(cmd, os.devnull)
    with open(path) as f:
        r = json.load(f)
    r["_cmd"] = " ".join(["spica", "run", URL, *args, "--lag-limit", LAG_LIMIT])
    r["_exit"], r["_cpu"], r["_rss"] = code, cpu, rss
    return r


def oha(*args):
    path = os.path.join(TMP, "oha.json")
    cmd = [OHA, "--no-tui", "--output-format", "json", *args, URL]
    code, cpu, rss = run_measured(cmd, path)
    with open(path) as f:
        r = json.load(f)
    r["_cmd"] = " ".join(["oha", "--no-tui", "--output-format", "json", *args, URL])
    r["_cpu"], r["_rss"] = cpu, rss
    return r


def ms(us):
    return f"{us / 1000:.2f} ms"


def sec_ms(s):
    return f"{s * 1000:.2f} ms"


def main():
    if shutil.which(OHA) is None:
        raise SystemExit(f"{OHA} not found; install it (cargo install oha) or set OHA=/path/to/oha")
    load = open("/proc/loadavg").read().split()[:3]
    cpu = next((l.split(":", 1)[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")), "unknown")
    print(f"machine: {os.uname().sysname} {os.uname().release}, {os.cpu_count()} CPUs visible, {len(os.sched_getaffinity(0))} usable, {cpu}")
    print(f"load average at start: {' '.join(load)}   connections: {CONNS}   each run: {SECS}s   lag limit: {LAG_LIMIT}\n")
    commands = []

    # 1. Peak throughput, closed loop, both tools against the same server.
    start_server()
    # oha spreads its work over every usable core, so spica gets the same number of threads here
    a = spica("--closed", "-c", str(CONNS), "-d", f"{SECS}s", "--threads", str(len(os.sched_getaffinity(0))))
    b = oha("-c", str(CONNS), "-z", f"{SECS}s")
    commands += [a["_cmd"], b["_cmd"]]
    print("## Peak throughput, closed loop, `spica serve` as the target\n")
    print("| tool | requests/s | p50 | p99 | cpu cores used | peak memory |\n|---|---|---|---|---|---|")
    sp_rps = a["throughput"]["ok_per_second"]
    print(f"| spica | {sp_rps:,.0f} | {ms(a['latency_us']['p50'])} | {ms(a['latency_us']['p99'])} | {a['_cpu'] / a['throughput']['elapsed_s']:.2f} | {a['_rss']:.1f} MiB |")
    op = b["summary"]["requestsPerSec"]
    print(f"| oha | {op:,.0f} | {sec_ms(b['latencyPercentiles']['p50'])} | {sec_ms(b['latencyPercentiles']['p99'])} | {b['_cpu'] / b['summary']['total']:.2f} | {b['_rss']:.1f} MiB |")

    # 2. Open loop: the highest rate at which the schedule is kept.
    print("\n## Open loop: does the generator keep its schedule?\n")
    print("Kept means: reported reliable, no errors, and at least 99% of the target rate achieved. A run that was not kept is repeated, up to three attempts; the last attempt is shown.\n")
    print("| target/s | achieved ok/s | p50 | p99 | idle start lag p99 | cpu cores used | kept | attempts |\n|---|---|---|---|---|---|---|---|")
    best = None
    for frac in (0.1, 0.25, 0.5, 0.75, 0.9):
        rate = max(100, int(sp_rps * frac / 100) * 100)
        for attempt in range(1, 4):  # another project may be using the machine; a run that was not kept is repeated
            r = spica("--rate", str(rate), "-c", str(CONNS), "-d", f"{max(4, SECS - 2)}s")
            ok = r["throughput"]["ok_per_second"]
            kept = r["reliable"] and r["requests"]["errors"] == 0 and ok >= 0.99 * rate
            if kept:
                break
        commands.append(r["_cmd"])
        best = rate if kept else best
        lat = r["latency_us"]
        print(f"| {rate:,} | {ok:,.0f} | {ms(lat['p50'])} | {ms(lat['p99'])} | {ms(r['generator']['start_lag_idle_us']['p99'])} | {r['_cpu'] / r['throughput']['elapsed_s']:.2f} | {'yes' if kept else 'no'} | {attempt} |")
    print(f"\nhighest rate kept in this table: {best:,}/s" if best else "\nno rate in this table was kept")

    # 3. A server that stalls for one second: what each tool reports.
    print("\n## One second of stall at t=2s, 400 requests/s, 2 ms service time, 32 connections\n")
    print("The server holds every response that would finish in the window until the window ends.\n")
    rows = []
    stall = ["--delay", "fixed:2ms", "--stall", "at=2s,for=1s"]
    start_server(*stall)
    r = spica("--rate", "400", "-c", "32", "-d", "6s")
    commands.append(r["_cmd"])
    rows.append(("spica, open loop", r["latency_us"]["p50"] / 1e3, r["latency_us"]["p99"] / 1e3, r["latency_us"]["max"] / 1e3))
    start_server(*stall)
    r = spica("--closed", "-c", "32", "-d", "6s")
    commands.append(r["_cmd"])
    rows.append(("spica, closed loop", r["latency_us"]["p50"] / 1e3, r["latency_us"]["p99"] / 1e3, r["latency_us"]["max"] / 1e3))
    for label, extra in (("oha -q 400", []), ("oha -q 400 --latency-correction", ["--latency-correction"])):
        start_server(*stall)
        r = oha("-q", "400", "-c", "32", "-z", "6s", *extra)
        commands.append(r["_cmd"])
        p = r["latencyPercentiles"]
        rows.append((label, p["p50"] * 1e3, p["p99"] * 1e3, r["summary"]["slowest"] * 1e3))
    print("| tool | p50 | p99 | max |\n|---|---|---|---|")
    for name, p50, p99, mx in rows:
        print(f"| {name} | {p50:.2f} ms | {p99:.1f} ms | {mx:.0f} ms |")
    stop_server()

    print("\n## Commands\n")
    print(f"server: `spica serve --addr 127.0.0.1:{PORT}` (and with `{' '.join(stall)}` for the stall table)\n")
    for c in commands:
        print(f"    {c}")


try:
    main()
finally:
    stop_server()
