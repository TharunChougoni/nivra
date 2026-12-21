# Testing

Keep tests fast, lean, and focused on observable behavior.
Test inside existing vertical scenario suites before adding new unit test files.

## Rules

- `nivra-tools test-budget` enforces the hard ceiling on `#[test]` and `#[tokio::test]` functions (currently `LIMIT = 304` in `rust/nivra-tools/src/budget.rs`), including `#[ignore]` tests.
- Default tests never use credentials, network, or real model providers.
- Integration tests that need TimescaleDB or local services carry `#[ignore]` so `cargo test --workspace --locked` stays self-contained.
- Each Rust fixture uses a unique `tempfile::tempdir()`. Never coordinate tests through fixed `/tmp` paths.
- Take advisory locks with `nivra_engine::lock::AdvisoryLock`.
- Never overwrite `fixtures/rust/` golden vectors to hide a changed result (`nivra-tools golden-check`).

## Coverage map

| Area | Layer | Location |
| --- | --- | --- |
| Domain finance, fees, risk, sleeves, calendar | Pure unit tests | `rust/nivra-core/` |
| Luau VM, AST safety, worker containment | Pure unit tests | `rust/nivra-luau/` |
| Book persistence, TimescaleDB, `research.sqlite` | Storage & ignored DB tests | `rust/nivra-store/` |
| `archive_bars`, `minute_replay`, `option_backtest` | Worker & ignored release tests | `rust/nivra-research/` |
| Controller, feeds, execution, rollover, pi lanes, autoresearch | Vertical E2E suites | `rust/nivra-engine/src/runtime/e2e_tests/` |
| Dashboard HTTP/SSE, auth, redaction, ETag, gzip | Real TCP E2E suite | `rust/nivra-web/src/web/e2e_tests.rs` |
| Dashboard React UI | Node 24 + jsdom + `tsc` | `rust/nivra-web/src/web/v2/` |
| CLI, preflight, updater, release checks | Integration tests | `rust/nivra-cli/`, `rust/nivra-tools/` |
| Multi-step state machines | TLA+ models & TLC | `verification/research/*.tla` |

## E2E scenario suites (`nivra-engine`)

The vertical E2E suites in `rust/nivra-engine/src/runtime/e2e_tests/` exercise real SQLite books, real TCP sockets, and real `nivra strategy-worker` processes:

- `agent_lanes.rs` — lane triggers, budgets, tool bridge, and fake `pi` round trips (`fake_pi.rs`).
- `arena_engine.rs` — five-arena Explore, Validate, promotion, Forward testing, and `docs/RESEARCH_TOOLS.md` JSON validation (`check_tool_guide`).
- `book_and_rollover.rs` — `BookStore` persistence, crash recovery, stops, halts, and rollover.
- `lane_jobs.rs` — durable `lane_job` lifecycle and restart recovery.
- `market_feed_and_archive.rs` — WebSocket reconciliation, REST fallback, and archive spooling.
- `minute_replay.rs` — causal minute-bar proxy and exit classification.
- `qualification.rs` — shadow scoreboard and qualification rung transitions.
- `sleeve_rotation.rs` — desk mailbox choices, host fallbacks, and generation fencing.
- `strategy_execution.rs` — hardened action worker IPC, cash/options fills, and risk latches.

## TLA+ verification models

Seven committed TLA+ models live in `verification/research/`:

- `ArchiveBarsBacktest.tla`
- `DailyScaleIntegrity.tla` (`NoMixedScaleAccepted`)
- `ExitRace.tla`
- `ResearchHistoryLifecycle.tla`
- `ResearchLedger.tla`
- `ResearchPromotion.tla`
- `ResearchScheduler.tla`

Run all models (including broken-config negative tests) with `TLA2TOOLS=/path/to/tla2tools.jar verification/research/check.sh` or `scripts/qa-run.sh --tla`.
See [verification/research/README.md](../verification/research/README.md) for bounds and invariants.

## Ignored integration tests

Start a disposable TimescaleDB container to run archive integration tests:

```sh
docker run -d --name nivra-archive-test -p 55435:5432 -e POSTGRES_PASSWORD=test timescale/timescaledb:latest-pg17
export NIVRA_ARCHIVE_TEST_URL=postgresql://postgres:test@127.0.0.1:55435/postgres
TMPDIR=/tmp cargo test --workspace --locked -- --ignored
docker rm -f nivra-archive-test
```

Run loaded `research_history` option tests against a populated database:

```sh
export NIVRA_RESEARCH_HISTORY_TEST_URL=postgresql://postgres:PASSWORD@127.0.0.1:55441/nivra_history
TMPDIR=/tmp cargo test --release -p nivra-research --locked shipped_option_strategies -- --ignored --nocapture
```

## Dashboard and agent tests

```sh
npm test --prefix rust/nivra-web/src/web/v2
npm test --prefix agent
```

See [DEVELOPMENT.md](DEVELOPMENT.md) for the complete local gate and [fixtures/README.md](../fixtures/README.md) for fixture provenance.
