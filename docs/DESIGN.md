# Design

spica measures how long a request took from the moment it *should* have been sent. This document explains how
the pieces make that number trustworthy, and where the number stops being trustworthy.

## The problem: coordinated omission

A simple load generator runs N loops. Each loop sends a request, waits for the response, records the time, and sends
the next one. If the server freezes for two seconds, each loop records one slow request and then waits. The requests
that real users would have sent during those two seconds are never sent, so they are never measured. The tail of
the latency distribution is missing exactly where the server was worst.

spica's default mode is open loop. A schedule says when each request is due. Latency is `end of response - due time`.
A request that was due during a stall but could only be sent after it carries the whole stall in its latency, the
way a user who arrived during the stall would have experienced it. Closed-loop mode exists for comparison and for
peak-throughput runs, and every report of it says what it hides.

## Schedule

A load shape is a list of segments, each a straight line from one rate to another (`shape.rs`). Constant, ramp, step
and spike are all built from segments. With a piecewise linear rate `r(t)`, the expected number of requests by time
`t` is a quadratic in each segment and can be inverted in closed form. `Shape::due_time(n)` returns the time at which
request `n` is due, `Shape::cumulative_at(t)` the reverse. The schedule is a pure function: there is no list of future
requests, so memory does not depend on rate or duration. Property tests check that due times never decrease, stay
inside the run, and invert the cumulative count.

## Generator

```text
pacer thread ──add_permits──▶ Semaphore ◀──acquire── worker 0 ── connection 0
 (sleeps, then spins          (a counter)            worker 1 ── connection 1
  the last 250 µs)                                   worker N ── connection N
```

* The **pacer** is an OS thread, not an async task, so a busy runtime cannot delay it. It computes how many requests
  have fallen due (`floor(cumulative_at(now)) + 1`) and adds that many permits. It sleeps until the next due time
  minus 250 µs and yields in a loop for the rest. At high rates it never sleeps; it then uses one core. That is the price
  of a 1 ms-accurate schedule on a timer wheel with 1 ms granularity.
* A **worker** owns one connection (HTTP/1.1) or one stream slot on a shared connection (HTTP/2). It takes a permit,
  claims the next sequence number `n` with an atomic increment, and computes `due = start + due_time(n)`. It sends the
  request and records `now - due`.
* If every worker is busy, permits accumulate. The backlog is the difference of two counters. When a worker frees up it
  takes the oldest outstanding sequence number, whose due time is in the past, and the wait shows up in its latency.
* When the schedule ends, workers keep working off the backlog until `--drain` has passed. Requests still unclaimed are
  counted as `unsent`, per interval, from the shape: they are errors, not silence, and lower bounds in the percentiles.

Connections are opened before the schedule starts, so connection set-up is not charged to the first requests. A
connection that is lost is reopened by the worker that finds it broken, and that time is charged to the request.

## Latency histograms

`hist.rs` is a high-dynamic-range histogram of microseconds. Values below 256 are exact. Above that each power of
two is split into 128 equal buckets, so a bucket is at most 1/128 wide relative to its lowest value and a reported
quantile is at most 0.78% above the exact one (never below it). The layout is fixed at 3,328 counters of 8 bytes,
27 KB, whatever the samples are. Recording is a leading-zero count, a shift and an increment. Merging adds arrays.
Property tests check the error bound against a sorted reference, that merging equals recording together, and that
merging is commutative and associative.

## Bounded memory

The run keeps one histogram for the whole run and one per interval. The interval width is chosen from the duration
so that there are never more than 120 intervals (121 slots, the last holding the final partial interval) (`stats::interval_width`): 100 ms for a 10 s run, 60 s for a one-hour
run. Memory is therefore about 121 x 27 KB plus a few small structures, for any duration or rate. Intervals are
allocated on first use.

A request is filed under the interval in which it was *due*, not the one in which it finished, so a stall appears
where it began. Workers batch 64 samples locally and take the shared lock once per batch.

## What is measured, and what is not

Every request ends in exactly one class (`stats::Outcome`): ok, 4xx, 5xx, rejected by the workload check, refused,
connect timeout, TLS error, reset, early close, malformed, timeout, slow body, HTTP/2 error, unsent, other. All are
counted, shown in the report and included in the error rate. A failure never counts as a success.

Which requests are in the latency percentiles depends on what is known about their latency:

* **A complete response**, whatever its status, has a latency and is recorded as it is.
* **A request that was given up on while the server had not answered** (timeout, slow body, connect timeout, or
  unsent because the run ended) has a latency that is unknown but at least the time it waited, from its due time to
  the moment it was given up. It is recorded at that value, in the same histograms as the responses, and also in a
  second histogram that holds only these requests. Leaving it out would let a server that hangs on some requests show
  a good p99, which is coordinated omission again. Unsent requests are recorded once per interval at the wait of the
  last request due in that interval, which is a lower bound for the others.
* **A request that failed quickly** (refused, reset, early close, malformed, TLS and HTTP/2 errors) has no latency
  worth recording: it says nothing about how long the service takes to answer. It is counted on its own line and is
  not in the percentiles. When more than 1% of requests are in this group a note next to the percentiles says so.

A percentile is a **lower bound** when a request that was given up on lies at or below it: that request's true latency
is larger than recorded, so the true percentile may be larger too (`stats::bounded_quantile`). The text summary,
live view, HTML and JSON mark such a value with `>` (JSON lists the names in `latency_us.lower_bounds`), and a note
says how many requests did not finish. An assertion with an upper limit on a lower-bound value fails, because the
value cannot be shown to be below the limit; a lower limit that the floor already clears passes. If nothing at all was
recorded, latency assertions fail instead of passing on an empty histogram.

The default check accepts any status below 400. A workload can replace it, and can ask for the response body.

## Watching itself

A generator that is starved of CPU produces late requests, and late requests look like a slow server. Two measurements
tell them apart (`engine::assess`):

1. **Idle start lag.** When a worker had to wait for a permit, it was idle when the request fell due. The difference
   between the due time and the moment it was able to send is the generator's own delay: pacer latency plus
   wake-up latency. The 99th percentile must stay under `--lag-limit` (default 5 ms).
2. **Timer overshoot.** A task on the same runtime asks for a 1 ms sleep over and over and records how late it wakes.
   Samples are weighted by elapsed milliseconds, so one long stall counts for the time it lasted. This catches a
   generator that is blocked while every worker is waiting on it, which idle lag cannot see.

If either exceeds the limit the result is marked unreliable: the report says so and why, the HTML report leads with
it, and the process exits with status 3. When a worker finds a permit already waiting, it had only just finished its
previous request, and any delay to the start is queueing behind the server rather than generator lag. That delay is
recorded separately ("busy" in the report); when half the requests wait more than a millisecond this way, the report
adds a note naming the server or `--connections` as the limit. It does not make the result unreliable, because it is a
finding about the server.

What this cannot catch: a generator that is slow in a way that affects neither measurement, for example a response
parser that is slow only for large bodies. CPU use is reported, and a warning is printed when it is close to the thread
count.

## HTTP client

`client.rs` uses hyper's connection-level API so that spica, not a pool, decides when connections are opened,
reused and dropped. Every error is mapped to an outcome by walking the error's source chain: I/O error kinds,
hyper's own flags (parse, incomplete message, canceled) and `h2::Error` reasons. The only retry is for a request
that hyper reports as never written on a reused keep-alive connection that turned out to be closed; that is how a
server's idle timeout looks and it is not the server's fault. Everything else is final. Response heads are limited to
64 KiB. A body is read to the end but kept only if the workload asks for it, up to 1 MiB.

TLS is rustls with the `ring` provider and the Mozilla root set, plus an optional `--ca-file`. There is no option to
skip certificate verification: a service under test should be reachable with a certificate that can be trusted, and
a CA file covers private CAs and self-signed development certificates. ALPN chooses HTTP/2 or HTTP/1.1; the first
connection decides for the whole run.

## Responsible use

* Loopback targets (`127.0.0.0/8`, `::1`) run directly.
* Any other target, including private addresses, is refused unless `--allow-remote` is given. The flag's help text
  and the refusal message say that the user must own the target or have permission.
* Non-loopback targets are capped at 500 requests per second and 64 concurrent requests unless `--rate-ceiling` raises
  the first, and they must be open loop, because closed loop has no rate to cap.
* The host is resolved once, the check applies to the resolved addresses, and connections go to that address. A name
  that resolves to both loopback and other addresses counts as remote.
* There is no feature to change the source address, rotate or fake headers, bypass a rate limiter or a WAF, or skip TLS
  verification.

## Terminal view

`tui.rs` renders a `Snapshot` into a `Frame`, a grid of cells with foreground, background and weight. Nothing is
written to the terminal until the frame is complete, and only changed rows are re-sent. The heat map uses half-block
characters so each terminal row holds two latency rows. Brightness is the logarithm of the cell count relative to the
busiest cell in that column, so a single slow request stays visible next to thousands of fast ones. The white trace is
each column's 99th percentile and the grey one its median.

Because a frame is data, the same renderer writes the SVG used in the README (`--svg`), and the tests render at many
sizes, including zero, without a terminal.

The terminal is restored by a guard that leaves the alternate screen, shows the cursor and disables raw mode when it
is dropped, which covers normal exit, `q`, and early return. Ctrl-C arrives as a key event in raw mode and SIGTERM as a
signal; both cancel the run, which then returns normally. A panic hook restores the terminal before the message is
printed; `examples/panic_probe.rs` panics inside the guard and `scripts/tui-restore-check.py` checks the result in a pseudo-terminal. When stdout is not a terminal, or `TERM=dumb`, or `--no-tui` is given, the program prints one progress line
per second to stderr instead and the summary to stdout.

## Proving accuracy

`demo.rs` is a server whose behaviour is a function of the request number. A `pattern` delay repeats a table in a
fixed scrambled order, so any window of `len` requests has exactly the stated distribution. A stall holds every
response that would complete inside a window until the window ends. `tests/accuracy.rs` runs the generator against
these servers and compares the report with the programmed truth. The error it allows is stated in the file and in
the README, and the test fails if a measurement is below the truth, because the server's timers never fire early.

## Limits

* One target URL per run. Requests differ only through a `Workload`.
* The schedule is kept by one pacer thread; above a few hundred thousand requests per second it, not the
  connections, is the limit, and one core is spent on it.
* Time resolution is 1 µs in the histogram, but the runtime's timers fire on 1 ms boundaries, so a worker that
  sleeps for a request sees up to 1 ms of timer error that the idle-lag measurement reports.
* Per-request timeouts count from the send, not from the due time.
* `--connections` caps requests in flight. A real population of users might have more, in which case latency under a
  stall would be lower than a population with no cap would see; the report says when requests waited for a connection.
* No redirects, cookies, or request pipelines.
* Linux is the tested platform. CPU and memory figures come from `/proc`.
