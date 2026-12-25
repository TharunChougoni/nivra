# Research loop and backtesting

The research subsystem develops, backtests, and qualifies strategies independently from the live controller loop.

Use `archive_bars_luau_v1` for `cash_swing` daily-bar rebalance strategies.
Use `strategy_actions_luau_v1` for `cash_intraday` and `options` action strategies.

## The autonomous research loop

With `planner.autoresearch.enabled`, Rust runs a continuous five-arena loop across all production slots:

- `cash_swing`
- `cash_intraday`
- `options:open`
- `options:midday`
- `options:afternoon`

Rust owns the arena ledger, frozen partitions, statistical gates, quotas, and clock.
An optional adviser model (`planner.autoresearch.plan.model`, gated by `planner.autoresearch.plan.enabled`, default `true` when `plan` is present) provides one Markdown memo per night (up to 16,000 characters in `research_day.plan_blob`). Set `plan.enabled` to `false` (or omit `plan`) to run direct researcher-only search and hillclimbing while preserving the saved adviser configuration.
The researcher model owns the search, iteration, and `evaluate` calls.
Validation numeric metrics stay hidden from model feedback.

State lives in `<sessions_root>/research/research.sqlite` (schema 7, `STRICT` arena tables, WAL, foreign keys) and immutable blobs under `<sessions_root>/research/objects/sha256/`.
Upgrade an older v2 research database with:

```sh
nivra research-loop migrate --config PAPER_CONFIG
```

### Logical night schedule

Each logical research night uses `night_id = IST date(now - stop_minute)` (default `stop_minute = 510`, 08:30 IST).

- On trading days, the loop waits `delay_after_close_minutes` after close, then runs until `stop_minute`.
- On weekends and holidays, the loop opens a `non_session` night without faking market sessions or resetting statistical exposure.
- The controller steps the loop between trading work. Off-hours, `nivra-research-loop.timer` calls `nivra research-loop tick` every 30 minutes under the same fenced SQLite lease.

### Step lifecycle (Explore, Validate, Forward)

Each step performs one durable transition:

1. Recover abandoned turns or evaluations and flush pending `promotion` library registrations.
2. Score newly sealed sessions on the nightly scoreboard and advance `Forward` candidates through Pocock sequential checks (`Graduate` to `eligible`, or `Reject("overfit_suspected")` to `demoted`).
3. Drain queued `Validate` requests under a code-only `TierGrant`. Commit the evaluation and look atomically, even on strategy error.
4. Review proposed skill drafts under `skills-proposed/` when `skill_review` is `true`.
5. Open `research_day`, assign hard per-arena quotas, and claim the optional adviser turn once per night.
6. Run a goal turn using `evaluate`, `research_history`, `finding_record`, and `request_validation` (see [RESEARCH_TOOLS.md](RESEARCH_TOOLS.md)).
7. Stop the night cleanly on `goal_achieved` (every ready arena sets a new Explore peak), `goal_turns_idle` (two consecutive turns without a new scored Explore result or validation claim), `arena_quota_spent`, or daily budget limits.

A repeat of the same `(arena, source_sha256, params_sha256)` on the same partition and evaluator returns the cached score with `repeat: true`.
A behavioral duplicate or failed Explore run restores the arena quota.
Deterministic strategy failures (including Luau worker wall-clock timeouts such as `archive_bars_strategy_worker_timeout`) record state `invalid` so repeated identical submissions fail fast without re-running the worker.
Model outages back off exponentially from 10 minutes up to 2 hours (`research_model_unavailable`).
An idle night with zero trials queues one `research_night_idle` alert.
Two consecutive eligible nights without progress queue one `research_loop_stall` alert.

Inspect or back up the research state with:

```sh
nivra research-loop --config PAPER_CONFIG status
nivra research-loop --config PAPER_CONFIG backup --to NEW_DIR
nivra research-loop --config PAPER_CONFIG verify --root DIR
```

## Research evaluators

Every arena evaluator pins the request, data snapshot, and evaluator digest.
Each returns a common evidence record across normal and doubled spread scenarios.
All three heavy evaluators use immutable SHA-256-verified binary caches on disk.

| Evaluator | Arena / sleeve | Cache magic | Revision | Key behavior |
| --- | --- | --- | --- | --- |
| `archive_bars` | `cash_swing` | `NVABC001` | `SIMULATION_VERSION = 2` | Daily OHLC bars, 70/30 instrument split, split-local causal `bars.market` (equal-weight return, 20d market vol, 20d/50d breadth), sells before buys, 80% CNC same-day sale credit, corporate action restatement. |
| `minute_replay` | `cash_intraday` (Explore) | `NVMRC002` | `simulation = 4` | Fast causal minute-bar proxy with `session_vwap`, `traded_value`, `rel_volume_tod`, `book_imbalance`, `circuit_distance_bps`, `market_move_bps`, and prior-day daily context (`prev_close/high/low`, `overnight_gap_bps`, `atr_20d_bps`, `ret_5d_bps`, `dist_high_20d_bps`). |
| `quote_replay` | `cash_intraday` (Validate) | — | `nivra-replay-events-v2` | Recorded two-sided quote tapes when 8+ ISO weeks of `quote_obs` exist, otherwise 30% held-out `minute_replay`. Freezes `decision_latency_ms` and `replay_universe_size`. |
| `option_backtest` | `options:*` | `NVOBC001` | `simulation = 4` | Minute option bars across nearest strictly-future expiry, causal chain regime (`atm_iv`, `iv_skew`, `rv_20d`, `iv_rv_ratio`, `pcr_oi`, `pcr_depth`, prior spot OHLC & overnight gap), 1x/2x spread, `SlotWindow` enforcement, and `sleeves.options.loss_bps` daily loss latch. |

Set `NIVRA_ARCHIVE_BARS_CACHE_DIR`, `NIVRA_MINUTE_REPLAY_CACHE_DIR`, or `NIVRA_OPTION_BACKTEST_CACHE_DIR` to override cache paths (or set `off` to bypass).
All replays attach configured sleeve risk limits through `Config::risk_policy_with_sleeves`.

### Backtest years of archived bars

Use `nivra-tools bar-bench` to benchmark every bar strategy in `strategies/` against an archive:

```sh
target/debug/nivra-tools bar-bench --archive-url postgresql://USER@HOST:PORT/DB \
  --password-file PASSWORD_FILE --unit day \
  --from 2025-10-17 --test-from 2026-06-01 --to 2026-11-25 \
  --costs strategies/costs/nse-delivery.json --output day.md --json day.json
```

Pass `--release nse_daily` to read a `research_history` release and `--sale-credit-bps 8000` to match CNC settlement.
See [strategies/BENCHMARK.md](../strategies/BENCHMARK.md) for measured runs.

### Backtest an option strategy on minute history

Run any `strategy_actions_luau_v1` options strategy offline with:

```sh
nivra option-backtest --config PAPER_CONFIG \
  --strategy strategies/nifty_open_trend_drive.luau \
  --release nifty_options_minute \
  --slot open \
  --from 2025-01-01 --to 2025-12-31 \
  --spread-bps 10 \
  --output REPORT.json
```

Replace `--spread-bps 10` with `--spread-model SPREAD_MODEL.json` (from `nivra archive measure-spreads`) to use empirical half-spreads.
Both normal (`1x`) and double (`2x`) spread books run concurrently.
The fill model executes buys at next-bar open plus spread, sells at next-bar open minus spread, and stops before targets on ambiguous bars.

#### Options acceptance

Validate tests both the recent block and the pinned historical `nifty_options_minute_2017` challenge on independent books.
Promotion writes `options-entries/<slot>-<strategy_id>.json` with frozen source and report hashes.
An unreadable entry is set aside on its own so other options versions keep loading.

#### Options shadow sessions

After promotion, the nightly scoreboard replays each options version on its slot using recorded `option_evidence` polls from TimescaleDB.
It uses the 2-second freshness bound, `call_deadline_ms`, `ActionBook::check`, and the options sleeve's daily loss room and latch.
Missing masters, expiry days, and missing option tapes record `inconclusive` rows instead of failures.

### Strategy replay

Replay an exported cash quote tape offline with:

```sh
nivra scanner-archive --config PAPER_CONFIG --tape --output TAPE_DIR --key NSE_EQ|INE000000001
nivra strategy-lab replay-strategy --source strategies/vwap_trend.luau \
  --parameters strategies/vwap_trend.params.json \
  --manifest TAPE_DIR/manifest.json --events TAPE_DIR/events.jsonl \
  --output REPORT.json
```

The replay outputs canonical JSON with exact paise, `events_sha256`, `report_sha256`, fills, round-trip trades, refusals, and the first 2,000 `action_trace` items.

### Benchmark the bar strategy library

Use `bar-bench` for bar strategies (`cash_swing` and minute bars) and `quote-bench` for `cash_intraday` action strategies on multi-session recorded quote tapes.

## Sandbox and action worker

Every strategy runs inside a hardened child process (`nivra strategy-worker` for action strategies, `nivra bar-worker` for bar strategies).
Before reading its first length-prefixed binary frame, each worker drops its environment, extra file descriptors, filesystem access (Landlock), network/exec/ptrace syscalls (seccomp), and caps address space.

- Action VMs receive 16 MiB RAM, 10 million loop steps per call, and `strategy_execution.call_deadline_ms` (default 250 ms).
- Scripts have no clock, filesystem, network, modules, or random number generator.
- `luau_static_check` compiles every script, verifies `on_observation`, and runs a bounded smoke call before replay or execution.
- `SandboxConfig` bounds bar jobs (`cpu_seconds`, `memory_mb`, `wall_ms`, `max_output_bytes`, `max_keys`, `max_processes`, `max_open_files`).

## Action strategies

An action strategy (`strategy_actions_luau_v1`) defines `on_observation(obs)` and returns up to 32 action tables (or `{ actions = {...} }`).
Optional `on_start(params)` runs once when the script loads.
Prices are whole paise and timestamps are epoch milliseconds.

Validate a script on a synthetic market before submitting it:

```sh
nivra strategy-check --source strategies/intraday_open_breakout.luau
```

Use `params.promotion` to nominate cash candidates from LTPC history (`order`: `rising`, `falling`, `largest_move`, `pullback`, plus liquidity and shape filters).
See [strategies/README.md](../strategies/README.md) for field tables and ABI rules.

## Qualification

Every promoted version enters `<sessions_root>/strategy-library/` as a `candidate`.
The nightly scoreboard replays registered versions on the last sealed session and publishes rungs to `qualification.json`.

| Rung | Meaning |
| --- | --- |
| `candidate` | Passed Validate; awaits clean shadow sessions (`strategy_qualification.shadow_sessions`). |
| `eligible` | Completed required clean shadow sessions; selectable by the desk lane. |
| `demoted` | Breached `demote.max_failure_bps` or drawdown multiple of holdout after becoming eligible. |
| `retired` | Exceeded `retire_after_failed_sessions` (default 3) failed shadow sessions. |

A clean session is conclusive, has zero strategy failures, and has refusal rate at most `max_refusal_bps` (default 2000).
Capacity refusals (no cash, full slots, or spent loss room) do not count as strategy refusals.

### In the paper controller

With `strategy_execution.enabled: true`, the controller dispatches observations non-blockingly to `StrategyHost` workers.
Workers hot-swap on strategy changes and revoke immediately on stand-down or disable.
The controller verifies `engine_sha256`, `adapter_sha256`, `source_sha256`, `runner_sha256`, and `review_policy_sha256` before loading any entry.
`/api/v1/summary` reports `strategy_execution.coverage`, `latency`, `observation_skips`, `no_action_calls`, and `last_feature_counts`.

#### Fallback strategies

Every binary embeds all 18 validated fallback strategies under `strategies/` (six per sleeve).
Configure priority order with `strategy_execution.fallback`, `strategy_execution.options_fallback`, and `strategy_execution.swing_fallback`.
Fallbacks carry `basis: "fallback"` and run through the exact same execution gate, risk limits, and fee schedule as accepted versions.
See [STRATEGY.md](STRATEGY.md#18-shipped-fallback-strategies) for the full list.

## Arena protocol for developers

`nivra_store::research_v3::ArenaStore` owns the five-arena storage boundary.

- Use the coordinator lease before reserving evaluations.
- Use `authorize_validate` to issue a code-only `TierGrant` before reading validation data.
- Recompute correlation families with `cluster_ledger`, compute DSR dispersion from Explore trials that passed `clean()` (capped at the zero-edge null sampling SE `1 / sqrt(T - 1)`), and apply `Gates::alpha` (`validate_alpha / look_budget`) to weekly bootstrap checks.
- Pin `nifty_options_minute_2017` inside each options arena's `release_refs` before running Validate.
- Replay ordered forward rows through `forward_test` and report `statistically_confirmed` separately from probation.
- Formal state-machine invariants live in [verification/research/README.md](../verification/research/README.md).

## Workspace and registered research jobs

The research lane works in `<sessions_root>/research/workspace/` with `reference/strategies/`, `strategies/<name>/`, `notes/`, `journal/<date>/`, `skills/`, `skills-proposed/`, and `scratch/`.
The host restores `README.md`, `reference/`, and approved `skills/` before turns.

Registered research jobs (`nivra-analysis` inside Bubblewrap and a transient systemd user unit) execute fixed hash-pinned analyses (`shared_core_backtest_v1`, `daily_history_summary_v1`) with no network, credentials, or trading files.
Command-line helpers: `nivra research-enqueue` and `nivra research-accept`.
