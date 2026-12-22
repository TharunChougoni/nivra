# Changelog

## Unreleased

### Changed

- **Research DSR dispersion, timeout handling, and researcher `AGENTS.md`.** Restricted DSR `comparable_sharpes` to Explore trials that cleared `clean()` and capped empirical DSR dispersion at the zero-edge null sampling SE (`1 / sqrt(T - 1)`), preventing rejected outliers and true skill spread from locking out all arenas while keeping `lifetime_trials` and `effective_trials` strictly monotone. Marked deterministic `*_strategy_*` worker timeouts (including `archive_bars_strategy_worker_timeout`) as non-retryable `"invalid"` and refunded daily Explore quota on evaluation errors. Lowered default `arenas.<id>.look_budget` from `30` to `4` (`3` in `autoresearch.fragment.json`, giving `α = 0.05` with `validate_alpha: 0.15`), raised `finding_record` text ceilings (`observation` 1,200 chars, `scope`/`limitation`/`next_test` 600 chars), and added `agent/prompts/AGENTS.md` loaded through pi's `getAgentsFiles()` on research turns.
- **Upgrade steps for DSR/validation calibration.** Install the rebuilt `nivra` binary, `agent/` build, and `agent/prompts/AGENTS.md`. On an existing paper host, lower `planner.autoresearch.arenas.<id>.look_budget` from `10` to `3` (with `validate_alpha: 0.15`, `α = 0.05`), validate with `nivra planner config-check`, apply with `config-apply`, and restart `nivra-paper.service`.
- **Adviser guidance and night goal turns.** The optional adviser returns one Markdown memo (up to 16,000 characters in `research_day.plan_blob`). Goal turns compare Explore results and pause with `goal_turns_idle` after two turns without new evidence. Idea files, status tools, and re-plans no longer gate the night. Validation numeric scores stay out of model feedback.
- **Upgrade steps for guidance changes.** Back up the paper config as `*.pre-guidance`. Remove `planner.autoresearch.replans_per_day` from the staged config. Keep `planner.autoresearch.plan.model` to enable the adviser, or omit `plan` for researcher-only nights. Install matching binaries, dashboard bundle, agent build, prompts, and skills together. Run `nivra planner config-check --config STAGED`, `nivra preflight --config STAGED`, and `nivra config-apply --config STAGED --confirm-paper-review`. Restart `nivra-paper.service` and verify `research_loop` in `/api/v1/summary`.
- **Five-arena autonomous research loop (`research.sqlite` schema 7).** Replaced legacy single-campaign research with five permanent arenas: `cash_swing`, `cash_intraday`, `options:open`, `options:midday`, and `options:afternoon`. Each arena uses Explore, 1-bit Validate under `look_budget`, and pre-registered Forward testing with Pocock sequential checks. Upgrade with `nivra research-loop migrate --config PAPER_CONFIG`.
- **Single paper config with three sleeves (`paper.sqlite` v2 `BookStore`).** Moved `planner` inline into `paper.json`. Configured `options`, `cash_intraday`, and `cash_swing` under `sleeves` with explicit capital, sizing, loss, and drawdown limits. Enforced NSE MIS rules, scoped risk latches, slot-bound options acceptance, and normalized `STRICT` ledger tables.
- **Research prompt loading.** All autoresearch task prompts load directly from disk under `agent/prompts/tasks/`. No compiled prompt strings remain.
- **Default `cash_intraday` spread.** Changed `ArenaSettings::default_for(ArenaId::CashIntraday).spread_bps` from 10 bps to 1 bps per side to match measured top-50 NSE cash spreads.

### Added

- **Local staging QA harness.** Added `scripts/qa-sync.sh`, `scripts/qa-run.sh`, and `nivra-tools qa-smoke` (including `--intraday-strategy NAME`) against a git-ignored `.qa/` clone and local TimescaleDB.
- **18 validated fallback strategies.** Added 6 shipped fallbacks per sleeve under `strategies/` (`swing_*`, `intraday_*`, and `nifty_*`), wired through `planner.strategy_execution.{swing_fallback,fallback,options_fallback}`.
- **Benchmarking tools.** Added `nivra-tools quote-bench`, `nivra-tools perf-bench`, `nivra-tools live-sim`, and `--release` / `--sale-credit-bps` flags on `bar-bench`.
- **Overlay exchange calendars.** Added `Calendar::merge` and `calendar_files` so newer annual holiday circulars overlay the compiled 2026 `NSE/CMTR/71775` calendar without dropping prior coverage.
- **Disk-backed replay caches and `NVMRC002`.** Added SHA-256-verified caches for `archive_bars` (`NVABC001`), `minute_replay` (`NVMRC002`, evaluator revision 3), and `option_backtest` (`NVOBC001`, simulation revision 2).
- **Dashboard `Instruments` and `Charts` redesign.** Added KPI cards, `Active today` and `Options & futures` tabs, live desk/scanner enrichment, auto-selected inspector with `Open in Charts` and watchlist sync, collapsible source provenance, and explicit `cash_execution_verified` / `lot_size` metadata in `Universe::dashboard_projection()`. Upgraded `Charts` with `#/charts/<key>/<symbol>` deep links, a quick-focus symbol switcher (indices, holdings, top scanner movers, watchlist), entry/target/stop guide lines, and side-by-side sleeve calendars.
- **ASD-STE100 documentation overhaul and HTML site.** Rewrote `README.md` and `docs/*.md` in ASD-STE100 from the current codebase, removed obsolete plans and memos, trimmed `CHANGELOG.md` to unreleased changes plus the `0.29.0` pointer, and added `scripts/build-docs.mjs` and `.github/workflows/pages.yml` to build a dashboard-styled HTML site for local reading and GitHub Pages.
- **Dashboard v3 layout and caching.** Grouped pages under Trade, Research, Look, and System. Added 5-arena `Research` and `Progress` views, `uPlot` multi-series charts, gzip compression, and `ETag` / `304 Not Modified` caching.
- **Automated pi update tools.** Added `scripts/update-pi.sh` and `scripts/deploy-agent.sh` with offline model checks and rollback commands.

### Fixed

- **Runtime latency and memory bounds.** Switched the transient archive spool to `synchronous=NORMAL` with 32-envelope Postgres batching (`paper.sqlite` stays `synchronous=FULL`). Removed per-pass 2,811-instrument clones, fixed controller `trade_wait()` busy-spin, bounded dashboard/transcript/catalog caches, and sped up mid-session `intraday_restore`.
- **WebSocket staleness and Full-socket promotion.** Isolated cash and options wakeups, added sequence-aware `Clock::replaces`, enabled `TCP_NODELAY`, fell back to bounded REST depth for stale carried shortlist keys, and restricted broad LTPC nominations to liquid names with 4 s stale-resident eviction.
- **Research reliability and risk parity.** Applied sleeve risk limits inside replays and `option_backtest`. Fixed multi-session quote-replay risk rollover, transient pre-open desk expiry, cross-sleeve position leakage, and 0-DTE weekly option expiry rollover.
- **Intraday fallback resilience.** Updated all six `intraday_*` fallbacks with volatility-scaled stops, loss cooldowns, per-symbol stop-out caps, and trailing profit locks on Nifty options fallbacks.

## 0.29.0

Earlier release history lives in Git history and tags.
Run `git log v0.29.0` or `git tag --list` to inspect prior releases.
