# Benchmarks

How the figures in the README were produced, under what conditions, and what is not yet measured. Every figure
comes from a command listed here.

## Conditions

The load generator and the server run on the same machine and share its CPUs, so the figures describe this pair of
programs and not either one alone. Machine: an Intel i7-13620H laptop on mains power, Linux 7.3 (zen), with 10 of its
16 logical CPUs available to the run (five performance cores). Other programs used about 1% of the processor. Release
builds unless stated, commit `a86c95d`. All figures come from one run of `scripts/bench.sh`.

## Accuracy against a known truth

`spica serve` takes a programmed delay, so the true latency distribution is known. `tests/accuracy.rs` measures it
and fails if a reported value is below the programmed one, or more than 1.6% plus 5 ms above it. The histogram
contributes at most 0.78% of that; the rest allows for the server's 1 ms timer, request handling in a debug build and
scheduler noise.

```text
cargo test --test accuracy -- --nocapture --test-threads=1
```

The numbers were taken from a debug-profile test binary.

Server `--delay pattern:10ms*90,50ms*9,200ms*1`, 250 requests/s for 8 s (2,000 requests):

| percentile | programmed | measured | error |
|---|---|---|---|
| p50 | 10.0 ms | 11.5 ms | +1.46 ms |
| p90.5 | 50.0 ms | 51.5 ms | +1.46 ms |
| p95 | 50.0 ms | 51.5 ms | +1.46 ms |
| p99.5 | 200.0 ms | 201.7 ms | +1.73 ms |
| max | 200.0 ms | 201.8 ms | +1.83 ms |

Server `--delay fixed:2ms --stall at=2s,for=1s`, 400 requests/s for 6 s on 32 connections. 400 of the 2,400
requests fall due during the stall and their latencies run evenly from 1 s down to 0, so the true open-loop p99 is
about 0.94 s and about 200 requests (8.3%) take more than 500 ms:

| measurement | responses | p50 | p99 | max | responses over 500 ms |
|---|---|---|---|---|---|
| open loop, from due time | 2,400 | 3.7 ms | 946.2 ms | 1002.1 ms | 210 (8.75%) |
| closed loop, from send | 44,692 | 3.8 ms | 4.3 ms | 1002.2 ms | 32 (0.07%) |

### Retries

A measurement is repeated, up to four times, when the generator reports itself unreliable, because the accuracy claim
is about runs in which the generator kept its schedule. Only that verdict can discard an attempt. It is computed from
the generator's own timers (start lag of requests that found an idle connection, and a 1 ms timer on the same
runtime) and never from the latencies measured, so a run with wrong percentiles and a healthy generator is not
repeated; it fails the test. Every discarded attempt is printed together with the numbers it produced. The run
above needed no retry.

## Comparison with oha

The stall above, measured by spica and by `oha` 1.14.0 against the same local server. The true p99 is about 0.94 s.

| tool | p50 | p99 | max |
|---|---|---|---|
| spica, open loop | 3.58 ms | 942.1 ms | 1001 ms |
| spica, closed loop | 3.28 ms | 3.6 ms | 1003 ms |
| oha -q 400 | 3.28 ms | 944.5 ms | 1002 ms |
| oha -q 400 --latency-correction | 3.31 ms | 944.1 ms | 1002 ms |

The server was `spica serve --addr 127.0.0.1:41500 --delay fixed:2ms --stall at=2s,for=1s`, restarted for each row:

```text
spica run http://127.0.0.1:41500/ --rate 400 -c 32 -d 6s --lag-limit 5ms
spica run http://127.0.0.1:41500/ --closed -c 32 -d 6s --lag-limit 5ms
oha --no-tui --output-format json -q 400 -c 32 -z 6s http://127.0.0.1:41500/
oha --no-tui --output-format json -q 400 -c 32 -z 6s --latency-correction http://127.0.0.1:41500/
```

With a rate limit, oha also sees the stall, and its p99 agrees with spica's open-loop p99. The row that misses the
stall is spica's own closed-loop mode.

## Peak throughput, closed loop

spica and oha against `spica serve` for 8 s each, with 64 connections and the same number of threads (`--threads` is
set to the usable CPU count, because oha uses all of them). CPU seconds and peak resident memory are read through
`wait4`.

| tool | requests/s | p50 | p99 | CPU cores used | peak memory |
|---|---:|---:|---:|---:|---:|
| spica | 270,016 | 0.22 ms | 0.62 ms | 3.34 | 16.4 MiB |
| oha | 218,959 | 0.29 ms | 0.46 ms | 3.38 | 564.0 MiB |

The server takes the rest of the machine, so a faster server would allow both tools more. spica keeps histograms of
a fixed size; its memory does not grow with the number of requests.

```text
spica run http://127.0.0.1:41500/ --closed -c 64 -d 8s --threads 10 --lag-limit 5ms
oha --no-tui --output-format json -c 64 -z 8s http://127.0.0.1:41500/
```

## The highest rate that keeps the schedule

Open loop at 10%, 25%, 50%, 75% and 90% of the peak above, 64 connections, 6 s each. A rate is *kept* when the
generator reports itself reliable, no request failed, and at least 99% of the target rate was achieved. A run that
was not kept is repeated, up to three attempts.

| target/s | achieved ok/s | p50 | p99 | idle start lag p99 | CPU cores used | kept | attempts |
|---:|---:|---:|---:|---:|---:|---|---:|
| 27,000 | 26,999 | 0.02 ms | 0.04 ms | 0.01 ms | 1.39 | yes | 1 |
| 67,500 | 67,497 | 0.02 ms | 0.04 ms | 0.01 ms | 2.26 | yes | 1 |
| 135,000 | 134,993 | 0.03 ms | 0.11 ms | 0.01 ms | 3.64 | yes | 1 |
| 202,500 | 202,489 | 0.07 ms | 4.00 ms | 0.01 ms | 4.86 | yes | 1 |
| 243,000 | 240,610 | 32.64 ms | 60.16 ms | 0.01 ms | 4.53 | yes | 2 |

At 243,000/s the server is saturated and requests queue, which open loop shows as latency. Up to 202,500/s the pair
keeps up. On a machine whose cores are all busy with other work, the generator reports itself unreliable instead.

## Cost of the generator

From the report of an open-loop run at 300 requests/s for 8 s against `spica serve` (read from `/proc`): 0.73
CPU-seconds, 0.09 of a core, and a peak of 10.7 MiB resident. The `login_flow` example (900 requests over 3 s) used
0.24 CPU-seconds and 8.1 MiB.
