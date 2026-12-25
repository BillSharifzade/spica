# spica

An HTTP load tester that measures latency from the moment each request was due, so a stalled server cannot hide its own stall.

![The live view of an open-loop run against a server that freezes for one second at t=3s. The heat map shows the stall as a diagonal: requests that fell due during the freeze wait until it ends.](assets/live.svg)

*Real output of `spica run http://127.0.0.1:41500/ --rate 300 --duration 8s --svg assets/live.svg` against `spica serve --delay pattern:2ms*90,20ms*9,100ms*1 --stall at=3s,for=1s`. Brightness is the share of a column's requests; the white line is p99, grey is p50. Recorded with `--lag-limit 25ms` on a busy machine; the generator's own start lag was 130 µs at p99, which is also inside the default 5 ms.*

## Try it

```sh
cargo build --release
target/release/spica serve --addr 127.0.0.1:8080 --delay pattern:2ms*90,20ms*9,100ms*1 --stall at=3s,for=1s &
target/release/spica run http://127.0.0.1:8080/ --rate 300 --duration 8s \
    --assert 'p99 < 2s' --assert 'errors < 0.1%' --html report.html --json report.json
```

In a terminal this opens the live view (`q` or Ctrl-C stops it). Piped, or with `--no-tui`, it prints a progress line per second and the summary. `report.html` is one file with no external requests; open it in a browser.

Compare with the same server measured as closed loop, where each connection waits for its own response before sending again:

```sh
target/release/spica run http://127.0.0.1:8080/ --closed --connections 32 --duration 8s
```

## What it does

* **Open loop by default.** Requests leave on a schedule. Latency is `end of response - due time`. A closed-loop mode exists, is labelled everywhere, and the report explains what it hides.
* **Load shapes**: constant, ramp, step and spike, from the command line (`--rate 500`, `--shape ramp:100..2000`, `--shape step:100,500,1000`, `--shape spike:base=100,peak=2000,at=10s,for=2s`) or a TOML scenario file with free-form stages.
* **HTTP/1.1 and HTTP/2**, TLS through rustls. ALPN picks the version; `--http 1|2` forces it. Memory is bounded: one 27 KB histogram per interval, about 120 intervals at most, for any duration.
* **It watches itself.** If the generator cannot keep its own schedule the result is marked unreliable and the exit code is 3.
* **Live heat map** of latency over time in the terminal. The terminal is restored on `q`, Ctrl-C, SIGTERM and panic. With no terminal it prints plain lines.
* **Reports**: a text summary, `--json`, a self-contained `--html` page with the same heat map, and `--svg` of the final terminal frame.
* **Assertions** such as `p99 < 50ms`, `p99.9 <= 200ms`, `max < 1s`, `errors < 0.1%`, `rps >= 900`. Exit code 1 if one fails.
* **Failure classes**: refused, connect timeout, TLS error, reset, early close, malformed response, timeout, slow body, HTTP/2 error, 4xx, 5xx, rejected by check, unsent. Each is counted on its own line. None is counted as a success.

![The HTML report for the run above: summary figures, the heat map, outcome counts, generator self-check and assertions.](assets/report.png)

Exit codes: `0` pass, `1` an assertion failed, `2` bad usage or configuration, `3` the generator could not keep its schedule, `130` interrupted.

### Scenario file

```toml
name = "checkout"
target = "http://127.0.0.1:8080/api/items?page=1"
headers = ["accept: application/json"]
connections = 64
assert = ["p99 < 50ms", "errors < 0.1%"]

[[stage]]
from = 50
to = 500
for = "20s"

[[stage]]
rate = 500
for = "40s"
```

Run it with `spica run --scenario checkout.toml`. Command-line options override the file. `spica run --help` lists everything.

### Plugging in your own requests

Implement `Workload`: `request` builds each request, `check` judges each response, and `setup` runs once before the schedule (to log in, for instance). `examples/login_flow.rs` is a complete worked example: it logs in, then sends requests that carry the token and rejects a 200 whose body is wrong.

```sh
cargo run --release --example login_flow
```

## Measured

All numbers below come from the commands shown, on the machine shown. The load generator and the server run on the same machine and share its CPUs, so they describe that pair.

Every figure below was produced here by the command shown. The load generator and the test server share the same six usable CPU threads (an i7-13620H, Linux 7.3 zen, 16 logical CPUs of which 6 were usable), and other programs were running on the machine, so the figures describe this pair under this load and not either program alone.

### Accuracy against a known truth

`spica serve` can be programmed with exact delays, so the true latency distribution is known. The test `tests/accuracy.rs` measures it and fails if the measurement is below the programmed value or more than 1.6% + 5 ms above it. The histogram itself contributes at most 0.78%; the rest allows for scheduling and the loopback server.

Server `--delay pattern:10ms*90,50ms*9,200ms*1`, 250 requests/s for 8 s (2,000 requests), load average 12 at the start:

| percentile | programmed | measured | error |
|---|---|---|---|
| p50 | 10.0 ms | 10.9 ms | +0.94 ms |
| p95 | 50.0 ms | 50.9 ms | +0.94 ms |
| p99.5 | 200.0 ms | 201.7 ms | +1.73 ms |
| max | 200.0 ms | 204.0 ms | +3.99 ms |

`cargo test --test accuracy -- --nocapture --test-threads=1` prints these tables (the numbers here are from a debug-profile test binary). The test repeats a measurement, up to four times, when the generator reports itself unreliable. On this machine the stall test needed three attempts and the percentile test two; the numbers above are from the attempt that was reliable. Run on a loaded machine without that rule, the same test measured p50 43.8 ms for a programmed 10 ms, and spica flagged that run as unreliable.

### A stall that closed loop hides

Server `--delay fixed:2ms --stall at=2s,for=1s`: every response that would finish during that second is held until it ends. 400 requests/s for 6 s, 32 connections. The true open-loop p99 follows from the schedule: 400 of the 2,400 requests fall due in the stall, their latencies run evenly from 1 s down to 0, so p99 is about 0.94 s and about 200 requests (8.3%) take more than 500 ms.

| measurement | responses | p50 | p99 | max | responses over 500 ms |
|---|---|---|---|---|---|
| open loop, from due time | 2,400 | 3.9 ms | 946.2 ms | 1003.7 ms | 213 (8.88%) |
| closed loop, from send | 28,252 | 4.8 ms | 19.6 ms | 1011.1 ms | 32 (0.11%) |

The closed-loop run saw the stall once, as a maximum, on the 32 requests that were in flight. Its p99 looks healthy. The same server, the same second.

### Comparison with oha

The same stall as above, measured by spica and by `oha` 1.14.0 (`-q 400 -c 32`, with and without `--latency-correction`) against the same local server. The numbers come from the stall section of a `SECS=2 CONNS=16 scripts/bench.sh` run, whose stall runs use fixed settings (6 s, 32 connections) whatever `SECS` is. The load average was 27 at the start on the six usable threads, and the table does not record whether spica flagged itself reliable on these runs. True p99 is about 0.94 s.

| tool | p50 | p99 | max |
|---|---|---|---|
| spica, open loop | 9.92 ms | 946.2 ms | 1004 ms |
| spica, closed loop | 5.54 ms | 9.9 ms | 1003 ms |
| oha -q 400 | 3.58 ms | 946.2 ms | 1004 ms |
| oha -q 400 --latency-correction | 3.60 ms | 946.9 ms | 1004 ms |

Commands (the server was `spica serve --addr 127.0.0.1:41500 --delay fixed:2ms --stall at=2s,for=1s`, restarted for each row):

```text
spica run http://127.0.0.1:41500/ --rate 400 -c 32 -d 6s --lag-limit 5ms
spica run http://127.0.0.1:41500/ --closed -c 32 -d 6s --lag-limit 5ms
oha --no-tui --output-format json -q 400 -c 32 -z 6s http://127.0.0.1:41500/
oha --no-tui --output-format json -q 400 -c 32 -z 6s --latency-correction http://127.0.0.1:41500/
```

With a rate limit, oha also sees the stall. On the p99 of a stall like this one the two tools agree. What spica adds is the per-interval view of when the stall happened, a check on whether the generator itself can be trusted, and a closed-loop mode that says what it hides. The row that misses the stall is spica's own closed-loop mode.

### Cost of the generator

An open-loop run at 300 requests/s for 8 s against `spica serve` used 0.73 CPU-seconds (0.09 of a core) and a peak of 10.7 MiB resident, read from `/proc` and included in every report. The worked example `login_flow` (900 requests over 3 s) used 0.24 CPU-seconds and 8.1 MiB.

### Not measured

* **Peak throughput against `oha`, and the highest rate at which the schedule is kept.** `scripts/bench.sh` does both and prints a table with both commands. A full-length run at load average 40 kept no open-loop rate, and gave spica fewer threads than `oha` (`scripts/bench.py` has since been changed to give both the same). A rerun at full length was refused because the machine had no spare CPU. The 2-second smoke run also kept no rate. No figure is reported.
* Latency of requests over HTTPS and HTTP/2 under load. Both are covered by correctness tests only.

`scripts/bench.sh` was checked for working end to end with `SECS=2 CONNS=16`; those numbers are not reported.

## How it works

```text
pacer thread ── add_permits ──▶ semaphore ◀── acquire ── worker ── connection ── server
(sleeps, spins the last         (a counter)               │
 250 µs; due times are a                                  ▼
 closed-form function of n)              latency = end - (start + due_time(n))
                                                 │
                                    interval histograms ──▶ heat map, reports, assertions
```

`docs/DESIGN.md` has the full argument. In short:

* The schedule is a pure function: request `n` is due at `due_time(n)`, found by inverting the integral of the rate. There is no queue of future requests.
* Workers take the next sequence number when a connection is free. If the server stalls, due times keep passing, and the backlog is two counters. When the stall ends, the late requests are sent and their latency includes the whole wait.
* The histogram has 128 buckets per power of two. A reported quantile is at most 0.78% above the exact one and never below it. Property tests check this, and that merging equals recording together.
* Latency is filed under the interval in which the request was due, so a stall appears where it began.
* Idle-start lag and a 1 ms timer on the same runtime measure the generator itself.

## Design decisions

* **Open loop first.** It is the only mode in which a percentile means what a user experienced during a stall. Closed loop is kept for peak-throughput runs and for showing the difference.
* **A pacer thread, not async timers.** Tokio timers have 1 ms granularity and run on a runtime that may be busy. A thread that sleeps and then spins for the last 250 µs keeps the schedule tight, at the cost of one core at high rates.
* **No histogram per request.** Each worker batches 64 samples and takes one lock. Memory does not grow with request count.
* **Failures have no latency.** A timeout is not a fast request and not a slow one; it is counted in its own class and in the error rate.
* **No option to skip TLS verification.** `--ca-file` adds a private CA or a development certificate.
* **hyper's connection API, not a pool.** The tool decides when connections open and close, so errors can be attributed exactly.

## Responsible use

Use spica only against services you own or have permission to test.

* Loopback targets run directly. Any other target, including private addresses, needs `--allow-remote`, which states that you own it or have permission.
* Non-loopback targets are capped at 500 requests per second (`--rate-ceiling` raises it), 64 connections and 8 streams per connection, and must be open loop.
* The host is resolved once and connections go to the address that passed the check.
* There are no features for hiding the source, rotating identities, or getting past rate limiting or other protection.

## Limits

* One URL per run. Variation between requests needs a `Workload`.
* Latency percentiles cover requests that got a complete response. Failures are counted separately; they do not appear in the percentiles.
* `--connections` caps requests in flight. A real population could have more.
* The pacer spends a core at high rates. Above a few hundred thousand requests per second it, not the connections, is the limit.
* Per-request timeouts count from the send, not from the due time.
* A connect timeout is classified but not covered by an automated test, because it needs an unroutable address.
* The panic path of the terminal guard is covered by a panic hook and checked by hand, not by an automated test. `scripts/tui-restore-check.py` automates the `q`, Ctrl-C and SIGTERM cases.
* Tested on Linux. CPU and memory figures come from `/proc`.
* No redirects, cookies, pipelining, or request bodies from files.
* There has been no independent review.

What was left out on purpose: distributed load, scripting languages, record and replay, per-request logging to disk.

## Tests

`cargo test` runs 65 unit tests, 15 of them property tests (histogram error bound and merging, shape inversion, heat-map conservation, interval merging, and the parsers on arbitrary input), and 35 integration tests that drive the real engine and binary: accuracy against programmed truth (2), each failure class (13), TLS with HTTP/1.1 and HTTP/2 (5), self-monitoring and cancellation (7), exit codes and output files (8). The accuracy tests measure timing and need a machine that is not busy; they retry when the generator reports itself unreliable, and fail if it never does.

## Licence

MIT or Apache-2.0, at your option.
