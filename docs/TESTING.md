# Testing

`cargo test --locked` runs everything below. `cargo fmt --check` and
`cargo clippy --all-targets --all-features -- -D warnings` are clean, and CI runs both with the tests and a release
build.

## Unit and property tests (73)

They live next to the code. Sixteen are property tests (proptest, kept small so the suite stays quick):

| module | property |
|---|---|
| `hist` | every value falls in the bucket that contains it; buckets are contiguous; a quantile is within 0.78% of a sorted reference and never below it; merging equals recording together; merging is commutative and associative; `record_n` equals repeated `record`; count, min and max are exact; quantiles are monotonic |
| `shape` | due times never decrease and stay inside the run; `due_time` inverts the cumulative count; the parser never panics on any input |
| `stats` | merging columns for the heat map preserves every total and histogram |
| `heatmap` | every response lands in exactly one cell |
| `assertion`, `target`, `units` | parsers never panic on arbitrary input |

The rest cover the statistics (a request given up on is a lower bound, a quantile below every give-up is exact, quick
failures are noted past 1%), assertions (an upper limit on a lower-bound percentile fails), the heat map grid, the
terminal frame at many sizes including none, the SVG writer, and URL, duration and shape parsing.

## Integration tests (37)

They start real servers on `127.0.0.1` and drive the real engine or the real binary.

| file | tests | what it proves |
|---|---|---|
| `tests/accuracy.rs` | 2 | reported percentiles against programmed delays; a stall that closed loop hides and open loop shows |
| `tests/failures.rs` | 13 | refused, reset, early close (before and during a body), malformed, oversized head, timeout, slow body, HTTP/2 stream reset, 4xx, 5xx, rejected by the workload check, server closing after every response, unsent: each its own class, never a success, and give-ups carrying a lower bound |
| `tests/give_up.rs` | 2 | a server that never answers 5% of requests fails `p99 < 50ms` and marks p99 as a lower bound in the text, JSON and assertions; a stall longer than the timeout shows in p99 |
| `tests/tls.rs` | 5 | HTTPS with HTTP/1.1 and with HTTP/2 chosen by ALPN; forcing HTTP/2 on an HTTP/1.1 server and an untrusted certificate are TLS errors; an unreadable CA file is reported |
| `tests/engine.rs` | 7 | schedule kept, self-monitoring catches a starved generator, cancellation, accounting of unsent requests |
| `tests/cli.rs` | 8 | remote targets refused without `--allow-remote`, the rate ceiling, usage errors exit 2, assertion exit codes, JSON, HTML and SVG output, closed-loop output explains itself, scenario files |

The accuracy tests measure timing and need a machine that is not busy. A measurement is repeated, up to four times,
only when the generator reports itself unreliable, which it decides from its own timers and never from the latencies
it measured; every discarded attempt is printed with the numbers it produced. If no attempt is reliable the test fails.
See [BENCHMARKS.md](BENCHMARKS.md).

## Terminal restore

`scripts/tui-restore-check.py` runs the binary in a pseudo-terminal and ends the live view four ways: the `q` key,
Ctrl-C, SIGTERM, and a panic (the `panic_probe` example enters the live view's terminal mode and panics). Each must
leave the alternate screen and show the cursor again; for the panic, before the panic message is printed.

```sh
cargo build --release --examples
target/release/spica serve --addr 127.0.0.1:41500 &
python3 -I scripts/tui-restore-check.py target/release/spica http://127.0.0.1:41500/ target/release/examples/panic_probe
```

## Not covered

* A connect timeout is classified but not tested, because it needs an unroutable address.
* TLS and HTTP/2 are tested for correctness, not under load.
* Only Linux is tested.
