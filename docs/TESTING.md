# Testing

Keep the suite lean and behavioral. Test what a caller can observe, inside an
existing scenario when you can, and avoid duplicate micro-tests.

## Rules

- `nivra-tools test-budget` caps the `#[test]` and `#[tokio::test]` count,
  ignored ones included. Raise the limit when a change needs more tests.
- Default tests never use credentials or call a real provider or model. Use
  fakes, fixture transports and injectable clocks.
- Integration tests may talk to a local service, such as a Postgres container.
  Mark them `#[ignore]` so `cargo test` stays self-contained, and run them with
  `cargo test -- --ignored`.
- Each Rust fixture owns a unique `tempfile::tempdir()`. Never coordinate tests
  through a fixed `/tmp` path, a process-wide environment change or a shared
  lock file.
- Take advisory locks in fixtures with `nivra_cli::lock::AdvisoryLock`. If a
  test returns an unexplained `*_locked` result, find the leak. Do not retry or
  serialize the suite to hide it.
- Do not refresh the frozen golden vectors in `fixtures/rust/` to hide a
  changed result. `nivra-tools golden-check` verifies their bytes.

Run the whole [local gate](DEVELOPMENT.md) before you commit. Fixture sources
are in [fixtures](../fixtures/README.md).

## Dashboard client

The React tests run under Node 24 with jsdom, the Node test runner and
`tsc --noEmit`. They need no browser:

```sh
npm ci --prefix rust/nivra-cli/src/runtime/web/v2
npm test --prefix rust/nivra-cli/src/runtime/web/v2
```

`npm test` typechecks, runs the suite and checks that the committed bundle
matches its source. Rust asset tests check MIME types, caching, gzip and
asset hashes.

## Coverage map

| Area | What the tests prove | Where |
| --- | --- | --- |
| Finance and execution | Exact costs and rounding, cash and held units, tick and lot identity, atomic fills, 2-second receipts | `nivra-core/tests`, runtime execution tests |
| Storage and recovery | Writer fencing, crash boundaries, stopped and halted state, dated pointers, carry seals | `nivra-store`, runtime controller tests |
| pi lanes and planner | Strict JSON and tools, evidence checks, failed calls, cancellation, plan supersession | `runtime/agent`, `runtime/planner`, `runtime/harness` |
| Data and history | Source times, malformed rows, immutable receipts, missing bars, partial coverage | Parser, download and preparation fixtures |
| Dashboard | Bearer, Host, method and origin checks, bounded inputs, redaction, no trading controls | Runtime web tests and `web/v2/src` |
| Delivery | Immutable tags and checksums, update admission, rollback on failed health | Updater and preflight tests |
| Research | Registration hashes, leases, hostile output, cancellation, no unsandboxed fallback | `nivra-research` |

## Limits

`nivra agent-check` runs a scripted pi decision and research round trip. See
[pi agent lanes](AGENT.md). Scripted turns test the lane plumbing, not
reasoning quality. Daily bars do not show executable depth or intrabar order.
Real provider calls, sandbox containment on a host and market execution need
separately recorded evidence.

### Market archive integration tests

Start a disposable TimescaleDB container and run the ignored tests. The
URL and password in these commands are for the disposable container. Each
test creates its own database there, so the tests can run in parallel and
repeat against the same container.

```sh
docker run -d --name nivra-archive-f -p 55435:5432 -e POSTGRES_PASSWORD=test timescale/timescaledb:latest-pg17
docker exec nivra-archive-f pg_isready
export NIVRA_ARCHIVE_TEST_URL=postgresql://postgres:test@127.0.0.1:55435/postgres
TMPDIR=/tmp cargo test --workspace --locked -- --ignored
docker rm -f nivra-archive-f
```

Set `NIVRA_ARCHIVE_SIZE_REPLAY=1` for the CLI test to replay 4,377 synthetic
batches and print the two checkpointed book sizes.

Set `NIVRA_ARCHIVE_WINDOW_PERF=1` and pass `--nocapture` to seed 22,000
synthetic quote batches and time a one-hour tape slice across five sessions.

### Research history integration test

The ignored `research_history` test reads releases that `load_release.py`
has already loaded, checks row counts against each manifest, and prints
read times. See [research history releases](MARKET_DATA.md#research-history-releases).

```sh
export NIVRA_RESEARCH_HISTORY_TEST_URL=postgresql://postgres:PASSWORD@127.0.0.1:55441/nivra_history
TMPDIR=/tmp cargo test --release -p nivra-store --locked loaded_releases -- --ignored --nocapture
```

The test skips with a message when the variable is unset.

The ignored `a_decade_campaign_reads_research_history_and_runs_luau_strategies`
test runs a 120-month `nse_daily` campaign through the loop's own manifest,
snapshot and coverage check, then runs `cross_sectional_momentum` and
`rsi2_reversion` through the bar worker. It prints the read and run times.
Build the release binaries first, because the test starts `nivra bar-worker`
beside it:

```sh
cargo build --release --locked -p nivra-cli --bins
TMPDIR=/tmp cargo test --release --locked -p nivra-cli --bin nivra a_decade_campaign -- --ignored --nocapture
```

The ignored `shipped_option_strategies_backtest_loaded_releases` test runs
both shipped option strategies over two months of each option release, twice,
and checks that the reports match and that their accounting adds up:

```sh
TMPDIR=/tmp cargo test --release -p nivra-research --locked shipped_option_strategies -- --ignored --nocapture
```

Set `NIVRA_OPTION_BACKTEST_REPORT_DIR` to an existing directory to save each
report there, without its timing and source digest. Compare the files from
two builds to prove that a change to the engine or a shipped strategy's code
left every trade and total unchanged.

### Synthetic feed load

Run the feed probe in a release build on Linux.

```sh
NIVRA_FEED_LOAD=1 cargo test --release -p nivra-cli --bin nivra --locked \
  synthetic_feed_load -- --ignored --nocapture
```

The probe alternates six-second idle and 540-message-per-second samples.
It measures CPU time on the feed reader and observation preparation threads,
and counts each time either thread returns from its wait. It runs the
protobuf decoder, screening snapshot, selection, and observation encoder
with 2,000 keys, 20 in full mode. The strategy worker, book transaction, and
network are outside this probe.

### Local live-bot simulation (`nivra-tools live-sim`)

To benchmark the full live paper tick-to-order path locally (no network, no
broker, disposable SQLite paper book), build the release binaries and run
`nivra-tools live-sim`:

```sh
cargo build --release --locked --bins -p nivra-cli -p nivra-tools
target/release/nivra-tools live-sim --duration-secs 6 --rate 540
```

`live-sim` drives a paced 540-tick/s synthetic burst (2,000 LTPC cash equities,
20 Full-depth cash shortlist equities, Nifty 50 spot, and a 10-contract Full-depth
Nifty option chain) through the real `market_feed::Cache`, `Link::ingest`,
`Worker::snapshot`, `Observation` encoder, persistent hardened
`nivra strategy-worker` processes (`vwap_trend.luau` and
`nifty_option_orb_vwap.luau`), and WAL+FULL SQLite paper book validation and
commits (`Portfolio`, `strategy_action`, `strategy_call_timing`). Every pushed
Full receipt is staged in a real durable archive spool before the book acts on
it, and a 1 Hz dashboard summary is handed to the summary publisher. It prints
p50/p95/p99/max tick-to-order latency (against `MAX_FINANCIAL_AGE = 2000 ms`),
quote age at apply, archive staging latency, dashboard publish latency,
strategy IPC latency, SQLite commit latency, 1 Hz feed snapshot/scan latency,
CPU usage, peak RSS, and error/fill counts, and accepts `--json FILE` for
machine-readable comparisons. It fails when a staged receipt is missing from
the spool.

The book and spool live in a temporary directory. Set `TMPDIR` to a directory
on the same kind of disk the paper host uses: on tmpfs every `fsync` is free
and the staging and commit numbers measure nothing.

```sh
TMPDIR=/var/tmp target/release/nivra-tools live-sim --json /var/tmp/live-sim.json
```


The ignored option archive fixture measures table and index growth and
exercises the options stage from TimescaleDB through the stored comparison.
Run it against the disposable archive and print its measurements.

```sh
NIVRA_ARCHIVE_TEST_URL=postgresql://postgres:test@127.0.0.1:55432/postgres \
  TMPDIR=/tmp cargo test -p nivra-cli --locked option_stage_compares -- --ignored --nocapture
```

The option shadow fixture runs `nivra archive option-shadow` against a
disposable TimescaleDB. It compares the shadow with standalone replay at
the same watermarks and checks restart, partial exits, expiry settlement,
coverage gaps, and changed evidence.

```sh
NIVRA_ARCHIVE_TEST_URL=postgresql://postgres:test@127.0.0.1:55432/postgres \
  cargo test -p nivra-cli --locked --test option_shadow_cli -- --ignored
```
