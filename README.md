# spica

An HTTP load tester that measures latency from the moment each request was due, so a stalled server cannot hide its own stall.

![The live view of an open-loop run against a server that freezes for one second at t=3s. The heat map shows the stall as a diagonal: requests that fell due during the freeze wait until it ends.](assets/live.svg)

*Real output of `spica run http://127.0.0.1:41500/ --rate 300 --duration 8s --svg assets/live.svg` against `spica serve --delay pattern:2ms*90,20ms*9,100ms*1 --stall at=3s,for=1s`. Brightness is the share of a column's requests; the white line is p99, grey is p50.*

## Try it

```sh
cargo build --release
target/release/spica serve --addr 127.0.0.1:8080 --delay pattern:2ms*90,20ms*9,100ms*1 --stall at=3s,for=1s &
target/release/spica run http://127.0.0.1:8080/ --rate 300 --duration 8s \
    --assert 'p99 < 2s' --assert 'errors < 0.1%' --html report.html --json report.json
```

In a terminal this opens the live view (`q` or Ctrl-C stops it). Piped, or with `--no-tui`, it prints a progress line per second and the summary. `report.html` is one file with no external requests.

The demo server stalls once, 3 s after its first request. For closed loop on the same stall, restart it and add `--closed --connections 32` to the `run` command.

## What it does

* **Open loop by default.** Requests leave on a schedule and latency is `end of response - due time`. Closed loop exists, is labelled everywhere, and the report says what it hides.
* **Requests that never finish count.** A request that times out, or is never sent before the run ends, counts as at least the time it waited. A percentile that includes such requests is marked as a lower bound (`p99 >10.0s`), and an assertion on it with an upper limit fails.
* **Shapes**: constant, ramp, step and spike from the command line (`--shape ramp:100..2000`, `--shape spike:base=100,peak=2000,at=10s,for=2s`) or a TOML scenario file with free-form stages (`spica run --scenario checkout.toml`).
* **HTTP/1.1 and HTTP/2**, TLS through rustls. Memory is bounded: one 27 KB histogram per interval and about 120 intervals, however long the run.
* **It watches itself.** If the generator cannot keep its own schedule the result is marked unreliable and the exit code is 3.
* **Reports**: a live heat map of latency over time (terminal restored on `q`, Ctrl-C, SIGTERM and panic), a text summary, `--json`, a self-contained `--html` page and `--svg` of the final frame.
* **Assertions** such as `p99 < 50ms`, `errors < 0.1%`, `rps >= 900`. Exit codes: `0` pass, `1` assertion failed, `2` bad usage, `3` generator unreliable, `130` interrupted.
* **Failure classes**, each counted on its own line and none counted as a success: refused, connect timeout, TLS error, reset, early close, malformed, timeout, slow body, HTTP/2 error, 4xx, 5xx, rejected by check, unsent.
* **Your own requests**: implement the `Workload` trait. `examples/login_flow.rs` logs in, then sends requests carrying the token.

![The HTML report for the run above.](assets/report.png)

## Measured

The generator and the server share one machine (five performance cores of an i7-13620H, nothing else running), so these figures describe that pair. Method and the other figures are in [docs/BENCHMARKS.md](docs/BENCHMARKS.md); `scripts/bench.sh` reproduces them.

**Accuracy.** `spica serve` can be programmed with exact delays, so the true distribution is known. The test fails if a result is below the programmed value or more than 1.6% + 5 ms above it. Server `--delay pattern:10ms*90,50ms*9,200ms*1`, 250 requests/s for 8 s:

| percentile | programmed | measured | error |
|---|---|---|---|
| p50 | 10.0 ms | 11.5 ms | +1.46 ms |
| p95 | 50.0 ms | 51.5 ms | +1.46 ms |
| p99.5 | 200.0 ms | 201.7 ms | +1.73 ms |
| max | 200.0 ms | 201.8 ms | +1.83 ms |

Command: `cargo test --test accuracy -- --nocapture --test-threads=1`.

**A stall that closed loop hides.** Server `--delay fixed:2ms --stall at=2s,for=1s`: responses that would finish in that second are held until it ends. 400 requests/s for 6 s on 32 connections. 400 of the 2,400 requests fall due in the stall, so the true open-loop p99 is about 0.94 s and about 200 requests (8.3%) take over 500 ms.

| measurement | responses | p50 | p99 | max | over 500 ms |
|---|---|---|---|---|---|
| open loop, from due time | 2,400 | 3.7 ms | 946.2 ms | 1002.1 ms | 210 (8.75%) |
| closed loop, from send | 44,692 | 3.8 ms | 4.3 ms | 1002.2 ms | 32 (0.07%) |

Closed loop meets the stall once per connection, as a maximum; its p99 looks healthy. `oha -q 400` also reports p99 near 0.94 s here, so the two tools agree once oha is given a rate.

**Speed.** Closed loop on 64 connections, 8 s each, equal threads:

| tool | requests/s | p50 | p99 | peak memory |
|---|---:|---:|---:|---:|
| spica | 270,016 | 0.22 ms | 0.62 ms | 16.4 MiB |
| oha 1.14.0 | 218,959 | 0.29 ms | 0.46 ms | 564.0 MiB |

In open loop the pair keeps up to 202,500 requests/s on schedule, with a p99 of 4 ms.

## How it works

```text
pacer thread ── add_permits ──▶ semaphore ◀── acquire ── worker ── connection ── server
(sleeps, spins the last         (a counter)               │
 250 µs; due times are a                                  ▼
 closed-form function of n)              latency = end - (start + due_time(n))
                                                 │
                                    interval histograms ──▶ heat map, reports, assertions
```

Request `n` is due at `due_time(n)`, found by inverting the integral of the rate, so there is no queue of future requests. A worker takes the next sequence number when its connection is free; during a stall due times keep passing, and the late requests carry the whole wait when they are finally sent. The histogram has 128 buckets per power of two: a quantile is at most 0.78% above the exact one and never below it. Latency is filed under the interval in which the request was due, so a stall appears where it began. [docs/DESIGN.md](docs/DESIGN.md) has the full argument; [docs/TESTING.md](docs/TESTING.md) lists the tests.

## Design decisions

* **Open loop first.** It is the only mode in which a percentile means what a user experienced during a stall.
* **A pacer thread, not async timers.** Timers have 1 ms granularity on a runtime that may be busy. A thread that sleeps and then spins for the last 250 µs keeps the schedule tight, at the cost of a core at high rates.
* **Give-ups are in the percentiles, quick failures are not.** A timeout says the latency was at least this long; a refused connection says nothing about how long the service takes. A note appears next to the percentiles when more than 1% of requests failed quickly.
* **No option to skip TLS verification.** `--ca-file` adds a private CA or a development certificate.

## Responsible use

Use spica only against services you own or have permission to test.

* Loopback targets run directly. Any other target, including private addresses, needs `--allow-remote`, which states that you own it or have permission.
* Non-loopback targets are capped at 500 requests per second (`--rate-ceiling` raises it), 64 connections and 8 streams per connection, and must be open loop. The host is resolved once and connections go to the address that passed the check.
* There are no features for hiding the source, rotating identities, or getting past rate limiting or other protection.

## Limits

* One URL per run. Variation between requests needs a `Workload`.
* A request that failed quickly has no latency and is not in the percentiles. A percentile marked `>` is a floor, not an estimate.
* Unsent requests are recorded at the wait of the last request due in their interval, which understates the others.
* `--connections` caps requests in flight. A real population could have more.
* The pacer spends a core at high rates and is the limit above a few hundred thousand requests per second.
* The timeout clock starts at the send, not at the due time; a timed-out request is still recorded from its due time.
* A connect timeout is classified but has no automated test, because it needs an unroutable address.
* Tested on Linux. CPU and memory figures come from `/proc`.
* No redirects, cookies or pipelining. Distributed load, scripting, record and replay were left out on purpose.
* No independent review.

## Licence

MIT or Apache-2.0, at your option.
