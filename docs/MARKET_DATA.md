# Market data and archive

Nivra reads all market data from Upstox using the application's own token.
The TimescaleDB market archive stores receipts, normalized quotes, bars, corporate actions, and option evidence across sessions.

## Data sources

| Source | Purpose | Executable fill price? |
| --- | --- | --- |
| Upstox v3 WebSocket, socket A (LTPC) | Prices for the full cash universe, index levels, and derivative spots | No |
| Upstox v3 WebSocket, socket B (Full) | Depth quotes for held lots, shortlist, research tape, Nifty chain, and derivative families | Yes (if <= 2 s old) |
| REST full-market quotes | Screening metadata, held protection fallback, stale shortlist recovery, and chain fallback | Yes (if <= 2 s old) |
| v3 historical candles | Daily feature history and research datasets | No |

## Two-second freshness and quote order

Executable quotes must be at most **2 seconds** old (`MAX_FINANCIAL_AGE`) on both source and receipt clocks.
A receipt time in the future or earlier than source time is dropped as clock skew.
Nivra keeps original receipt timestamps and never restamps an old quote.

One rule orders every quote, live or replayed: `Clock::replaces` in `rust/nivra-core/src/intraday.rs`.
Each clock stores `(receipt_ms, source_ms, sequence)`.
The transport `sequence` separates frames that arrive within the same millisecond.
An older frame never overwrites a newer quote, and consumed depth never returns.

## The v3 feed

Enable WebSockets through `discovery.market_feed` (see `packaging/rust/scanner-discovery.fragment.json`).
Upstox allows 2 sockets per user with mode-specific limits:

| Mode | Single mode on socket | Mixed modes |
| --- | ---: | ---: |
| LTPC | 5,000 keys | 2,000 keys |
| Option Greeks | 3,000 keys | 2,000 keys |
| Full | 2,000 keys | 1,500 keys |

Nivra dedicates one mode per socket and sets `TCP_NODELAY` on both WebSocket TCP connections:

- **Socket A (LTPC):** Planned for up to 5,000 keys. Streams the validated cash universe (~2,800 equities), index feeds, and derivative underlyings.
- **Socket B (Full):** Requires `depth_mode: "full"` and `max_connections: 2` (planned limit 1,500 keys). Streams in priority order: held positions, tradeable Nifty option chain, ranked shortlist, derivative context families, and watched research tape keys.

### Bounded REST fallback and promotion

- **Held protection:** Pushed depth drives held stops immediately. A 2-second REST read (`ReadKind::Held`) covers quiet holdings before the 2 s ceiling (`HELD_POLL_MS = 1650`, `HELD_REFRESH_LEAD_MS = 1350`) and 0-DTE options.
- **Stale shortlist recovery:** Quiet or stale carried shortlist keys fall through to bounded batched REST depth reads (`ReadKind::Depth`).
- **Nifty chain:** Pushed touches drive near-ATM contracts; a 5-second REST poll covers silent strikes only.
- **Cash promotion (`params.promotion`):** Restricts broad LTPC nominations to the causal top `liquid_universe` (default 150) by `price * avg_daily_volume`. Evicts promoted residents without a fresh quote after 4 seconds (`STALE_RESIDENCY_MS`).
- **Trigger isolation:** Pushed depth separates `cash_intraday` updates from `options` updates, and `cash_swing` ticks do not trigger `cash_intraday` runs.
- **Health tracking:** `/api/v1/summary` reports `market_feed.sockets.{ltpc,full}`, `market_feed.depth`, `market_feed.key_health` (`live`, `stale`, `silent`), and `market_feed.market_status` (advisory only; never modifies the calendar).

### Main `market_feed` keys

| Key | Default | Effect |
| --- | ---: | --- |
| `mode` | `rest` | `rest` or `ltpc`. |
| `depth_mode` | `rest` | `full` opens socket B for depth. |
| `max_connections` | `1` | `1` or `2`. Socket B requires `2`. |
| `shortlist_size` | `40` | Full-socket slots reserved for holdings and ranked shortlist. |
| `depth_poll_ms` | `8000` | Cadence for REST depth reads on unstreamed or stale tail keys. |
| `tick_ms` | `2000` | Universe ranking cadence on the `universe-rank` thread. |
| `scan_activity_timeout_ms` | `30000` | Connection activity timeout for LTPC screening eligibility. |
| `heartbeat_timeout_ms` | `30000` | Silence window before socket reconnect. |
| `metadata_poll_ms` | `8000` | Minimum interval between REST metadata walks. |
| `fallback_poll_ms` | `8000` | REST batch cadence when socket A is down. |
| `derivatives` | off | Optional index option/future context families (`tradeable: false`). |

### Read quota

All REST reads and feed authorizations reserve capacity in one shared read journal.
Caps are 45/s, 450/min, and 1,800/30 min (90% of Upstox published limits).
One full-quote REST call carries at most `quote_keys.max_keys` keys (default 200, max 500).

## Shared market archive

TimescaleDB (schema version 7) persists quote envelopes, normalized observations, candles, corporate actions, and option evidence.
The controller requires `market_archive.url` (no password) and `market_archive.password_file` (mode `0600`).

Initialize or upgrade the schema safely with:

```sh
nivra archive init --config PAPER_CONFIG
nivra archive check --config PAPER_CONFIG
```

The transient local spool (`archive-spool.sqlite`) uses WAL with `synchronous=NORMAL` and drains up to 32 envelopes per batch into a single Postgres transaction (`write_feed_quotes_batch`).
`paper.sqlite` stays strictly `synchronous=FULL`.
Configure PostgreSQL with `max_connections = 16` and `timescaledb.telemetry_level = off` (see [packaging/rust/postgres/README.md](../packaging/rust/postgres/README.md)).

### Archive layout

Every hypertable uses a 1-UTC-day (`86400000` ms) chunk interval and 1-day compression policy (`compress_after = 86400000` ms).
One UTC day holds one complete NSE session (03:45–10:00 UTC).

| Table | Segment by | Order by | Contents |
| --- | --- | --- | --- |
| `quote_obs` | `instrument_id` | `receipt_ms DESC, receipt_id` | Normalized REST full quotes; all prices in whole paise |
| `feed_obs` | `instrument_id` | `receipt_ms DESC, receipt_id` | Pushed Full-socket depth frames with `deeper_bids` JSONB |
| `minute_bars` | `instrument_id` | `bar_ms DESC` | Archived minute OHLCV bars |
| `option_evidence` | `session,kind` | `at_ms` | Dated Nifty option masters, 5 s chain polls, and gap records |
| `daily_bars` | — | — | Archived daily OHLCV bars |
| `corporate_actions` | — | — | Append-only split, bonus, and dividend rows |
| `session_universes` | — | — | Frozen dated cash universes from `wide-universe.json` |
| `receipts` | — | — | Zstd-compressed original provider envelopes and SHA-256 digests |

Schema 7 stores `session_vwap` as `bigint` whole paise on both `quote_obs` and `feed_obs`.

### Corporate actions

`corporate_actions` stores reviewed splits, bonuses (`shares_before`, `shares_after`), and dividends (`amount_paise`) with source text and payload SHA-256.
Reads across an ex-date restate earlier prices onto the window's final-session scale (`price_basis: recorded_action_adjusted`).
A `source`-basis read across a recorded ex-date fails with `corporate_action_missing`.

Import reviewed actions or NSE corporate-action CSV files with:

```sh
nivra archive import-corporate-actions --config PAPER_CONFIG ACTIONS.json
nivra archive import-nse-actions --config PAPER_JSON CF-CA-equities.csv \
  --securities BhavCopy_NSE_CM.csv --dry-run
```

A daily write that breaks scale (> 35% same-direction open and close move without a matching recorded action) fails with `archive_candle_scale_conflict`.
When a split or bonus is already recorded in `corporate_actions` and a provider restates pre-ex-date bars onto the post-action scale before they are archived, `write_candles` un-adjusts only those pre-ex-date bars back to the as-traded scale (keeping the raw provider response verbatim in `receipts`) if and only if doing so removes every scale break against archived neighbours and within the batch.
Verify existing daily history against the `NoMixedScaleAccepted` rule (modeled in `verification/research/DailyScaleIntegrity.tla`) with:

```sh
nivra archive check-scales --config PAPER_CONFIG
```

### Archive maintenance and backup

Maintenance, backfill, and backup refuse to run inside `nivra-paper.service` (`archive_inside_controller_cgroup`).
Run them in a sibling systemd scope outside market hours:

```sh
systemd-run --user --scope --unit=nivra-archive-maintenance --nice=10 \
  -p MemoryHigh=512M -p MemoryMax=768M -p MemorySwapMax=0 \
  -- nivra archive backup-quotes --config PAPER_CONFIG --out BACKUP_DIR
nivra archive backup-quotes --verify BACKUP_DIR
nivra archive maintenance --config PAPER_CONFIG --apply --require-verified-backup BACKUP_DIR
```

Retention windows clamp to `ist_midnight_ms(previous_session)` so current and previous sessions are never dropped.

## History preparation and mid-session restore

The feature store requires `daily_history_sessions` (default 21) daily bars per instrument.
With `history_preparation_enabled: true`, the controller prepares missing bars before the open (08:00–09:10 IST) and reports `READY`, `PARTIAL`, or `BLOCKED`.
A daily `empty` receipt is counted as covered (non-retryable) when the instrument has no bar in the window, has a later observed bar, or was queried at or after 06:00 IST on the following calendar day (after NSE EOD candles settle).
Coverage reports `READY` once observed bars exist and zero retryable missing bars or pass failures remain, while keeping `missing_bars` and `missing_sessions` explicit for recent IPOs and zero-trade days.
HTTP 429 stops the pass immediately and records a cooldown sidecar (at least 10 minutes, honoring `Retry-After`).

Run manual checks or catch-up passes with:

```sh
nivra history-backfill --config PAPER_CONFIG --check-only
nivra history-backfill --config PAPER_CONFIG --upcoming
nivra history-download --config PAPER_CONFIG --start 2025-10-17 --end 2026-10-16 --interval days
```

When the controller restarts mid-session, `intraday_restore` rebuilds cash and index bars from archived observations.
It uses a single prepared TimescaleDB `GROUP BY` OHLC query over 60-minute chunks and streams prices in 15-minute windows to bound memory.
`diagnostics.ndjson` logs `intraday_restore` with status `restored`, `partial`, or `unavailable`.

## Research history releases

External research datasets live in the `research_history` schema (`releases`, `active_releases`, `daily_bars`, `option_contracts`, `option_minute_bars`, `index_minute_bars`, `option_lots`, `option_sessions`).
The live paper controller never reads `research_history`.

Initialize and load releases with:

```sh
nivra archive init-research-history --config PAPER_CONFIG
python3 packaging/research/load_release.py load RELEASE_DIR -- psql ARCHIVE_URL
```

Each read opens a repeatable-read, read-only transaction and resolves a `ReleaseRef` pinned by dataset name and manifest SHA-256.
`read_source_batches` never mixes `public.daily_bars` with `research_history.daily_bars`.

## Measure recorded spreads

Build a versioned empirical half-spread JSON model from recorded two-sided quotes in `quote_obs`, `feed_obs`, and `option_evidence`:

```sh
nivra archive measure-spreads --config PAPER_CONFIG \
  --from 2026-11-25 --to 2026-12-11 --output SPREAD_MODEL.json
```

Cash spreads bucket by liquidity tier (`liquid`, `mid`, `thin`) and time of day (`open`, `mid`, `close`).
Option spreads bucket by premium band, strike offset from ATM, and days to expiry.
Pass `--spread-model SPREAD_MODEL.json` to `nivra option-backtest` or inside `archive_bars` requests to replace flat slippage with `1x` normal and `2x` double half-spreads.
