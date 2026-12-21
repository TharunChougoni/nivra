# Source snapshot

## Unreleased

### Changed

- **Breaking research tool and configuration change.** The optional adviser gives one Markdown memo. Goal turns compare Explore results and pause after two turns without new evidence. Idea files, status tools and re-planning no longer control the night. Validation scores stay out of model feedback. The dashboard shows the latest Explore result. Intraday status records skipped observations, the last reason, empty replies and feature counts. Use `nivra-tools qa-smoke --intraday-strategy NAME` to reproduce a shipped cash fallback in staging.
- **Upgrade between nights.** Back up the paper config as `*.pre-guidance`. Remove `planner.autoresearch.replans_per_day` from a staged copy. Keep `planner.autoresearch.plan.model` to use the adviser, or omit `plan` for researcher-only runs. Build and install the matching binaries, dashboard bundle, agent build, prompts and skills together. Run `nivra planner config-check --config STAGED` and `nivra preflight --config STAGED`, then `nivra config-apply --config STAGED --confirm-paper-review` using the documented paper procedure. Restart the paper runtime and check `research_loop` in the summary. Keep the research database and trial ledger. Submit strategy params as objects and drop `idea_id` from tool calls.

### Fixed

- **Live runtime, archive, ranker, startup restore, and dashboard performance overhaul.**
  - **Eliminated main-thread EBS `fsync` stalls and batched archive ingestion (`market_archive/capture.rs`, `nivra-store/src/market_archive/writer.rs`)**: switched the transient `batches` archive spool to `PRAGMA synchronous=NORMAL` (`paper.sqlite` book ledger remains strictly `synchronous=FULL`), added 32-envelope batch spool drains (`peek_batch`/`remove_up_to`), and coalesced consecutive pushed `FeedBatch` envelopes into single Postgres transactions (`write_feed_quotes_batch`) with one advisory lock and one deduplicated instrument upsert.
  - **Controller hot-path & single-pass universe ranking (`wide/controller/prepare.rs`, `discovery/projection.rs`, `market_feed.rs`, `market_feed/link.rs`, `wide/controller/trading.rs`, `agent/service/coordinator.rs`)**: removed the unconditional 2,811-instrument clone on every `prepare_history` pass (`history_and_readiness` drops from 2–16 ms to µs); collapsed `discovery::project` into a single pass over cash instruments without duplicate `rank_default_scanner_with_policy` re-scans or hash maps; added an unchanged-LTPC fast path in `observe_cache`; skipped cloning 2,811 LTPC points in `Worker::snapshot(false)` when points aren't needed; merged redundant `cache.lock()` acquisitions in `Link::step`; and cached 1-minute `market_regime` computation for 15 s in the agent coordinator.
  - **Pre-gzipped cached dashboard endpoints (`nivra-web/src/web/v1.rs`, `v1/research.rs`, `v1/progress.rs`)**: added gzip compression to `tagged_reply` (≥ 1 KiB payloads) and nanosecond file-stamp-validated `Arc<CachedReply>` caches with `ETag`/`304 Not Modified` for `GET /api/v1/research` and `GET /api/v1/research/progress`.
  - **Faster mid-session `intraday_restore` (`nivra-store/src/market_archive/intraday.rs`)**: replaced 4-way per-chunk window sorts and repeated string joins with a single prepared TimescaleDB `GROUP BY` OHLC query over 60-minute chunks and a preloaded `id -> Arc<str>` map.
  - Upgrade: deploy the updated `nivra` binary and restart `nivra-paper.service`; no config or database migration is required.
- **Scanner latency, controller busy-spin, WebSocket staleness recovery, options chain refresh, and strategy-aligned intraday promotion.**
  - **Eliminated controller CPU busy-spin (`wide/controller/trading.rs`)**: `trade_wait()` previously scheduled `last_protection_read + HELD_POLL_MS` whenever any position was open while `protection_read()` only advanced `last_protection_read` when a position was stale, permanently returning `Duration::ZERO` (~6,400–7,200 `fast_trade`/s, ~27% CPU) when holdings had fresh WebSocket quotes. Both paths now share `next_protection_deadline(now)` so fresh holdings sleep until `HELD_REFRESH_LEAD_MS`; the second `fast_trade()` in `trade_session()` is guarded behind `if slow_work`.
  - **Same-millisecond frame sequence identity & cross-sleeve wakeup isolation (`wide/strategy_run.rs`, `wide/controller/strategy_inputs.rs`)**: `Frozen` and `InFlight` now retain each observed quote's full `nivra_core::intraday::Clock` (including transport arrival `sequence`) so same-millisecond frame supersession is rejected at decision revalidation and post-commit depth clamping. `commit_pushed_depth` now separates `CashIntraday` wakeups from `Options` wakeups and stops `cash_swing` ticks from waking `CashIntraday`.
  - **Mixed pushed + bounded REST staleness recovery & WebSocket tuning (`wide/controller/trading.rs`, `strategy_inputs.rs`, `quotes.rs`, `options/mod.rs`, `market_feed/link.rs`, `network.rs`, `cache.rs`)**: quiet or stale carried shortlist keys now fall through to bounded batched REST depth reads (`ReadKind::Depth`) while keeping `MAX_FINANCIAL_AGE_MS` (2 s) intact; `Inputs::covered` accepts fresh pushed or REST quotes uniformly; near-ATM stale options strikes refresh on a 5 s cadence instead of 15 s; ATM strike shifts reconcile Full socket demand immediately; `options::spot_quote` verifies `source_at` within `MAX_FINANCIAL_AGE_MS`; Full disconnects clear `depth_updates.chain`; `Link::reconcile` looks up only configured derivative underlyings instead of cloning the full LTPC point map under `cache.lock()`; WebSocket TCP sockets enable `TCP_NODELAY`; and `Cache::family` isolates `tape` keys from `shortlist` health counts.
  - **Strategy-aligned causal LTPC ranking & stale-resident eviction (`strategy/selection.rs`, `strategies/intraday_*.params.json`)**: `Selection::refresh` enforces a 60 s per-key LTPC recency ceiling, evicts promoted residents without a fresh executable quote after 4 s (`STALE_RESIDENCY_MS`), filters broad-universe ranker backfill through the liquid pool, adds `order: "pullback"` plus optional integer causal LTPC shape filters (`max_move_bps`, `min_range_position_bps`, `max_range_position_bps`, `min_relative_move_bps`, `max_relative_move_bps`, `max_volatility_bps`), and filters unextractable keys before `top_n` truncation in `Selection::prospects`. Across the 12-session `.qa/` live-quote benchmark (`2026-11-25..2026-12-11`), `intraday_gap_hold_rvol` improved to `+₹248.35` (`+124 bps`, `46.9%` win, `53 bps` MaxDD, `6/4` sessions), `intraday_open_breakout` to `+₹211.68` (`+106 bps`, `43.3%` win, `5/4` sessions), and `intraday_liquidity_surge` to `+₹4.90` (`56` trades all-day).
  - Upgrade: deploy the updated `nivra` binary and restart `nivra-paper.service`; no config or database migration is required.
- **Intraday Full-socket nomination filters illiquid microcaps, fixes `intraday_absorption_reversal` stop cap, and deduplicates `calendar_coverage_expiring` logs.** `Selection::refresh` previously ranked LTPC promotion nominees across all ~2,809 NSE equities by raw percentage move with no liquidity or price floor, filling the 20 nominee slots with illiquid penny/microcap movers and starving liquid stocks on the Full socket. `Selection::refresh` now restricts broad-universe LTPC nominations to the causal top `liquid_universe` (default 150) by `price * avg_daily_volume`, supports optional `min_price`/`max_price`/`min_avg_daily_turnover`/`liquid_universe` fields in `params.promotion` (set to `[100, 4000..5000]` on the six shipped intraday fallbacks), and backfills remaining shortlist slots from top causal-turnover liquid leaders. `strategies/intraday_absorption_reversal.params.json` lowers `stop_vol_mult` (`5 -> 2.0`) and `max_stop_bps` (`180 -> 105`) so `t_bps >= 1.35 * s_bps` remains reachable under the 165 bps target cap. `Config::planner()` now logs `calendar_coverage_expiring` once per distinct warning per process instead of repeating every minute. Upgrade: deploy the updated `nivra` binary and restart `nivra-paper.service`; no config or database migration is required.
- **Research comparisons and budgets.** A child requires a scored parent on the active partition and evaluator. Repeats keep that lineage and check current validation limits. Spent validation looks count as progress even on a strategy failure. Variants and turns share one logical night across midnight.
- **Minute replay distinguishes protective fills from invalid exits.** A delayed sell or exit revision that protection superseded no longer counts as a strategy failure. Replay reports the reason counts and uses evaluator revision 3. Re-evaluate cash intraday candidates on the updated binary. No threshold, paper fill rule or ledger reset changes.

- **Agent session slots resume the right research session.** A new date in a shared agent directory now opens a fresh session, while a different directory (night plan vs goal turn) resumes that directory's existing session, so a plan turn no longer hands the first goal turn a session that fails immediately. Upgrade: deploy the updated agent build (`agent/dist` and `agent/prompts`).
- **All six `cash_intraday` fallbacks survive losing tapes better.** `intraday_liquidity_surge`, `intraday_absorption_reversal`, `intraday_gap_hold_rvol`, `intraday_rs_rvol_leader`, `intraday_open_breakout` and `intraday_pullback_rvol` now use volatility-scaled stops, loss cooldowns, a per-symbol stop-out cap, a minimum runway check and a 14:20 IST late-entry cutoff. Across the measured replay windows and both normal/double spread lanes, losses fell 45.7%–70.1% versus the previous fallbacks; `intraday_rs_rvol_leader` flipped from −₹1,292 to +₹134 (normal) and +₹350 (double). All six pass `nivra strategy-check`; `cash_intraday` now defaults `arenas.<id>.spread_bps` to 1 bps per side to match measured top-50 NSE cash spreads (2.19 bps full median). Upgrade: deploy the updated `nivra` binary (strategies are embedded) and restart `nivra-paper.service`; no config or database migration is required.
- **Research gates explain refusals and Explore stops testing duplicates.** `validate_gate` diagnostics now carry the thresholds, trade/active-session counts, drawdown, failure counts and per-scenario scores; `explore_gate` records the required Sharpe, null Sharpe and per-fold paired deltas; single-fold Explore uses Pareto dominance; and identical Explore sources/params are deduplicated within the night. This turns an unexplained rejection into a named threshold a goal turn can act on. Upgrade: deploy the updated `nivra` and `nivra-analysis` binaries; no config or database migration is required.
- **`cash_intraday` uses a measured cash spread and `nifty_midday_breakout` keeps its wide profit lock.** `ArenaSettings::default_for(ArenaId::CashIntraday).spread_bps` is now 1 bps per side instead of the 10 bps options default. On `.qa` top-50 NSE cash `quote_obs`, the median full spread is 2.19 bps (4.76 bps at p75); `minute_replay`'s half-spread offset of 1 bps synthesizes 2.65 bps full on the normal lane and 4.69 bps on the doubled stress lane, so `intraday_liquidity_surge` (`max_spread_bps: 5`) trades on both lanes instead of zero. The intraday arena partition's replay-terms hash changes, so the next `ensure_partitions` rolls the `cash_intraday` partition once; the planner `policy_sha256` and `book_binding` exclude `autoresearch` and do not move. `nifty_midday_breakout` widens `profit_lock_giveback_bps` from 800 to 1600 while keeping `arm=1500`, `floor=500`: on `.qa` `nifty_options_minute` it improves 2025 from ₹8,138/₹7,398 (normal/double, DD 2433/2493 bps) to ₹9,058/₹8,420 (DD 2339/2405 bps) and 2026 from ₹5,607/₹4,949 (DD 2535/2588 bps) to ₹5,642/₹5,050 (DD 2535/2588 bps) over the pre-Track-2 floor, with `nifty_open_trend_drive` and `nifty_afternoon_momentum` unchanged. Upgrade: deploy the updated `nivra` binary and restart the paper service; `.qa` `qa-smoke` Validate passes all five arenas without `--allow-zero-trades`.
- **A verified calendar file overlays the compiled year instead of replacing it (#58).** Installing a 2027 NSE holidays file with `calendar_file` replaced the compiled 2026 calendar, so 2026 dates were no longer covered and year-end rollover refused with `calendar_coverage_missing`. `Calendar::merge` in `nivra-core` now combines contiguous or overlapping calendars into one coverage window, preferring the overlay's holidays and special sessions on shared dates and rejecting a gap with `calendar_coverage_gap`. The loaded calendar overlays the compiled 2026 circular, and the optional `calendar_files` array stacks multiple annual files chronologically; the newest loaded circular remains `calendar_source`. `preflight` and `nivra planner config-check` warn with `calendar_coverage_expiring` or `calendar_coverage_expired` inside the 30-day horizon. No 2027 NSE holiday dates ship with this change: NSE has not published the 2027 circular. Upgrade: deploy the updated `nivra` binary; no config change is needed until NSE publishes the 2027 trading-holidays circular. Then save its holiday list and special sessions as a reviewed calendar JSON whose `source` is that circular's number, set `calendar_source` to that number and `calendar_file` (or append the file to `calendar_files`) to its absolute path in `PAPER_JSON`, verify with `nivra planner config-check --config PAPER_JSON` and `nivra preflight --config PAPER_JSON`, and apply with `nivra config-apply --config PAPER_JSON --confirm-paper-review`. The compiled 2026 calendar stays covered underneath.
- **Paper runtime memory is bounded after the 2026-12-16 OOM kill.** A restart at 13:06 IST reached 1,241 MB anonymous RSS against the 1280 MB `MemoryMax` and was killed again within an hour while idle. The dashboard journal cache now keeps at most 16 entries and 16 MiB of raw lines with fair per-request windows and LRU eviction, and the folded transcript cache keeps at most 12 MiB of plain plus gzipped bytes as shared `Arc` buffers. `GET /api/v1/agent/transcript` enforces `transcript_max_bytes` while assembling its page, scans only the newest eight night directories per folder, and reads the newest eight session files. Mid-session `intraday_restore` streams archived cash prices in 15-minute windows directly into the feature stores instead of materializing ~300k rows three times, reusing one `Arc<str>` per instrument key. The instrument display catalog stores compact typed rows with interned shared strings and rebuilds page JSON on demand instead of holding a duplicate `RawValue` string per row, and rollover drops the old catalog before loading the next session. SQLite writer connections use a 4 MiB page cache, 8 MiB mmap and `temp_store=FILE`; auxiliary read-only connections use 2 MiB and `temp_store=FILE`. Upgrade: deploy the updated `nivra` binary and restart `nivra-paper.service`; no config or database migration is needed. Existing `dashboard.transcript_max_bytes` values now apply literally (default 2 MiB).
- **Sleeve risk limits now apply to research replays, comparisons and `option_backtest`.** Live paper attaches each sleeve's configured loss and drawdown limits to the planner risk policy, but three research paths omitted them: the autoresearch quote-replay `ReplayGate`, diagnostic strategy comparisons (and direct backtests), and `option_backtest`. Research and comparison replays now attach `sleeves.limits()` through `Config::risk_policy_with_sleeves`, so a cash sleeve breached in a replay latches exactly as it does live. `option_backtest::Policy` gains an optional `loss_bps` (wired from `sleeves.options.loss_bps`, serialized as omitted when absent), and the engine enforces the same `nivra_core::risk::SleeveSessionLoss` room cap and daily loss latch as paper: each session opens its baseline at its carried equity, buys are sized down or refused with `sleeve_loss_room_insufficient` as the room is spent, a breach records `latched_at_ms` and refuses later buys (the spent room as `sleeve_loss_room_insufficient`, the latch as `sleeve_risk_reducing`), and loss-room refusals count in `affordability_rejections`. `option_backtest::evaluator_sha256` bumps to `simulation=2`, so old options arena evaluations under the previous engine hash are not reused. Upgrade: deploy the updated `nivra` binary; no config key changes. Existing options library entries stay registered, and re-running `nivra option-backtest` (or the next research Validate pass) for an options entry brings its report onto the new sizing and latch rules.
- **2026-12-16 paper-session runtime fixes: trailing profit lock, swing partial-fill convergence, refusal spam, and post-close stale alerts.**
  - Nifty options fallbacks (`nifty_open_trend_drive`, `nifty_midday_breakout`, `nifty_afternoon_momentum`) now use the `peak` premium gain for a trailing profit lock (`profit_lock_arm_bps: 1500`, `profit_lock_giveback_bps: 800`, `profit_lock_floor_bps: 500`): after arming at +15%, the lock exits on an 8-point giveback from the peak with a rising floor of at least +5%, while preserving the hard target, stop and open-drive 12-minute stagnation exit. On 2026-12-16 the open-drive NIFTY 25850 PE peaked at +26.9% and previously round-tripped to a net loss on stagnation; it now locks near +19% instead of giving back the gain.
  - `cash_swing` partial fills now keep depth-limited buys `pending` with an accurate `filled_units` counter (`swing_rebalance_orders.filled_units`, added on open to existing books) so the same window retries only the residual instead of marking 11 of 19 units `filled`. The nightly replay also emits delta catch-up buys for underweight live lots (for example 8 units when 11 of 19 are held), and the opening executor can add that residual to an existing `cash_swing` lot under the cash, position-cap, circuit and window guards.
  - Per-symbol `size_below_min_order` refusals are deduplicated with a 30-second cooldown when the sleeve is not deployed, so pushed-depth re-evaluations no longer write six identical blocked actions in one second.
  - `held_quote_stale` alerts are emitted only during an active trading session: sleeping/post-close views keep stale marks in `valuation` but no longer show five permanent overnight warnings for carried CNC positions. The engine also clears its stale-notice episode at session end so the next active stale mark alerts again.
  - Upgrade: deploy the updated `nivra` binary; the paper book adds `swing_rebalance_orders.filled_units` automatically on first open. No config change is required.
- **`minute_replay` causal split capacity, live-compatible intraday feature proxies, and hot-loop allocation cleanup.**
  - The 70/30 instrument split now filters each tier before taking the top `universe_size` names in both the DB/cache feed and pinned replay paths, so Explore and Validate each get their full admitted capacity instead of shrinking Validate after the top-N cut.
  - The minute proxy now derives `session_vwap` (rupees), cumulative `traded_value` (rupees), `rel_volume_tod` (live `FeatureSettings` time-of-day curve over trailing replayed sessions), `book_imbalance` (close-in-range pressure, also mapped to touch depth for the strategy ABI), and `circuit_distance_bps` (±10% band around the prior replayed close, or first open) from completed OHLCV bars with zero lookahead. The six shipped `strategies/intraday_*.luau` scripts evaluate these features and trade on minute tapes again.
  - Observation buffers (prospect features, instruments, quotes and positions) are reused per day instead of cloning feature vectors per instrument per minute. The minute-replay cache magic is bumped to `NVMRC002` and the evaluator simulation revision to `2`, so old cached day tapes are ignored automatically.
  - Upgrade: deploy the updated `nivra` and `nivra-analysis` binaries; no config or database change is needed.
- **Upgraded Nifty options fallbacks across all 3 slots (`open`, `midday`, `afternoon`) and fixed 7-DTE strike lockout.**
  - Replaced the bleeding `nifty_open_trend_drive` and `nifty_midday_breakout` fallbacks and drawdown-heavy `nifty_afternoon_momentum` / `nifty_afternoon_breakout` fallbacks with 1-lot, 7-DTE-compatible (`{-1, 0, 1, 2}` strike lookup) implementations featuring volatility-expansion gating, option-premium confirmation, and active profit-lock / 12-minute stagnation exits (all positive across 2017–2026 under both normal and double spreads with `< 26%` max drawdown and zero failures on `.qa/`), and enabled OTM `+1/+2` fallback on `nifty_vol_exp_active` and `nifty_vol_expansion_trend`.
  - Updated `agent/prompts/tasks/autoresearch_plan.md` with non-restrictive 6–7 DTE strike-fallback awareness so overnight research avoids ITM/ATM-only risk lockouts.
  - Upgrade: deploy the updated `nivra` binary and copy `agent/prompts/tasks/autoresearch_plan.md` to the host agent.
- **Proactive held-position REST refresh before 2 s staleness and cleaner Overview `Needs you` card.**
  - Fixed quiet-holding `held_quote_stale` cycling in `wide/controller/trading.rs`: lowered `HELD_POLL_MS` (`2500 -> 1650` ms) and `HELD_REFRESH_LEAD_MS` (`1800 -> 1350` ms) so quiet NSE holdings refresh ahead of the `2000 ms` `MAX_FINANCIAL_AGE_MS` ceiling, and batched all currently open holdings into the single `ReadKind::Held` REST call whenever any holding is due (same 1 read quota unit, eliminating staggered mid-cooldown staleness).
  - Scoped Overview's right-rail `Needs you` panel (`Sleeve.tsx`) to actionable operator alerts (halts, stops, risk latches, protective exits, feed/read failures, blocked models, low disk) while collapsing informational/transient system notices (`history_partial`, `book_closed`, `held_quote_stale:*`) into a single 1-line link to `#/health` so they never stretch the card beside the returns chart.
  - Upgrade: deploy the updated `nivra` binary.
- **Dashboard chart proportions, crisp multi-series returns canvas, and sleeve market-open trimming.**
  - Replaced the stretched SVG in Overview's `Return on allocated capital` panel with a new `uPlot`-based `MultiTimeChart` (`rust/nivra-web/src/web/v2/src/charts/MultiTimeChart.tsx`) featuring crisp `1.5px` HiDPI strokes, dashed `0%` baseline, subtle horizontal gridlines, IST time axis, `%` Y-axis, and interactive hover legend readouts without extrapolating past a series's final observation.
  - Balanced chart aspect ratios across Overview and Sleeve views: paired `Return on allocated capital` (`xl:col-span-8`, `height={280}`) beside `Attention` (`xl:col-span-4`, stacked), paired the Sleeve page's `Sleeve equity` (`xl:col-span-8`, `height={300}`) beside `Figures` (`xl:col-span-4`, 2-column rail), trimmed the Sleeve page's equity curve with `fromMarketOpen` (removing pre-09:15 overnight flatlines), and raised `SleeveCurve` (`180px`) and `HoldingChart` (`200px`) default heights.
  - Upgrade: deploy the updated `nivra` binary (embeds the rebuilt `v2` bundle).
- **Retired legacy `strategy_search` trigger, fixed multi-session quote-replay risk rollover and transient pre-open desk expiry, and moved all research prompts to live disk files.**
  - Retired `TriggerKind::StrategySearch` (which ran obsolete `backtest` calls on legacy cash scripts that could no longer register into `strategy-library/` after the 5-arena cutover) and updated session research playbooks and skills (`after_close.md`, `agenda.md`, `request.md`, `strategy-library/SKILL.md`, `backtest-methodology/SKILL.md`, `strategy-review/SKILL.md`) to reflect the 18 validated 3-sleeve fallbacks and the 5-arena `autoresearch` promotion pipeline.
  - Fixed `risk_session_mismatch` on multi-session quote replays in `strategy/replay/leg.rs`: `Leg::advance` now rolls `portfolio.risk` via `attach_risk` on each `new_session` (protecting both ad-hoc replays and 5-arena `cash_intraday` quote-replay validation).
  - Fixed transient pre-open desk job expiry in `agent/service/coordinator.rs`: a temporary `!prepared` / `!decision_ready` snapshot before session close no longer expires queued `pre_open` desk jobs (`choose_options`) with `agent_book_not_trading`; jobs stay queued until readiness recovers or their own deadline expires.
  - Removed all compiled prompt strings (`PLAN_TASK`, `GOAL_TASK`, `REVIEW_TASK`, continuing prompt, and `playbooks.rs` `include_str!`). Autoresearch task prompts now load fresh from `<prompts_dir>/tasks/{autoresearch_plan,autoresearch_goal,autoresearch_goal_continuing,skill_review}.md` on every turn, and `agent/src/agent.ts` reloads lane/playbook prompts when edited on disk — so prompt edits on the VM take effect immediately without recompiling.
  - Refactored `autoresearch_plan.md` and `autoresearch_goal.md` so the night planner sets 2–4 broad high-conviction research directions per arena (`max_variants` 20–40 each) instead of 35–40 brittle one-shot blueprints, and the researcher iterates deeply, adapts around proxy constraints, and submits clean Explore passes to `request_validation`.
  - Fixed cross-sleeve position leak into `cash_intraday` observations: `strategy/observation.rs` and `wide/strategy_run.rs` now filter held positions by `position.sleeve == sleeve` rather than `Segment` alone, stopping `cash_intraday` strategies from seeing `cash_swing` CNC holdings in `obs.positions` and emitting `held_by_other_sleeve` sell refusals.
  - Upgrade: deploy the updated `nivra` binary and agent package (`agent/dist`, `agent/prompts/`, `agent/skills/`).
- **Backtest performance for `cash_intraday` (`minute_replay`), `cash_swing` (`archive_bars`), and `options` (`ActionVm`).**
  - `minute_replay` now caches ranked per-day minute tapes in a SHA-256-verified on-disk binary cache (`NVMRC001`, keyed by the authoritative append-only `ArchiveBarWatermark` and configurable via `NIVRA_MINUTE_REPLAY_CACHE_DIR`), runs the normal-spread and double-spread lanes concurrently over shared `Arc<PreparedDay>` batches, uses dense per-day arrays and a zero-`Decimal` `FastScanner`, and skips `Instrument` clones when a strategy emits no actions.
  - `archive_bars` (`cash_swing`) now prepares an immutable SHA-256-verified bar tape once (`PreparedBarTape` / `NVABC001`, configurable via `NIVRA_ARCHIVE_BARS_CACHE_DIR`, always verifying pinned daily releases via `resolve_daily_release`), eliminating both the duplicate Postgres scan in `runner::swing` and all bar scans on warm runs; `Simulation::on_batch` caches its per-instrument split admission mask (eliminating ~4.85M SHA-256 hashes per 10-year run), `Book::on_open` fast-paths empty pending/held maps, and `nivra-luau` packs all 6 bar columns into a single Luau fill call (`FILL_BATCH_6`).
  - `nivra-luau`'s `ActionVm` initializes `Input` before untrusted script load, runs observation filling inside `trusted()`, and fills `quotes` and `prospects` via packed binary buffers (`FILL_QUOTES_LUA` / `FILL_PROSPECTS_LUA`) while skipping map rebuilds when quote keys are unchanged — cutting Luau observation overhead across `minute_replay`, `quote_replay`, and `option_backtest`.
- **Night planner (Astra) cost isolation and Research lane transcript visibility.**
  - `TurnKind::Plan` turns no longer charge `usage.json["lanes"]["research"]` or `research.sqlite`'s `day_spend` (`autoresearch.day.usd`/calls/turns), are no longer capped by the research lane's daily budget, and are excluded from frontend fallback lane cost sums.
  - Autonomous pi sessions are now scoped by `plan.grant.night` instead of `ist_date(now)` so a research night crossing midnight never collides with the next evening's session directory; `/api/v1/agent/transcript` now selects newest files by `(mtime, name)` with reserved night-plan slots, sorts folded exchanges chronologically by `at_ms`, matches turns across a 60 s startup window with `session_file` preference, and renders step labels (`Night plan`, `Research goal`, `Skill review`) plus session model badges in the Research lane reader.
- **5-arena hillclimb dashboard redesign and instant lane transcript caching.**
  - Added a `research` SSE/polling revision stamped from `research.sqlite` + WAL/SHM so Research and Progress live-refresh during multi-hour goal turns.
  - Added read-only 5-arena dashboard projections (`nivra-store/src/research_v3/dashboard.rs`) wired into `/api/v1/research` and `/api/v1/research/progress` without exposing `evidence_blob`, validation numeric metrics, raw planner output, or absolute paths.
  - Added two-tier lane transcript caching: server-side LRU response cache in `nivra-web/src/web/v1/transcript.rs` storing pre-redacted, pre-gzipped payloads keyed by file metadata stamps (`<1 ms` `304 Not Modified` / pre-compressed cache hits), client-side synchronous in-memory `api.peek` + tab-local IndexedDB hydration (`api.prime` for `If-None-Match` on hot reloads), `React.memo` on `Exchange` with stable keys, live-run step revalidation, and revision-scoped `visibilitychange` reloads.
  - Redesigned the `Research` page around a compact loop header, full-width 5-arena selectable board with inline SVG `StepSparkline`s, and selected-arena detail (partition metadata, `TrajectoryChart`, tonight's idea queue with jump-to-workspace file links, and tabbed Candidates/Families/Activity views with expandable `#candidate ← #parent` deltas); redesigned `Progress` around a 14-night 5-arena stacked bar chart with real `NightPlan` inspection, 5-arena trajectory small-multiples, and a 5-arena forward/promotion matrix; deleted dead legacy v2 campaign/job/markdown-plan UI.
  - Upgrade: deploy the updated `nivra` and `nivra-analysis` binaries (no config or DB migration required).

- **`minute_replay` no longer times out on Postgres `statement_timeout` during `cash_intraday` runs.** `minute_replay::run_stoppable` now pre-aggregates regular-hours daily turnover per `(day, instrument_id)` in Postgres (`minute_daily_turnover`) to rank each session's causal top-`N` universe, then fetches only the selected instruments one session at a time into memory before executing Luau — eliminating the 60 s `statement_timeout` failure from holding a 2,000-instrument `COPY` open during Luau execution and cutting scanned rows 15–32×. Upgrade: deploy the updated `nivra` and `nivra-analysis` binaries.
- **Options expiry-day catalog roll, `option_backtest` performance, and deterministic 5-arena validation blockers.**
  - On weekly expiry days (0-DTE), `options/universe.rs` now rolls the live option catalog to the next weekly expiry (`expiry > session`) when the book holds no contract expiring today, keeping today's expiry only while managing an open expiring lot (preventing 0-DTE `OptionContractInvalid` lockout on Tuesday Nifty expiries).
  - Sped up `option_backtest` with an immutable content-keyed streaming session cache (`NVOBC001` with trailing SHA-256 verification), single-query bulk session loading from Postgres, zero-copy incremental `spot_bars` & Luau string interning, and Explore fail-fast skipping of `double_spread` when `normal_spread` already fails hard gates.
  - Fixed deterministic blockers across all five autoresearch arenas: `ensure_partitions` now clamps each arena's `validate[0].to` to its primary data source's actual latest date (rolling overshooting partitions so `options:*` Validate gets a full 6-month block ending `2026-07-02` instead of 4 sessions, and aligning `cash_swing`/`cash_intraday` to available bars); `archive_bars/simulation.rs` now runs the adverse-slippage stress book on single-fold Validate runs so `cash_swing` Validate emits `SpreadScenario::Double` and warms up on 12 months instead of 6; `cash_intraday` Validate skips legacy double-splitting/single-shot holdout locks and falls back to held-out 30%-split `minute_replay` until 8+ ISO weeks of `quote_obs` exist, registering promoted intraday versions through `Library::register_intraday` without legacy `strategy_acceptance` overrides; and added optional `planner.autoresearch.arenas.<id>.max_drawdown_bps` so options arenas can use their sleeve drawdown ceiling (`3000 bps`) instead of a single global cap.
  - Upgrade: deploy the updated `nivra` and `nivra-analysis` binaries, copy `agent/prompts/tasks/autoresearch_goal.md` to the host agent, and optionally set per-arena `max_drawdown_bps` / `look_budget` / `gates` in `paper.json` (`config-check` + `config-apply`).
- **Swing opening catch-up buys, Full-depth subscription demand, and options fallback sizing/slot defaults.** `SwingPlanReplay` now emits catch-up `Side::Buy` rebalance orders (proportionally scaled if replay holdings appreciated above live capital) for model holdings absent from the live book so fresh books and strategy switches align at the open instead of idling with `orders_total: 0`; the controller pins pending `swing_rebalance_orders` symbols onto Socket B Full depth and REST depth fallback during the opening window and caps each buy against `sleeves.cash_swing.sizing.max_position_bps`. Options fallback scripts now match `sleeve.rs` conviction-aware risk prechecks with `conviction_bps: 10000` (respecting `sleeves.options.sizing.risk_per_trade_bps` without locking out 1-lot ITM contracts) and `min_days_to_expiry: 1` (so Monday 1-DTE sessions trade while 0-DTE remains blocked), `choice::choose` defaults each options slot to its slot-dedicated fallback (`nifty_open_trend_drive`, `nifty_midday_breakout`, `nifty_afternoon_momentum`), `desk_menu` filters slot-irrelevant options fallbacks and surfaces `entry_window`, and Desk prompts clarify not to stand down solely because fallback scorecards are null. Upgrade: deploy the updated binary and copy `agent/prompts/desk.md` and `agent/prompts/tasks/schedule.md` to the host agent.
- **Overnight research loop steps no longer stall on live session context or cold archive reads.** Background `research_loop` steps now pass an empty `TurnContext` (matching `nivra research-loop tick`) instead of reading `paper.sqlite`, scanner state, and 2,800-instrument `latest_daily_bars` on every step; `latest_daily_bars` runs in a read-only transaction with a 30 s `statement_timeout` so Desk and Review turns do not time out on cold pages; and `research_loop` worker failures now log `research_loop_worker_failed` to stderr and `diagnostics.ndjson` once per transition instead of retrying silently.
- Validation charges a look atomically with the verdict. Reacquiring a released or expired lease advances its generation. Swing scores and closing books commit together. An exhausted arena waits for another sealed session before rolling. Pocock spending stops at the configured session horizon. Restart with the updated binary. The next writable open installs the validation index and updated replay terms can roll existing partitions. Pin `nifty_options_minute_2017` in options arena release references before validation.

- **Research loop emits `research_night_idle` and stops on `goal_achieved` (#117).** A research night entering a terminal wait without Explore work (`goal_turns_idle`, `plan_failed` or `infrastructure_failures` before any Explore trial, or stalled idle goal turns) now queues one `research_night_idle` alert through `alert_webhook_file`; the loop state remembers the alerted night and the alert key dedupes by night, so polling the same wait does not repeat it. Each arena's historical clean passing Explore/Validate Sharpe is its prior high-water peak; `goal_status` exposes per-arena `peaks` (`peak_sharpe`, `tonight_peak_sharpe`, `new_peak_tonight`). Once every ready arena (active partition and non-zero Explore quota) records a clean passing candidate tonight strictly above its prior peak, the coordinator persists `research_day.stop_reason = "goal_achieved"` and waits with `goal_achieved` instead of spending leftover quota; if any ready arena has not set a new peak the night continues normally. Upgrade: nothing to migrate; deploy the binary.
- **`nivra-tools qa-smoke` reports its git revision and validation gates, and rejects zero-trade baselines.** `.qa/last-report.json` now carries `git_head` and `git_dirty`, each validate check reports `gate_passed`, `gate_reason`, `trades`, `normal_pnl`, `double_pnl`, `weekly_lower_bound` and `max_drawdown_bps`, and the top level reports `promotion_gates_passed` separately from the smoke infrastructure `status`. A shipped baseline with `trades == 0` now fails the smoke run (`--allow-zero-trades` explicitly overrides for a known quiet snapshot), while a negative bootstrap lower bound on a snapshot is reported as a gate failure without failing the infrastructure smoke; evaluator errors and registration failures still abort. Upgrade: no config change; run `scripts/qa-run.sh` or `target/debug/nivra-tools qa-smoke --qa-dir .qa`.

### Added

- **Local staging QA harness (`.qa/`, `scripts/qa-sync.sh`, `scripts/qa-run.sh`, `nivra-tools qa-smoke`).** Syncs a sanitized snapshot of the paper host's `public.*` market tables, `research.sqlite`, `strategy-library`, `wide-universe.json` (plus public instrument masters), and `paper.qa.json` into a git-ignored `.qa/` folder backed by local Docker TimescaleDB, then verifies real-DB 5-arena partition clamping, `cash_swing` / `cash_intraday` / dual-block `options:open` Validate + `Library` registration, bit-for-bit `option_backtest` uncached vs warm-cache parity, and optional `--full` / `--tla` checks. Documented in `AGENTS.md`.
- **Shared research evidence and intraday simulation.** Bar runs support the deterministic 70/30 instrument split. Options runs can stop between sessions and score a primary block with a separate historical challenge. The new Explore proxy runs cash action scripts on completed minutes with MIS fees and mandatory square-off. See [research evaluators](docs/RESEARCH.md#research-evaluators).

- **Research arena libraries.** Added the five-arena protocol, statistical gates and a SQLite migration on writable open. The previous record is saved as `research.sqlite.pre-arena`. See the [arena migration notes](docs/RESEARCH.md#arena-protocol-for-developers).

- **Validated 3-sleeve fallback libraries and `strategy_execution.swing_fallback`.** Added `planner.strategy_execution.swing_fallback` so the `cash_swing` sleeve can run shipped daily `archive_bars_luau_v1` fallback references (replaying trailing archived daily bars) when no accepted swing version has been selected or when the desk chooses `fallback:<name>` explicitly, while preserving protective exits on lane stand-downs and refused accepted versions. Added 18 benchmarked fallback strategies under `strategies/` (6 per sleeve: `swing_regime_trend`, `swing_trend_pullback`, `swing_smooth_momentum`, `swing_low_beta_trend`, `swing_downside_capture`, `swing_high_proximity`; `nifty_vol_expansion_trend`, `nifty_vol_exp_active`, `nifty_midday_breakout`, `nifty_afternoon_momentum`, `nifty_afternoon_breakout`, `nifty_open_trend_drive`; `intraday_liquidity_surge`, `intraday_rs_rvol_leader`, `intraday_pullback_rvol`, `intraday_open_breakout`, `intraday_gap_hold_rvol`, `intraday_absorption_reversal`), plus `nivra-tools quote-bench` and `--release`/`--sale-credit-bps` flags on `bar-bench`. Upgrade: deploy the updated binary and set `planner.strategy_execution.{fallback,options_fallback,swing_fallback}` in `paper.json`, verify with `nivra planner config-check`, and apply via `config-apply` or restart on a closed book.
- **The research lane tracks tonight's goal.** Goal turns get `goal_status` (the night's idea files with their status, tonight's backtests by kind, the kept incumbents, the allowance and the stop rule) and `idea_update` (mark an idea file `promising`, `exhausted`, `blocked` or `open`, with the experiments behind it). Only the first goal turn of a research night (from one `stop_minute` to the next) gets the full prompt; later turns in that night's pi session get the task and plan pointers. After `planner.autoresearch.goal.max_idle_turns` goal turns in a row (default `2`, range `1–10`) run no backtest, the loop stops for the night with `ideas_exhausted`. The night planner also gets `search` and `fetch`. `research.sqlite` moves to schema 6 (`research_funnel.idle_goal_turns` and the `night_idea` table) on the next writable open. Upgrade: nothing to migrate.
- **Research turns get a readable prompt.** An autonomous research turn (`plan`, goal or skill review) used to send the model `Brief:` with the brief as one compact JSON string, plus a JSON `Trigger:` line, and the dashboard's lane chat showed exactly that. The model now gets Markdown: the turn's task from its prompt file (`agent/prompts/tasks/autoresearch_goal.md` for goal turns, `autoresearch_plan.md` for the planner), tonight's plan with its idea files, then the facts as headed lists. The goal task treats the night plan as the night's direction: read each idea file, implement its rules, then hill-climb the best versions on after-cost net P&L, Sharpe, drawdown and consistency across folds. Desk and review lane turns keep the `Brief:`/`Trigger:` framing. Upgrade: deploy the agent build (`dist`) and the two prompt files to the host agent.
- **The night planner writes the math for each experiment.** The `plan` turn now writes one idea file per experiment in `ideas/<night>/` of the research workspace: the mechanism, every input as a formula, entry and exit rules as inequalities, sizing, costs, a parameter grid, a numeric falsifier and pseudocode. Its plan lists the files, and each goal turn's `night_plan` carries `ideas` with the paths and is told to read the matching file before it writes the strategy. Upgrade: copy `agent/prompts/tasks/autoresearch_plan.md` into the host agent's `prompts/tasks/`.
- [Update pi](docs/DEVELOPMENT.md#update-pi) with `scripts/update-pi.sh latest` and commit the tested pins. On an installed paper host, use [the agent deployment procedure](docs/OPERATIONS.md#update-the-pi-agent-on-the-host) with `scripts/deploy-agent.sh --config "$PAPER_CONFIG"` and the host arguments to refresh the catalog and verify configured models with automatic rollback. No host npm installation or config migration is needed.

### Changed

- **Uncapped intraday fallback trade counts.** Removed hardcoded `max_entries_per_day`, `max_per_symbol`, `max_concurrent`, and script-level daily loss pauses from all 6 shipped `intraday_*` fallback strategies, lowered per-symbol re-entry `cooldown_ms` from 60 min to 60 s, and extended `last_entry_minute` / all-day `mins` ceilings to `15:00 IST` (`900` / `345`) so entries are governed by each strategy's signal rules and deterministic sleeve risk/position limits. Updated `agent/prompts/tasks/autoresearch_plan.md` with the same `cash_intraday` design guidance. Upgrade: deploy the updated binary and copy `agent/prompts/tasks/autoresearch_plan.md` to the host agent.
- **The night planner sizes its own plan.** The plan prompt no longer asks for 5 to 10 experiments or a 12,000-character plan. The planner chooses as many experiments as the night can test, from the window left, the allowance and earlier nights' throughput, and is told the night stops early once the research lane runs out of ideas. The saved plan's safety bound rises from 16,000 to 64,000 characters. Upgrade: deploy the binary; copy `agent/prompts/tasks/autoresearch_plan.md` to the host agent's `prompts/tasks/`.

### Changed (breaking)

- **Five-arena continuous autonomous research loop (`research.sqlite` v3 / schema 7).** Replaced the single named daily-bar `campaign`, `cell`, `holdout_report`, `PaperHoldoutMode`, `TRANSLATION_TRIALS`, `minute_backtest`, evaluator-owned options auto-registration, `research_funnel` and legacy single-slot `strategy_shadow_window` with five permanent arenas (`cash_swing`, `cash_intraday`, `options:open`, `options:midday`, `options:afternoon`), three evidence tiers (`Explore` → 1-bit `Validate` under `look_budget` and Bonferroni `α = validate_alpha / look_budget` → pre-registered `Forward` scoreboard with Pocock sequential consistency testing), deterministic 70/30 instrument splits, correlation-clustered `N_eff` + gating Deflated Sharpe, logical nights keyed by `IST date(now - stop_minute)` (so weekends run fresh plans without faking market sessions), deficit-based hard per-arena quotas, structured JSON night plans with automatic re-plans, continuous per-version swing shadow portfolios, and a 5-arena dashboard view (`nivra-web` v2). Added `nivra research-loop migrate --config PAPER_CONFIG`. Upgrade:
  1. Replace `planner.autoresearch.campaign`, `goal`, `paper_holdout`, `forward_sessions_*`, `max_attempts`, `family_stall` and `max_drawdown_bps` in `paper.json` with `arenas`, `gates`, `forward`, `replans_per_day` and `day.compute_minutes` (see `packaging/rust/autoresearch.fragment.json` and `packaging/rust/CONFIGURATION.md`), keeping a backup `*.pre-arenas`.
  2. Validate with `nivra planner config-check --config NEW_PAPER_JSON`, copy updated `agent/prompts/tasks/autoresearch_{plan,goal}.md` and `agent/skills/autoresearch/SKILL.md` to the host agent, and run `nivra research-loop migrate --config PAPER_JSON` (which backs up `research.sqlite`, preserves desk/lane/findings/skills/objects, and seeds conservative `lifetime_trials` and `data_exposure`).
  3. Apply config (`config-apply` + `resume` on paper), deploy the new binaries, restart `nivra-paper.service`, and verify all 5 arenas report active on `/api/v1/summary`.

- **Autonomous quote manifests freeze latency and universe size.** Finish queued quote experiments before upgrading or resubmit them after deploying the new binary. Older manifests lack these settings and cannot be replayed under the new contract. Recreate any disposable arena migration from a fresh legacy copy to pick up the cash intraday action ABI. No config change is needed.

- **Options strategies register only after an out-of-sample pass.** `option_backtest` loses `from`, `to` and `spread_bps`: every run covers the whole release at the host's 10 bps half-spread (20 bps for `double_spread`). A pass on `nifty_options_minute` reruns the same source, params and slot on `nifty_options_minute_2017` and returns it as `oos_2017`; the strategy registers only when both pass. A run on `nifty_options_minute_2017` alone is research only. An options pass no longer counts in the night funnel's `passed_holdout`; its registration still counts. Upgrade: deploy the binary and copy `agent/prompts/tasks/autoresearch_goal.md` to the host agent's `prompts/tasks/`. Options entries already in the library stay registered.
- **Deploys no longer wipe bar experiments.** A bar campaign's manifest pinned the SHA-256 of the whole `nivra` binary, so every deploy gave it a new manifest: kept incumbents lost their cells and earlier scores failed as `archive_bars_snapshot_changed` while still counting against `trial_cap`. The manifest now pins `archive_bars::evaluator_sha256()`, a digest of the bar ABI, `archive_bars::SIMULATION_VERSION`, the experiment protocol and the Luau runtime; raise `SIMULATION_VERSION` with any change that can move a bar score. Upgrade: deploy the binary. The first `bars` submission after this release moves each campaign to the new digest once, which marks its earlier bar scores unreproducible as any earlier release did; later releases keep them.

- **The research night plan has no call cap of its own.** `planner.autoresearch.plan.max_calls` is removed. The plan turn now has a goal turn's `turn` allowance and timeout, so a planner that reads skills and reference files before it answers is no longer cut off (the paper host's plans failed with `plan_turn_failed` on the default of 3 calls). Upgrade: delete `max_calls` from `planner.autoresearch.plan` in `paper.json`, run `nivra planner config-check`, then restart. `config-check` refuses a config that still has it.
- **Desk sleeve management and nightly grading (Stages 4–5).** Cash and options losses now prompt desk decisions. Cash stand-down blocks new entries even with fallbacks. When a strategy fails, the host posts the next fallback or stand-down through the mailbox. The handover passes risk latches, skips the grading snapshot, and is posted again after a minute if refused and the strategy is still failing. The swing pre-open choice closes one minute before the open, the pre-open options choice covers the opening slot, and crossing several loss levels at once starts one desk turn. Manual `agent-turn` inspections omit `strategy_select`. After the seal, the shared nightly scoreboard grades applied desk choices before research. Keeps record zero advantage without replay. Switches and stand-downs pay the fees modeled by each replay. The owner gets one alert per losing streak based on the latest ten sessions with comparable switches or stand-downs.

- **One paper config with three sleeves (Stage 1B).** The planner lives inline under `planner` in `paper.json`; `planner_config`, the dated `effective_from` / `previous_config` chain and the separate planner file are gone. `nivra planner config-check` now takes `--config PAPER_JSON`. The paper config may be up to 256 KiB. `sleeves` has three blocks, `options`, `cash_intraday` and `cash_swing`, each with `capital`, a nested `sizing` policy and `drawdown_bps`; `options` and `cash_intraday` also take `loss_bps`, and `cash_swing` refuses it. `cash_intraday` takes `entry_cutoff_minute` (default `905`, 15:05 IST) and `square_off_minute` (default `915`, 15:15 IST). The top-level `capital` is removed: the book's capital is the sum of the sleeves. `risk.sleeve_loss_bps` is removed; each sleeve's limits are its own.
- **Explicit sleeve and product on every lot.** `nivra_core::sleeve::Sleeve` and `Sleeve::of_key` are deleted; the book, decisions, strategy runs, wire format and dashboard use `nivra_core::book::SleeveId` (`options`, `cash_intraday`, `cash_swing`). Every position and fill records its `sleeve` and `product` (`mis`, `cnc`, `nrml`), so an instrument's segment no longer decides whose cash it spends. Orders name their sleeve through `PlanOrder`; another sleeve's lot is refused with `held_by_other_sleeve`. Luau strategies see `obs.book.sleeve == "cash_intraday"` where they saw `"cash"`. The controller keys its strategy runs by sleeve.
- **NSE MIS rules for `cash_intraday`, live and in quote replay.** Its buys open MIS lots: no buy-side STT (`intraday_buy_bps`), intraday sale STT (`2.5` bps) and no depository charge, and sizing estimates use those MIS costs. Buys at or after the entry cutoff are refused with `mis_entry_cutoff_reached`. From the square-off minute, protection sells each MIS lot at the first fresh bid with exit reason `mis_square_off`. An MIS lot with no fresh bid at the close is carried as CNC through a recorded `Mis` to `Cnc` conversion (no price is invented) and sold at the next session's first fresh bid with exit reason `conversion_unwind`, as a delivery sale.
- **Scoped risk latches.** A risk breach latches the book or one sleeve. A sleeve latch refuses only that sleeve's buys (`sleeve_risk_reducing`); a book latch refuses every sleeve's (`risk_reducing`). Sales and protective exits are never refused, and the swing sleeve never takes a daily-loss latch. `RiskReport.latch` and `RiskState.latch` become `latches`; the dashboard shows each latch with its scope, and a sleeve row shows only the latches that pause it.
- **Zero-brokerage cost schedule.** `paper-costs.fragment.json` and the example config set cash `brokerage_per_order` to `"0"` and state `intraday_buy_bps: "0"` for equity and ETF.
- **`paper.sqlite` v2 (`BookStore`) live persistence cutover.** The runtime now persists paper books in the v2 `STRICT` normalized tables (`book`, `sleeve_config`, `sessions`, `cost_stacks`, `fills`, `position_events`, `cash_ledger`, `positions`, `sleeve_cash`, `risk_latch`, `sleeve_authority`, `rollovers`) plus small normalized runtime metadata tables, deleting the monolithic `state` JSON blob table. Fills and position events append incrementally; open-position marks checkpoint every 30 s without rewriting ledger tables or `ticks`; `sleeve_authority` advances atomically with `BookStore`; and `reconcile_full` runs on startup and rollover.
- **The scanner checkpoint leaves the controller thread and the book.** The ~3 MB scanner checkpoint moves from the `scanner` table in `paper.sqlite` to `scanner.json` in the session directory. The universe-rank worker writes it at most every 30 s from the scanner copy its rank request already carries, through a synced temporary file and a rename, so the controller no longer serializes the scanner or waits on a `synchronous=FULL` commit for it. A clean stop writes the newest scanner. The restart preload, `discovery::snapshot`, the options digest and `nivra agent turn` read the file. Without a planner `discovery` block the scanner is written only on a clean stop. Release `perf-bench` (5 runs) moved a 3.0 MB checkpoint from the controller thread (p50 `7.7 ms`, max up to `31.6 ms` on NVMe) to the rank worker.
- **The dashboard view is built off the controller thread.** `publish` now captures a typed snapshot (a portfolio copy, the controller's own status values, the strategy runs' in-memory status, the shared config, universe and last rank projection) and hands it to the `dashboard-summary` thread with `nivra_web::publish_built_summary`. That thread builds the same `Value` tree, reads the book through its own read-only connection (`sleeves`, `swing_plan`, strategy actions, latency and refusals), reads the strategy library, research ledger and updater files, encodes the summary and then stores the view for the other routes; the controller no longer locks the shared view. `publish_shared_summary` is removed, `StrategyRun::status` returns a `RunStatus` whose `json(db, p)` adds the book rows, and the pi lanes read the options executor's fields from the controller instead of the published view. A view that fails to build prints `dashboard_view_failed reason=<code>` once per reason and keeps the last view; it no longer stops the paper loop. Dashboard equity checkpoints move from the book's `equity_point` table to the session's `equity.sqlite`, written by that thread, so the controller no longer commits one every 15 s. The dumped view from release `perf-bench` matches the old one apart from clock fields. Release `perf-bench` (5 runs, 2,774 names, 105 fills): `publish` on the controller thread fell from p50 `1,047 µs` / p99 `1,277 µs` / max `7,904 µs` to p50 `46 µs` / p99 `70 µs` / max `79 µs`; the view reaches the dashboard about `2.2 ms` after the pass.
- **Pi lanes keep their work, and their work leaves the controller thread.** Every trigger is a durable `lane_job` row in `research.sqlite` (state `queued`, `running`, `done`, `failed` or `expired`, up to 3 attempts, a deadline per trigger and an idempotency key that supersedes a queued duplicate), journalled before any turn runs. A crashed or hung agent runs the job again; a controller restart resumes this session's running jobs; a passed deadline aborts the turn and expires the job; and every `failed` or `expired` job writes `lane_job_lost` to `diagnostics.ndjson` and queues a `lane_job_lost` alert. Two pi processes replace the single one: a persistent desk process and a background process that research, review and the research loop share, started on demand and stopped after `agent.background_idle_ms`. A desk turn no longer preempts research, and a research request cut off by a crash or a shutdown is queued again instead of failed as `interrupted`. A supervisor restarts a dead worker thread, and a circuit breaker per provider parks a lane after a quota or rate-limit error, or moves it to its `fallback` model. The controller now only publishes a bounded snapshot each pass; a lane coordinator thread fires triggers, runs `rotate()` and `rotate_options()` on a read-only book connection, and the workers build briefs and tool evidence themselves. Desk choices no longer touch the library from the worker: each becomes a `pending` row in `desk_decision`, which the controller applies or refuses at the top of a pass (session, `valid_until_ms` window, book and risk latches, the library's eligibility and owner controls, the cash rotation rule, and the sleeve writer's generation, checked in the book transaction that records the switch in the new `desk_applied` table). `triggers.ndjson` no longer records `fired`, `dispatched`, `skipped` or `deferred` triggers, and `trigger_restore_failed` is gone. The controller's agent summary reports both workers, their restarts and parked providers. Release `perf-bench` (`controller_2774.agent`, 40 passes with a research request waiting, median of 3 runs, no archive daily-bar read): the controller's `agent` stage fell from p50 `718 µs` / p99 `18.3 ms` / max `24.5 ms` to p50 `40 µs` / p99 `68 µs` / max `79 µs`.
- **`ProductConversion` only goes from MIS to CNC.** `cash_intraday` refuses a `Cnc` to `Mis` conversion with `conversion_invalid`.
- **Slot-bound options acceptance & 3-slot execution (Stage 2).** `OptionsEntry` is bumped to `entry_version: 2` and bound to a `SessionSlot` (`open`, `midday`, `afternoon`) stored as `options-entries/<slot>-<strategy_id>.json`; pre-slot v1 entries are ignored until re-accepted per slot. `option_backtest` enforces the slot's `SlotWindow` (`entry_from..entry_until` entries, stops/targets through `flatten_at`, forced `slot_end` exit at `flatten_at`), `strategy_select` and host options rotation operate independently per slot, `Controller` advances `OptionsAuthority` atomically via `BookStore` (skipping SQLite transactions on no-op ticks) and only swaps the active options `StrategyRun` while flat, and `/api/v1/summary` exposes `options_authority` and per-slot status.
- **CNC parity in `archive_bars` (Stage 2).** Daily archive bar backtests now execute pending sells before buys on each batch, settle fees via `CostStack::settle` in integer paise, and apply 80% same-day `sale_credit_bps` (`8000`) for delivery CNC sales (crediting the 20% holdback on the next session date while keeping NAV/drawdown unbroken). Minute backtests retain 100% intraday credit (`10000`). Overnight autoresearch `goal_brief` now tracks all three options slots alongside 0-brokerage MIS cash and CNC swing capital.

- **An old mark on another lot no longer refuses a buy.** The execution gate refused every buy in a sleeve with `stale_position_mark` while any lot there held a mark older than 2 s; on the paper host that was 13 of 20 intraday actions. Now only the traded instrument needs a fresh executable quote (`stale_quote`). The risk gate's exposure caps value a lot with an old mark at the lower of its last mark and entry price, both in its own value and in the book equity the cap is a share of, where before they valued every lot at entry once any mark was old. The daily-loss and drawdown limits now read every lot at its last mark instead of falling back to the entry-price ledger, so a loss on an old mark trips its latch; coverage still reports `degraded` while any mark is older than the quote limit. `Refusal::StalePositionMark`, `Portfolio::stale_marks_in`, `Portfolio::risk_equity`, `Portfolio::risk_sleeves` and the `mark_age_ms`, `stale_instrument_key` and `sleeve` refusal facts are removed. Upgrade: this changes `engine_sha256`, so every accepted cash strategy entry reports `strategy_engine_changed` until it is re-replayed. Run `backtest` with the new build, the same source and parameters and an eligible held-out window for each entry you want runnable again (see [Research](docs/RESEARCH.md)); the controller runs the configured fallback until then. Old journal rows that carry `stale_position_mark` still display.
- **One trade can no longer risk more than its sleeve's daily loss limit (#109).** Sizing caps each buy at the sleeve's daily loss room: the `loss_bps` limit less the sleeve's loss so far this session, on the marks the latch reads, never below zero. A buy's loss at its stop (units times the distance from `max_price` to the stop fill, plus both fees) must fit the room, so the buy is sized down in whole lots, and the plan's earlier buys use up the room first. When not even one lot fits, the buy is refused with `sleeve_loss_room_insufficient`, which counts as a capacity refusal. `nivra planner config-check` refuses a sleeve whose `sizing.risk_per_trade_bps` is greater than its `loss_bps` with `sleeve_trade_risk_above_loss_limit`; `cash_swing` has no `loss_bps` and is exempt. The controller still loads such a file, so the release installs on a host that has one: at start and at each rollover it logs `sleeve_trade_risk_above_loss_limit sleeve=<sleeve> risk_per_trade_bps=<n> loss_bps=<n> capped_by=daily_loss_room`, and the loss room caps every buy. On 2026-12-11 the options sleeve (₹30,000, `loss_bps: 1000`, `risk_per_trade_bps: 2500`) bought 3 lots, and a 10% premium dip latched it at ₹3,074.89. The example config's options `risk_per_trade_bps` moves from `3000` to `2000`. The option backtest keeps no daily loss latch and does not apply the room. This changes `engine_sha256` (and the strategy adapter's core contract digest), so every accepted cash strategy entry reports `strategy_engine_changed` until it is re-replayed. Run `backtest` with the new build, the same source and parameters and an eligible held-out window for each entry you want runnable again (see [Research](docs/RESEARCH.md)); the controller runs the configured fallback until then.

  Upgrade the paper host (old release, options `risk_per_trade_bps: 2500` with `loss_bps: 1000`) in this order. Do not edit `sleeves` before the release is installed: no older release can bind a `sleeves` edit, and `config-apply` refuses one on an open book.
  1. Install the release with the unchanged `paper.json`, by the timer or `nivra update --tag vX.Y.Z --config UPDATER_CONFIG` outside the 09:00–15:45 IST blackout. Confirm the controller's log shows `sleeve_trade_risk_above_loss_limit sleeve=options risk_per_trade_bps=2500 loss_bps=1000 capped_by=daily_loss_room`; each options buy is now held to what the sleeve's daily loss limit has left.
  2. After the next close (the dashboard shows the book closed), write the new file with options `sizing.risk_per_trade_bps` at most `1000`, keep the old one as `paper.json.pre-sleeve-risk`, and run `nivra planner config-check --config NEW_PAPER_CONFIG`. It must report `planner_config_valid` with `book_binding: "changed"`. Move the new file into place as `PAPER_CONFIG` and leave the service running.
  3. The controller's rollover on the next trading day reads the file and binds the new session to it. A restart or an install before then is safe; it reads the closed book by its own anchor. After the rollover, `nivra planner config-check --config PAPER_CONFIG` reports `book_binding: "unchanged"`, and the controller's log shows no `sleeve_trade_risk_above_loss_limit` line for the rollover.

  If the edited file is already in place while the book is open, the updater defers with `deferred_book_unreadable` and a restart refuses with `book_config_changed_restore_backup`. Restore `paper.json.pre-sleeve-risk` and start from step 1.

- **A config edit after the close binds the next session (#110).** The controller's rollover now reads `PAPER_CONFIG` from disk again, checks it and binds the new session's book to it, so an edit to `sleeves` or any other setting outside `planner` takes effect at the next session, as [operations](docs/OPERATIONS.md#change-settings-outside-the-planner) describes. Before, the rollover copied the config held in memory and the edit never bound. The rollover, the reviewed `nivra rollover --advance`, a controller restart and the updater's admission read a closed book by its own `book-identity.json`, not by the edited file, so a restart or an install between the edit and the rollover no longer stalls. An open book bound to another config still refuses: a restart and `config-apply` with `book_config_changed_restore_backup`, and the updater defers with `deferred_book_unreadable`. `original_paper_book_changed` now means only that the book file itself was replaced. A rollover, in the controller or the reviewed advance, refuses a sleeve `capital` that differs from the closed book's allocations with `rollover_sleeve_capital_changed` (capital funds a fresh book only), and a `sessions_root` change with `rollover_config_sessions_root_changed`. `nivra update --operator-stopped` now also admits a closed, settled model-led book that carries positions. A failed rollover logs `rollover_failed reason=<code>` once per blocked episode. `nivra planner config-check` reports `book_binding`: `unchanged`, `changed` (the edit binds the next session) or `no_book`. Upgrade: nothing to migrate; see the #109 entry for the paper host's order.
- **A strategy version qualifies through one shadow path before it can run (Stage 3, every sleeve).** A newly registered intraday cash, swing or options version is a `candidate`: it is not on the desk menu, the lane's `strategy_select` refuses it with `strategy_not_qualified`, the cash sleeve's newest-eligible fallback skips it, and the options executor runs registered versions only when eligible for their slots. The nightly scoreboard, which runs at the start of each research loop step and before any research turn, replays every version registered before the last sealed session opened: intraday cash on that session's recorded quotes; swing as a dry run of its plan at that session's official open from the replay book's holdings and cash, priced and sized as live fills it; options on their slot of that session's recorded option tape with the new `option_evidence` replayer, which fills at the recorded ask and bid with the cost stack's slippage and the sleeve's fees, keeps the slot's entry window and flatten time, starts from the options sleeve's equity at the session open (the paper book's sleeve baseline while the book is still that session's, else `capital`) and applies its daily loss room and loss latch, calling the strategy under `planner.strategy_execution.call_deadline_ms`. It writes one row per version, sleeve, options slot and session to the new `scoreboard` table in `research.sqlite` (`inconclusive` holds the reason code when the session cannot grade the version, NULL when it can), derives each version's rung (`candidate`, `eligible`, `demoted`, `retired`), reason and time into the new `qualification` table, and publishes the rungs to `strategy-library/qualification.json`, which the choice watch, the desk menu and the executors follow. A version is eligible after one clean shadow session by default: data covered it, no strategy failure, and no more than `max_refusal_bps` (default 2000, a fifth) of its actions refused; a buy refused only because the sleeve had no room counts neither way, as in live strategy health. The expiry session and a session without option evidence never count. A candidate with `retire_after_failed_sessions` (default 3) shadow sessions that had a strategy failure is `retired` (`shadow_sessions_failed`) and is not replayed again; an inconclusive session without a failure never retires one. A replay that cannot run, such as a version that cannot be read or a tape the replay cannot price, records an inconclusive row with one failure and a `stage: scoreboard` diagnostics line naming the reason, so the night moves on; a swing strategy fault is a conclusive failed call and is logged the same way. The roster, per sleeve, replays the running versions first (one per options slot), keeps half the other places for the candidates scored on the fewest sessions, the newest first among equals, and fills the rest with eligible versions by their last result; versions that are disabled, refused, demoted or retired are left out before the cut, so they never take a place. P&L is recorded, not graded. An eligible version is demoted on a later session for failures above `demote.max_failure_bps`, or for a drawdown above `drawdown_multiple_of_holdout` times its baseline: an intraday cash version's holdout worst drawdown, an options version's accepted backtest drawdown at the normal spread, and a swing version's `holdout_max_drawdown_bps` from its library summary, judged on its summed shadow P&L over its latest `demote.swing_drawdown_sessions` sessions (default 10), never one close. A version with no drawdown on record is demoted only for failures. The new `planner.strategy_qualification` block sets the sessions per sleeve, the roster size, the refusal limit, the retirement limit and the demotion rule (see [configuration](packaging/rust/CONFIGURATION.md#strategy-qualification)); it stays out of the planner policy digest, and a value outside its range refuses with `strategy_qualification_invalid`. The research loop reports `scoreboard_cash`, `scoreboard_swing` or `scoreboard_options` for a step that scored. When the swing sleeve is told to run no version (a lane stand-down, or its chosen version demoted, disabled or failing its review), the controller stores a protective plan that sells every held swing lot at the open against its last mark, so no held lot is left without an exit; the dashboard's swing row then stands down with `swing_protective_exits`. An owner pin still runs a registered version whatever its rung, and now works for the swing sleeve too: `nivra strategy pin` accepts a swing version's id (recorded as a `pin` control with `"sleeve": "cash_swing"`) and `nivra strategy unpin --swing` clears it; `list` reports it as `swing_pinned`. `nivra strategy list` reports `not_qualified` for a candidate, demoted or retired version. The scoreboard records the regime tags observed during the session.

- **Option research judges actions with the live planner's checks.** The planner's action checks now run on `nivra_core::decision::ActionBook`, a plain view of one sleeve's cash, equity, loss room, sizing, fees, option catalog and held lots. The paper planner fills it from the book (`validate_actions` is unchanged for callers); the `option_evidence` replay and the option backtest fill it from their own books, so neither fills an action the paper book refuses. A buy that names `units`, a price off the tick, a target at or below its stop, a sell without units or of a contract not held, an empty or unheld revision, a stop loosened past the sizing budget, an action on a lot whose protective exit is pending, and a buy over the loss room the call's earlier buys left are refused as live refuses them. The 13 codes `nivra strategy-check` treats as a wrong script (`nivra_core::decision::CONTRACT_REFUSALS`) count as strategy failures, so a shadow session with one is not clean and a backtest with one fails acceptance (`strategy_failures`); every other refusal counts as the book's. A strategy sell may sell part of a lot. The script-output conversion moves from the engine to `nivra_luau::luau::action::planner_actions`, so an action on a contract the call did not show fails the whole call with `strategy_unknown_instrument`, as live. Backtest `strategy_failures` and `entry_rejections` keys are strings in the report as before. Upgrade: `engine_sha256` is unchanged. The strategy adapter hash (`adapter_sha256`) changes, so every accepted cash strategy entry reports `strategy_adapter_changed` until it is re-replayed. Run `backtest` with the new build, the same source and parameters and an eligible held-out window for each entry you want runnable again (see [Research](docs/RESEARCH.md)); the controller runs the configured fallback until then. Re-run the option backtest for an options entry whose strategy names `units` on its buys: the old report no longer describes what the paper book would do.

### Added

- **Dashboard v3 information architecture.** Pages are grouped under Trade, Research, Look and System; existing links still open. Each sleeve has a page with money, execution and daily history (`#/sleeve/options`, `#/sleeve/intraday`, `#/sleeve/swing`). **Progress & qualification** shows research nights, lane jobs and qualification; **Scoreboard** shows shadow scores by version and session. **Charts** loads on demand and compares Nifty, holdings, indices and a browser watchlist. A sleeve's day is measured from an opening the session's first sample writes once, less the session's transfers, and ends at a close written at the seal, so a transfer or a reviewed risk reset never shows as profit or zeroes the day. Trade statistics fold in option expiry settlements and corporate actions, and one sleeve's unreadable trade record no longer takes `/api/v1/sleeves/performance` down. New read-only routes: `/api/v1/sleeves/performance`, `/api/v1/desk-decisions`, `/api/v1/research/progress`, `/api/v1/qualification`, `/api/v1/scoreboard`. See [dashboard](docs/DASHBOARD.md).

- **Sleeve history and holding charts.** Overview shows equity, holdings, strategy, risk limits and the latest settled desk decision for each sleeve. Expand a holding to see prices since the opening fill. The summary publisher now saves each sleeve's marked equity and stale mark count in the nullable `equity_point.sleeves` JSON text column in the session's `equity.sqlite`. To upgrade, install the new binary and restart the paper worker. It adds the column automatically, preserves existing account checkpoints and starts sleeve history with the first new sample. No paper book reset or configuration change is needed.

- **The research night's funnel.** `research.sqlite` has a `research_funnel` table with one row per research night, named by the sealed session that opened it: goal turns, backtests by kind (`bars`, `quote_replay`, `minute`, `option`), verdicts, registrations, runnable library versions per sleeve, the plan step's outcome and the first blocking reason (a refused backtest such as `research_finalist_frozen`, a wait such as `waiting_for_unseen_quote_tape`, `swing_registration_failed` or `research_model_unavailable`). `nivra research-loop status` and the dashboard's research loop show it as `funnel`. A finished night with goal turns and no backtest or registration queues one `research_night_idle` alert through `alert_webhook_file`; ideas and findings alone are not progress.
- **A night plan from a stronger model.** With `planner.autoresearch.plan` set (`{"model": {"provider", "id", "thinking"}, "max_calls": 3}`), the loop runs one `plan` turn per research night before its first goal turn, on that model with no fallback and in its own pi session. It reads the funnel, the campaign and the library's runnable versions and answers with 5 to 10 experiments (hypothesis, sleeve, parameters, stop rule). The host saves the answer as `plans/<night>.md` in the research workspace and gives it to every goal turn that night as `night_plan`. A failed or unanswered plan turn is recorded and the night runs without a plan. Absent, there is no plan step.
- **v2 paper ledger core (Stage 1A).** `nivra_core::book` holds the pure multi-sleeve ledger: `SleeveId` (`options`, `cash_intraday`, `cash_swing`), `Product` (`mis`, `cnc`, `nrml`), lots keyed by `(Product, symbol)` per sleeve so MIS and CNC lots of one symbol never mix, settled and buy-only cash buckets, scoped `RiskLatch`es that block purchases only (a swing daily-loss latch is refused with `swing_daily_loss_latch_forbidden`), the options `SlotSchedule` (09:20–10:30, 10:45–13:00, 13:15–14:55; flatten 10:45, 13:15, 15:15) and `OptionsAuthority` (active, handoff, idle, stuck), position events (MIS→CNC conversion, split, bonus, dividend, expiry settlement) and `reconcile_from_logs`, which replays fills, events and session starts and demands the same cash entries, cash and lots to the paisa.
- **`paper.sqlite` v2 store.** `nivra_store::book_store::BookStore` persists that ledger in `STRICT` tables (`book`, `sleeve_config`, `sessions`, `cost_stacks`, `fills`, `position_events`, `cash_ledger`, `positions`, `sleeve_cash`, `risk_latch`, `sleeve_authority`, `swing_orders`, `latency`, `rollovers`) with WAL, `synchronous=FULL` and foreign keys. Each fill, event and rollover is one `IMMEDIATE` transaction; fills are idempotent per `order_id` and cost stacks are interned by SHA-256. `reconcile_full` proves the materialized views equal their logs, `rollover` is idempotent per session and `snapshot_to` archives with `VACUUM INTO`. Stage 1B cuts the live runtime over to it and removes the legacy `state` blob table.
- **Per-stage controller latency (Stage 1C).** The controller times `fast_trade`, `trade_session`, `rank`, `prepare`, `history_and_readiness`, `agent`, `persist_book` and `publish` into fixed log2 µs histograms (`nivra_core::latency`) and adds the counts to the book's `latency` table once a minute, on rollover and on a clean stop, outside every ledger transaction. `/api/v1/summary` shows `controller_latency`: per-stage `samples`, `p50_us`, `p95_us`, `p99_us` and `max_us`, and `db_size_bytes` of `paper.sqlite`. `nivra_store::book_store::latency_bucket` moves to `nivra_core::latency::bucket`, which caps at bucket 24.
- **Direct `cash_swing` CNC live runner (Stage 3).** `nivra-research/src/archive_bars/plan.rs` generates nightly `SwingRebalancePlan`s by replaying `archive_bars_luau_v1` strategies from a fixed anchor date through `basis_date` on official adjusted daily bars (failing closed with `swing_plan_bars_incomplete` if `basis_date` bars are missing), ordering sells before buys and reporting live-vs-replay `tracking_diffs`. `strategy_library/swing.rs` registers accepted swing strategies under `swing-entries/` with unified `ChoicePolicy` and Desk `strategy_select(sleeve: "cash_swing")` support. `runtime/swing.rs` persists plans idempotently in `paper.sqlite` (`swing_rebalance_plans`, `swing_rebalance_orders`), runs the `09:15–09:45` opening rebalance (sells first with 80% same-day `BuyOnly` credit strictly scoped to `cash_swing`, buys second gated by `max_shortfall_bps`, circuit depth, and drawdown-only latches, abandoning unfilled orders cleanly at `09:45`), applies ex-date `Split`, `Bonus`, and `CashDividend` (`paper_simplification:ex_date_credit`) corporate actions to held CNC lots at rollover, and exposes `swing_plan` on `/api/v1/summary`.
- **Hot-path performance benchmark & optimization (Stage 4A).** Added `nivra-tools perf-bench` measuring 2,774-stock universe ranking, `paper.sqlite` v2 fill/mark persistence, 252-day swing replay, embedded Luau `ActionVm`, and peak RSS (`VmHWM`). Added `rank_default_scanner_with_policy` (eliminating duplicate 2,774-stock `Scanner` cloning, O(N²) universe membership scans, unused `ScanSnapshot` sealing, `Instrument` clones, `.to_string().parse::<f64>()` round-trips, and pre-truncation JSON serialization in `discovery::project`), skipped redundant `BookStore` full loads inside `book_db::save_tx`, and added bounded SQLite `cache_size` / `mmap_size` PRAGMAs (`synchronous=FULL` preserved). Release `perf-bench` cut 2,774-stock rank p99 from `46.7 ms` to `4.56 ms` (**10.2× faster**) and peak RSS from `45.1 MiB` to `27.2 MiB` (**-40%**), with `ActionVm` p99 at `23 µs` and 252-day swing replay at `4.2M bars/s`.
- **MIS buy STT and paise settlement.** `SttRates` takes an optional `intraday_buy_bps` (default `0`, the NSE rate), charged on intraday (MIS) purchases; existing cost files load unchanged and keep their digests. `CostStack::settle` returns an order's charge in whole paise, rounded to the nearest paisa with halves upward, so the paper book and backtests settle fees through one function.

### Fixed

- **Bar Sharpe carries equity across folds.** The three selection folds share one test book, but `daily_moments` restarted equity at the campaign capital in every fold, so a fold's daily returns were taken on the wrong denominator and the deflated Sharpe was off for any strategy that made or lost money in an earlier fold. Equity now starts once and carries from fold to fold.
- **A pre-dawn goal turn no longer shortens the next night's first turn.** The coordinator gave the short "continuing" prompt whenever a goal turn had started on the same IST date, so a 02:00 turn made that evening's first 23:00 turn skip the full prompt. It now looks only at goal turns since the current research night began, at the last `stop_minute`.
- **A hung coordinator no longer holds the research lease forever.** A lease whose holder process was still alive was never reclaimed, even long past its expiry. Once it expires another worker takes it with a new generation, which fences the hung holder's writes.
- **The research lane sees every closed family.** The goal brief listed closed families only among `trend`, `reversal` and `breakout`, but `idea_record` closes any family after `family_stall` rejects in a row, whatever the lane named it. On 2026-12-13 the lane spent 18 calls on `research_family_closed` for families it could not see were closed, and short continuation prompts dropped the list entirely. The brief, `goal_status` and continuation prompts now list every closed family of the campaign.
- **Shipped baselines can be screened as they are.** `backtest`, `option_backtest` and `minute_backtest` accept `reference/strategies/<name>.luau` as well as `strategies/<name>/draft.luau` and `scratch/<name>.luau`, so the lane can compare a candidate with the shipped baseline without copying it.
- **The lane chat follows a running turn live.** The lane chat refetched only when a turn was journaled at its end, so a research turn running for hours stayed invisible until the page was reloaded. The `agent_turns` revision now also follows the newest pi session file under the book's `model/agent/pi/` and the research loop's `research/pi/`, so an open chat refreshes within one summary refresh (about 5 s) of each model step.
- **The research summary shows the turn in progress.** The loop published its state only when a step ended, so the dashboard showed the last finished step (for example `night_planned`) for as long as a goal turn ran. Before the model is asked, the loop now publishes `plan_turn_running`, `goal_turn_running` or `skill_review_running`.
- **Parallel web calls are spaced out, not refused.** A model that sent several `search` or `fetch` calls at once got `web_tool_rate_limited` for every call after the first, because calls must be `min_interval_ms` apart. The host now waits out the spacing and runs each call; `max_calls_per_run` still ends the run's web calls. The night planner lost 10 of its searches to this on 2026-12-13.
- **A running lane turn reads as working on the dashboard.** The lane chat showed "Cut off before it finished" for any unfinished exchange that had a reply, including the turn still running. It now shows working until the turn is journaled, and cut off only for a journaled turn that ended unfinished or an exchange quiet for 15 minutes with no turn record.
- **The research lane's chat shows the night planner.** `GET /api/v1/agent/transcript?lane=research` read only the goal turns' pi sessions under `research/pi/research/`, so the planner's session under `research/pi/plan/` and its tool calls never appeared on the dashboard. The research lane now includes the plan sessions in time order, each with its own model. Upgrade: nothing to migrate.
- **The daily-bar research campaign is scored on the swing sleeve's capital.** A daily-bar finalist registers into `cash_swing`, but the campaign froze `cash_intraday`'s capital (₹20,000 on the paper host, not swing's ₹1,50,000), so every daily trial and the brief's `capital_rupees` used the wrong starting equity. A `day` campaign now freezes `sleeves.cash_swing.capital` and a `minute` campaign `sleeves.cash_intraday.capital`; either refuses with `cash_sleeve_capital_required` when that capital is zero. Upgrade: a campaign already open keeps its frozen manifest, so start a new one (rename `planner.autoresearch.campaign.name` or start with a fresh research store).
- **A dead research process frees the research lease at once.** A controller restarted during a research turn left the `coordinator` lease held by its dead process until the lease expired, which is twice the turn timeout plus 15 minutes (10h15m with a 5-hour timeout). Every step until then waited with `lease_held`. Now a holder whose process no longer exists loses the lease on the next step. A live holder still keeps it past expiry. Upgrade: nothing to migrate.
- **Lane job recovery (#111).** A research request fails with `attempts_exhausted` on its third interruption. The coordinator checks the queue again after the job settles, so a stale count cannot start an empty request job. A replacement coordinator waits for both old workers to stop before recovering running jobs.

- **A swing version switch no longer strands the outgoing version's lots.** The swing plan came only from the new version's replay book, so a lot the previous version bought, and the new one never held, got no order and no exit. The plan now also sells every held `cash_swing` lot its replay book does not hold, whole at the open, gated by `max_shortfall_bps` against the symbol's basis close. A lot a failed sell left behind under the same version is retried the same way. With no swing choice made yet, held lots still wait as before.
- **A split or bonus no longer hides a holding's opening fill.** The **Price since entry** chart traced a lot's opening fill by walking back through fills until the position was flat. A split or bonus changes the units without a fill, so after a 1:2 split the chart said the opening fill was not recorded. The trace now uses the same event fold as the completed-trade statistics, corporate adjustments included, and scales the opening price by each adjustment's `units_before / units_after` so it reads against post-split marks.
- **One unreadable options source no longer hides the options library.** The library checked every options entry against its source and report when it loaded, so one missing or changed file made the whole read fail. The options scoreboard, qualification and selection stopped for every version. The broken version is now set aside with its own failure code, such as `strategy_library_source_unreadable`, and the rest load. The nightly scoreboard records that code as an inconclusive row against the broken version, which retires after the configured failed sessions.
- **Preflight checks the autoresearch plan model (#115).** Preflight checks `planner.autoresearch.plan.model` with pi and refuses the config with `preflight_autoresearch_plan_model_unknown` or `preflight_autoresearch_plan_auth_missing`. Before upgrading, make sure the agent knows the configured model and has a credential for its provider.
- **A pi turn that answers on its last allowed model call keeps its answer.** The host aborted a turn with `agent_budget_exhausted` as soon as its model calls reached the allowance, even when that last call was the final answer. On 2026-12-11 the night plan used two tool rounds and answered on its third call (`plan.max_calls: 3`); the host recorded `plan_turn_failed` and saved no `plans/2026-12-11.md`. Spending the call or cost allowance now stops only a turn whose last call still asks for a tool. No config change.
- **The host no longer hands a failing sleeve back to a fallback that already failed.** A failing handover picked the first configured fallback other than the one failing, so with two or more fallbacks that all failed (a worker build change or a broken feed fails them all) the host switched between them on every health check and never stood the sleeve down. It now skips every fallback that failed in the sleeve this session and stands down once none is left; a missed deadline's fallback skips them too. A handover the book applied no longer counts as an answer once the desk puts the failing strategy back before the executor moved, so the host answers it again. Found by `DeskMailbox.tla`. Upgrade: none.
- **A desk decision never lands on a sleeve that moved under it.** The mailbox checked only the writer generation, which moves when the executor takes a new writer, not when a decision applies. Two decisions made against the same incumbent and applied in one pass both took effect: a host failing handover posted while the desk's switch was pending stood down the strategy the desk had just chosen. `desk_decision` now records the incumbent each decision was made against (new `incumbent` column), and the controller refuses a decision whose sleeve no longer runs it with `desk_decision_superseded`. A decision the book recorded before the controller died between its two writes was settled `applied` without reaching the strategy library, so the sleeve kept the old strategy; the next pass now writes the library first. Found by `DeskMailbox.tla`. Upgrade: the paper worker's first writable open of `research.sqlite` moves it to schema 5 (adds `desk_decision.incumbent`, `research_funnel.passed_holdout` and the `desk_report` table); nothing to run. Every writable open checks both columns, so a dev record from a build that added only one of them is completed. A decision posted by the old build and still pending at the restart has a NULL incumbent and is refused once as `desk_decision_superseded` unless the sleeve runs nothing; the desk decides again on its next turn.
- **The desk's losing-streak alert survives a cut-off step.** The nightly step that graded a session's last desk choice reported the desk's record in the same call; a crash, a preemption or a failed webhook after the grade was written skipped the report for good, and the streak's only alert was lost. The report is now a step of its own (`desk_report`), kept in the new `desk_report` table only after the alert went out. Found by `DeskGrade.tla`. Upgrade: none beyond the schema 5 step above.
- **The controller no longer opens `research.sqlite` to read the desk mailbox.** Each mailbox read, once a minute and after every posted decision, opened the record on the controller thread, which re-ran the schema and wrote `user_version` with a 2 s busy timeout, so a busy record could stall a pass. The lane service now keeps one connection for the mailbox, and an empty mailbox costs one read. Release `perf-bench` (`controller_2774.agent`, which now includes the mailbox read on every pass, 3 runs): p50 `423`-`467 µs` to `66`-`74 µs`, p99 `552`-`1,055 µs` to `93`-`105 µs`; max `560`-`1,292 µs` to `415`-`467 µs`, the first pass, which opens the connection. Upgrade: none.
- **A lane job's ending survives a busy research record.** The lane coordinator cleared the worker's batch before it wrote the batch's ending to `research.sqlite`. When that write failed, for example with `SQLITE_BUSY`, the ending was dropped and the job stayed `running` for the rest of the session: queued-job expiry skipped it, and the `request` trigger, which waits while a request job is open, stopped firing. The coordinator now keeps each ending, with the `strategy_search_done` and `review_agenda` triggers it starts, until the store records it, and tries again on every pass. A `running` job that no worker holds and no kept ending names goes back to the queue with reason `lane_job_unheld`, and expires with an alert once past its deadline. Upgrade: none.
- **A trigger that cannot be journalled fires again.** The lane coordinator marked a once-a-session trigger (`pre_open`, the open and pre-close schedule, `seal`, `after_close`, `strategy_search`) spent before it wrote the trigger's `lane_job` row. When that write failed, for example on a busy `research.sqlite`, the trigger was lost for the session and only `research_store_unavailable` was logged. A trigger is now spent only after its row commits; the ones not written fire again on the next pass. Upgrade: none.
- **A failed review or after-close attempt runs again.** The once-a-session marker files `model/agent/review-claimed.json` and `model/agent/research-after-close.json` now name the lane job that claimed them. Before, a review attempt cut off by a crash, a timeout, a provider error or a parked quota left the marker behind, and the next attempt ended the job `done` without a review and without an alert; a restarted controller did the same to a retried after-close turn. An attempt now treats the marker as spent only when another job claimed it. Upgrade: none; a marker written by an earlier build counts as claimed by another job.
- **Two first openers of `research.sqlite` no longer race.** `Store::open` created the file only when it did not exist, so a second thread opening a new record at the same time failed with `research_store_io_failed`. It now treats a file another opener just created as present. Setting WAL mode does not wait on the busy timeout, so the second of two first openers could also fail with `research_store_unavailable`; it now waits up to 2 s for the first to set WAL, and an open of a record already in WAL mode no longer sets it again.
- **A confirmed finalist no longer freezes overnight bar research.** After a campaign confirmed its finalist, `backtest` with `stage: bars` unconditionally returned `research_finalist_frozen`, `selection_window` confirmations also sealed the campaign's own development window (`research_holdout_sealed`), and the coordinator kept running goal turns waiting for an unneeded `quote_replay` translation on daily swing finalists. `stage: bars` now refuses with `research_finalist_frozen` only while a holdout is still pending (`reserved` or `opened`), `holdout_overlaps` / `holdout_windows` / `campaign_holdout` seal only future unseen holdouts (`holdout_from > development_to`), a confirmed daily swing finalist registers in `swing-entries/` and continues bar trials up to `trial_cap` before finishing cleanly (clearing `promotion_blocker`), and a confirmed intraday finalist waiting on unseen quote tape tracks that wait independently in `promotion_blocker` and `research_funnel` while bar trials continue. Also synced the in-memory `campaign.trial_cap` after `set_trial_cap` so `goal_brief` reflects cap changes immediately, and split `autoresearch/coordinator.rs` into `coordinator.rs`, `coordinator/brief.rs`, `coordinator/status.rs` and `coordinator/turns.rs`.
- **A release no longer stops every daily-bar experiment.** A campaign froze the SHA-256 of the `nivra-analysis` binary when it started, and `backtest` with `stage: bars` refused every later submission with `archive_bars_runner_changed` once a release replaced that binary. Goal turns kept running and recorded findings, but no `experiment` row was written after the v0.29.0 install. The runner is now part of the manifest each submission freezes, like the bar snapshot: a new runner gives the campaign a new manifest, the bar scores of the old runner become unreproducible (`archive_bars_snapshot_changed`) and leave the cells, and research continues on the new runner. An experiment already reserved under the old runner still fails with `archive_bars_runner_changed`.
- **A swing registration error fails the confirmation.** When a kept confirmation could not register its daily-bar finalist into the `cash_swing` library, the error was only printed and the loop reported `holdout_passed`. The step now reports `swing_registration_failed`, waits on it, names it as the night's blocker and retries the registration on the next step.
- **The swing sleeve builds its opening plan.** The controller looked for a `status` key that the swing plan summary never had, so it never built a `cash_swing` rebalance plan and the sleeve's capital stayed idle. It now asks the book whether a plan is stored for the session (`swing::stored_plan`) and builds one when none is.
- **The swing sleeve row names its writer.** The Overview read a `cash_swing` strategy projection that the controller never filled, so the swing row always stood down with `no_strategy_run_here`. Its writer is now the accepted swing version whose rebalance plan is stored for the session; with no plan it stands down with `no_swing_plan_today`.
- **Overnight autoresearch budget clamp for non-goal turns.** `gated_turn` now clamps upfront call and USD reservations to the day's remaining allowance for every `TurnKind` (including `SkillReview`), instead of only `TurnKind::Goal`, preventing `day_usd_exhausted` stalls whenever `turn.usd == day.usd` after any prior spend.
- **Intraday losing-incumbent rotation.** When an incumbent is losing intraday, `SelectionPolicy::evaluate_switch` no longer rejects a strictly less-losing challenger on `challenger_stressed <= 0` when it clears margin + switch cost and beats the incumbent under stressed costs; `strategy_rotation` refreshes finished intraday comparisons every 30 minutes while losing instead of reusing the first morning snapshot all day.
- **Upstox half-hour REST read quota pacing.** Raised quiet held-position REST protection poll cadence from `1.0 s / 1.2 s lead` to `2.5 s / 1.8 s lead` and silent option-strike REST backfill while socket B is live from `5 s` to `15 s`, keeping combined market-hour REST reads well below the 1,800/30 min shared cap.
- **Unblock autoresearch `quote_replay` promotions.** `RecentArchiveWindow::after` now skips sessions already recorded in `replay_exposure`, campaign holdouts, or `strategy-library/holdouts.json` instead of permanently deadlocking a frozen `quote_draft` when its first post-freeze day is exposed by Desk or a morning research replay. When `autoresearch.paper_holdout` is `"selection_window"`, `quote_replay` falls back to `RecentArchiveWindow::resolve` on the latest 3 sealed sessions whenever its held-out third is still unseen (recording only that held-out slice in `replay_exposure` and `holdouts.json`), allowing paper promotions to enter 1-day `forward_shadow` without a multi-day deadlock. Added actionable `detail` on `quote_draft_frozen` and updated `goal_brief` post-confirmation instructions.
- **Accurate intraday sell fees in `archive_bars` (`minute_backtest`).** Same-day IST sells in `nivra-research/src/archive_bars/book.rs` now use the intraday equity `CostOrder` (intraday STT rate, no depository participant charge), matching live paper `execution/sells.rs` instead of overcharging ₹15.93 DP + delivery sell STT on intraday round trips.

- **No refusal churn from a deployed sleeve.** When a sleeve holds positions and has no free `max_positions` slot or less spendable cash than `min_order_rupees`, its capacity buy refusals (`sleeve_positions_full`, `sleeve_cash_insufficient`, `size_below_min_order`, `sizing_policy_exceeded`, `insufficient_cash`) are journaled once per strategy, instrument and code until room frees, and count as `strategy_health.capacity_refusals` instead of feeding the Desk `refusals` and `idle` triggers. Sells, exits and real refusals (`stale_position_mark`, `stale_quote`, risk) still journal and count on every call; an empty sleeve keeps all its refusals visible. Validation refusals now carry the action's side.
- **Lane choices survive unrelated planner edits.** `lane_select` controls now bind to a digest of `strategy_execution`, `exit_policy` and `risk` only, so editing `strategy_acceptance`, `autoresearch`, agent or research settings no longer drops an accepted options strategy back to its fallback.
- **Deterministic options rotation.** The host now rotates the options sleeve: an accepted options version that lost this session leaves for the first `options_fallback` intraday (`options_losing_fallback`), and a running fallback yields to the newest runnable accepted options version at a session boundary, outside the two-session cooldown (`selection_accepted_over_fallback`). Decisions are recorded in `strategy-rotation/selection/options.json`. Cash rotation is unchanged.
- **Pushed depth no longer waits for the universe rank.** The controller commits pushed held, shortlist and chain depth (after held protection) and observes the strategy at the start of each pass, again after the 2 s universe rank, and between the slow maintenance phases, so a frame that arrives during the rank is observed when the rank ends instead of on the next pass. The options strategy is now observed on the fast path even without a cash strategy.
- **The universe rank leaves the controller thread (Stage 1C).** Projecting and scoring all 2,774 universe names runs on a `universe-rank` worker thread. The controller sends it a scanner copy on the `tick_ms` cadence and keeps committing pushed depth and protecting positions meanwhile; one request slot means a newer request replaces one the worker has not started. The finished rank signals the controller, which updates the shortlist, the research tape and Full-socket demand on that pass. A rank for a book the controller has since left is dropped. The dashboard reuses the last rank's projection while a rank is in flight, instead of projecting the universe on the controller. Merging socket prices into the scanner (`observe_cache`) stays on the controller, which owns the scanner.

### Upgrade

- **Dashboard v3.** No config change. Install the release and restart the paper worker, then refresh the dashboard. The paper worker's first writable open of `research.sqlite` moves it to schema 5 (see the desk decision entry under Fixed); a read-only dashboard never upgrades it, so restart the paper worker before relying on the research pages. Nights recorded before the upgrade keep an unknown holdout-pass count; the night in progress counts from the upgrade. The dashboard worker creates `sleeve_day` and `slot_runner` in the session's `equity.sqlite` on its first sample. Sessions before the upgrade show daily results from their last sleeve checkpoint, and the session in progress at the upgrade measures its day from the first sample after the restart.

- **Strategy qualification and desk sleeve management.** Rebuild the pi agent with the updated desk prompts. In a copy of the paper config, remove `quiet_ms` and `regime_cooldown_ms` under `planner.agent.triggers.desk` and keep only `min_calls` and `failure_rate_pct` under its `strategy_health`. Set `losing_steps_bps` to your increasing loss levels (default `[100, 200]`). Unknown keys produce `config_invalid field=<name>`. Keep the old file as `paper.json.pre-desk-sleeves`, run `nivra planner config-check --config PAPER_CONFIG`, apply with `config-apply` and record the change in `.vm/`. Install and restart outside market hours before pre-open. The research store creates `scoreboard`, `qualification`, `desk_regime`, `desk_basis` and `desk_grade` on first open. If you ran an unreleased build whose `scoreboard` had a `conclusive` column, stop the controller, back up `research.sqlite` to `research.sqlite.pre-scoreboard` and run `sqlite3 research.sqlite 'DROP TABLE scoreboard; DROP TABLE qualification;'` before restarting. Replay and register cash strategies again for the changed replay adapter hash. Grading starts with decisions made on this build. Qualification defaults to one clean shadow session per sleeve. Until then, candidates stay off the desk menu, and cash and options use their configured fallbacks. Check the next morning with `nivra strategy --config PAPER_CONFIG list` or `strategy-library/qualification.json`. The scoreboard needs `planner.autoresearch.enabled`, plus `strategy_execution.enabled` and `research_tools.candidate_compute.strategy.enabled` for intraday cash, and `nifty_options.enabled` with archived option tape for options. See [configuration](packaging/rust/CONFIGURATION.md#strategy-qualification) to change qualification limits.

- **Durable lane jobs and the desk mailbox.** No config change is required: `research.sqlite` gains `lane_job` and `desk_decision`, and `paper.sqlite` gains `desk_applied`, on first open. Install the release and restart the controller outside market hours. Triggers that fired before the upgrade are not read back from `triggers.ndjson`, so a mid-session restart may fire the session's `open` or `pre_close` desk turn once more. To change how long the background pi process stays up when idle, set `planner.agent.background_idle_ms` (default `600000`) in a new `paper.json`, keep the old file as `paper.json.pre-lane-jobs`, run `nivra planner config-check --config PAPER_CONFIG`, apply with `config-apply` and record the change in `.vm/`. Check `/api/v1/summary`: `agent.workers.desk` and `agent.workers.background` report each worker, and lost jobs appear as `lane_job_lost` in the session's `diagnostics.ndjson`.
- **Stage 1B needs a fresh paper book.** Stop the controller (`nivra stop --config PAPER_CONFIG --confirm-paper-review`, then `systemctl --user stop nivra-paper.service`). Rewrite `paper.json`: move the planner file's contents under `"planner"`, delete `planner_config` and `capital`, and replace `sleeves` with the three-sleeve shape in `packaging/rust/paper-current.example.json` (move each old sleeve's sizing keys under `sizing`, rename `cash` to `cash_intraday`, set `loss_bps` and `drawdown_bps`, and add `cash_swing` with `"capital": "0"`). Delete `sleeve_loss_bps` from `planner.risk`. Keep the old file as `paper.json.pre-stage-1b` and record the change in `.vm/`. Check with `nivra planner config-check --config PAPER_CONFIG`. Books, carry-over files and `sleeve_writer` tables written before this change do not load (positions and fills now carry `sleeve` and `product`); move the current session directory aside and start a fresh book with `nivra setup … --confirm-fresh-paper`, then `config-apply`. Host selection records under `strategy-rotation/selection/cash.json` are not read any more; the cash intraday sleeve starts from its default until the next selection writes `cash_intraday.json`.
- **Research funnel and night plan.** `research.sqlite` migrates in place from v3 to v4 on first open (narrowing `campaign_holdout` to future unseen holdouts `holdout_from > development_to`) and gains `research_funnel`; no manual migration step. Every `bars` score of a campaign started before this release is retired as `archive_bars_snapshot_changed` on its first `backtest`, because the runner changed; the trial count is kept. To turn on the plan step, add `"plan": {"model": {"provider": "openai-codex", "id": "gpt-6.2-astra", "thinking": "high"}, "max_calls": 3}` under `planner.autoresearch` in a new `paper.json`, keep the old file as `paper.json.pre-night-plan`, run `nivra planner config-check --config PAPER_CONFIG`, apply with `config-apply` and record the change in `.vm/`. The planner's provider must be signed in for the pi agent. Check `nivra research-loop status`: `plan_model` names the model and `funnel.tonight.plan_state` reads `written` after the night's first step.
- **Equity checkpoint file.** No config change. A restart of this release starts the session's equity curve from `equity.sqlite`, so the points recorded in the old `equity_point` table before the upgrade are not shown for that session; the next session is complete. The old table stays in `paper.sqlite` unused.
- **Scanner checkpoint file.** No config change. The first start of this release does not read the old `scanner` table, so a mid-session restart screens every name again until the feed and the metadata poll refill the scanner (about a minute); stop and start outside market hours to avoid that. The old table stays in `paper.sqlite` unused.
- Stage 1C needs no config or book change. Install the release and restart the controller; `controller_latency` fills from the first pass and the book's `latency` table from the first minute.
- **Stage 2 options slot cutover.** Because `SessionSlot` is now part of options acceptance identity, pre-slot v1 options entries under `strategy-library/options-entries/` are no longer selectable; each options slot runs its configured `options_fallback` until overnight `option_backtest` populates accepted strategies for `open`, `midday` and `afternoon`. Existing `cash_swing` daily strategies should be re-qualified under the new 80% sale-credit, sells-first archive rules at configured `cash_swing.capital`. Optionally add `sleeves.options.slot_schedule` to `paper.json` (defaults to the NSE 3-slot schedule).
- **Stage 3 `cash_swing` activation.** Set `sleeves.cash_swing.capital` (e.g., `"150000"`) and optional `sale_credit_bps` (`8000`), `max_shortfall_bps` (`150`), `open_from_minute` (`555`) and `open_until_minute` (`585`) in `paper.json`, verify with `nivra planner config-check`, and apply with `config-apply`. Existing books gain the new `book_corporate_meta`, `swing_rebalance_plans` and `swing_rebalance_orders` tables automatically on open.
- Lane choices recorded under the old whole-planner digest no longer match. After installing, each sleeve runs its default (cash: the newest eligible accepted version; options: the first `options_fallback`) until the next Desk `strategy_select` or, for options, the next session-boundary host rotation. No config change is needed.

## 0.29.0 — 2026-12-08

### Fixed

- **Workspace crate split and vertical E2E test consolidation (Phase 6).**
  Reshaped the Rust workspace into 8 layered crates: renamed `nivra-sandbox`
  to `nivra-luau` (owning the Luau VM, static AST check, and worker runners),
  extracted `nivra-web` (HTTP/SSE dashboard server, v1 projections, redaction,
  and embedded React `v2` bundle) and `nivra-engine` (paper controller, market
  feeds, strategy execution, sleeve rotation, pi lanes, autoresearch, and
  rollover) out of `nivra-cli`, left `nivra-cli` as a thin CLI + preflight +
  updater binary, and switched `nivra-tools live-sim` to run
  `nivra_engine::runtime::live_sim` directly in-process (removing the hidden
  `nivra live-sim` subcommand). Consolidated fragmented runtime/web unit tests
  outside `nivra-core` and `nivra-luau` into vertical E2E suites
  (`nivra-engine/src/runtime/e2e_tests/` and `nivra-web/src/web/e2e_tests.rs`),
  removing ~36.7k LOC of mocked test scaffolding and tightening the test budget
  from `588` to `222`. Upgrade: rebuild the `nivra` binary (`nivra-cli`) and
  ensure dashboard builds target `rust/nivra-web/src/web/v2`.
- **Storage, lock, and dashboard label consolidation (Phase 5).** Inter-lane
  research requests (`lane_messages` and `lane_message_events`) now live in
  `<sessions_root>/research/research.sqlite` instead of a separate
  `model/agent/requests.sqlite` file; `strategy-library/` consolidates
  `controls.lock`, `registration.lock`, and `holdouts.lock` into one
  `library.lock` (also guarding options registration); the dashboard adds
  plain-language labels for `strategy_execution_active`,
  `strategy_execution_off`, and `no_strategy_run_here`; and the Rust test
  budget ceiling is tightened from `653` to `588`. No upgrade step; old
  `model/agent/requests.sqlite` and `strategy-library/{controls,registration,holdouts}.lock`
  files are ignored.
- **A quote-tape backtest reads its archive window once.** The in-sample run,
  the held-out run and the parent comparator share one pass over the tape
  instead of two. An archive tape past `max_tape_bytes` measures on the
  connection that resolved the window, counts events past the bound without
  building them, and hands that connection to the replay. Acceptance grades
  the report tree the stored bytes were encoded from instead of reading the
  file back, and autoresearch files the bytes the replay returns. The quote
  `backtest` answer now carries the report's `qualification` block. No upgrade
  step.
- **Losing cash strategies can now rotate intraday on a one-day archive
  comparison, and `ChoiceWatch` watches `options-entries/`.** Selection policy
  v2 lowers `min_common_dates` from 2 to 1 (matching archived live comparisons),
  reads `net_with_open_marks` and refuses legs with strategy failures, permits
  intraday rotation when the incumbent is losing on the book, re-checks waiting
  comparisons mid-session, and starts `ChoiceWatch` whenever either cash or
  options execution is active.
- **Daily autoresearch finalists are unblocked through holdout and quote-replay
  translation, and bar/option backtests are faster.** Daily-bar finalists skip
  minute-bar parity on `quote_replay`, get 3 translation trials past
  `trial_cap`, and compare against cash when their bar parent has no quote
  translation yet; `selection_window` holdouts on pinned `research_history`
  releases retry cleanly after a restart; hitting `target_incumbents` runs
  confirmation/translation before `goal_achieved`; Goal-mode daily bar jobs run
  in-process under the compute slot without `jobs.sqlite`/`systemd-run`
  overhead, reuse frozen release snapshots, and cache experiment Sharpe in
  `research.sqlite`; `option_backtest` shares one repeatable-read Postgres
  transaction per run and takes the compute slot.
- **Controller hot-loop writes, portfolio parsing, and REST lookups are
  throttled and indexed.** `checkpoint_scanner` writes at most every 30 s plus
  shutdown, mark-only pushed ticks update in memory without an `IMMEDIATE`
  transaction or full `Portfolio::reconcile()` (checkpointing at least every
  15 s), `book_binding` is hashed once per dated book, `summary.rs` reads
  precomputed equity and stale marks instead of deserializing `Portfolio` three
  times per encode, `view.rs` reuses `rank()`'s discovery projection, and REST
  quote matching uses a `HashMap`.
- **The controller builds the dashboard summary at most once a second.** A
  pass within a second of the last summary skips building it unless the
  status line, the book's flags, fills or positions, read or archive health,
  or the lanes' state changed. The controller no longer copies the whole
  view for the summary publisher; the publisher thread reads the shared view
  itself.
- **A mid-session restart no longer fires every trigger again.** The pi
  lanes rebuild the trigger engine from the session's `triggers.ndjson`:
  once-a-session triggers stay spent, `regime_changed` and per-reason
  `strategy_health` cooldowns run from the original firing, and a trigger
  that fired but never reached a turn is queued again. An unreadable journal
  writes `trigger_restore_failed` to `diagnostics.ndjson` and starts fresh.
- **The controller pass stops re-reading unchanged files.** Lane spend
  (`usage.json`), strategy supervision (the strategy library's controls and
  entries), the research-loop status (`research.sqlite`), the dashboard's
  research library (`experiment-trials.sqlite`) and the alert transport
  status (`delivery.sqlite`) are read again only after the file's inode,
  length or modification time changes. The alert transport status also
  refreshes once a minute, so its one-hour retained window can lag by up to
  a minute. Host cash rotation parses only the comparison job records
  written since its last read.
- **A failed or missing comparison no longer pins a losing cash strategy.**
  When no usable comparison speaks to the running cash strategy (none ran,
  the replay jobs were refused or unreadable, or the finished one covers
  another incumbent, policy or session), `strategy_select` may still switch to
  any configured `fallback:<name>` or stand down, and host loss rotation moves
  a losing accepted strategy to the first configured fallback. Both record
  `comparison_unavailable_fallback`. Accepted-to-accepted switches still need
  a completed comparison, and a comparison in flight still holds every switch.
- **Long `strategy_select` and `skill_verdict` reasons are clipped, not
  refused.** The tool schemas accept reasons up to 2,000 characters so pi's
  validator forwards them, and the host records at most 400 characters,
  ending a clipped reason with `…[clipped]`. Reasons that carry a secret are
  still refused.
- **A failed options, depth or scanner read no longer stops cash trading.**
  The controller keeps each read lane's last failure. Only a held or plan
  read failure gates new cash decisions; a side lane that cannot reach the
  broker no longer blocks the planner or marks the book
  `read_unavailable_no_financial_action`. `/api/v1/summary` adds
  `read_failures` by lane, and `read_failure_reason` now names only the
  gating failure. `health_transition` diagnostics are written once a change
  holds for two passes or five seconds and no longer track the feed mode.
- **Controller stalls are diagnosable and the strategy worker no longer waits
  on model turns.** A controller pass phase (or a whole pass) slower than
  10 s writes one `pass_slow` diagnostic with `phase` and `ms`. The desk
  lanes lock the feature store only while they capture a turn's evidence
  snapshot instead of for the whole agent tick. `nivra-paper.service` drops
  `MemoryHigh=1G`, whose reclaim throttling stalled the watchdog heartbeat;
  `MemoryMax=1280M` still bounds the unit. Upgrade: copy
  `packaging/rust/nivra-paper.service` to `~/.config/systemd/user/`, run
  `systemctl --user daemon-reload`, remove any drop-in that sets
  `MemoryHigh`, and restart `nivra-paper.service`.
- **Desk and review `read` resolve skill paths in one place.** Rust's
  `workspace_read` accepts absolute paths that canonicalize inside the
  workspace or the shipped `agent/skills` beside the agent entry, and a miss
  returns `readable_roots` and the nearest directory's entries. The agent's
  TypeScript skill-path shim (`resolveSkillRead`) is gone, and the post-seal
  task reads `strategy-review` only when a strategy was accepted that session.
  Upgrade: rebuild the agent (`npm ci --prefix agent && npm run build --prefix
  agent`) with the new binary.
- **A mid-session restart keeps the day's intraday bars.** When the
  controller starts after the session open, it rebuilds the index spot bars
  from archived option-poll spots and the cash bars from archived REST and
  pushed last-trade prices, each at its original receipt time, so
  `spot_bars_from` stays at the open and opening-range strategies can still
  trade. Minutes the archive lacks stay without a bar, and an archive that
  cannot answer leaves the bars starting at the restart. Each restore writes
  an `intraday_restore` diagnostic.
- **Paper-fast holdout confirmations stay labelled, and a parked campaign
  says why.** Holdout confirmation reports carry `confirmation_mode`
  (`selection_window` or `future_months`). `/api/v1/summary`'s
  `research_loop` adds `promotion_blocker` (`qualification`, `holdout` or
  `quote_replay`) while a campaign's bar incumbents wait on that step.

- **Dashboard Research lane conversation shows autonomous research turns.**
  `GET /api/v1/agent/transcript` now reads both book-scoped Pi sessions under
  `model/agent/pi/<lane>/` and autonomous research-loop sessions under
  `<sessions_root>/research/pi/<lane>/<day>/`, so Research and Review lane
  conversations render in the dashboard reader instead of reporting empty.
- **Research turns can invoke `nivra strategy-check` under systemd.** Spawning
  the Pi agent prepends the running `nivra` binary's directory to `PATH` (and
  packaged systemd units include `%h/nivra-current` on `PATH`), so research
  shell commands no longer fail with `nivra: command not found`.
- **Ten-year `archive_bars` reports fit within the worker result limit.**
  Raised the `AnalysisResult` ceiling from 32 observations / 48 KB–64 KB to
  1,024 observations / 1 MiB (`OUTPUT_LIMIT: 1_000_000`,
  `MAX_RESULT_BYTES: 1_048_576`) so 10–20 year `nse_daily` reports (whose
  `daily_equity`, `daily_net_pnl` and `bar_snapshot.dates` total ~200–450 KB)
  no longer fail with `archive_bars_report_limit`. `nivra-analysis` now prints
  the failure code when a worker run fails.
- **Autoresearch bar experiments no longer stop after four jobs.** Each bar
  experiment now scopes its queue `parent_turn_id` to its campaign and
  experiment ID instead of sharing the literal `"autoresearch"` review ID,
  preventing the per-review 4-job queue cap from refusing the fifth bar job
  with `research_task_enqueue_refused`.

### Added

- **Optional paper-mode selection-window holdout confirmation (`autoresearch.paper_holdout`).**
  Set `autoresearch.paper_holdout` to `"selection_window"` in the planner config
  to confirm a campaign finalist immediately on its already-reserved
  `selection_months` out-of-sample window instead of waiting two future calendar
  months (`"future_months"`, default), allowing bar winners to translate to
  `quote_replay` and enter paper shadow without a two-month calendar wait. Also
  preserves the `confirmed_finalist` translation instruction in `autoresearch_goal`
  mode so goal-driven runs hand off confirmed finalists to `quote_replay`.

- **Tavily search provider in `web_tools` (`provider: "tavily"`).** Adds
  SSRF-checked, Bearer-authenticated `POST` search against the configured
  Tavily endpoint (key read from `api_key_file`, never logged or exposed in
  config) so Desk and autonomous research turns can use `search` and `fetch`.
- **Options backtest diagnostics, acceptance, and Desk library selection.**
  `option_backtest` now reports per-year `yearly` metrics and `worst_drawdown`
  episodes (`peak_session`, `trough_session`, `drawdown_bps`), evaluates
  dual-spread acceptance (`option_backtest_accepted`), registers passing Nifty
  options strategies in `strategy-library/options-entries/`, and allows Desk's
  `strategy_select(sleeve: "options", ...)` and the live options executor to
  run accepted options strategies alongside fallbacks.
- **Intraday 1-minute equity backtest (`minute_backtest`) and daily bar
  diagnostics.** Added `yearly` and `worst_drawdown` diagnostics to inline
  `archive_bars` verdicts, added a bounded `minute_backtest` research tool over
  `public.minute_bars` (`top_liquid` equities, up to 90 calendar days), and
  updated `agent/skills/autoresearch/SKILL.md` for 3-track (10y daily equity,
  5y Nifty options, 1m intraday equity) Tavily-assisted hill-climbing.
- **Nifty options backtesting (`option_backtest`) and unlimited hill-climb in
  autonomous research.** Added `option_backtest` as a research-lane and
  `autoresearch_goal` tool so the autonomous research agent can test and
  hill-climb `strategy_actions_luau_v1` Nifty options strategies over
  `nifty_options_minute` and `nifty_options_minute_2017` alongside 10-year
  `nse_daily` equity strategies (and wired `search`/`fetch` into goal turns
  when `web_tools` is enabled). Setting `autoresearch.goal.target_incumbents`
  to `0` disables early `goal_achieved` stops so overnight hill-climb sessions
  run until trials, daily budget, or the overnight window end.
- **Archive universe fallback for `nivra history-download --top-liquid`.** When
  a fresh future session directory has no `wide-universe.json` yet,
  `nivra history-download --top-liquid <N>` falls back to ranking `NSE_EQ|`
  keys already stored in `public.instruments` by recent `daily_bars` turnover.
- **Continuous goal-driven hill-climb mode (`autoresearch.goal`).** Setting
  `autoresearch.goal` (`objective` and `target_incumbents`) switches the
  autonomous research loop from single-experiment micro-turns to a continuous
  goal session (`autoresearch_goal`) that runs `stage: "bars"` backtests inline
  and returns scored verdicts directly to the agent, letting it hill-climb
  across multiple strategies until `target_incumbents` are kept or the
  campaign/window ends. Raised `turn.timeout_ms` and lane `turn_timeout_ms`
  ceilings to `18_000_000` (5 hours), `max_tool_calls` to `2_000`, and
  `turn.calls` to `10_000`.
- **Local live-bot simulation & latency benchmark (`nivra-tools live-sim`).**
  Runs a reproducible, offline, paper-only end-to-end simulation at 540 ticks/s
  (2,000 LTPC equities, 20 Full-depth shortlist equities, Nifty spot, and
  10 Full-depth Nifty option contracts) through `market_feed::Cache`,
  `Observation` encoding, persistent hardened `nivra strategy-worker` processes
  (`vwap_trend.luau`, `nifty_option_orb_vwap.luau`), and WAL+FULL SQLite paper
  book commits, reporting p50/p95/p99/max tick-to-order, strategy IPC, SQLite
  commit, and feed snapshot latencies, CPU %, peak RSS, and error/fill counts.
  See [local live-bot simulation](docs/TESTING.md#local-live-bot-simulation-nivra-tools-live-sim).
- **Verified recorded-quote backups and post-close archive maintenance (#105).**
  `nivra archive backup-quotes --config PAPER_JSON --out DIR [--session YYYY-MM-DD]`
  exports completed sessions (`quote_obs`, `feed_obs`, `option_evidence`, and
  referenced `receipts`) into zstd-compressed NDJSON bundles with a
  `manifest.json` carrying compressed/uncompressed SHA-256 digests, sizes, and
  row counts; `--verify DIR` validates an existing bundle offline.
  `nivra archive maintenance --require-verified-backup DIR` verifies the bundle
  and refuses fail-closed (`archive_backup_manifest_missing`,
  `archive_backup_hash_mismatch`, `archive_backup_session_uncovered`) before
  dropping any recorded-quote chunks or receipts. Added bounded systemd user
  units [`nivra-archive-maintenance.service`](packaging/rust/nivra-archive-maintenance.service)
  and [`nivra-archive-maintenance.timer`](packaging/rust/nivra-archive-maintenance.timer)
  (daily post-close at 11:30 UTC / 17:00 IST).
- **Low-free-disk-space health check and alert (#105).** The controller probes
  the data filesystem via `statvfs`, publishes `operational_health.disk_space`
  on `/api/v1/health` and `/api/v1/summary`, surfaces a `low_disk_space`
  dashboard warning, and emits one `low_disk_space` webhook alert per
  contiguous low-space episode when free space drops below
  `alert_low_disk_free_percent` (default `10`, range `1..=50`) or
  `alert_low_disk_free_mb` (default `2048`, range `64..=1048576`).
- **Research history releases.** The `research_history` schema
  ([`research_history_schema.sql`](packaging/research/research_history_schema.sql))
  holds outside market data as whole, checked releases, loaded by
  [`load_release.py`](packaging/research/load_release.py). The read-only
  `nivra_store::market_archive::research_history` module resolves a release
  by dataset name or manifest SHA-256, streams restated daily bars with the
  archive's snapshot identity, and reads usable option sessions. See
  [research history releases](docs/MARKET_DATA.md#research-history-releases).
- **Configurable research campaigns on research history.**
  `autoresearch.campaign.development_months` (default 11) and
  `selection_months` (default 3) set the campaign window and its three scored
  folds, and `campaign.research_history` runs the loop on a daily research
  history release, such as ten years of `nse_daily`. The campaign freezes the
  release's manifest SHA-256, and bar jobs, snapshots and confirmation read
  only that release. `nivra archive init-research-history` applies the
  research history schema. See
  [configuration](packaging/rust/CONFIGURATION.md) and
  [use a release in research](docs/MARKET_DATA.md#use-a-release-in-research).
- **Recorded spread models for candle backtests (#103).**
  `nivra_core::spread::SpreadModel` estimates versioned median bid/ask spreads
  from recorded two-sided quotes (by instrument/liquidity tier and IST time of
  day for cash equities, and by premium band, strike offset from ATM and DTE
  for options, dropping zero/crossed quotes and carrying a small-sample /
  volatile-day caveat). `nivra archive measure-spreads --config PAPER_JSON
  --output FILE.json` builds the model read-only from `public.quote_obs`,
  `public.feed_obs` and `public.option_evidence`. `nivra option-backtest
  --spread-model FILE.json` and `nivra_research::archive_bars` apply it at `1x`
  normal and `2x` adverse size while recording `spread_model_version`,
  `spread_model_sessions` and `spread_model_caveat` in reports, and preserve
  flat slippage when absent. See
  [measure recorded spreads](docs/MARKET_DATA.md#measure-recorded-spreads).
- `nivra option-backtest` runs a `strategy_actions_luau_v1` options strategy
  over the option minute bars of a research history release, with the
  session's own lot size, the options sleeve's capital, sizing and NSE_FO
  costs, next-bar-open fills plus a spread, and stop-first exits. Each report
  is `research_only`, pins the release, and gives normal-spread and
  double-spread results with affordability and price-limit rejection counts.
  See [backtest an option strategy on minute history](docs/RESEARCH.md#backtest-an-option-strategy-on-minute-history).
- `nivra strategy-check --source FILE.luau` compiles an action, bar or ranker
  script in its sandbox, runs it on a synthetic market and prints JSON: what it
  did, or the code, message and `file:line` of what it broke. See
  [check a strategy](docs/RESEARCH.md#check-a-strategy).
- `nivra archive import-nse-actions --config PAPER_JSON FILE.csv
  [--securities SECURITIES.csv] [--dry-run]` records NSE's dated splits,
  bonuses and consolidations from its corporate-action CSV. `nivra archive
  check-scales --config PAPER_JSON` reports every daily bar whose price scale
  jumps with no recorded action, and exits with `archive_daily_scale_breaks`
  when it finds one. See [corporate actions](docs/MARKET_DATA.md#corporate-actions).

### Changed

- **Autoresearch runs one unified Goal-mode loop with in-process `archive_bars`.**
  The legacy three-step Classic Proposal/Drive/Interpretation loop
  (`TurnKind::Proposal`, `TurnKind::Interpretation`, `awaiting_interpretation`)
  and `autoresearch`'s `jobs.sqlite` / `QueueJobs` / `archive-bar-inputs/`
  queue indirection are removed. Every autoresearch turn now runs as
  `TurnKind::Goal` (defaulting to a continuous objective with
  `target_incumbents: 0` when `autoresearch.goal` is omitted), evaluating both
  `bars` and `quote_replay` submissions inline under the shared compute slot
  and settling any interrupted attempt cleanly on restart. No upgrade step;
  any leftover `research/jobs.sqlite` or `research/archive-bar-inputs/` on an
  existing host is ignored and may be deleted.
- **The host owns the cash rotation and its comparisons.** One deterministic
  rule decides every cash switch from the book's results, the library's
  runnable versions and fallbacks, and the latest comparison the host queued
  this session. The host queues that comparison itself on a `losing` trigger
  and at the boundary after the close, once per session and incumbent, and
  journals `comparison_queued`. The desk lane's cash `strategy_select` is now
  advice the host ratifies through the same rule after the turn: the tool no
  longer refuses a switch mid-turn, a switch the rule does not back fails the
  turn with `agent_strategy_select_comparison_held: <reason>`, and the desk
  brief carries the latest selection record as `strategies.host_selection`.
  A boundary review that waits on its comparison no longer advances
  `next_review`.
- **Archive replays read the archive once.** The pass that measures an
  archive window keeps its decoded events while they fit the tape's
  `max_tape_bytes` (default 32 MiB, about 40,000 two-name receipts), and every
  replay of that tape, its holdout and parent passes included, reads them
  instead of streaming the archive again. A larger window streams as before.
  Receipt and observation counts, refusal codes, manifests and report bytes
  are unchanged. On a 30,000-receipt, five-session tape the replay pass fell
  from 135 ms to 4 ms, and setup plus one replay from 324 ms to 203 ms.
- **Pushed archive rows render outside the feed cache lock.** Socket B
  renders the archive row of each held, shortlist and tape key before it takes
  the cache lock, which now only picks the accepted rows and wraps them, still
  in the same critical section that queues their depth. Envelope bytes are
  unchanged. With 60-key Full frames, the book writer's lock wait fell from
  p50 7 µs and p99 89 µs to p50 0.1 µs and p99 26 µs.
- **Quiet option strikes read on their own REST lane.** The Nifty chain's
  REST read for strikes socket B has not touched runs on an `option-quotes`
  reader, as held protection does, so it no longer waits behind scanner, plan
  or depth batches. Each read still reserves the shared read journal.
- **A healthy socket that drops reconnects promptly.** A connection that
  stayed up for `reconnect_max_ms` restarts the backoff at
  `reconnect_initial_ms`, even if none of its keys ticked, and a token
  rotation no longer doubles the backoff.
- **Archive spool staging, live ranking and dashboard encoding no longer block
  the controller.** Each drained slice of pushed Full receipts is staged in the
  session's `archive-spool.sqlite` in one durable transaction, in receipt
  order, still before the book can act on any of them; a receipt past the
  64 MiB bound is refused alone and counted in `archive_push_gap`. The spool
  now runs `journal_mode=WAL` with `synchronous=FULL` (one log flush per
  commit, log cut back to 4 MiB after each checkpoint). A non-default live
  ranker scores on its own thread once per `evaluate_ms`; the last admitted
  ranking for the same version and universe stays in force meanwhile, and a
  score for a selection or universe no longer in force is discarded. The
  dashboard summary is redacted, hashed and gzipped on one coalescing
  publisher thread (newest view wins) instead of the controller thread.
  `nivra-tools live-sim` now stages every pushed receipt in a real spool and
  reports `quote_age_at_apply`, `archive_stage` and `dashboard_publish`; run it
  with `TMPDIR` on a real disk. On a btrfs NVMe disk at 540 ticks/s,
  tick-to-order p50 fell from 24.1 ms to 12.0 ms and archive staging p50 from
  17.5 ms to 5.4 ms (median of 5 alternating runs per side).
- **Lower live tick-to-order tail latency and controller CPU.** No-action
  strategy call timing telemetry (`strategy_call_timing` /
  `option_strategy_call_timing`) is buffered in memory and flushed in a single
  transaction with the next action commit, failure, retirement, or 128-call
  batch instead of running two synchronous autocommit disk syncs per no-op
  call, while `status()` merges buffered and persisted samples with unchanged
  durability (`PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL`) on every
  book fill and state transition. `market_feed::Worker::snapshot` captures
  compact health counters via a single linear merge-join over sorted socket
  keys and builds health JSON and Full-depth point merges after releasing
  `Cache`'s mutex; `observe_point` updates `Scanner` samples in one lookup
  without cloning `MarketFields`, and `observe_feature` / `options::chain`
  convert `Amount` directly to `f64` and paise without string round-trips.
  `nivra-sandbox` writes non-blocking frames before polling `POLLOUT`,
  pre-reserves action observation buffers, and writes worker replies directly
  to stdout fd 1 without `LineWriter` byte scanning. The strategy runner
  digest changes.
- **Faster option backtests.** `nivra option-backtest` runs the normal and
  doubled spreads on two threads over the same sessions and reads the next
  session while they run. It prices each near strike's lot once per ask
  instead of every minute. `nifty_option_orb_vwap` and
  `nifty_option_momentum_pullback` no longer copy every spot bar of the
  session into new tables on each call: they check every bar in one pass and
  mirror only what their rule reads. Decisions are unchanged: the shipped
  options backtest over the loaded 2017 and 2024 releases gives byte-identical
  reports in about a quarter of the time. Both strategies' source digests
  change, so step 9 of the upgrade covers them too.
- **Action strategies reuse their observation tables.** `ActionVm` builds the
  `obs` tables once per VM and overwrites them on each call. A call writes only
  the spot bars after those the last call showed, and skips `instruments` when
  they are unchanged. A session of 375 one-minute observations builds 375 spot
  bar tables instead of about 70,000. The shipped options backtest over the
  loaded 2017 and 2024 releases runs about three times faster with
  byte-identical reports. The tables stay read-only, but a table kept from an
  earlier call now shows the latest observation, so copy what a script keeps
  with `table.clone`. The strategy runner digest changes.
- **Faster decade bar backtests (#100).** A ten-year `nse_daily` run of
  `cross_sectional_momentum` drops from about 19 s to 13 s and `rsi2_reversion`
  from about 35 s to 24 s, with byte-identical reports. Bar reads stream the
  window as binary `COPY` instead of fetching a cursor, hash each batch in one
  update and skip per-bar work an unfiltered read never uses. The bar worker
  copies each batch into the script's columns with one trusted Luau call per
  column instead of a protected call per value, and the Luau tick meter is a
  plain single-threaded cell. Tick limits, wall limits and snapshot hashes
  are unchanged.
- **Raised strategy replay receipt and observation bounds for pushed depth (#106).**
  `candidate_compute.strategy.max_quote_events` now defaults to `500000` (ceiling
  `5000000`, previously ceiling `1000000` with no default) and
  `max_observations` now defaults to `2500000` (ceiling `25000000`, previously
  `5000000`), and `action-bench` uses the raised streaming ceilings instead of
  the legacy `10000` / `100000` REST-era caps that refused 32k-receipt
  pushed-depth sessions.
- A daily candle download whose bars sit on another price scale than the
  archived bar next to them is refused with `archive_candle_scale_conflict`
  instead of being joined as a false one-day crash (#108). Preparation reports
  it as `archive_candle_scale_conflicts:N`. To upgrade, update Nivra, run
  `nivra archive check-scales --config PAPER_JSON` on the paper host, and
  import NSE's splits and bonuses with `nivra archive import-nse-actions`.
  Breaks it still reports need the owner's decision.
- **All strategies and rankers are embedded Luau (breaking ABI change).**
  `archive_bars_luau_v1`, `strategy_actions_luau_v1` and `ranker_luau_v1`
  replace the Python bar, action and ranker contracts. Python strategies and
  rankers no longer run.
- **Action strategies (`strategy_actions_luau_v1`).** Prices are whole paise,
  times are epoch milliseconds, and a field name that does not exist is an error
  with its line. See [the contract](docs/RESEARCH.md#action-strategies). All ten
  shipped action strategies and fallbacks run as Luau with the same parameters.
  Live and shadow strategies run in `nivra strategy-worker`, a child process
  with no files, network, environment or children, over binary frames; replays
  run the same VM in-process.
- **Deterministic Luau review replaces LLM `strategy_review`.** Action
  strategies are checked by `luau_static_check` (compiling in the sandboxed VM,
  verifying `on_observation`, and running a bounded smoke call) rather than a
  model review turn. The `strategy_review` planner config block is removed.
- **Bar strategies (`archive_bars_luau_v1`).** A script defines
  `on_bars(at_ms, split, bars, execution, params, state)`, reads column arrays
  and the trusted book, and returns `{ id, units }` targets. See
  [the contract](docs/RESEARCH.md#backtest-years-of-archived-bars). Bar jobs run
  in `nivra bar-worker` without Bubblewrap or Python. Failure codes report the
  exact failure (such as `archive_bars_strategy_runtime_error` or
  `archive_bars_strategy_output_invalid`). `nivra-tools bar-bench` runs
  `<name>.luau` strategies and reports strategy time and peak memory.
- **Rankers (`ranker_luau_v1`).** Workspace (`scratch/<name>.luau`) and live
  library rankers define `score(snapshot)` and run in `nivra ranker-worker`
  (hardened Luau child process, no files, network, environment or children).
- The summary API reports `strategy_execution.script_error` in place of
  `stderr_tail`, and adds `last_call_us`. A replay report's
  `first_strategy_failures` carry the script's error and line. The report's
  `worker` block holds only `call_deadline_ms` and `runner_sha256`.
  `strategy_output_non_finite`, `strategy_output_schema` and
  `strategy_output_limit` are now `strategy_output_invalid`.

### Removed

- The dead legacy `redecision` / `planner_plan` model-led execution path
  (`redecision.rs`, `wide/projection.rs`, `planner_plan` polling,
  `planner_action` / `planner_refusal` / `authority_refusal` recording, and the
  `model_plan_ready` / `model_plan_unavailable_no_trades` entry statuses).
  `/api/v1/summary` now reports `strategy_execution_active` or
  `strategy_execution_off` for `entry_status` (and `no_strategy_run_here` when a
  funded sleeve has no active strategy run). Existing `paper.sqlite` books
  with old `planner_*` tables continue to open cleanly without migration.
- The desk tools `strategy_compare` and `strategy_comparison`, the
  `agent_strategy_select_comparison_pending` refusal and the
  `comparison_override` field of `strategy_select`. The per-session hold file
  `<sessions_root>/strategy-rotation/<session>.json` is no longer written or
  read; the selection record carries the reason instead. A desk lane's own
  `backtest` replays no longer hold a cash switch.
- Legacy Python strategy files (`strategies/*.py`, `strategies/check_actions.py`,
  `rust/nivra-research/src/strategy_python.py`), the `bwrap` Python scorer
  launcher in `nivra-sandbox`, and the `research_env` Python virtualenv builder
  (`nivra research-env build|verify`, `packaging/research/requirements.txt`).
- Legacy compatibility shims and dead helpers: `Proposal.scorer` Python/Wasm
  source fields in `strategy_results`, `HistoryInput::Legacy` (`daily_research::Dataset`)
  in `nivra-analysis`, the `deterministic_momentum_v1` rollover rewrite shim,
  `PlannerConfig.max_handoff_instruments` (use `tools.max_instrument_keys` in
  planner configs), the one-time `scripts/`+`params/` workspace migration,
  book `scripts/` import in autoresearch, non-`harness-` legacy audit directory
  matching in retention, and unused futures policy helpers (`SharedWallet`,
  `controller_stance`, `build_continuous_series`). To upgrade, move any
  `max_handoff_instruments` setting in planner config to
  `tools.max_instrument_keys` and ensure paper configs no longer name
  `deterministic_momentum_v1`.
- Removed planner/workspace/sandbox config keys: `research_env`,
  `strategy_review`, `python_path`, `bwrap_path`, `env_dir`, and `env_sha256`.
- Removed retired dashboard config keys (`dashboard.model_feed_unavailable_grace_ms`,
  `dashboard.static_max_age_s`, `dashboard.history_list_cache`), the unused
  `nivra-research-worker` binary and `rig-core` dependency, and the obsolete
  `nivra-tools migration-audit` subcommand. Before upgrading, remove any of the
  three retired keys from the host paper config and check it with
  `nivra planner config-check`.
- The Tier-1 declarative strategy lab and the pre-Luau ranker shadow: the
  `nivra strategy-lab` lab subcommands (`init`, `export-features`, `replay`,
  `replay-actions`, `qualify`, `approve`, `default-spec` and the rest;
  `strategy-lab replay-strategy` stays), the strategy results database,
  `nivra planner register-ranker`, the hidden `nivra ranker-worker`, the
  `strategy-library.sqlite` ranker library and selector, the shadow scorer,
  the scanner prefilter, live ranking and the `workspace_run` and
  `workspace_install` tools. The scanner always uses its built-in ranking. The
  fallback market regime uses the default regime thresholds.
- The `ranker_luau_v1` contract: `nivra strategy-check --kind ranker`, the
  Luau ranker VM and the `ranker` strategy kind. Nothing ran a ranker after the
  shadow scorer went. A library entry whose metadata says `"kind": "ranker"` now
  fails the read, as a hand-edited kind already did. No upgrade step.
- The dashboard's strategy and score columns on the Scanner page and the
  "Strategies the scanner used" table on the Strategies page. No scanner row
  carries a strategy any more.

- The legacy option gate replay (`nivra_research::option_replay`), the
  research tool `option_compare`, the `option_ranking_proposal` research turn
  and the `option_replay` experiment stage. The commands
  `nivra archive option-eligibility`, `option-replay` and `option-shadow` go
  with it; `option_backtest` over `research_history` option minutes replaces
  them. `/api/v1/summary` `research_loop` no longer carries `options`, and the
  dashboard no longer shows the option cohort cap note.
- The never-written `research.sqlite` tables `handoff`, `promotion`, `shadow`,
  `option_research_stage` and `option_research_comparison`. A fresh record no
  longer creates them; an existing record keeps them, unread. The research
  lineage drops `registrations`, which only the `promotion` table fed, and the
  dashboard drops the registration and shadow rows of a lineage trial.
- The `drift` trigger and its `drift` playbook, which nothing could fire, and
  the trigger keys `agent.triggers.research.drift_threshold` and
  `drift_min_samples`.

### Upgrade

1. Remove `agent.triggers.research.drift_threshold` and
   `agent.triggers.research.drift_min_samples` from the paper planner config if
   it sets them; they are now refused as unknown keys. Check with
   `nivra planner config-check` and apply with `config-apply`. Drop any timer
   or script that runs `nivra archive option-shadow`, `option-replay` or
   `option-eligibility`, and delete its checkpoint file. Optionally drop the
   unread tables: `sqlite3 <sessions_root>/research/research.sqlite 'DROP TABLE
   IF EXISTS option_research_comparison; DROP TABLE IF EXISTS
   option_research_stage; DROP TABLE IF EXISTS shadow; DROP TABLE IF EXISTS
   promotion; DROP TABLE IF EXISTS handoff;'` with the controller stopped.
1. The host's comparisons need
   `research_tools.candidate_compute.strategy.enabled`, which the retired
   desk tools needed too; check it is on in the paper planner config. Comparison
   records the desk lane requested are ignored, so the host asks for its own
   at the next loss or close. Optionally delete the old hold files:
   `rm -f <sessions_root>/strategy-rotation/*.json` (the `selection/`
   directory stays).
1. Nothing to run for the archive spool: an existing `archive-spool.sqlite`
   switches itself to WAL when the controller opens it, and `-wal` and `-shm`
   files now sit beside it while the controller runs. Do not copy the spool
   file alone while the controller is running.
1. Remove `research_env`, `strategy_review`, `python_path`, `bwrap_path`,
   `env_dir`, and `env_sha256` from your planner config (including nested
   `workspace` and `sandbox` blocks), and set `candidate_compute.strategy.abi`
   to `strategy_actions_luau_v1`. Validate with `nivra planner config-check` and
   apply with `config-apply`. Removed keys and the old ABI value are refused.
2. Set `autoresearch.campaign.name` to a new name. An old campaign pins the old
   runner and holds Python bar strategies, so its bar jobs are refused with
   `archive_bars_runner_changed`.
3. Stop the controller and move the paper host's `strategy-library` directory
   aside (and any Python ranker library configured under
   `discovery.strategy_selection.library_path`). Old libraries hold Python
   entries whose IDs name the old contracts and fail to load, so not even a
   fallback would run. Configured fallbacks run until research accepts a new
   Luau version.
4. Any previously built `/opt/nivra/research-env` directory on the paper host is
   no longer read and may be removed once upgraded.
5. Optional, for research history: after the close, run
   `nivra archive init-research-history --config PAPER_JSON` (or apply
   `packaging/research/research_history_schema.sql` with `psql`), then load
   each release directory with
   `python3 packaging/research/load_release.py load RELEASE_DIR -- psql ARCHIVE_URL`.
   Nothing reads it until a campaign sets `autoresearch.campaign.research_history`.
6. Existing campaigns keep their frozen 11-month window. To run a ten-year
   campaign, set a new `autoresearch.campaign.name` with
   `development_months: 120`, `selection_months: 12` and
   `research_history: {"name": "nse_daily"}`, then validate with
   `nivra planner config-check` and apply with `config-apply`.
7. To enable scheduled quote backups and post-close maintenance, install
   `packaging/rust/nivra-archive-maintenance.service` and
   `packaging/rust/nivra-archive-maintenance.timer` into
   `~/.config/systemd/user/`, run `systemctl --user daemon-reload &&
   systemctl --user enable --now nivra-archive-maintenance.timer`, and
   optionally add a drop-in setting `NIVRA_ARCHIVE_BACKUP_DIR` to an off-host
   backup mount.
8. In `planner.json`, raise any legacy `candidate_compute.strategy.max_quote_events`
   (such as `10000`) and `max_observations` (such as `100000`) to at least
   `500000` / `2500000` (or omit them to use the new pushed-depth defaults),
   then validate with `nivra planner config-check` and apply with `config-apply`.
9. Backtest library strategies again. The strategy runner changed, so entries
   report `strategy_adapter_changed` until a new replay accepts them.
10. Before restarting on this build, delete the retired keys from the installed
   planner config, then validate with `nivra planner config-check` and apply
   with `config-apply`; the build refuses them. Under `discovery`:
   `strategy_selection`, `shadow_scorer`, `scorer_sandbox`, `prefilter`,
   `strategy`, `strategy_results_database`, `strategy_results` and
   `strategy_min_shadow_days`. Under `workspace`: `run_allowlist`,
   `install_allowlist`, `cpu_seconds`, `memory_mb`, `wall_ms`, `network` and
   `ranker_memory_mb`. A shadow-mode `strategy_selection` block never entered
   the policy hash. The `workspace` block always serialized its sandbox
   defaults, so every planner config with a `workspace` block gets a new
   policy digest on this build, which clears a lane strategy choice made under
   the old digest; configured fallbacks run until the desk chooses again. The
   `strategy-library.sqlite` ranker library and any strategy results database
   may be deleted.

## 0.28.0 — 2026-12-04

### Fixed

- **The cash strategy comparison works through the whole session.** It built the
  session's tape in memory, so it was refused with
  `candidate_execution_tape_too_large` about two hours after the open, and that
  refusal also blocked every later switch and host rotation. It now streams the
  market archive like any other strategy replay. On a recorded full session with
  today's push volume it reads 300 names in 4 s and replays three strategies in
  under a minute below 150 MB on a development machine.
- A comparison no longer waits for every strategy to be flat. It values open
  positions at their last bid, reported per leg as `net_with_open_marks`, and
  `comparison_open_risk` is gone. Most mid-session comparisons ended that way.
- A lane session that outlives an agent upgrade can read its skills again. Its
  history named the old install's directory and every such `read` failed with
  `workspace_path_absolute`.
- The lane can tell when the options strategy has lost its day.
  `strategies.options.status.coverage.spot_bars_from` is the minute the index
  bars start, and the prompt says which strategy can still enter.
- The secret guard no longer blanks ordinary text such as `risk-off` or `task-id`.
  It matched `sk-` inside any word. It now needs a word start, or a key body of
  twenty characters or more after it.

### Changed

- `candidate_compute.strategy.max_quote_events` accepts up to 1,000,000 and
  `max_observations` up to 5,000,000. `max_tape_bytes` still bounds a book-journal
  tape.
- **The `equity` lane is now `desk` everywhere.** The lane id, the config keys
  `agent.lanes.equity` and `agent.triggers.equity`, `agent/prompts/equity.md`,
  `nivra agent-turn --lane`, and the codes `pi_paper_equity_lane_required` and
  `agent_equity_lane_required` all change. The old config keys are refused. The
  dashboard still labels turns in older journals as Desk.

### Upgrade

1. Upgrade after the close. The lane starts a new session directory and a new
   daily budget count under its new name.
2. Install the binary together with its `agent/` package, prompts included.
3. In the planner config, rename `agent.lanes.equity` to `agent.lanes.desk`, and
   `agent.triggers.equity` to `agent.triggers.desk` when it is set.
4. In `research_tools.candidate_compute.strategy`, set `max_quote_events` to
   `200000`, `max_observations` to `1000000` and `replay_universe_size` to
   `300`. The old values refuse a comparison once pushed depth passes 10,000
   receipts. Then run `nivra planner config-check` and `config-apply`.

## 0.27.1 — 2026-12-04

### Added

- **The equity lane supervises the options sleeve.** `strategy_select` takes an
  optional `sleeve`, `cash` by default. With `sleeve: "options"` the lane runs
  any strategy in `strategy_execution.options_fallback`, or stands the sleeve
  down with `null`. The choice applies after a successful turn, the running
  controller picks it up at once, and it stays in force across sessions until
  the next choice or a planner policy change. The equity brief has
  `strategies.options` with the running strategy, the configured list and the
  executor's chain coverage. Turn journals and `/api/v1/agent` record the choice
  in `options_selection`. See
  [who enters option positions](docs/AGENT.md#who-enters-option-positions).

  To move an installed host forward, install the binary together with its
  `agent/` package. Name both shipped strategies in
  `strategy_execution.options_fallback` so the lane has something to switch
  between. An options choice adds a `sleeve` field to
  `strategy-library/controls.json`, which 0.27.0 and earlier refuse with
  `strategy_controls_invalid`. Before a downgrade, remove the `lane_select`
  records that have `"sleeve": "options"`.

### Changed

- **The equity chart moves with each price batch.** Between checkpoints, the
  browser values the recorded cash and units at the newest receipt prices and
  draws that as the end of **Equity through the session**. The next checkpoint
  replaces it. A checkpoint marks holdings at the bid and the live end uses the
  last traded price, so the two can differ by the spread. The equity, change and
  drawdown figures still read recorded checkpoints only. The host does no extra
  work.
- The equity chart starts at 09:15 IST once the session has market-hours values,
  so a book opened overnight no longer squeezes the trading day. Before the open
  it shows every checkpoint.
- Renamed the `equity` lane display label in the dashboard to **Desk** to match
  its cross-sleeve (cash + options) supervision role.

### Fixed

- Quiet held positions on a push-only WebSocket now trigger a proactive REST
  quote refresh once their last mark or pushed quote reaches 1.2 s (before the
  2 s financial freshness bound), and the protection poll timer only advances
  when a refresh is actually dispatched. This prevents quiet mid-cap holdings
  from blocking new entries in the same sleeve.
- **The options sleeve had no chain from Wednesday to Friday.** The contract
  request asked for `current_week`, which is empty once Tuesday's Nifty weekly
  has expired, so preparation failed with `option_contract_rows` and the sleeve
  stayed on `option_catalog_unavailable`. The request now reads every expiry and
  the host keeps the nearest weekly that has not passed. In a monthly expiry
  week that is the following weekly, where the sleeve used to open nothing. The
  response limit is 4 MB. No configuration change is needed.

## 0.27.0 — 2026-12-04

### Added

- **Nifty option strategies run on paper.** Two shipped long-option strategies,
  `nifty_option_orb_vwap` and `nifty_option_momentum_pullback`, can open
  positions in the options sleeve through the same locked worker, execution gate
  and latency record as the cash strategies. Pushed depth for contracts near the
  money starts each call. `strategy_execution.options` in `/api/v1/summary` and
  the dashboard show the run. Neither strategy has been backtested. See
  [Nifty option strategies](docs/STRATEGY.md#nifty-option-strategies).

  The feature is off until the planner names a strategy. To turn it on:

  1. In the planner, set `strategy_execution.enabled` to `true` and
     `strategy_execution.options_fallback` to
     `["nifty_option_orb_vwap", "nifty_option_momentum_pullback"]`. Only the
     first strategy that passes the static check runs.
  2. In the paper config, confirm `nifty_options.enabled`, and that the options
     sleeve can pay for one lot. A 65-unit lot of a ₹120 option costs about
     ₹7,800.
  3. Run `nivra planner config-check`, then apply the file as in
     [change the planner policy](docs/OPERATIONS.md#change-the-planner-policy).
  4. In `/api/v1/summary`, check that the `options` row of `sleeves` names the
     strategy and that `strategy_execution.options.coverage.state` is `ready`
     during the session.

### Changed

- **Breaking:** the research lane works with pi's own coding tools: `bash`,
  `read`, `write`, `edit`, `grep`, `find` and `ls`, in the research workspace
  and with the internet. They replace the bridged `list`, `read`, `write`, `run`
  and `install` on that lane, and the research loop's steps on that lane get
  them too. Research keeps every bridged tool that reaches the bot, such as
  `backtest` and `research_history`. Equity and review stay bridge-only, and the
  agent refuses native tools on them. The strategy sandbox, AST check and model
  review are unchanged: a submitted or running strategy still has no network, no
  files and none of the packages installed in the workspace.

  The shell runs as the service user and is not a sandbox. It can read what that
  user can read, including the broker token file and pi's `auth.json`. Read
  [research coding tools](docs/AGENT.md#research-coding-tools) before you
  upgrade.

  To move an installed host forward:

  1. Move any skill you placed by hand in the research workspace's `skills/`
     into `skills-proposed/<name>/SKILL.md`. The host now resets `skills/` to
     the approved revisions before each research and equity turn and removes
     everything else in it.
  2. Install the binary together with its `agent/` package. An older agent
     ignores `native_tools` and would leave research without file tools.
  3. Confirm that the planner has `workspace.enabled: true`. It is the only
     switch.
  4. Reinstall `nivra-research-loop.service`, which now sets `TasksMax=256`, and
     run `systemctl --user daemon-reload`.
  5. Raise `autoresearch.turn.calls` and `autoresearch.turn.timeout_ms` if the
     loop should explore before it submits. Each shell step is a model call, and
     the defaults of 8 calls and 120 seconds were sized for bridged tools.

  The workspace keys `run_allowlist`, `install_allowlist`, `network`,
  `ranker_memory_mb`, `env_dir`, `env_sha256`, `cpu_seconds`, `memory_mb` and
  `wall_ms` still parse, but no lane has a tool that uses them.
- Each entry in a turn's `tool_calls` has `native`, true for a coding tool that
  pi ran. `max_tool_calls` counts bridged calls only.
- **Breaking:** the `fno` and `gate` model lanes are gone. Nivra runs three
  lanes: `equity`, `research` and `review`. No lane opens, sells or revises
  Nifty options, and the options sleeve has no entry writer until
  `strategy_execution.options_fallback` names a strategy. Held options keep their stops, targets, time exits and
  expiry handling. The cash sleeve also has no writer while `strategy_execution`
  is off.

  To move an installed host forward, write a new planner file with these edits:

  1. Remove `agent.lanes.fno` and `agent.lanes.gate`. A policy that names either
     is refused with `planner_config_invalid`.
  2. Keep or add `agent.lanes.equity`. The paper controller requires it
     (`pi_paper_equity_lane_required`).
  3. Remove `agent.triggers.fno` and `agent.triggers.fo.threshold_rise` if
     present. The other `agent.triggers.fo` keys still apply.
  4. If `strategy_review` is absent, the strategy code review now uses the
     `agent.lanes.review` model instead of the gate's. Add `strategy_review` to
     keep the model you had.

  Check the file with the new binary's `nivra planner config-check`. Install the
  binary together with its `agent/` package while the service is stopped, and
  apply the file as in
  [change the planner policy](docs/OPERATIONS.md#change-the-planner-policy).
  With an open book, `config-apply` suspends the old options writer and retires
  any plan still waiting to execute. With a closed book, the next rollover binds
  the new file and opens both sleeves without a writer. Journals and spend from
  the old lanes stay readable.
- The strategy replay fingerprint changed, because the trade plan parser is no
  longer part of it and the decision gate now serves both sleeves. Accepted strategy versions do not run on this build until
  you replay and register them again. The configured fallback runs meanwhile.
- The equity lane now has the `research` tool. Its question runs as a research
  turn, and the answer arrives in a later equity brief.
- Option chain moves no longer start a model turn. The host writes each one to
  the option archive as a `gate` row with the chain, the thresholds and the
  original quotes. `autoresearch` comparisons and the options shadow keep
  reading that tape. Their frozen gate arm stays in cash on these rows.
- `GET /api/v1/agent` turns carry the canonical `role`: `portfolio`,
  `researcher` or `reviewer`. Readiness takes `models.status` from the equity
  lane.
- Removed `nivra agent-shadow-report`, which only reported fno turns.
- Simplified the release and updater workflow: added `scripts/release.sh vX.Y.Z`
  for one-command local musl build/sign/publish, allowed `nivra update
  --operator-stopped` on a stopped host with a fresh uninitialized paper book,
  and removed the obsolete `0.25.0` pre-signature migration ceremony from
  `docs/OPERATIONS.md` and `docs/DEVELOPMENT.md`.

### Fixed

- `nivra agent-check` keeps its sessions root in its scratch directory. It wrote
  its fixture's strategy choices to the strategy library under the default
  `~/nivra-data/sessions`.
- Derivative families load on the Full socket again. The loader looked for the
  master's hashes under a `source_hashes` key that `wide-universe.json` never
  had, so every session since `0.26.0` reported `feed_bod_master_changed` and
  streamed no family. It now reads the manifest as the type that writes it.
  Upgrade the binary and restart `nivra-paper.service`; the saved manifest
  needs no change.
- `backtest_status`, `backtest_result` and `backtest_cancel` accept the
  `replay-…` task ID that a quote-tape `backtest` returns. The tool schema and
  the host took only the 64-digit ID of an archive bar job, so a lane could not
  read its own replays.
- `strategies/<name>/replays/` exists as soon as the host seeds a fallback or
  accepts a `backtest`, so listing it no longer fails with `workspace_missing`.
  A finished replay's result now carries `workspace.path`, the report's path.
  No upgrade step: the next workspace access adds the folder to each configured
  fallback.
- A candle that contradicts an archived one no longer ends history
  preparation for every later instrument. The archive keeps its bar, the pass
  continues, and the coverage report names the instrument in
  `conflicting_instruments`. Manual downloads finish the pass and then fail.
- The research loop backs off when the model does not answer, for example on
  exhausted quota or a refused key. It waits from 10 minutes up to two hours
  instead of retrying at once. These turns no longer use up `day.turns`,
  discard an interpretation or reject a skill draft. No config or data change
  is needed.

## 0.26.1 — 2026-12-04

### Fixed

- Align `nivra-tools release-artifact` static musl binary size cap with the
  updater's 64 MiB limit so the `0.26.x` binary can be packaged and signed.

## 0.26.0 — 2026-12-03

### Changed

- Strategy library entries use schema v3 (#91). They record the mandate,
  signal horizon, data, ABI, engine, risk and fee versions, and eligible
  deployment modes from the accepted report. To upgrade an installed host,
  rerun the backtest and re-register each accepted strategy with the new
  binary. Re-registration replaces its v2 entry. The library refuses v2
  entries until they are reaccepted.
- The paper book tracks entry writers and generations separately for cash and
  options (#94). Restart `nivra-paper.service` with the upgraded binary to
  create the registry in the existing SQLite book. Pending buys saved by an
  older binary need a fresh turn. Held positions keep their protection.
- The host keeps the running strategy after a loss until a completed
  comparison names an eligible challenger. With no comparison, the
  selection record reports `comparison_required`.
- The equity lane also needs a completed comparison to replace an incumbent.
  The host checks the comparison against the turn's cutoff before publishing
  a change (#92).
- Per-sleeve strategy selection enforces the frozen v1 selection policy
  (`nivra_core::selection::SelectionPolicy`): fixed session-boundary decisions,
  compatible mandate, current hashes, fresh coverage, risk capacity, minimum
  common dates (blocking single last-session winners), minimum observations,
  drawdown/worst-session/turnover limits, predeclared improvement margin +
  switch cost, stressed-cost checks, and post-switch cooldown persisted across
  restarts (#92).
- Index futures ledger (`nivra_core::futures`) now requires verified
  effective-date `terms_authority`, replaces hardcoded `execution_authorized: false`
  with a staged admission gate (`Research` / `Replay` / `Shadow` / `Paper`),
  adds controller-level risk stances for margin deficit and stale settlement
  input, proves shared-wallet collateral isolation against cash and option
  sleeves, and constructs research-only continuous series with recorded
  provenance (#96).
- Model turns now record canonical role labels (`researcher`, `reviewer`,
  `portfolio`) while preserving pre-cutover `gate` and `fno` lanes
  under their original role names, and `research.sqlite` persists deduplicated
  role-to-role handoffs (`handoff` table) with expiry and run-generation
  validation for brief reconstruction (#98).
- The equity lane records changes to its strategy selection in the session's
  trigger journal (#97).
- Replay requires an explicit sizing policy for each funded sleeve (#95).
  Buys in an unfunded sleeve are refused with `action_sleeve_unfunded`.
- Pending Nifty options buys bind the dated lot, tick, expiry, and mandate
  shown to the decision lane. A queued buy from an earlier binary needs a
  fresh decision turn before it can fill.
- Cash decisions bind the session and the instrument terms offered to the
  worker. The paper journal records the master revision on each decision,
  and cash workers receive cash instruments only.
- Cash paper execution, shadow, and quote replay share action validation,
  held protection, and session close. Research and shadow freeze the planner's
  risk policy with their inputs. Replay applies receipts and held exits while
  a strategy call is pending. The report records ordered action results and
  whether the tape reached session close.
- The cash engine and replay adapter fingerprints changed. Run a new replay
  and register the accepted result before selecting an existing strategy
  version with the upgraded binary. Use the original binary to reproduce
  older replay reports.

### Added

- The dashboard shows the current session's sleeve selection history, its
  evidence and its reason, with links to the turns that made the decisions
  (#87).
- The dashboard shows the entry writer and its generation, held-lot origin,
  protection, exposure, and mark freshness for each funded sleeve (#88).
- The research dashboard traces ideas through graded trials and the recorded
  registration, shadow and selection history. Diagnostics show job status.
  Holdouts show their window and state, with the verdict after retirement (#89).
- The Model lanes page shows recorded evidence cutoffs, budget remaining after
  a turn, model requests beside host decisions, and groups turns by role and
  book, campaign or review (#90).
- `nivra-tools futures-ledger` replays a separately funded offline index
  futures book. It accounts for signed positions, margin and reductions,
  daily variation, expiry settlement, and separate roll fills.
- `strategy_compare` runs a diagnostic batch for the equity lane (#77). The
  host freezes up to four cash strategies, starting with the incumbent, then
  configured fallbacks and runnable accepted versions. It also freezes paper
  sleeve capital, costs, execution rules, worker settings, and the journal's
  clock and receipt watermark. `strategy_comparison` returns the plan hash
  and all leg results or refusals together. A stopped job reads `abandoned`.
- Diagnostics use receipts from the current and previous paper sessions. The
  host excludes dates reserved in research or spent in the strategy library,
  including reservations left behind when autoresearch is off. `backtest`
  continues to qualify candidates through its single-use ledger.
- After a diagnostic request, automatic rotation and `strategy_select` keep
  the incumbent until a comparable batch names a challenger. Pending,
  refused, abandoned, stale, and inconclusive evidence leaves a durable
  reason. Owner pins and disables still apply.
- Each strategy decision writes a per-sleeve selection record to
  `<sessions_root>/strategy-rotation/selection/cash.json` and a `selection`
  line to `triggers.ndjson`. The record carries the decision cutoff, the
  incumbent and its eligibility, the comparable result it read, the cash
  baseline a stand-down keeps, the keep/stand-down/switch decision with a
  durable reason, and the next review boundary. Host rotation and the equity
  lane's `strategy_select` both route through the selector, which refuses a
  switch on a tie or partial evidence, on evidence that was not available at
  the cutoff, on a challenger that cannot run on this build, and under an
  owner pin. The current rotation uses the cash sleeve.
- Restart the agent host with `systemctl restart nivra-paper` to publish the
  current tool schemas. The comparison uses the existing
  `research_tools.candidate_compute.strategy` settings.
- `nivra archive option-eligibility` reports pre-ranking eligibility and
  executable exit coverage across archived Nifty weekly option sessions and
  expiries. It uses the option sleeve's configured capital, fees, and sizing.
- `nivra archive option-replay` streams a bounded full-session as-of typed
  option tape (`master`, `held`, `poll`, `gate`, `gap`, `capture_gap`) up to a
  frozen watermark and compares a pinned deterministic Nifty weekly long rule
  (`nifty_weekly_atm_call_v1`) against the frozen gate/incumbent and staying in
  cash using `Portfolio` fee, lot, protection, partial-exit, and settlement
  rules while preserving unresolved exits.
- `nivra archive option-shadow` advances the pinned Nifty weekly rule against
  the frozen gate and cash by one closed archive session. Reuse `--state`
  across sessions to keep the original policy and verify the committed tape
  before advancing. Shadow reports carry no execution authority.

### Fixed

- Option ranking replay checks the spot's original source time and receipt
  time. A new receipt for stale spot data now produces a refusal.
- A repeated cash strategy observation can commit only once per run and book.
  The paper book creates its commit table when the first action is evaluated.
  New fills record the original quote clock so a restarted controller can
  recover the depth already spent on that receipt. Older books still load.
- Protective exits, planned sells, and expiry flattening on held Nifty options
  no longer fail with `option_catalog_unavailable` or fall back to cash fees
  after a restart or rollover before `prepare_options` runs. `Portfolio::sell_protected`
  and `Portfolio::execute_plan` (sells only) resolve the position's immutable
  dated `Position.contract` via `Portfolio::option_contract` while preserving
  lot-grid, expiry, and stale-quote checks, and new option buys still require a
  fresh `OptionCatalog`. `load_wide`, `stored_portfolio`, and
  `pending_fresh_portfolio` now attach the full per-segment `FeeSchedule`
  immediately on load/adopt and fail closed with `paper_fee_schedule_missing`
  when a held option lacks an `NSE_FO` schedule.
- Quote-tape replay now reads receipts stored inline in a paper book. It
  fetches imported receipts from the market archive. If a book contains
  archive references and the archive is unavailable, replay refuses with
  `archive_quote_read_failed`.
- An archive-window strategy replay now tapes only the names a strategy can be
  handed (#57). The tape carries the most liquid prepared cash names by
  average daily traded value over the 35 calendar days before the window,
  capped at `candidate_compute.strategy.replay_universe_size` (default 100),
  instead of every archived name the full-universe feed streamed. On the paper
  host one streamed session held 678,064 observations and 5,070 receipts
  against a 100,000-observation bound. The rows still stream; the tape is
  measured once before the first pass, and one over a bound refuses without
  running with `strategy_replay_tape_observation_limit` or
  `strategy_replay_tape_receipt_limit`, reporting the exact `receipts`,
  `observations` and limits. `tape.archive_window.universe` names the selection
  rule, the name count, a key digest and the cap, so two windows stay
  comparable. `manifest_sha256` and `events_sha256` now cover the scoped
  universe: a window recorded before this change rehashes differently. A
  window with no prepared daily bars before it refuses with
  `candidate_archive_replay_universe_unavailable`.
- The held-out split uses the tape's covered sessions, so a date with no
  archived quotes is neither held out nor graded. Before, the most recent
  third could hold out a date the tape never reached, which no strategy could
  pass (#70).
- A quote-tape replay executes as the paper controller does. Held exits read
  only the executable quotes of the receipt being committed, so a scan receipt
  for another name no longer prices a held exit from an older quote. The tape
  manifest records the controller's `execution` session window and the replay
  opens, closes, protects and calls inside it. An action applies only while its
  key's executable quote is still the one the call observed: `decision_latency_ms`
  (a replay parameter, or `candidate_compute.strategy.decision_latency_ms` for
  a research backtest) models the time between freezing an observation and
  applying its actions, so a receipt inside that window that replaces the
  quote makes the action `quote_unavailable` and a quote aged past two seconds
  at the gate is refused, as the controller refuses it. The fills themselves
  keep the paper gate's price with costs, adverse tick rounding, bid walking,
  shared sweep charge, statutory fees and latched stop.

  This changes the report bytes of every strategy replay and therefore
  `adapter_sha256`, so a registered strategy reports `strategy_adapter_changed`
  until a replay on this build accepts it again. Upgrade an installed host:
  stop the controller, update Nivra, run the research `backtest` (or
  `nivra strategy-lab replay-strategy`) for the strategy you want to trade so
  its accepted report names this build, then start the controller. A tape
  written before this release replays on the compiled 09:15–15:30 window and
  without a modelled latency, so leave `decision_latency_ms` unset until you
  have read `strategy_execution.latency`'s p50 for the phase hops.
- The research acceptance gate now grades a strategy on a held-out part of the
  recorded window. A quote-tape `backtest` cuts the tape's own session coverage
  into an in-sample part and a held-out part (the most recent third, at least
  one and never the whole window; rule `most_recent_third_v1`), replays each
  part as its own book with the sleeve's capital, keeps the held-out run as the
  report and carries the in-sample summary, tape block, failures and
  `report_sha256` beside it. The in-sample report is kept under
  `model/strategy-replays/` too. Acceptance grades money, risk, trade count and
  open positions on the held-out part and tape coverage and failure rate on the
  whole window. A report with no held-out part is refused with
  `holdout_not_available`; one whose split does not match the rule over its own
  dates with `holdout_split_invalid`; one whose held-out figures contradict its
  own fill ledger with `holdout_figures_mismatch` (#70).
- `min_trades` counts closed round trips, recounted from the report's fill
  ledger rather than its self-reported `summary.trades`, so one entry sold in
  ten pieces is one trade and a date with only a strategy call is not traded
  activity. A refused candidate lists every rule it misses in a fixed order and
  now carries `figures`: held-out round trips, sell fills, net P&L, drawdown in
  bps, active dates, whole-window call dates and failure rate, open positions
  and the in-sample result (#70).
- `<sessions_root>/strategy-library/holdouts.json` records the held-out dates
  every completed replay was graded on, with its `strategy_id`, hashes, window
  and verdict, whatever the verdict. A replay whose held-out dates already
  graded a different strategy is refused before it runs with
  `strategy_holdout_consumed` and the earlier record, so a lane cannot keep
  submitting new parameter sets against the same dates. The same source and
  params may be replayed to reproduce their verdict (#70).
- The autonomous research quote score counts held-out closed round trips, the
  same quantity acceptance grades, instead of sell fills (#70).
- Bar backtests keep one test book across its folds instead of starting a
  fresh book at each fold boundary. A fill and a pending order carry into the
  next fold, and each fold's P&L is the change in that shared book over the
  fold's dates. Only the training-to-test split starts a fresh book. The
  runtime drops the strategy's `state["book"]` at that boundary, lists it in
  `book_resets`, and publishes the trusted `cash_paise`, filled `held` units,
  `entry_paise` and `reset` flag in `state["execution"]` before every batch. A
  refused buy can no longer become a phantom holding, a sell of an unfilled
  position is refused, and each open holding in the report names the fill
  that created it. `reconciliation` reports that book-wide fills match round
  trips plus open holdings (#72).
- A bar row with a zero or negative open, high, low or close is dropped at
  the read boundary with `archive_bars_zero_price_bar`; it is never a mark,
  fill or denominator. `coverage.rejected` counts the rows. `coverage` also
  names missing and partial days for an explicit instrument list and counts
  market-closed weekdays apart, so incomplete history is visible instead of
  looking like a flat session. Quote-derived minute display bars ignore a
  zero last-traded print too, so a zero quote cannot become a zero low or
  close (#72).
- A minute candle only marks its day as observed history when it printed in
  the cash session. A lone overnight print no longer hides a missing day from
  a later download (#72).
- Bar report bytes change because of the new fields and the trusted-book
  refresh. The source, params, window and accepted-input hashes keep their
  meaning; a window with rejected zero-price rows gets a new
  `input_bars_sha256` because those rows no longer feed the replay. Rebuild
  `nivra-analysis` from the same commit as the controller.
- Options research no longer refuses a session whose gate evidence exceeds the
  replay cap. The cohort keeps one observation per holding window, samples up
  to 128 evenly from the first signal to the last, and reports the dropped
  count in the stage body and the comparison. A gate turn with no chain
  records an `option_gate_chain_missing` gap and one without a fresh spot
  records `option_gate_spot_missing`, instead of an empty observation. A cohort
  where no observation carries a spot and a candidate refuses with
  `option_cohort_input_missing` (#81).
- An instrument's tick size, lot size and suspension status come only from the
  dated instrument master prepared for the session being traded. The cash
  master records every normal-market `NSE_EQ` key with its date, source hashes
  and suspension, and the instrument catalogue reports it under `authority`.
  A saved cash plan action is refused by name before its quote read:
  `instrument_suspended`, `instrument_authority_missing`,
  `instrument_authority_session_mismatch` or
  `instrument_tick_authority_changed`. An installed session whose manifest
  predates the master is filled from the hash-verified rebuild on start, so no
  manual step is needed (#76).
- The derivative families read the BOD only when the session manifest dates it
  and its hash matches the prepared one (`feed_bod_session_mismatch`,
  `feed_bod_master_changed`, `feed_suspended_master_changed`), and a suspended
  contract is counted and never streamed as live context (#76).
- Feed health reports per-key freshness, so a key that silently stops ticking
  is no longer indistinguishable from a quiet market while the socket is
  alive. `market_feed.key_health` and each socket's `key_health` count
  `live`, `stale` (last tick older than the 2 s executable window) and
  `silent` (no tick since the subscription) keys, name the families they
  belong to, say when the episode started, and name at most eight keys. The
  dashboard's Health page shows the same counts and families (#76).
- Option expiry settles deterministically at the close from the clock and the
  contract the entry recorded, even when no held read succeeded: an
  out-of-the-money lot returns nothing and an in-the-money lot returns its
  intrinsic value less the fee schedule's charge. The settlement is journalled
  and reported as a settlement, never as a fill. A lot that cannot be settled
  halts the book instead of being sealed as a carried position (#62).
- A rebuilt option shortlist keeps every held strike with the contract its
  entry recorded, so a spot move or a restart no longer leaves a held strike
  without a contract to sell or settle (#62).
- Protection survives an archive outage. A REST receipt the archive spool
  cannot take is recorded as an explicit `archive_quote_gap` at its own
  receipt time instead of a reference the archive cannot honour, protective
  exits and sells still run on that receipt, the controller starts and keeps
  protecting when the spool cannot be opened at all, and the spool is retried
  every minute so a repaired disk ends the gap. New risk is refused with
  `archive_unavailable` until a receipt reaches the archive again, and the
  dashboard reports `market_archive` (#63).
- `preflight` refuses a start only for what protection needs: a config that
  parses and a book, sessions root and ledger directory the user can write and
  the unit grants. A missing agent install, prompt, model or credential prints
  `preflight_degraded code=... lanes=...` and exits zero, so a restart no
  longer leaves open positions unprotected over a research-only credential
  (#63).
- A stuck controller is restarted instead of holding open positions:
  `nivra-paper.service` is `Type=notify` with `WatchdogSec=120`, `nivra paper`
  sends `READY=1` after the book opens and `WATCHDOG=1` after every pass and at
  least every 30 seconds while idle. Archive coverage and daily-volume reads
  run on their own thread because the archive connects with a three second
  timeout, longer than the two second executable-quote window (#63).
- Nifty option orders larger than the contract's exchange freeze quantity are
  refused with `option_freeze_quantity` instead of filling units past the
  freeze, and a plan's entry limit must sit on the instrument tick
  (`action_price_tick`) before the plan is accepted. An off-tick stop or target
  was already refused (#69).
- Correct the 2026 NSE calendar for the January 15 holiday, the February 1
  Budget session, and the November 8 Muhurat session. Overnight research
  accepts archived special sessions and lists missing or unexpected dates
  when coverage blocks a campaign (#58, #79).
- The updater restores the previous release when a candidate halts the book
  on startup. The book keeps its recorded halt for operator review (#74).
- The packaged paper service sets `TasksMax=256` so the controller and its
  workers have the measured task allowance after reboot (#80).
- F&O affordability uses the options sleeve balance, matching the buy gate (#83).
- The dashboard restores the current session's recorded equity checkpoints after
  restart. Agent briefs report sleeve calculation errors, and the strategy
  review skill names the price refusal codes used by execution (#84).
- The controller records an operator stop before archiving its request. On
  restart, it applies a valid pending stop before any agent lane runs (#64).
- Rerunning an interrupted rollover replaces its own temporary decision and
  carry-over files. Unexpected successor files still require review (#64).
- Protective exits walk available bids, trade whole option lots, and keep a
  triggered exit active until the position is flat. A failed exit leaves other
  exits intact. Saved-plan sells share receipt depth and honor their minimum
  price. Each sell order pays one fee across its fills (#59, #61).
- Exit revisions preserve omitted fields. A wider stop or add-on rechecks risk
  against the entire holding (#60).
- A stale held mark blocks new entries only in the sleeve that uses it for
  sizing. Protective exits still require fresh executable quotes (#66).
- The summary flags stale held marks by instrument, and the equity chart
  labels checkpoints based on older marks. The controller sends a
  `held_quote_stale` warning when a held mark stays stale (#66).
- Pushed held quotes keep their arrival order inside one receipt millisecond,
  so a stop-crossing frame that shares a millisecond with an earlier frame is
  no longer dropped. A held-depth queue burst keeps the newest frames, counts
  what it dropped in `quote_tape_gap`, and requests a full held read. A quote
  older than the held mark can no longer move the mark or execute protection,
  so a delayed REST read cannot act after a newer pushed price (#65).
- A REST quote whose provider source time is later than its receipt is dropped
  at parse, matching the typed archive, so a live decision cannot depend on a
  row that replay refuses (#65).
- The equity lane's `strategy_select` takes effect only after the turn that
  made it completes ok. A failed, aborted or cut-off turn leaves the running
  strategy alone, and the turn journal records the choice as `discarded`. A
  switch is refused with `agent_strategy_select_comparison_pending` while a
  replay the lane started for the session is still queued or running; the error
  names the task IDs and the lane chooses again next turn (#73).

### Added

- The verified exchange calendar now warns before it runs out, can be installed
  without a release, and is guarded by the feed's own segment status (#58):
  - The controller queues `calendar_coverage_expiring` once inside the 30-day
    warning horizon and `calendar_coverage_expired` once after the covered end.
    Each notice names the loaded circular and its coverage end, and neither
    repeats for the same calendar, so the deadline arrives as one alert per
    calendar instead of a refused rollover.
  - `calendar_file` names an absolute path to a reviewed calendar JSON for a
    year the binary does not compile in; omitted, the compiled 2026 year
    applies. `calendar_source` must be an NSE circular number (`NSE/CMTR/` and
    up to eight digits) and must equal the `source` inside the loaded record,
    so an installed file can never claim dates under a circular nobody
    verified. A refused start or apply reports `calendar_file_not_absolute`,
    `calendar_file_unreadable`, `calendar_file_invalid`,
    `calendar_file_synthetic`, `calendar_source_invalid` or
    `calendar_source_mismatch` instead of falling back to 2026.
  - The v3 feed decoder keeps `FeedResponse.marketInfo` instead of discarding
    it. Feed health reports the segment phases as `market_feed.market_status`,
    and the cash segment reporting a phase that contradicts the verified
    calendar raises one `market_status_mismatch` notice per episode. The feed
    never edits the calendar: a real schedule change is installed as a new
    verified file, so archived bars, replays and research keep resolving the
    same holidays.
- Market archive schema 6, measured hypertable layout, bounded maintenance, and
  resumable quote backfill (#75):
  - `layout::apply` runs on every `nivra archive init` to convert
    `option_evidence` into a one-UTC-day (`86400000` ms) compressed hypertable
    segmented by `session,kind` (`orderby at_ms`) and set the measured 1-day
    chunk width and 1-day compression policy across `quote_obs`, `feed_obs`,
    `minute_bars`, and `option_evidence` so a single-session replay reads one
    chunk.
  - `market_archive.retention` adds per-table retention windows (`quote_obs_days`
    90, `feed_obs_days` 90, `minute_bars_days` 730, `option_evidence_days` 180,
    `coverage_days` 400, `session_universes_days` 730, `receipt_days` 90; valid
    `1..=36500`). Defaults are starting points for the owner to adjust; nothing
    is deleted automatically.
  - `nivra archive maintenance --config PAPER_JSON [--dry-run | --apply]`
    defaults to `--dry-run`, reports layout status and planned chunk/row
    deletions with byte estimates as JSON, clamps every cutoff to the previous
    trading session from the reviewed calendar so the current and previous
    sessions are never deleted, and drops per-row receipt FKs on `quote_obs`
    and `feed_obs` in favor of a chunk-boundary anti-join check on `receipts`.
  - `nivra archive backfill-quotes --config PAPER_JSON [--max-chunks N]`
    (default `4`) processes at most `N` chunks per run, keeps unfinished
    `quote_replay_backfill` markers for deterministic resume, and prints
    `{completed_chunks, remaining_chunks, remaining_rows, done}`. Both
    `maintenance` and `backfill-quotes` refuse to run inside
    `nivra-paper.service` (`archive_inside_controller_cgroup`).
  - Upgrade an installed host: stop the paper controller, update Nivra, run
    `nivra archive init --config PAPER_JSON` twice (idempotent upgrade to
    schema 6), start the controller, and run `nivra archive maintenance` or
    `nivra archive backfill-quotes` from a separate `systemd-run --user --scope`
    unit.

- `nivra risk-reset --config PAPER_CONFIG --confirm-paper-review` is the
  reviewed control that clears a `REDUCING` risk latch and moves the session,
  sleeve and high-water baselines to the book as it stands, so a later loss is
  measured from today's equity. It refuses without the confirmation, with no
  active latch, without an attached `risk` policy, on a missing, unreadable or
  unwritable book, while another controller holds the session lock, and on an
  open book or held positions unless the policy sets
  `risk.allow_reset_while_open` / `risk.allow_reset_with_positions`. It clears
  the latch in one journal transaction, recording
  `operator_risk_reset_confirmed_paper_review` with the invoking user and
  command, the mode before and after, the session, the daily-loss and drawdown
  figures at reset, both baselines and the prior and current state hashes, and
  writes a `risk_reset` line to the day's `diagnostics.ndjson`. Neither
  `resume` nor `config-apply` can clear a latch (#86).
- The market archive records corporate actions and applies them point in time.
  `nivra archive import-corporate-actions --config PAPER_JSON ACTIONS.json`
  records dated rows keyed by instrument, ex-date and kind, with the share
  restatement or cash amount the source stated, the source and the SHA-256 of
  the ingested payload. A repeat import verifies identical evidence and a
  conflicting payload is refused (`corporate_action_conflict`); a row with no
  date, no ratio, no amount, no source, both a ratio and an amount, or a
  duplicate key, date and kind is refused with a snake_case code, so no ratio
  is ever inferred from a price series (#68).
- A bar or quote read over a window restates the prices before every recorded
  ex-date onto the window's last session, and reports
  `corporate_actions: {count, ex_dates, kinds}`, `price_basis` and the
  unadjusted source SHA-256. A 1:2 split or a 1:1 bonus therefore no longer
  reads as a 50% drop, and a dividend no longer reads as a loss. A read or
  replay that asks for source prices across a recorded ex-date is refused with
  `corporate_action_missing` instead of handing a strategy a false break, and a
  restatement that leaves no positive price is refused
  (`corporate_action_price_not_positive`) (#68).
- The dashboard's archive daily and minute series, the exploratory
  `exit-backtest` report (schema 3) and a research `archive_window` bar replay
  report the price basis and the actions they applied (#68).
- The controller and the off-hours research timer queue a `research_loop_stall`
  warning when the research loop waits across two eligible nights. The outbox
  deduplicates by incident. Pending notices survive research recovery, and the
  timer retries due messages when the controller is down (#79).
- A strategy that ran and lost this session rotates in code. When `losing`
  fires and the book's own `session_results` say the running strategy opened a
  lot and lost it, the host records the rotation itself: the first alternative that
  has not lost today, else the smallest session loss, even after the
  equity lane's daily calls or cost are spent. The health trigger is
  deterministic code, so a spent model budget no longer suppresses it.
  `triggers.ndjson` records `rotation` and `rotation_deferred` (#73).
- A strategy replay queues behind the running job instead of ending
  `research_compute_busy` after one attempt. One worker thread per process runs
  queued replays in order, waits for the research compute slot to free and
  starts there; the status reports `queued` until it does. A queue holds the
  running replay plus seven waiting ones per book and refuses more with
  `strategy_replay_queue_full`, and a replay that never gets the slot ends
  `research_compute_busy` after 15 minutes. A queued record no live process
  works on reads as `abandoned`, like a running one (#73).
- The `decisions` tool reads the session's recorded strategy choices and plan
  attempts. Equity briefs include each strategy's after-cost session result
  across strategy switches and controller restarts (#82).
- The archive keeps the pushed Full-socket receipts the feed accepts for held
  and shortlist names, in a new `feed_obs` hypertable beside `quote_obs`: the
  touch, the deeper bid levels the frame carried, open interest, volume, VWAP
  and total buy and sell quantity, with the frame's own source and receipt
  clocks. A protective exit or a strategy observation replayed from the archive
  now sees the depth the live book saw, so a protective sell can walk deeper
  bid levels that a REST read never returned. The receipts take the same
  bounded spool and batched writer as the REST receipts, and a burst that
  neither the feed queue nor the spool can take records one `archive_push_gap`
  quote-tape gap instead of losing depth silently (#55).

### Changed

- The replay engine fingerprint now covers the executable quote freshness limit,
  fee calculations, settlement, sleeve P&L, and event decoding. Previously, a
  change to the freshness limit alone left existing reports eligible. Core modules
  own their source lists, and the strategy replay adapter uses a digest of its
  core contracts.
- Market fields hold exact prices instead of `f64` (#78). `MarketFields`
  `session_vwap`, `best_bid` and `best_ask`, the intraday touch and VWAP a
  sample keeps, and a replayed observation's `session_vwap` are `Price`
  values now, parsed once at the JSON boundary from the decimal the provider
  printed rather than from its binary bits. A zero, a negative or a
  non-decimal is absent instead of zero, so an impossible price can no longer
  reach a feature, a fill or the archive. The strategy feature map widens each
  exact price to the nearest `f64` at that one boundary, so feature values a
  strategy reads are unchanged for provider prices printed at paise.
- The market archive stores the session VWAP as `bigint` paise in schema 7
  (#78). `quote_obs.session_vwap` and `feed_obs.session_vwap` carried
  `double precision` while every other price in both tables was already whole
  paise, so a replay re-rounded the provider average price from binary noise
  (`(vwap * 100.0).round()`) on every archived row. Both columns are `bigint`
  with a non-negative bound, written from the same half-up paise rule as
  `ltp`, `bid` and `ask`, and a replay reads them as exact prices. A live
  reading, its archived receipt and the replay of that receipt now carry the
  same `session_vwap`, `best_bid` and `best_ask`. The replay event encoding is
  therefore version 2 (`nivra-replay-events-v2`): it writes the session VWAP
  as the exact canonical decimal every other price already uses, so a tape's
  `events_sha256` and every strategy report's `report_sha256` rehash, and
  `adapter_sha256` changes with the code that reads them.
- One replay pass now compares several strategies at once (#77). The reader
  decodes the tape once and feeds the same typed events to every candidate in
  tape order, and each candidate keeps its own book, selection, depth ledger
  and Python worker, so its canonical report is byte-identical to the report of
  replaying it alone. Three strategies cost one archive read instead of three,
  and they finish together, so a comparison never decides on partial evidence.
  A candidate whose source fails the review gate or whose parameters are
  invalid is refused on its own; a pass the host stops on budget or preemption
  returns no report for any candidate. A gated replay's parent comparator is
  one such candidate and is graded on the same held-out dates from the same
  read, so a gate over an archive window now reads the window once instead of
  twice. `adapter_sha256` covers the new files, so every replay report from an
  earlier build hashes differently.
- Depth for a key socket B carries now comes from its pushed Full frame, and
the REST depth poll no longer runs for it (#53). The research tape's watched
names join the Full demand after the live demand, so their frames are pushed
and archived as shortlist evidence instead of being read every
`depth_poll_ms`; a watched name the socket has no room for, and every
promoted key while the socket is down or `depth_mode` is `rest`, keep the
8 s read. With socket B streaming and carrying the whole shortlist and tape,
that removes 7.5 REST depth requests a minute. A carried key with no fresh
frame has no executable quote until its next frame — the book never restamps
an older REST book as fresh — and `key_health` counts it as `stale` or
`silent` under its `held`, `chain` or `shortlist` family. Held
protection (2 s, expiring options and a forced read after a full queue) and
the per-key chain read for a silent strike stay. `market_feed.depth` reports
`source`, `reason`, `carried_keys`, `rest_keys`, `dropped_keys` and
`rest_reads_per_min`, and `sockets.full.tape` counts the watched names the
socket carries.
- Socket B is planned to 1,500 keys, the smaller of the provider's two Full
pools, because it always runs beside the LTPC socket. The derivative
family validation and the docs use that budget instead of 2,000. Socket A
keeps LTPC's individual 5,000-key limit; the mixed 2,000 applies only to a
socket that carries several modes, which Nivra never opens.
- The autonomous research loop waits `autoresearch.delay_after_close_minutes`
  (300, five hours, by default) after a session's own close from the calendar
  before its first step, so the overnight data and the day's books settle
  before research reads them. The wait comes from the calendar and the clock on
  every step, so a controller restart keeps it, a half day uses its earlier
  close and a day without a session never waits. The off-hours timer exits
  before the night opens without opening a book, spawning the agent or queueing
  an alert, and `research-loop status`, `/api/v1/summary` and the `#/research`
  page name the next work time in plain words (#56).
- `paper_costs` is now the cash-equity statutory cost stack instead of a flat
  per-side bps assumption: brokerage per order and in bps, the exchange
  transaction charge and IPFT, the SEBI fee, stamp duty on the buy, GST on
  brokerage + exchange + SEBI, STT per instrument class (equity share, ETF,
  option premium) split by delivery and intraday and by side, the
  depository-participant charge on a delivered sale, STT's nearest-rupee
  rounding rule and the order's upward rounding step. `finance::CostStack`
  owns the arithmetic; `packaging/rust/paper-costs.fragment.json` carries the
  copyable defaults. The `NSE_FO` entry uses the same parts and reproduces the
  worked example in `docs/reference/NSE_FO_PAPER_COSTS.md` exactly. Every
  existing replay and paper book charges different fees, and a stored book or
  manifest from before this change no longer parses (#69).
- A sale's STT depends on the lots it closes: units bought in the same session
  pay the intraday rate and units held from an earlier session pay the
  delivery rate. Each fill records `intraday_units`, and an instrument records
  `etf` so the ETF STT table applies. A delivered sale's net proceeds settle in
  a later session, so a same-session buy can never spend them: the buy gate,
  sleeve sizing, the option chain and the strategy brief read settled cash, and
  a refused buy reports the settled amount in `insufficient_cash` facts.
  Intraday proceeds and the book's ledger are unchanged (#69).
- The Model lanes page lists every lane that ran, including research, so a
  session where only research worked no longer looks empty. Research keeps its
  own page for the loop, budget and record.
- `nivra-core::risk` holds the paper risk contract: editable daily-loss,
  marked-drawdown, sleeve-loss, per-order, exposure, rate and trailing-stop
  thresholds, a durable reducing latch that is not a second halt flag, explicit
  degraded valuation while a held mark is stale, and tick-aligned trailing
  stops from fresh bids (#67).
- The paper portfolio and the shared replay entry point now enforce that
  contract. `Portfolio` keeps one `RiskState` beside its fills and positions,
  derives the public mode as `ACTIVE`, `REDUCING` or `HALTED` from the existing
  halt authority and the latch, and admits buys, risk-increasing exit revisions
  and trailing-stop ratchets through it. Protective and expiry exits, planned
  sells and tighter stops are never refused. The policy is runtime-only and
  explicit, so a book or a replay that names none keeps the legacy gate and an
  identical journal (#67).
- Each risk baseline is now a comparable pair, `realised` from the ledger and
  `marked` from the opening book, per sleeve as well as per book: a profitable
  marked carry no longer reads as a loss once its marks go stale. The marked
  high-water mark carries across a session roll unless the policy resets the
  drawdown, even before any latch exists (#67).
- The archive database configuration raises `max_connections` to 16. The
  operations guide covers boot checks, webhook tests, and separate resource
  limits for heavy jobs (#80).
- Read recorded entry decisions in `decisions`. It replaces the empty
  `entry_rationale`, `entry_thesis`, and `last_review` fields in `get_portfolio`
  (#82).
- The release manifest (`release.json`) now binds the paths and SHA-256 hashes
  of both `nivra` and `nivra-analysis` assets (`assets`), and `nivra update`
  requires a valid `SSHSIG` detached signature (`release.json.sig`, namespace
  `nivra-release`) verified against an independently provisioned
  `trusted_signers_file` in `updater.json` before staging or changing the
  active version (#85).
- `rust-release.yml` uploads unsigned staging artifacts instead of publishing
  unsigned asset refs; releases are signed offline with `nivra-tools release-sign`
  (`ssh-keygen -Y sign`) so private keys never touch CI or build hosts, and
  publication verifies `release.json.sig` against owner-provisioned
  `RELEASE_ALLOWED_SIGNERS` without executing fetched asset-ref binaries (#85).
- `web_fetch` now checks the address it fetches, not only the URL shape: it
  refuses credentials, fragments, non-HTTPS schemes, non-default ports, and a
  host name when any address it resolves to is loopback, link-local, private,
  unique-local, carrier-grade NAT, multicast, unspecified or an
  instance-metadata endpoint. It connects to exactly the addresses it
  resolved, so a second DNS answer cannot reach the connection, and it follows
  at most four redirects with the same check on every hop. A refusal names the
  reason (`web_fetch_private_address`, `web_fetch_metadata_address`,
  `web_fetch_redirect_refused`, `web_fetch_redirect_count_exceeded`, and the
  shape codes) and never repeats the query string. No configuration change is
  needed (#85).
- Wired `PlannerConfig.risk` into `planner::policy_bytes`, `wide` restore, carry
  rollover and `config-apply` (`RiskState::new` for never-traded books,
  `RiskState::adopted` for running books without counting prior P&L), with
  copyable paper defaults in `packaging/rust/risk.fragment.json` sized for cash
  ₹10,000 / options ₹15,000 and real option lots while keeping the 2 s
  executable-quote limit and unchanged legacy semantics for omitted replay
  policies (#67).
- Projected `Portfolio::risk_report`, `Portfolio::risk_mode()` and `Coverage`
  into `/api/v1/summary`, `/api/v1/portfolio`, `/api/v1/health`, `risk_reducing`
  derived alerts, and plain-language `Paper risk` panels and `Reducing only`
  banners in the v2 dashboard (`nivra-tools` web bundle updated). Reviewed latch
  resets stay separate from `planner-recover` and `resume` (#67).

### Upgrade

- After upgrading, rerun the research lane's `backtest` for each affected
  strategy with the same source and parameters and an eligible held-out window.
  An accepted replay refreshes the same `strategy_id`. Until then the old report
  is ineligible with `strategy_engine_changed`. For historical manifests with
  an older engine binding, use the original build to reproduce the replay or
  regenerate the manifest with the upgraded build for a new replay.
- No host step for the calendar notices (#58): both come from the loaded
  calendar, so an upgraded host reports them without a config change, and
  `calendar_file` is omitted by default. The 2027 NSE trading-holidays circular
  is not issued yet, so no 2027 date ships with this change and none may be
  guessed. When the circular is published, save its holiday list and special
  sessions as a calendar JSON whose `source` is that circular's number, set
  `calendar_source` and `calendar_file` in `PAPER_JSON`, and apply them with
  `nivra config-apply --config PAPER_JSON --confirm-paper-review` before
  31 Dec 2026. Until then the controller alerts 30 days before 2026-12-31 and
  a later date refuses with `calendar_coverage_missing`.
- The exact-price migration (#78) needs one `nivra archive init` and one
  strategy replay. Stop the paper controller, update Nivra, and run
  `nivra archive init --config PAPER_JSON` (twice: the second run must report
  the same version and row counts). The run rewrites `quote_obs` and
  `feed_obs` once, in one transaction: it decompresses their compressed
  chunks, converts `session_vwap` from the stored decimal to whole paise
  (`round(session_vwap::numeric * 100)`), adds the non-negative bound and
  compresses the same chunks again. Budget for a full rewrite of both tables
  and run it outside market hours; a busy archive refuses with a lock timeout
  and leaves the archive on its previous version, so rerun it. The upgrade
  changes no captured byte — receipt bodies, `receipt_sha256` and existing
  archive digests are untouched — but every strategy replay now hashes
  differently, so a registered strategy reports `strategy_adapter_changed`
  until a replay on this build accepts it again: run the research `backtest`
  (or `nivra strategy-lab replay-strategy`) for the strategy you want to
  trade, then start the controller. A market feed spool file written by an
  earlier build carries its `session_vwap` as a float and is refused with
  `archive_feed_value_invalid`; let the spool drain before the upgrade, or
  move the leftover files aside. A journal or a scanner checkpoint written by
  an earlier build records its market fields as floats, so it cannot restore
  exact prices: the journal's events refuse with `action_replay_event_invalid`
  and the scanner checkpoint with `scanner_state_invalid`. A restart in the
  same session that reports either starts a fresh paper book for the next
  session. An older journal stays on disk as history and its recorded
  `report_sha256` stays what it was, but this build does not replay it.
- No host step for the single-pass strategy comparison (#77): the pass is the
  only replay path, so `backtest` and the gate use it without a config change.
  Every replay report from an earlier build carries a different
  `adapter_sha256` and no longer matches this build, so a strategy whose
  library entry was accepted before the upgrade is re-reviewed when it is next
  submitted; re-run the replay to record a report the paper controller accepts.
- No host step for the bounded replay universe (#57): the key defaults to 100
  and the tape is built from the archive, so an upgraded host uses the new
  shape without a config change. To widen or narrow it, set
  `research_tools.candidate_compute.strategy.replay_universe_size` in
  `PLANNER_JSON` (1 to 1000), run
  `nivra planner config-check --planner PLANNER_JSON --session SESSION`, and
  apply it with `nivra config-apply --config PAPER_JSON --confirm-paper-review`.
  Every replay recorded before the upgrade used the whole archived universe,
  so its `manifest_sha256`, `events_sha256` and result are not comparable with
  a new run; re-run the strategy on the current window to compare it. A tape
  that still exceeds `max_quote_events` or `max_observations` now refuses with
  the exact numbers instead of running: narrow the selection window or lower
  `replay_universe_size`.
- No host step for the reviewed risk reset (#86): `risk.allow_reset_while_open`
  and `risk.allow_reset_with_positions` default to `false` and are omitted from
  the serialized policy, so an existing `PLANNER_JSON` keeps its policy hash.
  A host that wants a reset before the close, or with a position still held,
  adds the key to the `risk` block, validates it with
  `nivra planner config-check --planner PLANNER_JSON --session SESSION`, and
  applies it with `nivra config-apply --config PAPER_JSON --confirm-paper-review`.
  Clearing an existing latch needs no config change: stop the service and run
  `nivra risk-reset --config PAPER_JSON --confirm-paper-review` (see
  [operations](docs/OPERATIONS.md#reset-a-risk-latch)).
- No host step for the research loop's close delay (#56): the key defaults to
  300 minutes, so an upgraded host keeps the loop waiting five hours after the
  close. To start it at the close again, set
  `autoresearch.delay_after_close_minutes` to 0 in `PLANNER_JSON`, validate it
  with `nivra planner config-check`, and apply it to the stopped book with
  `nivra config-apply --config PAPER_JSON --confirm-paper-review`.
- Archive schema 5 adds the `feed_obs` table. Stop the paper controller, update
  Nivra, run `nivra archive init --config PAPER_JSON` and start the controller
  again. `nivra archive check --config PAPER_JSON` then reports `schema_version`
  5 and the new `feed_obs` count. The upgrade creates the table and its
  compression policy; it reads no rows, so it needs no backfill. A controller
  started against a schema-4 archive refuses to run until `archive init` has
  run (#55).
- Archive schema 5 adds `corporate_actions` (#68). To move an installed host
  forward:
  1. Stop the paper controller and update Nivra.
  2. Run `nivra archive init --config PAPER_JSON` as the archive owner. The
     command creates the table and is idempotent; running it twice leaves the
     archive unchanged. An archive that predates schema 4 still needs
     `nivra archive backfill-quotes --config PAPER_JSON`.
  3. Import the corporate actions for every date your replays and research
     windows cover:
     `nivra archive import-corporate-actions --config PAPER_JSON ACTIONS.json`.
     A window that spans an ex-date with no recorded action is read exactly as
     archived, so import before you replay across it.
  4. Verify with `nivra archive check --config PAPER_JSON`: it reports schema
     version 5 and the new `corporate_actions` count.
  5. Start the controller. `exit-backtest` reports move to schema 3 because the
     report names the price basis and its unadjusted source hash; a research bar
     report's `input_bars_sha256` changes only for a window whose prices were
     restated, and its `coverage` block names the basis and actions applied.
- The cash and `NSE_FO` cost blocks changed shape, so a stored paper book and
  a recorded replay manifest from before this release no longer parse
  (`#69`). To move an installed host forward:
  1. Back up the paper config (`cp PAPER_JSON PAPER_JSON.pre-cash-costs`) and
     replace its `paper_costs` and `paper_costs_by_segment` blocks with
     `packaging/rust/paper-costs.fragment.json` (or review your own rates
     against `packaging/rust/CONFIGURATION.md#paper-costs`).
  2. Start a fresh paper book with the new costs: stop the controller, archive
     the old book directory, and start the session with the new config
     (`nivra resume --config PAPER_JSON --confirm-paper-review` after the
     reviewed session advance). A book cannot resume across the cost shape
     change.
  3. Verify `/api/v1/summary` reports the new `paper_costs` block, and check
     that the first cash fill's fee is at least 10 bps of its turnover on the
     buy side (delivery STT alone).
  4. Re-run affected strategy replays and after-cost research: every recorded
     fill now pays the statutory stack, so net P&L changes.
- No host step for the held-out acceptance gate (#70). The replay report gained
  a `holdout` and an `in_sample` block, so a new report has a new
  `report_sha256`; `engine_sha256`, `adapter_sha256`, `manifest_sha256` and
  `events_sha256` are unchanged, so registered strategies keep running and none
  needs a new replay. A `backtest` can only register from a window covering at
  least two sessions, and its newest third is graded out of sample; each
  completed attempt spends those dates, so the next different candidate needs a
  later closed session. `recent_archive` moves forward by itself, and the
  defaults are unchanged when `strategy_acceptance` is absent.
- To enable the paper risk policy on an installed host (#67):
  1. Back up `PLANNER_JSON` (`cp PLANNER_JSON PLANNER_JSON.pre-risk`) and copy
     the `"risk"` block from `packaging/rust/risk.fragment.json` into
     `PLANNER_JSON` (see
     [paper risk configuration](packaging/rust/CONFIGURATION.md#paper-risk-policy)).
  2. Validate the file with
     `nivra planner config-check --planner PLANNER_JSON --session YYYY-MM-DD`.
  3. Stop the controller (`nivra stop`), apply to the stopped book with
     `nivra config-apply --config PAPER_CONFIG --confirm-paper-review`, and
     resume (`nivra resume --config PAPER_CONFIG --confirm-paper-review`).
  4. Verify `/api/v1/summary` reports `"risk":{"enabled":true,...}` and the
     Overview dashboard shows `Paper risk`. If your webhook receiver filters
     alert names, allow `risk_reducing`. Historical replays without `"risk"` in
     their manifest continue using legacy uncapped semantics.
- Reinstall the [paper host services](docs/OPERATIONS.md#install-the-paper-host-services)
  so the unit picks up the new comments. `preflight` keeps checking the same
  things; it now names the lanes a missing credential strands and still exits
  zero. Run `nivra preflight --config PAPER_CONFIG` after deploying and read
  any `preflight_degraded` lines before the restart.
- Install the new release before the new paper unit, then copy the unit, run
  `systemctl --user daemon-reload` and restart `nivra-paper.service`. The unit
  is `Type=notify` and waits for `READY=1`, so an older `nivra` under it never
  becomes active and the start times out after `TimeoutStartSec=300`. Check
  that `systemctl --user show nivra-paper.service --property=Type,WatchdogUSec,NotifyAccess`
  reports `notify`, `2min` and `main`, and that
  `journalctl --user -u nivra-paper.service` shows no
  `systemd_notify_degraded` line.
- Restart `nivra-paper.service`. A book that already traded through an archive
  outage keeps its `archive_quote_gap` ticks; replay skips them and reads every
  archived receipt. Nothing needs to be rewritten.
- The updated binary uses the corrected embedded calendar on its next research
  tick. If the loop still waits, check the date details in the dashboard's
  research section or `SESSIONS_ROOT/research/loop.ndjson`.
- The overnight warning uses the existing `alert_webhook_file` and alert spool.
  If the receiver filters event names, allow `research_loop_stall`.
- Reinstall the paper service unit and enable the user services at boot. Follow
  [Install the paper host services](docs/OPERATIONS.md#install-the-paper-host-services).
- Reinstall the [PostgreSQL archive configuration](packaging/rust/postgres/README.md)
  and restart the cluster. Verify `max_connections=16` and `timescaledb.telemetry_level=off`.
- Copy the updated `agent/prompts` and `agent/skills` to the installed agent runtime.
- If startup recovers an operator stop, review the book before running
  `nivra resume --config PAPER_CONFIG --confirm-paper-review`. If a rollover was
  interrupted, repeat the [reviewed advance](docs/OPERATIONS.md#rollover).
- Replay affected strategies again because the updated engine can produce
  different fills and fees.
- The book adds checkpoint freshness metadata on upgrade. Checkpoints from
  before the change have unknown freshness. If the alert receiver filters
  event names, allow `held_quote_stale`.
- Provision `~/.config/nivra/release-allowed-signers` (`0600`) with the owner's
  offline release public key (`nivra-release namespaces="nivra-release" <pubkey>`)
  and set the same content in GitHub Actions `RELEASE_ALLOWED_SIGNERS`. When
  bootstrapping from `0.25.0`, pause `nivra-update.timer`, verify `release.json.sig`
  with `ssh-keygen -Y verify` and match the downloaded executable's basename and
  SHA-256 directly to `release.json` before backing up `UPDATER_CONFIG`, adding
  `"trusted_signers_file"`, running that verified binary's
  `update --tag vX.Y.Z --config UPDATER_CONFIG` (preserving `0.25.0` as
  `~/nivra-previous`), and restarting `nivra-update.timer` (#85).

## 0.25.0 — 2026-12-01

### Fixed

- Strategy replays stream full-universe session windows. The quote-event,
  observation, and byte caps apply to book-journal tapes (#57).

### Changed

- A quote-tape `backtest` runs in the background. It answers at once with a
  `task_id`; `backtest_status` reports `running`, `finished` or `abandoned`,
  and `backtest_result` returns the report. The job holds the research
  compute slot, runs at a lower CPU priority than the controller and records
  itself in the research workspace. A waiting lane turn no longer stops it,
  and `backtest_cancel` refuses it. Lane prompts and playbooks read finished
  replays in a later turn.
- Strategy replays run faster with identical fills and reports. Feature
  extraction and quote reduction convert decimals to `f64` without
  formatting text, the per-second universe ranking no longer clones rows or
  hashes a scan identity it discards, and scan state reuses its buffers.
  A second thread reads, checks and hashes tape events ahead of the replay.
  Held protection runs only when a held name has a fresh quote to sell into.
  The replay scans and ranks the next event while the strategy works on the
  current one.
- The strategy worker protocol is version 2. Each request is a JSON header
  line followed by the observation as a pickle of plain values, which Python
  loads about three times faster than JSON. A strategy receives the same
  objects as before.
- `candidate_compute.strategy.max_wall_ms` accepts up to 1,800,000 (30
  minutes).
- Archive-window replays stream typed quote rows instead of decoding broker
  receipts. The v4 archive records session VWAP and total buy and sell
  quantity. Reports hash typed events, so `events_sha256` changes. A window
  with pending legacy quote rows returns `archive_quote_backfill_required`.

### Upgrade

1. Stop the paper controller and update Nivra. Replace the agent runtime's
   prompts with this release's `agent/prompts`.
2. If background replay needs more time, raise
   `research_tools.candidate_compute.strategy.max_wall_ms` in the planner
   config, for example to 900000. Validate with `nivra planner config-check`
   and apply with `nivra config-apply`.
3. Run `nivra archive backfill-quotes --config PAPER_JSON` to upgrade the
   archive to schema 4 and fill the replay fields. If interrupted, rerun the
   command to resume.
4. Start the controller.
5. Backtest library strategies again. The replay adapter digest and the
   strategy runner changed, so entries report `strategy_adapter_changed`
   until a new replay accepts them, and that backtest repeats their model
   review.

## 0.24.1 — 2026-12-01

### Fixed

- The dashboard follows the controller into the next session. A controller
  that ran across midnight kept serving the previous day's model lanes,
  transcripts and research record, so today's turns did not appear. No
  upgrade step.
- Research tasks and archive-bar backtests work after the first session.
  The queue anchored its identity in the session that created it, so every
  later session refused it with `research_original_queue_missing`. The
  anchor now lives in `SESSIONS_ROOT/research-queue/`.

### Changed

- The equity lane rotates to the next fallback when `losing` fires and no
  replay favours the running strategy. On 2026-12-01 it kept a losing
  fallback all day because every replay was refused and regime fit was its
  only evidence.
- The research loop appends each change of state or reason to
  `SESSIONS_ROOT/research/loop.ndjson`.

### Upgrade

With the controller stopped, move the existing queue anchor next to the
sessions root:

```sh
mkdir -m 700 -p SESSIONS_ROOT/research-queue
mv SESSIONS_ROOT/*/model/research-queue-*.json SESSIONS_ROOT/research-queue/
```

Without the move, the queue reports `research_original_queue_missing`. To
start a fresh queue instead, move the `research_tools.queue` file and its
`.identity.json` aside.

## 0.24.0 — 2026-11-30

### Fixed

- Release recovery validates the immutable asset set and reports missing downloads.
- The Full socket ignores frames for keys outside its current subscriptions,
  including after a reconnect with no demand.
- The Research dashboard marks failed, invalid, and abandoned experiments as
  faults and uses the same trigger labels across the journal and model lanes.

### Changed

- The Upstox feed runs on two sockets, one mode each, because Upstox applies
  its V3 key limits per socket (#53, #52). Socket A streams the whole cash
  universe, the index keys and the derivative families' spots in LTPC mode
  (5,000-key limit), so every cash name streams. Socket B streams Full depth
  for held names, the tradeable Nifty chain, the shortlist and the
  derivative families (2,000-key limit). Each socket reconnects with its own
  backoff, and a socket that drops sends only its own keys back to REST.
- While socket B streams, the pushed Nifty chain replaces the 5 s REST chain
  read and is archived as an option poll every 5 s with each touch's
  original receipt. A held option with a fresh pushed quote skips the 2 s
  REST read, except on its expiry day.
- The scanner's REST read walks the universe for metadata only, paced so a
  walk ends within half of `metadata_stale_ms` (one read every 25 s for
  2,779 names at 500 keys a read). A name the socket has not priced takes
  its price from that read.
- `market_feed` health keeps its top-level socket A fields and adds
  `sockets.ltpc` and `sockets.full`, with keys, fresh keys, reconnects, tick
  rate, state and reason per socket, and per-family counts on socket B.
- The market archive (schema version 3) now owns each session's frozen cash
  instrument universe in `session_universes`. The controller stores the universe
  when preparing a session (and on startup when `wide-universe.json` is already
  present), `nivra archive import-book` imports `wide-universe.json` alongside
  the book's quote receipts, and `archive_window` paper replays read each
  session's universe from the archive rather than `<sessions_root>/<day>/wide-universe.json`
  while preserving `candidate_archive_instrument_changed` checks across
  sessions.
- Added `nivra archive import-universes --config PAPER_CONFIG [PATH ...]` to
  backfill `session_universes` from existing `wide-universe.json` manifests
  (scanning `sessions_root` and the configured session directory by default, or
  explicit book directories / files for pre-`sessions_root` layouts).

### Added

- `discovery.market_feed.derivatives` streams near-the-money index options
  and index futures as context: `underlyings`, `strikes_each_side`
  (default 10), `option_expiries` (default 2) and `future_expiries`
  (default 2). Keys, lots, ticks and expiries come from the session's BOD
  instrument master. Models see the families in `index_context.derivatives`,
  marked `tradeable: false`; the dashboard summary shows per-family counts
  under `market_feed.sockets.full.families`. Only Nifty options remain tradeable. Pushed family
  receipts are not archived yet (#55). The block is off and not serialized at its
  default, so existing policy digests and book bindings do not change.
- Breaking: the agent lanes split by kind of work, each with its own pi
  session, prompt, model and budget. A new `equity` lane chooses and
  supervises the cash strategy (`pre_open`, the open and pre-close reviews,
  `regime_changed`, `strategy_health`, `quiet`) and ends every turn with
  `strategy_select`, never `null` while fallbacks are configured. The
  `decision` lane is renamed `fno`: gated `fo_signal`, option fills and
  option risk, ending with `plan`; a cash buy is refused with
  `agent_fno_options_only` (was `agent_paper_decision_options_only`).
  `research` keeps requests, `strategy_search`, after-close, agenda, drift
  and the loop; a `strategy_search` that fires with `pre_open` now runs on
  research after equity's choice, and equity gets a `strategy_search_done`
  turn when it finishes. Fno and equity both preempt research and review.
  See [Model lanes](docs/AGENT.md).
- Per-trigger playbooks: `agent/prompts/tasks/<kind>.md`, registered in
  `rust/nivra-cli/src/runtime/agent/playbooks.rs`, give each trigger kind its
  lane, goal, checks, tools and terminal call. The brief carries them as
  `playbooks`; the lane prompts shrink to identity and rules. Equity briefs
  carry the strategy facts; research briefs carry the loop state as
  `research`.
- Dashboard: Model lanes shows equity, fno, gate and review. A new Research
  tab shows the research loop (moved from Strategies), research turns, ideas
  with experiments and findings, a read-only workspace browser and the
  trigger journal, from the new read-only `GET /api/v1/research` and
  `GET /api/v1/research/files?path=` routes.

### Removed

- The mixed-mode socket, its 2,000-key LTPC pool ranked by traded value, and
  the overflow REST price reads for names outside that pool.

Upgrade:

1. Stop the controller (between sessions) and run `nivra archive init --config PAPER_CONFIG`
   to migrate the market archive schema to version 3, then backfill existing sessions with:

   ```sh
   nivra archive import-universes --config PAPER_CONFIG
   ```

   If older sessions live outside `sessions_root`, pass their directories or
   `wide-universe.json` paths as extra arguments to `nivra archive import-universes`.

2. Update the planner for the two-socket feed (`max_connections: 1` with
   `depth_mode: "full"` still starts, keeping socket B closed with
   `feed_full_needs_two_connections` and depth on REST). Write a new planner file
   with these keys under `discovery.market_feed`:

   ```json
   "max_connections": 2,
   "derivatives": {
     "underlyings": [
       "NSE_INDEX|Nifty 50",
       "NSE_INDEX|Nifty Bank",
       "NSE_INDEX|Nifty Fin Service",
       "NSE_INDEX|NIFTY MID SELECT"
     ],
     "strikes_each_side": 10,
     "option_expiries": 2,
     "future_expiries": 2
   }
   ```

   Keep `mode: "ltpc"` and `depth_mode: "full"`, run
   `nivra planner config-check --planner NEW_PLANNER --session SESSION`, and apply
   it through the documented procedure (stop, `config-apply`, `resume`), or
   schedule it with `effective_from` and `previous_config`.
3. After the open, check `/api/v1/summary`: `market_feed.connections` is 2,
   `market_feed.sockets.full.state` is `streaming`, `full_fresh_keys` is
   above 0, and each family under `market_feed.sockets.full.families`
   reports futures and options.

The policy digest changes with these keys, so apply them only between
sessions.

Upgrade for the lane split (the planner config changes; the new lane key
changes the policy hash, which binds at the next rollover):

1. Copy `agent/prompts/` (now `fno.md`, `equity.md`, `research.md`,
   `review.md`, `gate.md` and `tasks/`) into the agent runtime's `prompts/`
   and remove the old `decision.md`.
2. In the planner's `agent.lanes`, rename `decision` to `fno` and add an
   `equity` lane with its own `model`, `daily_calls` and `daily_cost_usd`
   (see `packaging/rust/agent-settings.example.json`).
3. In `agent.triggers`, if present, move `decision.proximity_bps`,
   `decision.adverse_move_bps` and `decision.exit_score` to `fno.*`; move
   `decision.top_k`, `decision.pre_open_minute`, `decision.pre_close_minute`,
   `decision.regime_cooldown_ms` and `decision.strategy_health` to
   `equity.*`; and move `research.quiet_ms` to `equity.quiet_ms`.
4. Write the new file, run `nivra planner config-check`, apply it with
   `config-apply` and keep a `*.pre-lane-split` backup. The old pi session
   at `model/agent/pi/decision/` is no longer read; the next session starts
   fresh `fno/` and `equity/` sessions.

## 0.23.0 — 2026-11-30

### Changed

- The research workspace (`<sessions_root>/research/workspace/`) is one
  session-independent tree: `strategies/<name>/` (`STRATEGY.md`, `draft.py`,
  `draft.json`, host-written `versions/` and `replays/`), `experiments/`,
  `ideas/`, `findings/`, `notes/`, `journal/<date>/`, `skills/`,
  `skills-proposed/` and `scratch/`. The host rewrites `README.md`, a map of
  the tree, each time it opens the workspace. See
  [Workspace](docs/RESEARCH.md#workspace).
- Each configured `strategy_execution.fallback` gets a seeded
  `strategies/<name>/STRATEGY.md` (status `fallback`) and its shipped source
  and params under `versions/`.
- `backtest` (`candidate_submit`) takes a nullable `strategy` name. The host
  keeps each backtested version and its report under that strategy's folder
  (or under `task_key`) and returns the path as `workspace.path`.
- The overnight loop writes each experiment's source, params and state to
  `experiments/<campaign>/<n>/`. Review and after-close text also lands in
  `journal/<date>/review.md` and `after-close.md`.
- Breaking: the flat `scripts/` and `params/` directories are gone. Rankers
  live at `scratch/<name>.py` (`workspace_run`, `register-ranker --script`),
  strategy drafts at `strategies/<name>/draft.py`, and the autonomous
  `backtest` `source_path` must be one of those two. Research can no longer
  write `params/`, `versions/`, `replays/`, `journal/` or `experiments/`.

Upgrade: install the release and copy `agent/prompts/research.md` and
`agent/skills/` into the agent runtime. The first time the host opens the
research workspace it moves `scripts/` and `params/` into the tree and lists
every move in `notes/workspace-migration.md`; nothing is deleted. Pass
`--script scratch/<name>.py` to `nivra planner register-ranker` from now on.
No config change is needed.

### Fixed

- `idea_record` and `finding_record` now persist day-session research ideas
  and findings in `research.sqlite` even before the overnight loop has created
  a campaign (previously `idea_record` failed with
  `research_campaign_unavailable` and `finding_record` required an experiment
  id). Unattached ideas are stored with `campaign_id = NULL`, `research_history`
  continues to return them both before and after a campaign exists, and
  overnight proposal briefs surface them under `unassigned_ideas` (alongside
  `unassigned_findings`) so the loop can adopt them into the active campaign.

Upgrade: `research.sqlite` upgrades in place from schema v2 to v3 on open; no
manual migration step is needed.

## 0.22.2 — 2026-11-30

### Changed

- While `strategy_execution.fallback` lists a fallback, some strategy always
  runs. A lane stand-down (`lane_select` with no strategy) keeps the first
  fallback running and reports `strategy_lane_stood_down` as the reason, and
  `strategy_select` with `null` is refused with
  `agent_strategy_select_fallback_required`. Health reports the basis as
  `fallback`. Without fallbacks a stand-down still runs nothing.

Upgrade: install the release and copy `agent/prompts/research.md` into the
agent runtime's `prompts/`. No config change is needed.

## 0.22.1 — 2026-11-30

### Fixed

- With Nifty options loaded and one cash position open, REST reads ran at
  about 75 a minute, above the 1,800-per-30-minute read cap. The held-position
  protection read now skips cash holdings that already have a fresh pushed
  full-depth quote (that quote already protects them), and the Nifty chain
  read runs every 5 seconds instead of every 2. Option holdings keep the
  2-second held read, which also handles expiry.

Upgrade: install the release; no config change is needed.

## 0.22.0 — 2026-11-30

### Changed

- The decision lane and the gate work on Nifty options only. The decision
  lane wakes on gated `fo_signal` batches, option fills and option position
  risk. A cash `buy` in a decision plan is refused with
  `agent_paper_decision_options_only` (was
  `agent_paper_strategy_owns_cash_entries`, only while a strategy ran);
  sells and `revise_exit` on cash holdings still pass.
- The `entry_candidate` trigger and the hourly `hourly_top_k_changed`
  schedule turn are gone, with the `entry_score`, `entry_score_rise`,
  `persist_cycles`, `cooldown_ms` and `material_change` decision trigger
  settings and the brief's `entry_score_bar` and `entry_top_k`.
- The research lane owns the cash strategy: `pre_open`, the `open` and
  `pre_close` reviews, `regime_changed` and `strategy_health` run on research,
  and `strategy_select` moved to the research lane. A `strategy_search` that
  fires with the pre-open choice shares its turn.
- `quiet` now fires after `quiet_ms` with no fill (reason
  `no_trade_activity`), not after `quiet_ms` without a decision turn.

Upgrade: install the release and copy `agent/prompts/decision.md` and
`agent/prompts/research.md` into the agent runtime's `prompts/`. Remove
`agent.triggers.decision.{entry_score,entry_score_rise,persist_cycles,cooldown_ms,material_change}`
from any planner that sets them, or it fails to load. The policy digest of a
planner without them does not change.

## 0.21.2 — 2026-11-30

### Fixed

- v0.21.1 raised the defaults of `quote_keys.max_keys` and
  `market_feed.rest_batch_size` to 500. Both are serialized into the book
  binding and the planner policy digest, so v0.21.1 refused an open book with
  `original_paper_book_changed` and rolled back. The defaults are 200 again;
  500 remains the allowed maximum. A test now pins these defaults.

Upgrade: install the release. To read 500 keys per scanner request, set
`quote_keys.max_keys: 500` in the paper config and
`discovery.market_feed.rest_batch_size: 500` (or `discovery.scan_batch_size`
without a feed) in the planner, and let them bind at the next session's
rollover. Do not install v0.21.1.

## 0.21.1 — 2026-11-30

### Changed

- The full-depth stream's 2,000-key LTPC pool now takes the names with the
  highest mean daily traded value in the archive history window, not the
  first 2,000 by instrument key. Names without history go last. The feed
  starts once the controller has loaded that history.
- Scanner REST reads now spend most of their requests on the names outside
  the stream, with the universe metadata walk paced to finish within half of
  `market_feed.metadata_stale_ms`. With about 780 unstreamed names each one
  gets a new price every 16 to 32 seconds instead of about every 2 minutes, at
  the same request rate.
- One REST quote read may carry up to 500 keys, the Upstox limit:
  `quote_keys.max_keys`, `market_feed.rest_batch_size` and
  `discovery.scan_batch_size` allow 500 (was 200).
- `nivra research-loop tick` reports
  `{"status":"skipped","reason":"controller_running"}` and exits 0 while the
  controller runs, so `nivra-research-loop.service` no longer shows failed
  every 30 minutes.

Upgrade: do not install; use 0.21.2.

### Fixed

- Nifty options never prepared: Upstox sends `freeze_quantity` as a whole
  float (`1755.0`) in the option contract API and the BOD master, and every
  contract was refused, so the options sleeve and the gate lane stayed idle
  with `option_contracts_empty`. A whole float is now read as the same count;
  a fractional one is still refused.

## 0.21.0 — 2026-11-28

### Changed

- Redesigned the dashboard from scratch on a calm, low-contrast OKLCH
  palette with a bundled Inter font, Tailwind CSS tokens, Radix primitives
  and quiet motion. Every page is new. The model lanes open a full-height
  conversation reader at `#/lanes/<lane>`, with model text rendered as
  formatted markdown. A light theme is in the command palette. Live mode now
  shows one top-bar chip instead of a band. See the design section in
  `docs/DASHBOARD.md`.
- The binary serves one more static asset, `/inter.woff2`. Upgrade: install
  the new release as usual; no config change is needed.

### Added

- Strategy health triggers wake the decision lane when a running paper
  strategy is idle despite fresh prospects, losing, lagging replay, failing,
  or often refused. The lane can also recheck a blocked executor or fallback
  when an eligible strategy exists.
- Capture the verified Nifty option master, spot, chain touches and gate
  verdicts in the market archive.
- Compare prospect rankings with the frozen gate in a separate virtual
  options sleeve after an exchange session seals.
- Cash equity research uses content-addressed archive input, three monthly
  folds and one sealed confirmation of a frozen finalist. The research and
  ordinary compute lanes share a slot. Paper registration still follows
  accepted, reviewed quote replay.
- Run one reviewed strategy in a separate forward-test book, using the same
  market receipts as the active paper strategy. The decision brief,
  `shadow_status`, and the Strategies dashboard show the evidence.
- Protect inherited positions across strategy switches. The opening strategy
  stays with the position until it is flat.

### Fixed

- The autonomous research loop no longer stays blocked on `waiting_for_tape`
  over a weekend when the latest sealed session's daily bars will not be
  archived until the next pre-open window. When `last_sealed` is not covered
  yet, it walks back up to 5 trading sessions to freeze the campaign on the
  newest session with archived daily-bar coverage, reports
  `tape_state: "using_previous_tape"` and `tape_session` in `research_loop`
  status and the Operations dashboard panel, and falls back to
  `waiting_for_tape` only when nothing within 5 sessions qualifies.
- After `nivra rollover --open-fresh-book` moves `current.json` to
  `current.before-SESSION.json`, `history-backfill`, `readiness` and
  `research-loop tick` resolve the pending session and its predecessor's cached
  universe from `fresh-book.json` (reporting `lifecycle.status:
  "pending_fresh_book"` in `readiness`), and outdated configs or missing files
  return specific snake_case codes (`session_pointer_pending_fresh_book`,
  `paper_book_missing`, `history_universe_unavailable`) instead of the masked
  `paper_runtime_unavailable`.

### Upgrade an installed paper host

1. Install a build that includes these changes and refresh the agent prompts.
   The research database adds the forward-test tables when the controller opens
   it; open paper positions recover their opening strategy from the fill
   ledger, and old `bars-v1` campaign records remain in `research.sqlite`.
   During an off-hours window, run `nivra archive init --config PAPER_CONFIG`
   to upgrade TimescaleDB to schema 2, then run
   `nivra archive check --config PAPER_CONFIG`.
2. Confirm the effective paper config has `nifty_options.enabled`,
   `market_archive`, `sleeves.cash.capital`, `sleeves.options`, and
   `paper_costs_by_segment.NSE_FO`.
3. Keep a `*.pre-offline-qualification` copy of the planner file. Set
   `autoresearch.campaign.name` to a fresh name such as `bars-v2`, remove the
   two day-count settings from the old campaign block, set
   `autoresearch.campaign.embargo_sessions` to 1 or to the declared label
   horizon, confirm `strategy_execution.enabled`, `autoresearch.enabled`,
   `autoresearch.forward_sessions_paper` (1), and the gate and research lanes
   are configured. Health triggers use defaults when
   `strategy_execution.enabled` and the decision lane are configured
   (`agent.triggers.decision.strategy_health` overrides). Run
   `nivra planner config-check --planner NEW_PLANNER --session SESSION` and
   apply it using
   [the open-book procedure](docs/OPERATIONS.md#change-the-planner-policy) or
   `config-apply` for a closed book.
4. Replay any strategy version you want to use on the updated engine, then
   restart `nivra-research-loop.timer` and the paper service before the next
   exchange session with the fresh-book config. During the session, check for
   `strategy_health` in the dashboard's lane history or in
   `model/agent/triggers.ndjson`, and `strategy_execution.forward_shadow` in
   `/api/v1/summary`. After the session, run
   `nivra archive option-coverage --config PAPER_CONFIG --session YYYY-MM-DD`,
   and check `research_loop.campaign`, `research_loop.holdout`, and
   `research_loop.options` in `/api/v1/summary` or
   `nivra research-loop --config PAPER_CONFIG status`. The options stage
   reports `option_tape_unavailable` until the captured evidence supports replay.

## 0.20.1 — 2026-11-28

v0.20.0 was tagged but never published: a test failed on the CI runner. This
release ships the same code.

### Upgrade an installed paper host

Follow the 0.20.0 steps below with `--tag v0.20.1`.

### Fixed

- A strategy-cycle test asserted the worker's readiness event with a zero
  wait, which raced the worker's I/O thread on a loaded runner. It now waits
  up to five seconds.

## 0.20.0 — 2026-11-28

The research lane remembers across daily books and runs a bounded
autonomous research loop overnight: one idea, one strategy, one frozen
evaluation, then a recorded verdict.

### Upgrade an installed paper host

1. Install the release. The first research-loop step creates
   `SESSIONS_ROOT/research/` (`research.sqlite`, `objects/`, `jobs.sqlite`,
   `workspace/`) and copies every dated book's workspace scripts, notes and
   skills into it once. Book skills become proposed drafts. Old books stay
   unchanged.
2. Write a new planner file with the `autoresearch` block from
   `packaging/rust/autoresearch.fragment.json`. It needs the `workspace` block
   enabled, `research_tools.candidate_compute` enabled, `market_archive` in
   the paper config and a `review` lane. Optionally set the research lane
   model to `openai-codex/gpt-6.2-sol` as in `agent-settings.example.json`.
   Keep the old file as `*.pre-autoresearch`, run
   `nivra planner config-check --planner NEW_PLANNER --session SESSION`, then
   apply it with `config-apply`. The block does not change the policy hash.
3. Install the timer for the hours the controller is down:
   `cp packaging/rust/nivra-research-loop.{service,timer} ~/.config/systemd/user/`,
   `systemctl --user daemon-reload` and
   `systemctl --user enable --now nivra-research-loop.timer`.
4. After the next seal, check `research_loop` in `/api/v1/summary` or run
   `nivra research-loop --config PAPER_CONFIG status`. Expect
   `waiting_for_tape` until the archive holds the sealed session's daily bars,
   then proposals and verdicts.
5. `nivra planner register-ranker` now takes `--sessions-root` instead of
   `--book`; the script resolves in the research workspace.

### Changed

- The research lane's workspace moved from `<book>/workspace/` to the
  persistent `<sessions_root>/research/workspace/` with `scripts/`,
  `params/`, `notes/`, `skills-proposed/`, `skills/` and
  `reference/strategies/`. The decision, review and gate lanes keep the
  book's workspace. Rust names each lane's skills directory in the turn, so
  pi discovers reviewed research skills; drafts stay out of discovery until a
  review-lane turn approves them and Rust installs them.
- New research tools `research_history`, `idea_record` and `finding_record`
  read and write `research.sqlite`: ideas, experiments with every loser,
  findings, cell incumbents and approved procedures.
- The research loop runs from the seal until 08:30 IST and all day without a
  session, one job at a time, yielding to decision work and memory pressure.
  It freezes a campaign (365 days of daily bars ending on the last sealed
  session, the last 90 scored, ₹5,000 capital, paper costs, cash as the
  comparator), reserves each trial, its day slot and its submission key in
  one transaction, keeps only what beats its parent, the cell incumbent and
  cash after costs, and counts every trial against a cap of 60. Day ceilings:
  30 variants, 60 turns, 200 calls and USD 8. A quote-replay experiment that
  passes acceptance still registers in the library directly.
- `nivra research-loop` steps the loop off-hours (`tick`), prints its state
  (`status`), and backs up (`backup --to`) or checks (`verify --root`) the
  record.
- Bar reports carry the scored split's daily net P&L and its maximum
  drawdown in bps.
- The dashboard's operations page shows the research loop: what it does or
  why it waits, today's allowance, trials used and the latest verdict.
- The research prompt no longer says every backtest is asynchronous: quote
  replays answer inside the call and only `archive_bars` runs are jobs.

## 0.19.0 — 2026-11-28

The book splits its capital into a cash sleeve for the stock strategies and
an options sleeve for Nifty options, and the runtime sizes every buy from its
sleeve and the live book instead of a fixed `order_rupees`.

### Upgrade an installed paper host (breaking)

The book format, the paper config and the strategy action ABI change. A book
of the old format cannot be carried, so the next session opens a fresh book in
the same sessions root. The closed book and the strategy library stay. The
source book must be closed, flat and not halted.

1. Stop the paper service and the update timer, and check the closed book:

	```sh
	systemctl --user stop nivra-paper.service nivra-update.timer
	sqlite3 "$SESSIONS_ROOT/$(jq -r .session "$SESSIONS_ROOT/current.json")/paper.sqlite" \
	  "SELECT json_extract(body,'$.closed'),json_extract(body,'$.halted'),json_extract(body,'$.positions'),json_extract(body,'$.cash') FROM state WHERE id=1"
	```

	Expect `1|0|{}|CASH`. Anything else needs review before you go on.
2. With the current paper config unchanged, install the release with
   `nivra update --tag vX.Y.Z --operator-stopped --confirm-paper-review --config UPDATER_CONFIG`.
   The installed updater reads that config, and the new binary refuses it
   (`config_invalid`) until step 3. The service stays stopped.
3. Copy the paper config to `PAPER_CONFIG.pre-sleeves`. In a new file, set
   `session` and `previous_session` to the next trading session and the
   closed one, `directory` to `SESSIONS_ROOT/SESSION`, `capital` to `"10000"`,
   and add `sleeves` and the `NSE_FO` costs from
   `packaging/rust/paper-current.example.json`
   ([capital sleeves](packaging/rust/CONFIGURATION.md#capital-sleeves-and-sizing),
   [F&O paper costs](docs/reference/NSE_FO_PAPER_COSTS.md)). Keep
   `nifty_options.enabled: true`. Move the new file into place and check it
   with `nivra readiness --config PAPER_CONFIG`.
4. Open the fresh book:
   `nivra rollover --config PAPER_CONFIG --open-fresh-book --confirm-paper-review`.
   It writes `fresh-book.json` in the new session directory and renames
   `current.json` to `current.before-SESSION.json`.
   [Fresh book](docs/OPERATIONS.md#open-a-fresh-book-beside-a-closed-one)
5. Refresh the pi agent runtime (`npm run build --prefix agent`) so the
   decision lane gets the new `plan` schema and the `strategy-abi` skill.
6. Start `nivra-paper.service` and `nivra-update.timer`. In
   `/api/v1/summary`, `capital` is `10000` and `sleeves` lists `cash` and
   `options` with `5000` each. The dashboard's Paper account panel shows
   Stock strategies and Nifty options.
7. Re-backtest library strategies. The adapter digest changed, so entries
   report `strategy_adapter_changed` until a new replay accepts them.
   Configured fallbacks run meanwhile. Record the changed keys in `.vm/`.

To roll back, stop the service, restore `PAPER_CONFIG.pre-sleeves`, rename
`current.before-SESSION.json` back to `current.json`, move the new session
directory aside and roll back the release with `nivra update --tag`.

### Changed

- **Capital sleeves.** `Portfolio.initial_allocation` becomes an
  append-only `allocations` ledger. Each sleeve's cash is its allocation plus
  its sells, minus its buys and fees. A buy spends only its own sleeve's cash
  (`insufficient_cash`), and reconciliation refuses a buy that overdrew it
  (`sleeve_cash_overdrawn`). Drawdown halts stay book-level.
- **Config.** The paper config needs `sleeves`, each with `capital`,
  `risk_per_trade_bps`, `max_position_bps`, `max_positions` and
  `min_order_rupees`. Their capitals must add up to `capital`
  (`sleeve_capital_sum_mismatch`). `nivra setup` takes `--cash-capital` and
  `--options-capital` instead of `--capital`.
- **Sizing.** Every buy needs a stop below its `max_price`. The runtime buys
  the most whole lots whose loss to the stop, with fees and exit slippage,
  fits the sleeve's risk budget, within the position cap, the sleeve's cash
  and, for strategies, the displayed depth. Options size to the contract lot.
  Refusals: `sleeve_positions_full`, `size_below_lot`,
  `sleeve_cash_insufficient`, `size_below_min_order`,
  `size_stop_not_below_price`, `sizing_policy_exceeded`,
  `action_stop_required`.
- **Action ABI.** Actions lose `rupees` and gain an optional `conviction` in
  (0, 1]. A strategy buy never names units (`action_strategy_buy_units`). A
  decision-lane buy may, capped by the policy. The strategy observation
  replaces `cash` with `book` and `sizing`. The eight action strategies,
  `check_actions.py` and the replay fixture follow, and `order_rupees` and
  `max_positions` leave the params files. Replays take an optional `sizing`
  policy; research replays use the config's cash sleeve and its capital.
- **F&O costs.** The example config models an Upstox Nifty option order:
  ₹23.60 per order, 4.50434 bps on a buy, 19.20434 bps on a sell (0.15% STT),
  5 bps slippage. See [F&O paper costs](docs/reference/NSE_FO_PAPER_COSTS.md).
- **Decision brief and dashboard.** The brief, `/api/v1/summary` and
  `/api/v1/portfolio` report each sleeve's capital, cash, equity, P&L and open
  positions. `nivra agent-check` sizes a cash and an option buy.
- **Fresh book.** `nivra rollover --open-fresh-book` opens a new session's
  book beside a closed, flat predecessor in the same sessions root.

## 0.18.0 — 2026-11-27

Strategies react to fresh pushed quotes for candidates they nominate, and a
strategy switch takes effect in milliseconds. No upgrade step beyond installing
the release; add a `params.promotion` rule to a strategy to nominate its own
candidates, otherwise the ranker fills the slots.

### Changed

- Action strategies can nominate up to 20 cash candidates with a price-only
  rule in `params.promotion`. Holdings stay subscribed and the ranker fills
  spare slots. The summary reports how many nominees have fresh full depth.
- Full-depth updates start strategy calls without waiting for a rank pass.
  An update during a call requests one follow-up on the latest state. Each
  call includes at most 20 prospects plus holdings. Archive replay uses
  the same nomination and receipt-triggered selection rules.
- Strategy choice publications trigger background worker startup. The first
  call for a replacement waits for its ready event. A stand-down revokes the
  active call immediately. The summary reports switch-to-first-call latency.

## 0.17.0 — 2026-11-27

Strategy actions reach the execution gate in about 130 ms instead of 2 to 3 s,
and strategies get fresh quotes and complete features for their candidates.

### Upgrade an installed paper host

1. Install the updated binary. The book creates its bounded strategy timing
   table on the first completed call. Back up the active planner file with a
   `.pre-full-depth` suffix.
2. Set `discovery.market_feed.mode` to `"ltpc"` and
   `discovery.market_feed.depth_mode` to `"full"` in a new planner file.
   Keep `max_connections` at 1. `shortlist_size` defaults to 40.
3. Run `nivra planner config-check --planner NEW_PLANNER --session SESSION`.
   Point `planner_config` in the paper config at the new file and use the
   reviewed `config-apply` procedure. During the next open session, check
   `market_feed.full_fresh_keys` in `/api/v1/summary`.
   [Planner policy changes](docs/OPERATIONS.md#change-the-planner-policy)
4. Re-backtest and register action strategies against the new strategy
   adapter digest. Existing entries keep their history and need new reports
   before they can run on this build.

### Changed

- Strategy replies notify the paper controller as soon as they arrive.
  Held-quote reads use a separate worker. Rank, scan, and depth reads keep
  their configured cadences.
- The summary API reports strategy latency percentiles from quote to gate.
- Upstox full-mode subscriptions supply paper strategies with displayed depth,
  session VWAP, book imbalance, and relative volume. The original source and
  receipt clocks still have to pass the two-second gate.
- Quote tapes preserve the archived VWAP, book totals, and touch. Archive-backed
  tapes include pre-session average daily volumes. Rebuild tapes to pick up
  these fields. The execution tape ceiling is now 32 MiB.

## 0.16.0 — 2026-11-27

### Upgrade an installed paper host (breaking)

1. Install the release and deploy the rebuilt `nivra` binary and updated `agent/` runtime (`npm run build --prefix agent`).
2. **Owner override of sandbox guard:** `strategy_actions_v1` scripts now
   require a top-level `on_observation(obs)` entry point (adapter digest changed)
   and run on a persistent hardened Python worker (`python3 -I -S -B`, rlimits,
   Landlock, seccomp, no bubblewrap) instead of per-call `bwrap`. Remove old
   v1 entries under `<sessions_root>/strategy-library/entries/` (or re-backtest
   strategies so `entry_version: 2` entries with passing `reviews/` records are
   written).
3. Ensure `strategy_review` or `agent.lanes.gate` is configured in the planner
   so the review gate can approve new candidate strategies. Optionally tune
   `strategy_execution.call_deadline_ms` (default `250`).

### Changed

- **Persistent hardened strategy worker & `StrategyHost` pool.** Replaced per-call
  bubblewrap spawning for `strategy_actions_v1` with persistent `python3 -I -S -B`
  workers (`on_observation(obs)`), lockstep sequence-checked NDJSON framing,
  one-time OS hardening in `pre_exec` (closed fds `>= 3`, `setpgid`, memory/fd/fsize/core
  rlimits without lifetime `RLIMIT_CPU`, `PR_SET_NO_NEW_PRIVS`, Landlock, and
  seccomp), monotonic per-call deadlines, exponential backoff/quarantine, and
  a `StrategyHost` pool with non-blocking hot swap and in-transaction
  `activation_generation` + `choice::choose` verification.
- **Two-stage strategy review gate.** Every `strategy_actions_v1` script must
  pass a deterministic Python AST import/attribute check (`ast_check.py`) plus
  an ephemeral tool-less model security review (`strategy_review` / `gate` lane),
  bound to exact `source_sha256`, `runner_sha256` and `review_policy_sha256`
  digests (`entry_version: 2`).
- **Removed** `nivra_sandbox::run_document` (one-shot action-strategy bubblewrap helper).

## 0.15.1 — 2026-11-27

**Fixed:** a decision-lane strategy choice now counts only under the planner
policy it was made under. A stand-down recorded before fallbacks were
configured kept blocking them after `config-apply`. Each `lane_select` records
the policy digest; older records count under no policy. No upgrade step.

## 0.15.0 — 2026-11-27

A strategy runs from the open, and the gate screens F&O.

### Upgrade an installed paper host

1. Install the release (stop, `update --operator-stopped`, or the updater
   after the close). No book or data migration.
2. In the planner, set `strategy_execution.fallback` to the shipped action
   strategies you want as fallbacks, best first (for example
   `["bollinger_reversion"]`), run `nivra planner config-check`, then apply it
   with `config-apply` and keep a `*.pre-fallback` backup.
3. Keep `nifty_options.enabled: true` with the `NSE_FO` fee schedule in the
   paper config; without it the gate lane never runs.
4. Refresh the pi agent runtime on the run host so the new prompts and the
   `strategy-library` skill load.

### Added

- **09:00 strategy choice.** At `agent.triggers.decision.pre_open_minute`
  (default 540, 09:00 IST) the decision lane picks today's strategy: an
  accepted library version, a configured fallback, or none. When nothing
  accepted can run, research gets a `strategy_search` task that replays the
  shipped strategies over the last `recent_archive_sessions` (default 3)
  closed sessions and registers what passes acceptance.
- **Fallback strategies.** `strategy_execution.fallback` lists shipped action
  strategies to run while no accepted version can. A fallback is labelled
  `fallback:<name>` on actions, fills, refusals, briefs and the dashboard and
  goes through the same execution gate. An accepted version, an owner pin or a
  lane stand-down stops it.
- **F&O gate.** The gate lane wakes on `fo_signal` triggers (Nifty spot,
  near-money premium or open-interest moves on tradable contracts) and hands
  the decision lane up to five ranked option prospects, checked against the
  option universe, as `gate_prospects`. Thresholds are under
  `agent.triggers.fo`. Cash entry candidates go straight to the decision lane.
- Every build ships `strategies/`; lane workspaces get it read-only under
  `reference/strategies/`. `action-bench` replays action strategies over
  archived quote tapes (`strategies/BENCHMARK.md`).
- `AGENTS.md` rules: configuration follows the owner's intent; codebase
  structure and change rules.

### Changed

- `regime_changed` supervision turns fire whenever strategy execution is on.
- A replay on the current build replaces an acceptance made by an older build.

## 0.14.1 — 2026-11-27

**Paper fills must carry their fee policy and benchmark price.** Every fill
stores `costs` and `expected_price`, and reconciliation re-derives each fee
(#50). Before upgrading, check the stopped book: every fill in
`state.body.fills` must have both fields. If one does not, close the book flat
with the previous binary and start a fresh paper book with
`nivra setup --confirm-fresh-paper`. See
[configuration](packaging/rust/CONFIGURATION.md).

**Removed** virtual observation tape events, the unused `research_quotes`
paper tick, placeholder Health activity metrics, unused market and research
APIs and three Cargo dependencies. Quote staging no longer has a test-only
bypass.

**`nivra update` installs `nivra-analysis`.** The updater fetches the
published `nivra-analysis-x86_64-unknown-linux-musl` asset with its checksum,
checks it, and installs it as `nivra-analysis` beside `nivra` in the release
directory, listed in `SHA256SUMS`. Archive bar jobs on an updater-managed host
no longer fail with `archive_bars_worker_unavailable`. The controller now
looks only for `nivra-analysis`; the long asset name is no longer a fallback.
Releases installed by an older updater have no worker. Update to the next
release to get one. An older release can still be reactivated as a rollback.

## 0.14.0 — 2026-11-27

A cleanup release. Market data lives only in the TimescaleDB archive, the
research lane evaluates only strategies, and about 34,000 lines of retired
code are gone.

### Upgrade an installed paper host

1. Stop the book with the open-book sequence in
   [operations](docs/OPERATIONS.md#change-the-planner-policy) before you
   switch binaries.
2. Remove `history_directory`, `prior_config`, `keep_full_quote_bodies` and
   `max_quote_body_bytes` from the paper config. A config that still has them
   fails with `config_invalid`. Paper operation requires `market_archive`; run
   `nivra archive init --config PAPER_CONFIG` if it is new.
3. In the planner, remove `abi`, `replay`, `max_result_bytes`, `limits`,
   `helper_path`, `unit_open_files`, `execution` and `observation` from
   `research_tools.candidate_compute`, and any `archived_feature_snapshots`
   dataset. Add `candidate_compute.strategy` to keep the `backtest` tools (see
   [research](docs/RESEARCH.md#in-the-research-lane)). Check it with
   `nivra planner config-check`, then run `config-apply` and `resume`.
4. Check that the book stores `initial_allocation`:
   `sqlite3 PAPER_BOOK "SELECT json_extract(body,'$.initial_allocation') FROM state WHERE id=1"`.
   If it prints nothing, start a fresh paper book.
5. Replay registered library strategies with this build. Entries from older
   builds report `strategy_adapter_changed` until a new replay accepts them.
6. Optional: shrink closed books with
   `nivra archive import-book --rewrite --config PAPER_CONFIG BOOK_DIR`.
   Queued ranker jobs and experiment-lifecycle tables from older builds are no
   longer read; the [research guide](docs/RESEARCH.md#in-the-research-lane)
   lists the tables you can drop.

### Added

- `backtest` with an `archive_bars` dataset runs one strategy over years of
  daily or minute NSE bars as a research job, with separate training and test
  results. The archive-window replay is configurable up to 60 days
  (`max_archive_window_days`).
- A pinned, read-only Python research environment (numpy, pandas, scipy,
  statsmodels, scikit-learn) for sandboxed strategies: `nivra research-env
  build|verify` and the planner's `research_env` block.
- 15 bar strategies and 8 action strategies under `strategies/`, with
  `nivra-tools bar-bench` and a leaderboard on 13 months of NSE data in
  `strategies/BENCHMARK.md`. Most lose money after costs.
- The pi agent loads research skills from `agent/skills/` and the book
  workspace's `skills/`.
- Dashboard charts read past sessions and multi-day history from the archive.

### Fixed

- A paper buy that adds to a held position no longer drops its stop, target
  and time exit.
- A protective exit blocked by thin bid depth sets health to
  `held_exit_depth_insufficient` on every pass instead of failing silently
  (#49).
- The dashboard checks the bearer token before it reads a request body.
- Quote receipts are staged durably before the book writes their archive
  reference. Future-dated quote observations are excluded. Journal time
  bounds apply before the row limit. Download exclusions match coverage.
- Strategy replays count a tape date only when the strategy ran that day.
- A leftover `planned-restart.next` file after a crash no longer blocks the
  planned-restart notice.
- Dashboard: daily axes show IST dates, zoom resets when the instrument or
  range changes, series reads retry after an error, archived sessions no
  longer show today's realized P&L, and the response cache is bounded.

### Removed

- Ranker candidate backtests, prospective observation, cross-session
  continuation and the experiment lifecycle ledger, with the
  `candidate-supervise`, `experiment-lifecycle` and `scorer-compare` commands
  and the `cost_aware_momentum` ranker.
- The `orchestrator`, `strategy-scorer`, `protection-gap`, `service-review`,
  `loopback-tunnel-text`, `novel-evaluate`, `memory-check`,
  `protection-timings` and `protection-diagnostics` commands and their
  library code.
- Dashboard routes `/api/v1/positions`, `/orders` and `/tools`, and the
  observation, measurement and continuation panels.
- Offline quote compaction, the LTPC frame database, the original-install
  config chain and the single-instrument book format.

## 0.13.1 — 2026-11-26

Publishes the 0.13.0 changes below. The 0.13.0 tag failed the release-link
check and was never published.

## 0.13.0 — 2026-11-26

**Strategy acceptance now defaults to three tape dates.** Configure an
`archive_window` dataset and replay strategies across at least three
reviewed NSE sessions. Update all quote writers to this build before pinning
archive windows. Replay a new source revision or parameter set to register
an entry with this build's replay adapter hash. See [research](docs/RESEARCH.md#strategy-replay).

**Breaking history change.** TimescaleDB now stores daily and minute candles,
coverage, and receipts. Set `market_archive`, run
`nivra archive init --config PAPER_CONFIG`, then run
`nivra archive import-history --config PAPER_CONFIG HISTORY_DIR` against your
former history folder. Check the result with
`nivra history-backfill --config PAPER_CONFIG --check-only`. The import
preserves the source files. Paper configs that do not use history can still omit
`market_archive`.

Remove `--output` and `--receipts-only` from `history-download` and
`--history` from `exit-backtest`. Exit reports now count archived daily bars.
Use `nivra archive export-daily-history`
to build daily research datasets. See [operations](docs/OPERATIONS.md#move-an-existing-history-folder-to-timescaledb).

**Quote capture moves to TimescaleDB.** With `market_archive` configured, the
controller writes bulk REST quote bodies and normalized observations to the
archive, and the paper book keeps a reference row in their place. Executable
receipts that fills, protection and plan checks cite stay in the book. Run
`nivra archive init --config PAPER_CONFIG` before starting the controller, and
keep the archive configured when replaying books that contain references.
`nivra archive import-book --config PAPER_CONFIG BOOK_DIR` copies a closed
book's quote bodies into the archive without changing the book.

**Retention shrinks closed books after archiving.** With `market_archive`
configured, `nivra retention --apply` replaces a closed book's bulk quote
bodies with archive references once TimescaleDB holds a receipt with the same
SHA-256 and receipt time, then vacuums the book. Run `nivra archive import-book`
on older closed books first and check `kept_missing_archive_quotes` in the
`--dry-run` summary. See [operations](docs/OPERATIONS.md#shrink-closed-books-after-archiving-quotes).

**Dashboard history from the archive.** The instrument chart has a range
picker for past sessions and multi-day history. Minute charts cover up to 14
days and daily charts up to 366 days, read from TimescaleDB on request. Live
sessions still stream over SSE.

## 0.12.8 — 2026-11-26

A pre-open history pass no longer parks a session it cannot start (#27). A
`PARTIAL` pass with no ready instrument keeps its bounded attempt running
instead of ending the retry schedule, so the controller never sits out the day
waiting for a pass that will not come.

A missing day counts as an empty gap only when the provider answered past it, or
answered no bar at all for that instrument. Listing and suspension gaps still
stop retrying; the days after the last bar the provider returned stay fillable,
so a bar that is published late is never written off. `covered_empty_bars` and
`retryable_missing_bars` now mean what docs/MARKET_DATA.md says they mean.

The guides no longer describe a pending-order guard that paper never had.

## 0.12.7 — 2026-11-25

Nivra now follows an algorithms-first direction: models research and write
paper strategies, and code executes them. See docs/DIRECTION.md and #44. The
guides are rewritten, shorter and checked against the source.

- Nifty options can load. The option spot now comes from the index feed point
  for the underlying, with the original receipt as the two-second freshness
  clock (#38).
- The decision brief states the book's paper cost rates per segment, and the
  prompt warns that stops and targets inside the round-trip cost lose (#37).
- Every execution-gate refusal records an exact reason, such as a stale quote,
  a price above the cap or too little depth, in a new `planner_refusal` table.
  The dashboard shows it in plain words (#28).

## 0.12.6 — 2026-11-25

An idle dashboard tab uses far less bandwidth during market hours (#33).
Projection revisions hash content only, without per-loop clocks, ages, loop
counters or feed tick counters, so a page refetches a projection only when it
changed. `summary_changed` fires at most once a second when a revision moves,
and every 5 s otherwise so summary figures stay current; the scanner revision
moves at most every 15 s. `/api/v1/health` revalidates on content, so a repeat
read returns 304 while only ages differ. The event stream is gzipped when the
browser accepts it. The Lanes thread reloads only when a turn lands, through a
new `agent_turns` revision. The Health page ages quote and loop times locally
from the summary.

## 0.12.5 — 2026-11-25

The dashboard reads in plain language. Code names, internal field names,
`NSE_EQ|` keys and full hashes give way to short labels, symbols and
eight-character IDs with the full value on hover. Repeated disclaimers are
gone; the few safety facts an operator needs, such as "an acknowledgement is
not a fill", stay as one short sentence. Tables hide columns that are empty
for every row. Only the mode pill says Live; the stream indicator says
Streaming.

In the Lanes tab, tool calls show plain names and argument values, only
failed or unfinished calls carry a tag, and decision answers say how many
trades were proposed. The trigger message holds only the trigger, with its
time, reason and a brief icon below it.

## 0.12.4 — 2026-11-25

The Lanes tab shows each pi lane as a chat. Browser-style tabs switch between
the decision, gate, research and review lanes, and a side-by-side layout shows
two at once. Each trigger appears as a message with its time, reason and
instruments, and the full brief folds beneath it. The model's thinking and
each tool call are single lines that expand to the full arguments and result.
Answers carry the gate verdict, the validated plan or the turn error. Lane
stats sit below the thread, and the session charts fold into one section.

`GET /api/v1/agent/transcript` serves a lane's pi session transcripts
read-only, capped by the dashboard transcript limits. The Lanes tab no longer
reports a healthy journal as unreadable: it requested more turns than
`/api/v1/agent` allows.

## 0.12.3 — 2026-11-24

The dashboard explains its state. A banner at the top of each page says when
the controller is starting, the book is halted or stopped, the session has
closed, sources are missing, or the dashboard runs research only, and links
to the next useful section. A research-only Overview lists the sections that
work without a paper book instead of empty values. Empty, unavailable and
failed views have distinct boxes, and a strip with no recorded values shows
one empty state.

The unlock page names the failure: a rejected token, an unreachable dashboard
or a dashboard error. The workspace has a brand mark and favicon, page
metadata that keeps it out of search indexes, higher text contrast, and
entrance and data-arrival animations that respect reduced motion.

## 0.12.2 — 2026-11-24

The updater now leaves the paper controller stopped during a reviewed
`--operator-stopped` install. Normal updates accept authenticated health
responses up to 4 MiB so detailed history readiness can be checked.

## 0.12.1 — 2026-11-24

Paper history backfill can check exact candle coverage before startup and
prepare the dated universe for a new session. Checks for past sessions use
the original frozen universe.

The research lane can replay hash-pinned historical scanner snapshots in its
existing sandbox. A stopped controller's sealed paper book can export those
snapshots for an operator to register. Archived ranking results stay
retrospective. Current-session after-cost cash replay uses original quote
receipts.

## 0.12.0 — 2026-11-24

Pi now owns every model turn. The controller starts the pi agent subprocess,
builds bounded briefs, publishes each lane's tools and validates the returned
TradePlan before the unchanged two-second receipt gate. `planner.agent`
configures the process and the decision, research, review and optional gate
lanes: provider, model and thinking level, daily calls and spend, turn timeout,
tool cap, compaction size and a fallback that runs once after an authentication
or usage failure that produced no output. Fresh setup writes the pi paper
planner from reviewed agent settings. Preflight checks the node, entry, package
dependencies, prompts, an owner-only writable agent directory, known models and
stored credentials without reading them; release CI now requires the pi agent
build and tests before it publishes a tag. `agent-check`, `agent-turn` and
`agent-shadow-report` prove the loop offline with pi's scripted fake provider.
The legacy harness is removed: the model CLI and provider transports, the
supervisor and digest/orchestrator lanes, owner tasks, the usage journal, the
packaged prompt bundle, recorded-reply replay and `host-migrate`. Older journals
and archive projections stay readable.

Paper scanning keeps deterministic authority. Reviewed research rankers
register by exact workspace source SHA and bind to a paper trial; research
claims expire, answers publish atomically and the post-seal review reaches the
next brief. The optional gate lane screens batches made only of entry-candidate
triggers on a cheaper model, escalates only a verdict to the decision lane and
fails open; fills, position risk and scheduled turns skip it.

The dashboard is a rebuilt React/TypeScript workspace: a muted design system,
one status-bar shell, grouped navigation, a pi lanes view with turn drawer,
gate funnel and lane budgets, an order lifecycle, an instruments catalog,
synced equity and drawdown charts, a read-only readiness panel and operational
health v2. Projections publish their own revisions so a page refetches only
what changed, price frames arrive as delta batches and the lane journal is
served as a bounded cached tail. The retired Tailwind/light theme, run,
transcript and approval views are gone. The brand reads Nivra.

The controller keeps the instrument display catalog as serialized rows with a
typed index and streams the BOD gzip instead of materializing its JSON, removing
its two largest heap consumers. `nivra-tools check-release` refuses retired
harness vocabulary beyond a per-file allowance that may only shrink.

Upgrading from 0.11.x: the planner policy must be the pi lane shape, with the
agent package, its prompts and an application-owned agent directory under the
granted state root installed beside the configured node and entry; the retired
roles are refused. `nivra dashboard --model-config` is now `--config`. Release
assets no longer include `default-prompts.json`; prompts ship with the agent
package. Live orders remain disabled.

## 0.11.1 — 2026-11-18

Raise the local Upstox read caps from the retired shared-journal values
(5/s, 120/min, 1,500/30 min) to 90% of the published per-API, per-user limits
(45/s, 450/min, 1,800/30 min). The journal now serves only this application.
The half-hour cap bounds the daily prior-session history refresh, one request per
instrument, so the refresh is about 20% shorter and fits the 08:00–09:10 window
with more margin. Preflight now skips a `-`-prefixed optional `ReadWritePaths`
entry whose path is absent, as systemd does, so the packaged unit's optional
research staging path no longer fails every start on a host without it.

## 0.11.0 — 2026-11-18

Stop losing paper trading days to lifecycle edge cases. A stop signal is now a
typed shutdown kind decided once. Only an explicit `nivra stop --config
PAPER_CONFIG --confirm-paper-review` makes the next stop an operator stop. That
command writes a private request bound to the account and active session, and the
controller consumes it on SIGTERM, or it stops the book directly when no
controller is running. Every other stop is a service stop: `systemctl --user
restart`, the updater's stop, a host shutdown. A service stop cancels workers and
retires an in-flight planner attempt as failed
`service_shutdown_interrupted_no_replay` with its charges preserved and no sticky
block. It records the `service_shutdown` tick and leaves the book open, so the
same dated session continues on restart. A crash also continues the session as
before. Operator-stopped books still need a reviewed `resume`, and halted books
stay halted. Procedures that end in `resume` now start with `nivra stop`.

A controller that first comes up after 09:15 IST still starts the day's session.
An eligible predecessor seal rolls over until the 15:00 IST late-start cutoff
instead of the 09:15 gate, and a first-ever book configured for today starts the
same way. A session adopted after the history cutoff prepares history immediately with the
same quota journal, validation and bounded retries; a crash-interrupted attempt is
never replayed. Carried holdings are
protected as soon as the session is adopted. The readiness disposition and the
stale-feed anchor follow a late start.

The updater's health check now refuses an open book that comes back
operator-stopped, unless the update used `--operator-stopped`, and its guard
defers such a book. The forced `market_open_flat` restart, and every other forced
restart, now continues the same session as documented. The planned-restart
notice is written before the controller stops, so its service-stop alert is the
informational `planned_restart`; it is written only after every step that can
refuse the update. `resume` and a direct `nivra stop` archive a pending stop
request, so a later service restart cannot consume it. A service stop during pre-open preparation
records the cancelled attempt as retryable instead of leaving it interrupted.

Upgrading from 0.10.x: the installed updater still runs the old binary's stop,
which operator-stops an open book. Update outside market hours and never force the
0.10.x to 0.11.0 update while a session is open; otherwise `resume` the book after
the update.

## 0.10.4 — 2026-11-17

Fix #14. The orchestrator's `request_research` tool was declared strict but did
not require its `refs` property. Strict function schemas must require every
property, so the provider rejected every decision turn that advertised the tool
as an opaque HTTP 200 at response validation, while compaction and session-open
turns, which send no tools, were accepted. `refs` is now required and nullable,
and a null `refs` queues the question with no references. The strict-schema test
now covers every owner tool, including the research request and quote capture.

## 0.10.3 — 2026-11-17

Stop supervisor runs failing on grant contention. Luna digests and the persistent
orchestrator share one grant file and run concurrently, but the grant lock was
non-blocking and held for the whole provider call, so whichever role arrived
second failed at `grant_owner` with `grant_busy_or_unavailable`. Supervisor runs
died mid-way after already spending fallback turns. The lock now guards only the
grant read or refresh, waits within the role deadline, and is released before the
provider call. Contention still never switches to the fallback.

Failure records keep an allowlisted `local_cause` for pre-provider grant failures,
and an opaque HTTP 200 rejection keeps the provider's identifier-shaped error code
(`provider_error_code`; `primary_error_code` in fallback evidence) so #14 can be
diagnosed without provider text.

## 0.10.2 — 2026-11-17

Keep the dashboard, the reviewed fallback and the host migration honest after
the 2026-11-17 outage.

Dashboard: an archived transcript without a terminal event reports `interrupted`
instead of `Running` (only a current-session run inside its role's bounded
allowance stays running); controller startup renders a retrying loading state
instead of "Unavailable v1 evidence"; and the order authority is reported
explicitly as `paper` in paper mode, never implying a live broker.

Fallback: the reviewed explicit limit fallback now also covers entitlement/auth
failures at the catalog or inference stage and opaque HTTP 200
response-validation rejections, with stage-bounded static reason codes. Timeouts,
5xx, cancellation, malformed output from a real response, grant-refresh auth
failures and local refusals still never switch. Readiness publishes the eligible
reason codes.

Model artifacts: a failure before any provider turn keeps a bounded receipt and
at most one representative request and audit input per failure window instead of
the full multi-megabyte bundle on every retry. The first failure evidence is
preserved and linked; nothing is deleted. This removes the outage write load that
could exceed the controller's stop timeout.

Host migration: `host-migrate` rewrites every planner in the `previous_config`
chain (bounded to 32 entries with cycle detection), so a dated planner schedule
passes `preflight` after migration instead of refusing on a legacy predecessor.

## 0.10.1 — 2026-11-17

Fix the transcript index test to inspect the supervisor archive named by its
recorded run ID. Filesystem directory order could select an earlier supervisor
run and fail CI despite correct recorded output. Explicitly release stopped-
and halted-carry acceptance locks with the existing advisory guard, so concurrent
process creation cannot keep a completed operation locked. Includes the 0.10.0 cleanup
below; that source tag did not pass CI and has no binary release.

## 0.10.0 — 2026-11-17

Keep one paper decision path. Luna compiles factual digests and the persistent
orchestrator owns actions, sizes, holding periods and exits. Remove the retired
Decide role, handoff gates, legacy policy migrations and repair commands. Old
usage reservations and archived transcripts retain their original identities.
Planner configs must use the owner-only shape and pass reviewed `config-apply`
before an existing book resumes.

Rename the crates, binaries, environment variables, release assets and service
templates to Nivra. Add `nivra host-migrate` to review and apply the one-time
installation transition while preserving bound book and credential paths. The
command defaults to a dry run and requires `--during-market-hours` inside the
activation window. It never starts a service or resumes a book.

Remove the retired dashboard routes and Decide identity filter, split large
runtime modules, and delete unreachable financial and storage implementations.
The offline full-day demo now records factual digest attempts without running
the persistent owner or creating fills. Live orders remain disabled.

## 0.9.33 — 2026-11-16

Tighten the bounded prompt inputs. Replay now keeps at most 4 KB for one replayed
request, 12 KB for the whole replayed conversation and 6 KB of carried summary,
and host facts bound `model/luna-latest.json` to 8 KB. The owner prompt is built
from the brief, host facts, a compact summary and a bounded replay instead of a
growing transcript, which was still reaching about 220 KB after the earlier
changes. Compaction thresholds, decision authority, tool definitions and the
append-only log are unchanged; only prompt reconstruction is bounded.

## 0.9.32 — 2026-11-16

Bound the replayed committed conversation. The owner prompt replayed every
committed turn's request after the latest compaction summary, so old turns that
still carried Luna's raw tool observations and data rows kept the decision prompt
at about 223 KB even after the digest and the owner facts became small. Replay now
drops host envelope and legacy tool-result fields, keeps only the digest brief and
coverage, bounds one replayed request to 8 KB and the whole conversation to 32 KB
(oldest exchanges omitted first, with `omitted_exchanges`), and bounds the carried
summary to 12 KB. The append-only log, recorded requests and results are
unchanged; only the prompt reconstruction is bounded.

## 0.9.31 — 2026-11-16

Keep the owner prompt small. The decision facts embedded Luna's raw digest tool
observations, so the prompt grew with every digest tool call (about 211 KB on the
live host) even after the digest itself became a short brief. The owner prompt now
carries only the brief, the digest identity/count and host facts; the observations
stay on the durable digest plan and are read on demand through
`get_luna_tool_results`. No evidence is deleted, and the owner can still cite or
re-read any observation through its tools.

## 0.9.30 — 2026-11-16

Wait for a slow but healthy controller restart before calling an activation
failed. A restart re-derives pre-open history coverage, and on a large receipt
corpus that took about 150 seconds on the paper host while the updater allowed
only 60 seconds. The healthy candidate was reported as `update_dashboard_health_failed`
and the rollback restart failed the same way, leaving the book stopped. The
authenticated health wait is now a named 240-second bound; it is still a bound,
still requires the same healthy projection, and still rolls back on a real
failure.

## 0.9.29 — 2026-11-16

Give the decision owner a digest in words instead of a data dump. The owner
digest now carries a bounded `brief` (plain prose, at most 2000 characters) and
the Luna prompt asks for direction, focus and options rather than pasted tool
output and tables. Detailed ranking, bar, spread, recent-action and experiment
rows stay optional and empty by default; the orchestrator fetches the exact
values with its own tools, and the decision template and orchestrator system
prompt now say the brief is direction, never data. A missing brief warns rather
than refusing the factual digest, and an oversized brief fails closed.

The live decision prompt had grown to roughly 211 KB, and every provider
decision turn failed response validation (HTTP 200) before any plan was read.
This change shrinks that prompt to the brief plus host facts. Prompt bytes
participate in authority, so installing it follows the reviewed policy
transition.

## 0.9.28 — 2026-11-16

Accept the research-lane usage bucket in the usage reservation inventory. An
owner-research turn records a `research-NNNN` usage reservation (#238), but the
inventory validator only accepted the six trading role prefixes. A completed
research turn therefore made every later usage read refuse
`planner_usage_reservations_invalid`, and the controller halted on authority
initialization with no digest or owner decisions. The validator now accepts the
documented `research` bucket; unknown role prefixes still refuse, and budget
accounting, trading policy and execution are unchanged.

## 0.9.27 — 2026-11-16

Reviewed forced activation for a flat in-session book. `--force-unwatched-window`
now admits a bounded restart window when the paper book is flat and in session
(no positions, no pending orders, not halted, not an operator-stopped book) with
reason `market_open_flat`, instead of deferring until the blackout ends. The
original book is preserved and the same session resumes after the health-checked
restart; a halted or operator-stopped book still defers, and every integrity,
hold, identity, preflight and rollback guard is unchanged. The unwatched window
is recorded in the transaction receipt. No trading policy, sizing or execution
behaviour changed.

## 0.9.26 — 2026-11-16

First Nivra binary release and the one-time deployment rehome. A host installed
from the retired `ind-sadr` repository can now adopt the exact installed release
identity once, under review, and continue receiving guarded updates from this
repository through the canonical `github-nivra:` transport. The rebind is inert
without `--migrate-distribution`, refuses a mismatched or still-published legacy
identity, requires an explicit advancing target tag, and records
`distribution-migration.json`; every existing integrity, book, clock, hold,
preflight and rollback guard still applies. The retired `github-ind-sadr:`
transport remains accepted only for that migration, and the old release
directory is retained unchanged as the rollback target.

Pre-open history coverage no longer fails on an accumulated receipt corpus. The
coverage pass skips write-once receipts that predate the required window before
decoding them, and its explicit entry/decode bounds fail closed with
`history_receipt_inventory_limit`/`history_receipt_decode_limit` instead of a
fixed 50,000-file ceiling. Coverage derivation, cancellation, deadline, quota and
evidence handling are unchanged; a skipped receipt can only understate coverage
for that pass. No trading policy, sizing or execution behaviour changed.

## 0.9.25 — Initial Nivra source snapshot

This is the initial public source snapshot of Nivra, an experimental paper-only
trading and research workspace. The version is retained for CLI, configuration
and on-disk compatibility; it does not identify a published Nivra binary release.

The snapshot includes the deterministic financial engine, model-led paper
controller, sandboxed research lane, shared-engine replay and read-only dashboard.
See [architecture](docs/ARCHITECTURE.md) and [testing](docs/TESTING.md) for the
current design and verification commands.

Prior operational Git history, issues, logs, tags and releases are not included.
