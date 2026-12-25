# Benchmarks

How the figures in the README were produced, under what conditions, and what is not yet measured. Every figure
comes from a command listed here.

## Conditions

The load generator and the server run on the same machine and share its CPUs: an Intel i7-13620H with 16 logical
CPUs of which 6 were usable, Linux 7.3 (zen), release builds unless stated. Other programs were using the machine
during the runs, and the load average at the start of each is given. The figures therefore describe this pair of
programs under that load, and not either program alone. `scripts/bench.sh` records the load average and the number of
usable CPUs at the start of its output.

## Accuracy against a known truth

`spica serve` takes a programmed delay, so the true latency distribution is known. `tests/accuracy.rs` measures it
and fails if a reported value is below the programmed one, or more than 1.6% plus 5 ms above it. The histogram
contributes at most 0.78% of that; the rest allows for the server's 1 ms timer, request handling in a debug build and
scheduler noise.

```text
cargo test --test accuracy -- --nocapture --test-threads=1
```

The numbers were taken from a debug-profile test binary, with a load average of 12 at the start.

Server `--delay pattern:10ms*90,50ms*9,200ms*1`, 250 requests/s for 8 s (2,000 requests):

| percentile | programmed | measured | error |
|---|---|---|---|
| p50 | 10.0 ms | 10.9 ms | +0.94 ms |
| p90.5 | 50.0 ms | 50.7 ms | +0.69 ms |
| p95 | 50.0 ms | 50.9 ms | +0.94 ms |
| p99.5 | 200.0 ms | 201.7 ms | +1.73 ms |
| max | 200.0 ms | 204.0 ms | +3.99 ms |

Server `--delay fixed:2ms --stall at=2s,for=1s`, 400 requests/s for 6 s on 32 connections. 400 of the 2,400
requests fall due during the stall and their latencies run evenly from 1 s down to 0, so the true open-loop p99 is
about 0.94 s and about 200 requests (8.3%) take more than 500 ms:

| measurement | responses | p50 | p99 | max | responses over 500 ms |
|---|---|---|---|---|---|
| open loop, from due time | 2,400 | 3.9 ms | 946.2 ms | 1003.7 ms | 213 (8.88%) |
| closed loop, from send | 28,252 | 4.8 ms | 19.6 ms | 1011.1 ms | 32 (0.11%) |

### Retries

A measurement is repeated, up to four times, when the generator reports itself unreliable, because the accuracy claim
is about runs in which the generator kept its schedule. Only that verdict can discard an attempt. It is computed from
the generator's own timers (start lag of requests that found an idle connection, and a 1 ms timer on the same
runtime) and never from the latencies measured, so a run with wrong percentiles and a healthy generator is not
repeated; it fails the test. Every discarded attempt is printed together with the numbers it produced. In the run
above the percentile test used two attempts and the stall test three.

## Comparison with oha

The stall above, measured by spica and by `oha` 1.14.0 against the same local server. These figures are the stall
section of a `SECS=2 CONNS=16 scripts/bench.sh` run (the stall runs use fixed settings, 6 s and 32 connections,
whatever `SECS` is), with a load average of 27 at the start. The table does not record whether spica judged itself
reliable in these runs. The true p99 is about 0.94 s.

| tool | p50 | p99 | max |
|---|---|---|---|
| spica, open loop | 9.92 ms | 946.2 ms | 1004 ms |
| spica, closed loop | 5.54 ms | 9.9 ms | 1003 ms |
| oha -q 400 | 3.58 ms | 946.2 ms | 1004 ms |
| oha -q 400 --latency-correction | 3.60 ms | 946.9 ms | 1004 ms |

The server was `spica serve --addr 127.0.0.1:41500 --delay fixed:2ms --stall at=2s,for=1s`, restarted for each row:

```text
spica run http://127.0.0.1:41500/ --rate 400 -c 32 -d 6s --lag-limit 5ms
spica run http://127.0.0.1:41500/ --closed -c 32 -d 6s --lag-limit 5ms
oha --no-tui --output-format json -q 400 -c 32 -z 6s http://127.0.0.1:41500/
oha --no-tui --output-format json -q 400 -c 32 -z 6s --latency-correction http://127.0.0.1:41500/
```

With a rate limit, oha also sees the stall, and its p99 agrees with spica's open-loop p99. The row that misses the
stall is spica's own closed-loop mode.

## Peak throughput and the highest rate that keeps the schedule

`scripts/bench.sh` measures both and prints the tables:

1. **Peak throughput, closed loop**: spica and oha against `spica serve` with the same number of connections and the
   same number of threads (`--threads` is set to the usable CPU count, because oha uses all of them), with CPU
   seconds and peak resident memory for each process read through `wait4`.
2. **Open loop at 10%, 25%, 50%, 75% and 90% of spica's own peak**: a rate is *kept* when the generator reports
   itself reliable, no request failed, and at least 99% of the target rate was achieved. A run that was not kept is
   repeated, up to three times. The table lists the attempts used and the highest rate kept.
3. **The stall comparison** above.
4. The accuracy tests above, unless `SKIP_ACCURACY` is set.

Peak throughput against oha and the highest kept rate have not been measured on an idle machine, so this document has
no figures for them. A full-length run at a load average of 40, and a short smoke run at 27, each kept no rate: the
generator's own checks reported that the machine did not leave it the CPU to keep its schedule, which is what they are
for.

## Cost of the generator

From the report of an open-loop run at 300 requests/s for 8 s against `spica serve` (read from `/proc`): 0.73
CPU-seconds, 0.09 of a core, and a peak of 10.7 MiB resident. The `login_flow` example (900 requests over 3 s) used
0.24 CPU-seconds and 8.1 MiB.
