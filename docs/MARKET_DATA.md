# Market data

Nivra reads all market data from Upstox with the application's own token.

## Data sources

| Source | Used for | Can it set a fill price? |
|---|---|---|
| Upstox v3 WebSocket, socket A (LTPC mode) | Screening prices for the whole cash universe, index levels and family spots | No |
| Upstox v3 WebSocket, socket B (Full mode) | Executable quotes with depth for held names, the shortlist, the research tape, the Nifty chain and the derivative families | Yes, if no more than 2 s old |
| REST full-market quotes | Screening metadata, plan execution, and the fallback for a key a socket is down for or does not carry | Yes, if no more than 2 s old |
| v3 historical candles | Daily feature history and research shards | No |

## Shared market archive

TimescaleDB stores full-quote, pushed Full-frame and candle receipts across
sessions. Candle acquisition, preparation, and research queries require the
archive. It preserves the original receipt envelopes, including provider bodies,
as zstd-compressed bytes. A pushed frame's envelope is the decoded touch, the
deeper bid levels the frame carried and its open interest, so a replay reads
the depth without a protobuf decoder. It stores prices rounded to the nearest
paise, including the provider average price a replay hands to a strategy as
`session_vwap`, and leaves missing quote depth null. A candle attempt records
coverage for each date in its request window.

Set [`market_archive`](../packaging/rust/CONFIGURATION.md#market-archive) in
the paper configuration. Run `nivra archive init --config PAPER_JSON` to
create or upgrade the schema. Run `nivra archive check --config PAPER_JSON`
to see its version and row counts as JSON. You can repeat either command.

The archive database's own limits are part of the setup:
`max_connections = 16` (13 usable client slots beside the 3 superuser ones) so
the controller, the research worker, one backfill scope and an operator session
fit at once, and `timescaledb.telemetry_level = off` so no usage data leaves the
host. Both live in the fragments under [market archive
database](../packaging/rust/postgres/README.md); verify the running cluster with
`SHOW max_connections;` and `SHOW timescaledb.telemetry_level;`. An installed
host that predates them reinstalls the fragments and restarts PostgreSQL.

TimescaleDB partitions quote observations by receipt time and minute bars by
bar time. The compression policies group rows by instrument and compress
chunks older than one day. History backfill commits each successful receipt,
its bars, and its coverage in one transaction.

Archive schema 5 adds the recorded corporate actions below. To upgrade an
existing archive, stop the paper controller and update Nivra. Run
`nivra archive init --config PAPER_JSON` twice: the second run proves the
upgrade is idempotent. If the archive predates schema 4, also run
`nivra archive backfill-quotes --config PAPER_JSON` as the archive owner to
fill the nullable session VWAP and total buy and sell quantity on quote
observations. That command runs the client at reduced CPU priority and
commits each chunk's quote fields and progress together; rerun it after an
interruption to finish pending chunks. If the planner config changes, run
`nivra planner config-check` and apply it with `nivra config-apply`. Then
start the controller.

### Corporate actions

A split, bonus or dividend restates the price of every observation before its
ex-date. The archive records the actions the operator imported, so a replayed
window is restated from dated evidence rather than from a ratio someone
inferred from the price series:

- `corporate_actions` is keyed by instrument, ex-date and kind (`split`,
  `bonus`, `dividend`). A split or bonus row carries the share restatement its
  source stated, `shares_before` to `shares_after`; a dividend row carries
  `amount_paise` per share. Each row also records the source text and the
  SHA-256 of the payload it was ingested from. The table is append-only: a
  repeat import of identical evidence is verified, and a different rule,
  source or payload hash for a recorded action is refused with
  `corporate_action_conflict`.
- Import a reviewed file with:

```sh
nivra archive import-corporate-actions --config PAPER_JSON ACTIONS.json
```

The file is a JSON array of rows. Every row names its key, date, kind, rule
and source. Nothing is defaulted and no ratio is ever computed:

```json
[
  {
    "instrument_key": "NSE_EQ|EXAMPLE",
    "ex_date": "2026-02-10",
    "kind": "split",
    "shares_before": 1,
    "shares_after": 2,
    "source": "NSE corporate actions 2026-02-05"
  },
  {
    "instrument_key": "NSE_EQ|EXAMPLE",
    "ex_date": "2026-03-10",
    "kind": "dividend",
    "amount_paise": 2500,
    "source": "NSE corporate actions 2026-03-05"
  }
]
```

A 1:2 split and a 1:1 bonus both state `shares_before: 1, shares_after: 2`,
because one held share became two. A row with no date, no ratio, no amount,
no source, an unknown field, both a ratio and an amount, or a duplicate
instrument, ex-date and kind is refused with a snake_case code
(`corporate_action_date_missing`, `corporate_action_ratio_missing`,
`corporate_action_ratio_invalid`, `corporate_action_amount_missing`,
`corporate_action_source_missing`, `corporate_action_row_invalid`,
`corporate_action_rule_mismatch`, `corporate_action_duplicate`, …). The
command applies the idempotent schema upgrade and prints the inserted and
verified counts with the actions it recorded.

- Import NSE's dated splits, bonuses and consolidations straight from its
  corporate-action CSV download:

```sh
nivra archive import-nse-actions --config PAPER_JSON CF-CA-equities.csv \
  --securities BhavCopy_NSE_CM.csv --dry-run
nivra archive import-nse-actions --config PAPER_JSON CF-CA-equities.csv \
  --securities BhavCopy_NSE_CM.csv
```

  The command reads `SYMBOL`, `SERIES`, `PURPOSE` and `EX-DATE`. NSE's file
  has no ISIN column, so `--securities` names an NSE security list or UDiFF
  bhavcopy (`TckrSymb`, `SctySrs`, `ISIN`) that maps each symbol and series
  to `NSE_EQ|ISIN`. A file with its own `ISIN` column needs no list. `Bonus
  3:2` (three new shares for every two held) is recorded as two shares
  becoming five. `Face Value Split ... From Rs 10/- ... To Rs 2/-` is recorded
  as one share becoming five. Every other purpose is counted in
  `skipped_purposes`, and a symbol with a share action and no ISIN is listed
  in `unmapped`. A split or bonus whose ratio cannot be read refuses the file
  with `nse_action_purpose_unrecognised`. `--dry-run` prints the converted
  rows in the reviewed-file format above without opening the archive. The
  rows then pass the same validation, hashing and conflict rules as a
  reviewed file.
- A bar read over a window applies every recorded action whose ex-date is
  inside it, on the window's last session's scale. The same rule restates
  quote receipts in a replayed archive window. A price printed on or after an
  ex-date keeps its value; an earlier price is multiplied by the recorded
  share ratio and then has the recorded cash dividend subtracted. Ratios
  compose before any cash is subtracted and one half-up rounding applies per
  price. Volume is not restated. The result is reported as
  `corporate_actions: {count, ex_dates, kinds}` with the unadjusted source
  SHA-256 and `price_basis: recorded_action_adjusted`.
- A read or replay that asks for source prices (`price_basis: source`) across
  a recorded ex-date is refused with `corporate_action_missing` instead of
  returning a series with a false break. A dividend larger than a price, or a
  restatement that leaves no positive price, is refused with
  `corporate_action_price_not_positive`; no price is invented. An instrument
  with no recorded action is read exactly as recorded.

Archive schema 5 adds `feed_obs`, the table of pushed Full-socket receipts.
To upgrade an existing archive, stop the paper controller and update Nivra,
then run `nivra archive init --config PAPER_JSON`. The command adds the table,
its compression policy and the fourth receipt kind, and `nivra archive check`
reports the new `feed_obs` row count. Repeating either command is safe; no
backfill is needed because the new rows start with the next captured frame.

Archive schema 6 applies the measured hypertable layout below (`option_evidence`
becomes a compressed one-day hypertable segmented by `session,kind`), installs
the session-scoped retention trigger (`nivra.archive_retention = 'on'`) on
`receipts` and `session_universes`, and removes per-row receipt foreign keys
from `quote_obs` and `feed_obs` so compressed-chunk retention never rescans
retained quote chunks. Run `nivra archive init --config PAPER_JSON` twice to
upgrade and verify idempotency, then run `nivra archive maintenance --config
PAPER_JSON --dry-run` in a transient scope outside the controller cgroup to
inspect layout status and planned retention before passing `--apply`.

Archive schema 7 stores every price as whole paise. `quote_obs.session_vwap`
and `feed_obs.session_vwap` were `double precision` while `ltp`, `bid`, `ask`,
the circuit bands and the deeper bid levels were already `bigint` paise, so the
session VWAP was the one column a replay had to re-round from binary noise.
Both columns are `bigint` with a `CHECK (session_vwap IS NULL OR session_vwap
>= 0)` bound now, the same rows a fresh archive writes.

`nivra archive init --config PAPER_JSON` performs the upgrade once, in one
transaction: it inspects `pg_attribute`, and for each table still carrying a
`double precision` column it decompresses that table's compressed chunks,
rewrites the column with `round(session_vwap::numeric * 100)::bigint` (the
stored printed decimal multiplied by 100 and rounded half up, never a second
binary multiplication), adds the bound, and compresses the same chunks again.
An interrupted run rolls back to the previous version and a repeated run finds
whole paise and changes nothing. Budget for one full rewrite of `quote_obs` and
`feed_obs`: stop the paper controller, or run `archive init` outside market
hours, because the rewrite takes an exclusive lock on both tables and a busy
archive refuses with a lock timeout rather than stalling capture. `nivra
archive check` reports the new version, and the upgrade changes no captured
byte: receipt bodies, `receipt_sha256` and the archive's own digests are
untouched. Replayed reports do change, because a tape's `session_vwap` is now
the exact paise the archive stored rather than a re-rounded `f64`; see the
changelog for the `adapter_sha256` step.

### Archive layout

Every hypertable uses a one-UTC-day (`86400000` ms) chunk interval and a
one-day compression policy (`compress_after = 86400000` ms), applied on every
`nivra archive init` run (`layout::apply`):

| Table | Chunk interval | Segment by | Order by | Measured row / chunk size |
| --- | --- | --- | --- | --- |
| `quote_obs` | 1 UTC day (`86400000` ms) | `instrument_id` | `receipt_ms DESC, receipt_id` | 120–152 B/row; 229,376 B raw / 57,344 B compressed fixture chunk |
| `feed_obs` | 1 UTC day (`86400000` ms) | `instrument_id` | `receipt_ms DESC, receipt_id` | 136–184 B/row (includes `deeper_bids` JSONB) |
| `minute_bars` | 1 UTC day (`86400000` ms) | `instrument_id` | `bar_ms DESC` | 93 B/row |
| `option_evidence` | 1 UTC day (`86400000` ms) | `session,kind` | `at_ms` | ~94 B gap row; poll rows carry the requested contract set as JSONB |

Because NSE cash hours (09:15–15:30 IST) run 03:45–10:00 UTC, one UTC day per
chunk keeps an entire session in a single chunk. A session replay window on
`quote_obs`, `feed_obs` or `minute_bars` therefore prunes to the single chunk
covering that session without scanning other chunks, and `option_evidence`
decompresses only the requested `(session, kind)` segments.

### Archive maintenance and retention

Configured windows live under [`market_archive.retention`](../packaging/rust/CONFIGURATION.md#market-archive).
Defaults are a starting point, not an imposed policy: how long each table keeps
evidence is the owner's call, and nothing is deleted automatically or on a dry
run. Every configured window is clamped to `ist_midnight_ms(previous_session)`
from the reviewed calendar so the current and previous trading sessions (across
weekends and holidays) are never deleted.

Run maintenance outside the paper controller cgroup (see
[operations](OPERATIONS.md#run-a-heavy-job-beside-the-controller)); running inside
`nivra-paper.service` refuses with `archive_inside_controller_cgroup`:

```sh
systemd-run --user --scope --unit=nivra-archive-maintenance --nice=10 \
	-p MemoryHigh=512M -p MemoryMax=768M -p MemorySwapMax=0 \
	-- nivra archive maintenance --config PAPER_JSON --dry-run
```

`--dry-run` is the default and prints a JSON report (`dry_run`, `floor_ms`,
`floor_session`, `layout`, `tables`, `freed_bytes`) showing which layout
updates, whole-chunk drops (`quote_obs`, `feed_obs`, `minute_bars`,
`option_evidence`), or batched row deletes (`coverage`, `session_universes`,
and `receipts` with `kind IN (1, 4)` older than the oldest remaining
`quote_obs`/`feed_obs` chunk and unreferenced by `book_quote_imports`) would
run. Pass `--apply` instead of `--dry-run` to execute them; repeating an
applied pass is a no-op (`freed_bytes: 0`).

To backfill replay fields on legacy `quote_obs` rows without monopolizing host
memory, run `backfill-quotes` in its own scope with a chunk bound (default
`--max-chunks 4`):

```sh
systemd-run --user --scope --unit=nivra-backfill --nice=10 \
	-p MemoryHigh=512M -p MemoryMax=768M -p MemorySwapMax=0 \
	-- nivra archive backfill-quotes --config PAPER_JSON --max-chunks 4
```

Each chunk commits its updated rows and deletes its `quote_replay_backfill`
marker together, then prints `{completed_chunks, remaining_chunks,
remaining_rows, done}` so an interrupted or bounded run resumes from the next
unfinished marker.

Use a disposable TimescaleDB database to run the archive integration tests.
They write synthetic rows.

```sh
export NIVRA_ARCHIVE_TEST_URL=postgresql://postgres:test@127.0.0.1:55434/postgres
cargo test --locked -p nivra-store --test market_archive -- --ignored --nocapture
cargo test --locked -p nivra-cli --bin nivra import_history_twice_and_measure_coverage -- --ignored --nocapture
```

## Read quota and quote batches

Every REST read and feed authorization counts in one shared read journal.
Nivra caps reads at 45 per second, 450 per minute and 1,800 per 30 minutes.
These caps are 90% of the
[published Upstox limits](https://upstox.com/developer/api-documentation/rate-limiting/).
A failed request still uses its reservation. Feed pushes use no reservation.
History starts are spaced at least 1.25 seconds apart, or at most 1,440
per 30 minutes from pacing alone. The shared read cap and configured headroom
still apply. This is Nivra's starting pace. Upstox can throttle below its
published limits.

One REST quote request carries at most `quote_keys.max_keys` keys (default
200, maximum 500, the Upstox limit for one full-quote call).
`market_feed.rest_batch_size` and `discovery.scan_batch_size` (default 200,
maximum 500) set the keys in one scanner batch. Raising them changes the book
binding and the planner policy, so set them before a session's rollover. `quote_keys.prefixes` lists the key
prefixes that Nivra may request, by default `NSE_EQ|`.

## Two-second freshness gate

An executable quote must be no more than 2 seconds old by both its source time
and its receipt time. A quote with a receipt time in the future also fails.
The limit is `MAX_FINANCIAL_AGE` in `rust/nivra-core/src/market.rs`. Validation,
fills and protection check it. Nivra keeps the original receipt time and never
replaces it with a later clock reading. LTPC prices, index levels, and candles
provide screening context. A full-feed touch can pass the gate with valid
prices and sizes on both sides.

A REST row whose provider source time is later than the receipt sampled after
the complete response is clock skew, and Nivra drops it at parse. The typed
archive keeps quote rows only when the source time is not after the receipt, so
live decisions and replay see the same rows. A pushed frame with the same
impossible clock is not archived, and its table enforces that bound too.

## Quote order

One rule orders every observation of an instrument, live or replayed:
`Clock::replaces` in `rust/nivra-core/src/intraday.rs`. The receipt is when this
process read the data, the source time is the provider's, and the transport's
sequence separates two frames that arrive inside one millisecond. A later
receipt with a source time at or after the one already held replaces it. A
frame that is older in either clock never does, and a repeat of the same frame
changes nothing, so depth a fill consumed never comes back.

Protection reads the same rule. A held mark records the older of its quote's two
clocks, and only a quote at or after that mark may move it or trigger a stop or
target. A delayed REST read that is still inside the two-second window therefore
cannot act on a price a newer pushed quote already superseded.

## The v3 feed

To turn on the feed, merge
[the discovery fragment](../packaging/rust/scanner-discovery.fragment.json)
into the planner `discovery` settings. Without a `market_feed` block,
`mode` is `rest` and scanning uses REST quotes only.

Upstox applies its V3 key limits to each socket. A socket that carries one
mode gets that mode's individual limit; a socket that mixes modes gets the
lower combined limits. A user may open 2 sockets.
[Upstox V3 feed documentation](https://upstox.com/developer/api-documentation/v3/get-market-data-feed/)

| Mode | One mode on the socket | Several modes on the socket |
| --- | ---: | ---: |
| LTPC | 5,000 | 2,000 |
| Option Greeks | 3,000 | 2,000 |
| Full | 2,000 | 1,500 |

Nivra opens one socket per mode, so no socket carries several modes and none
is planned to the mixed column. Socket A is planned to LTPC's individual
5,000 keys; the paper host streams 2,766 cash names on it. Socket B is
planned to 1,500 keys, the smaller Full pool, because it always runs beside
the LTPC socket.

- **Socket A, LTPC.** The whole validated cash universe, the configured
  index keys and the underlying index of each derivative family. About 2,800
  keys of 5,000. Every cash name streams, so no name waits for a REST price.
- **Socket B, Full.** Opens with `depth_mode: "full"` and
  `max_connections: 2`. It carries, in priority order, every held position,
  the tradeable Nifty option chain, the strategy and ranking shortlist
  (`shortlist_size`), the derivative families, and the research tape's
  watched names. Holdings are never dropped. If the 1,500 keys run out, the
  tape gives way first, then the families and then the shortlist; a name the
  socket does not carry keeps its REST depth read.

With `depth_mode: "full"` and `max_connections: 1`, socket B stays closed,
the health reports `feed_full_needs_two_connections`, and depth comes from
REST as with `depth_mode: "rest"`.

The [wire format](../rust/nivra-cli/src/runtime/market_feed/MarketDataFeed.proto)
defines `ltpc`, `fullFeed.marketFF`, and `firstLevelWithGreeks`. Nivra
decodes all three. Full frames provide the first level's bid, ask, and sizes,
average traded price, cumulative traded volume, and total buy and sell
quantities. Nivra uses frame `currentTs` as the depth source time and records
the local receipt time separately. `ltt` describes the last trade.

A pushed Full touch is an executable quote. It feeds:

- **Held protection.** Each held receipt is applied to the book in order, so
  two frames that share a receipt millisecond keep their arrival order. An
  older update never replaces a newer touch. The pushed held-depth queue holds
  256 frames; a burst drops the oldest frames, keeps the newest, records
  `held_depth_queue_full` with the dropped count, and requests a full held REST
  read so protection still sees every holding. The 2 s REST protection read
  skips a holding with a fresh pushed quote. An option that expires today keeps
  the REST read, because only that read may flatten it.
- **Strategy observations.** Shortlist receipts reach the strategy inputs as
  they arrive. A shortlist name socket B carries is not read by REST: its
  depth is the pushed frame, with that frame's own receipt.
- **Replay evidence.** A watched research-tape name's frames are archived as
  shortlist evidence, so the after-close replay reads the same pushed depth
  the strategy saw.
- **The Nifty chain.** While socket B streams, the pushed chain replaces the
  5 s REST chain read. Each frame for a contract
  within three strikes of the money also calls the options strategy. Every 5 s Nivra archives one option poll built from
  the pushed touches, each with its original receipt (see
  [Nifty option tape](#nifty-option-tape)).

REST still covers what the sockets do not:

- **Scanner metadata.** One REST read every `metadata_poll_ms` at most walks
  the universe for circuit bands, volume and other metadata, paced so one
  walk finishes within half of `metadata_stale_ms`. With 2,779 names and
  500 keys a read, that is one read every 25 seconds. A name the socket has
  not priced takes its price from the same read.
- **Plan execution.** A pending planner action reads its instruments every
  2 s, and the book settles it against that REST receipt.
- **The unstreamed tail.** A key socket B does not carry is the only key the
  8 s depth poll still covers: a research-tape name the socket had no room
  for, and every promoted key while the socket is down or `depth_mode` is
  `rest`.
- **Option contract masters.**

The paper archive stores the REST receipts and every pushed Full receipt the
feed accepted for a held, shortlist or research-tape key. The option chain
reaches the archive as option evidence, and the derivative families stay live
context, so neither is duplicated at frame rate. The socket caches stay in
memory.

### Depth from the push, not the poll

Socket B carries Full depth for held names, the shortlist, the research tape
and the chain, so a REST depth poll would only re-read a key the socket
already streams. Nivra reads depth for a carried key from its pushed frame and
schedules no depth read for it (#53). The consequence is deliberate: a
carried key with no fresh frame has no executable quote, and the book waits
for the next frame instead of reading a possibly stale REST book.

The remaining reads are per key, not per poll:

- **Held protection**, every 2 s, still covers a holding with no fresh pushed
  quote, an option that expires today, and a read forced by a full held-depth
  queue.
- **The Nifty chain**, every 5 s, still covers exactly the strikes socket B
  has not touched inside the executable bound (`chain_silent`), so one quiet
  strike is never read as a dead chain (#62). The chain reads on its own
  reader, as held protection does, so it never queues behind a scanner, plan
  or depth batch. Every read still reserves the shared read journal first.
- **The unstreamed tail** above: the 8 s `depth_poll_ms` read runs only while
  it has keys.

A promoted key that never ticks is not a dead market: `key_health` counts it
as `silent` or `stale` under its family (`held`, `chain` or `shortlist`; a
research-tape key counts under `shortlist`), names up to eight of those keys,
and `market_feed.depth` reports how many keys the 8 s read still covers.

An LTPC price remains eligible for screening while socket A has had a
heartbeat or message within `scan_activity_timeout_ms`. Executable quotes
must satisfy the two-second limit on both clocks.

### Derivative families

`market_feed.derivatives` streams index options near the money and index
futures on socket B as context. The keys, lots, ticks and expiries come from
the session's BOD instrument master (`upstox-NSE.json.gz`, saved by the
universe preparation). Nothing is derived from a symbol.

```json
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

For each underlying, socket B carries the nearest `future_expiries` futures
and, for each of the nearest `option_expiries` option expiries, the call and
put at the strike nearest the spot plus `strikes_each_side` strikes on each
side. The spot is the underlying's LTPC price on socket A. A window moves
only when the spot is two strikes past its centre. Until a spot arrives, a
family streams its futures only. The four indices above need at most 344
keys.

The families are context, marked `tradeable: false`. Models see them in the
decision brief's `index_context.derivatives`. The dashboard summary shows each
family's key and freshness counts under `market_feed.sockets.full.families`
(see [feed health](#feed-health)). Futures appear one per contract.
Options appear as one row per strike for each expiry, with the columns named
in `option_columns`: the call's and the put's last price, bid, ask and open
interest. A bid or ask appears only while its touch is at most 2 s old. The
four indices at 10 strikes each side come to about 14 KB of brief (an
estimate from the row size). Only Nifty options, which the paper book already
supports through `nifty_options`, can be traded. Family receipts are context,
never executable by the paper book, so they are not archived.

The setting is off until `underlyings` names an index. It is validated with
the planner: at most 8 underlyings, each an `NSE_INDEX|` key, 1 to 50
strikes each side, at most 4 option and 3 futures expiries, and the largest
family set plus `shortlist_size` within the 1,500-key Full limit. It needs
`depth_mode: "full"` and `max_connections: 2`
(`market_feed_derivatives_need_full_socket`). At its default it is not
serialized, so it does not change a policy digest.

### Instrument authority

Every tick size, lot size and suspension status comes from the instrument
master prepared for the session being traded, and the date travels with the
values. Nothing is defaulted, and an older day's file never speaks for today.

- **The cash master.** `wide-universe.json` records a dated master next to the
  tradeable instruments. It holds the tick, lot and suspension of every normal
  market `NSE_EQ` row, including the keys the session's suspended list blocks.
  Those keys stay out of the tradeable universe, so socket A never subscribes
  them and no quote is read for them. The instrument catalogue reports the
  master under `authority`: `session`, `source`, `sha256`, `received_at_ms`,
  `keys`, `suspended` and a sample of up to eight `suspended_keys`. A manifest
  written before the master was recorded is filled from the hash-verified
  rebuild of the same source files, so an installed host needs no migration.
- **The derivative master.** The BOD a family streams is read only when the
  session manifest dates it and its hash matches the one recorded at
  preparation. A file from another session fails with
  `feed_bod_session_mismatch`; one that changed after preparation fails with
  `feed_bod_master_changed`; a suspended list that changed fails with
  `feed_suspended_master_changed`. The shipped code appears in
  `market_feed.sockets.full.families_reason`, and no family context is
  published without it. Contracts on the session's suspended list are counted
  in that context as `suspended_contracts` and never streamed. The context
  carries the master's `master_session`.

A saved cash plan action trades only on the session's dated master. Before a
quote is read for it, the lane refuses a key the master lists as suspended
(`instrument_suspended`), a key with no terms
(`instrument_authority_missing`), an action whose terms are for another session
(`instrument_authority_session_mismatch`) and an action sized on another day's
tick (`instrument_tick_authority_changed`). Each refusal is recorded in
`planner_action` and `planner_refusal`, so the plans view names the reason
instead of leaving the action silently unexecuted. A suspended key is never
traded, sized or quoted as if live; a held one keeps its older mark, which the
dashboard reports as a stale mark until it ticks again. An `NSE_FO` key is
authorised by the dated option catalogue the book already checks, so the cash
master's date never refuses an option.

### Feed health

`/api/v1/summary` reports `market_feed`. The top-level fields describe
socket A, as before: `state`, `connected`, `fallback`, `cached_keys`,
`ticks_total`, `tick_rate_per_s`, `reconnects` and `reason`. `sockets.ltpc`
and `sockets.full` report each socket with `keys`, `fresh_keys`,
`reconnects`, `tick_rate_per_s`, `state` and `reason`. Socket B also reports
`held`, `chain`, `shortlist`, `tape`, `chain_silent` and, per family,
`options`, `futures`, `fresh_keys` and `spot`. An LTPC key is fresh when it
updated within `telemetry_window_ms`. A Full key is fresh when its touch is at
most 2 s old.

`market_feed.depth` reports where executable depth came from this pass:
`source` (`pushed`, `mixed` or `rest`), `reason` (`depth_mode_rest`,
`feed_full_down`, `unstreamed_tail` or `null`), `carried_keys` (held,
shortlist and tape keys the live socket carries), `rest_keys` (keys the depth
poll still covers), `dropped_keys`, `rest_poll_ms` and `rest_reads_per_min`.
A poll with nothing to read reports `rest_keys: 0` and
`rest_reads_per_min: 0`.

`market_feed.key_health` and each socket's `key_health` count keys by their
own state, so a key that silently stops ticking is not read as a quiet market
while the socket is alive:

- `live` means a tick inside the 2 s executable window (`window_ms`).
- `stale` means the key's last tick is older than that window.
- `silent` means the key has not ticked at all since it was subscribed.

Each report gives `subscribed`, `live`, `stale`, `silent` and `state` (the
worst of the three). `stale_since_ms`/`stale_age_ms` start at the oldest last
tick among stale keys; `silent_since_ms`/`silent_age_ms` start at the earliest
subscription among silent keys. `stale_families` and `silent_families` count
quiet keys by the group they are streamed for: `held`, `chain`, `shortlist`,
`universe`, `index`, `derivatives:<underlying>` or `other`. At most eight
keys
are named in `stale_keys` and `silent_keys`; the rest stay counted. A key on
both sockets counts once at the top level, with the fresher state. The
dashboard's Health page shows the counts, the families and the start of the
silent or stale episode.

`market_feed.market_status` carries the provider's own segment phases from the
feed's `MarketInfo` message: `state` (`reported` or `not_reported`),
`source_ms`, `received_at_ms`, `age_ms` and `segments`, a map of segment name
to `pre_open_start`, `pre_open_end`, `normal_open`, `normal_close`,
`closing_start` or `closing_end`. A code this build does not name is dropped,
and the phase is cleared when the connection that reported it goes away, so a
reader never sees a dead socket's claim. `basis` is
`provider_segment_status_never_exchange_calendar_evidence`.

That field is deliberately an operational signal only. It never edits the
exchange calendar, for three reasons:

- The calendar is a versioned exchange document with a circular number, while
  `segmentStatus` is an unversioned provider claim about one connection. Bars,
  replays and research resolve holidays from the calendar, so letting a feed
  message move a session would make recorded evidence and history disagree.
- A provider bug or a replayed frame would silently create or erase a session.
  A wrong holiday has no recovery path in archived bars; a wrong alert does.
- The phase describes the auction states around the continuous session, not
  only open and closed, so it cannot be mapped onto a calendar day without
  guessing.

The controller therefore alerts and guards only: the cash segment (`NSE_EQ`)
that reports `normal_open` on a day the calendar says is not a session, or a
close (`normal_close`, `closing_start`, `closing_end`) inside one, queues one
`market_status_mismatch` notice per episode. A pre-open phase describes an
auction before the session and never alerts. A real schedule change is
installed as a new verified calendar, by
[configuration](../packaging/rust/CONFIGURATION.md#exchange-calendar).

Main `market_feed` settings:

| Key | Default | Effect |
|---|---:|---|
| `mode` | `rest` | `rest` or `ltpc`. |
| `depth_mode` | `rest` | `full` opens socket B for depth. |
| `max_connections` | 1 | Sockets Nivra may open, 1 or 2. Socket B needs 2. |
| `shortlist_size` | 40 | Slots on socket B for holdings and the ranker's shortlist. |
| `depth_poll_ms` | 8000 | Time between REST depth reads for the keys socket B does not carry. |
| `derivatives` | off | Derivative context families on socket B. |
| `tick_ms` | 2000 | Time between scanner ranks. |
| `scan_activity_timeout_ms` | 30000 | Connection activity window for price eligibility. |
| `heartbeat_timeout_ms` | 30000 | Silence before a socket reconnects. |
| `metadata_poll_ms` | 8000 | Shortest time between REST metadata reads. |
| `metadata_stale_ms` | 300000 | Metadata age that the walk keeps ahead of. |
| `fallback_poll_ms` | 8000 | Time between REST batches in fallback. |
| `fresh_drop_alert_fraction` | 0.5 | Drop in fresh prices that raises `scanner_fresh_drop`. |

The fragment lists the other keys with their defaults.

### Market archive

Set `market_archive.url` to a PostgreSQL URL without a password and
`market_archive.password_file` to an absolute path to a private mode-0600 file.
Run `nivra archive init --config PAPER_CONFIG` before starting the controller or
after an archive schema upgrade.

The paper controller requires the archive. When it prepares a session's cash
universe it writes `wide-universe.json` and stores the validated instrument list
in `session_universes` so archive-window replays never depend on dated book
directories existing on disk. It also stages each REST quote receipt
in the session's `archive-spool.sqlite` before writing its SHA-256 reference
to the paper book. The book records the original event and receipt times.
A background writer stores the exact envelope compressed with Zstandard and
writes the normalized observations in the same archive transaction. A provider
row with invalid fields stays in the envelope and is skipped during
normalization.

The spool holds up to 64 MiB per session, plus a write-ahead log that is cut
back to 4 MiB after each checkpoint. Every commit is durable (`journal_mode=WAL`,
`synchronous=FULL`) with one log flush. If staging fails, the controller stops and records an `archive_gap`
when it can still write to the book. The writer retries queued receipts in
order and also drains spools under earlier dated session directories.

Pushed Full receipts take the same path: the feed keeps at most 512 accepted
receipts and hands them to the controller, which stages each drained batch in
the spool, in receipt order and in one transaction, before the book can act on
any of them. A receipt that does not fit is refused alone; the rest are still
staged. A burst beyond that queue keeps the newest
frames and records one `quote_tape_gap` tick with reason `archive_push_gap`
and the dropped count. A spool that cannot take them records the same gap
instead of failing the book: pushed depth is evidence debt, not a trade.

Research queries and tape exports use the book's time bounds and ordering to
read from the archive. A receipt that is still queued or missing causes a
read error. Use the same archive configuration when opening the book. Pass
the paper configuration to `strategy-lab source` and `strategy-lab tools`
with `--archive-config`.

To copy original quotes (and `wide-universe.json`, when present) from a closed,
checkpointed book, run `nivra archive import-book --config PAPER_CONFIG BOOK_DIR`.
The command verifies identical receipts and universes on repeat runs and refuses
a changed receipt or universe for an already imported tick or session. Add
`--rewrite` to replace verified inline receipts with archive references and
reclaim SQLite space. The summary counts compacted legacy rows whose original
body is unavailable. With `--rewrite`, those rows become explicit gaps at their
original times.

To backfill `session_universes` from existing `wide-universe.json` manifests
without requiring closed books (for example, after upgrading to schema version 3
or for books in an older directory layout), run:

```sh
nivra archive import-universes --config PAPER_CONFIG [PATH ...]
```

Without `PATH` arguments, `import-universes` scans `sessions_root` and the
configured session directory; with `PATH` arguments, each path may be a
`wide-universe.json` file, a book directory, or a parent directory of dated
books. Repeat runs verify matching rows and refuse conflicting universes.

### Research quote tape

Each name that enters the top `top_k` of the live ranking (see
[AGENT](AGENT.md#triggers)) stays on the research tape until 30 minutes after
it last ranked there. Its depth comes from socket B's pushed Full frames: a
watched name joins the Full demand after the live demand, so the socket takes
it as soon as it has room. Its frames are archived as shortlist evidence,
with the same original receipt, so the after-close replay reads the depth the
strategy saw. A watched name the socket has no room for falls back to the 8 s
REST depth read together with the shortlist names socket B does not cover,
and uses no extra read. Held names are skipped because socket B or the
protection read covers them. Held and shortlist requests run on separate
workers; the paper controller commits their results and processes held depth
first. The journal records ordinary `wide_quotes` with the original receipt
times used by the two-second gate.

With the default 40-name shortlist, 160 keys are left for watched names
before the 200-key REST batch is full. Nivra never adds a read to cover a
gap. It records one `quote_tape_gap` tick instead, with `reason`, `watched`
and `dropped`:

| Reason | When |
|---|---|
| `depth_batch_full` | More watched names than the REST batch has room for and no socket carries. The most recently ranked names are kept. |
| `feed_fallback` | The depth read pauses while socket A is in fallback and depth streaming is off. With `depth_mode: "full"` it continues. |
| `held_depth_queue_full` | A burst filled the pushed held-depth queue. The newest frames are kept, `dropped` counts the frames that gave way, and the controller requests another held REST read. |
| `archive_push_gap` | Pushed depth kept for the archive gave way: the feed queue or the archive spool could not take the frame. `dropped` counts the receipts, and the book keeps trading because the live quote was already applied. |

A controller restart forgets names that had already left the top K.

## REST fallback

Each socket falls back on its own, and only for its own keys.

- **Socket A.** The scanner switches to REST quotes when socket A is
  disconnected, has no prices for the screening keys, or has been silent for
  longer than `scan_activity_timeout_ms`. Nivra polls REST batches every
  `fallback_poll_ms`, sends an alert, and sends a recovery notice when
  streaming returns.
- **Socket B.** A chain contract without a fresh pushed quote goes back to
  its 5 s read, and a held name to the 2 s protection read. A shortlist or
  research-tape name the socket carries stays on the push: its last frame is
  its depth, `key_health` reports it as `stale` or `silent` under its family,
  and no REST read restamps an older book as fresh. A key the socket does not
  carry (its keys ran out, or the socket is down) keeps the 8 s depth read.
  Screening keeps streaming.

A reconnect or a token change clears that socket's cache, so each key needs
a new valid price from it, and the keys it carried go back to the REST depth
read until it streams again. Reconnects use exponential backoff per socket,
from `reconnect_initial_ms` up to `reconnect_max_ms`. An accepted tick, or a
connection that stayed up for `reconnect_max_ms`, starts the next drop at
the initial delay again; a token change reconnects at once and leaves the
backoff unchanged.
Socket A subscribes the whole universe again; socket B subscribes its
current demand again. The decoder accepts only keys in the current socket's
subscription set, including when socket B reconnects with an empty demand.

`scanner_fresh_drop` fires when the fresh-price count falls by more than
`fresh_drop_alert_fraction` between two streaming scans. Fallback resets its
baseline.

## Index feeds

The session config can add NSE index keys to socket A, the LTPC socket. The
feature is off by default.

```json
{
  "index_feeds": {
    "enabled": true,
    "keys": ["NSE_INDEX|Nifty 50", "NSE_INDEX|Nifty Bank", "NSE_INDEX|India VIX"]
  }
}
```

Before you enable it, add `NSE_INDEX|` to `quote_keys.prefixes`. Otherwise
config validation fails with `index_feeds_prefix_not_allowed`. The section
allows at most 64 keys.

Index keys never enter the cash universe, the scanner ranking or the screens.
A cash-equity paper mandate refuses an index instrument. The dashboard health
view and the decision brief's `index_context` show each index level. An
optional `index_feeds.regime` adds a regime label to that context.

## Historical candles

`history-download` reads v3 candles for the frozen universe of a config. It
uses the shared read journal and never starts a session.

```sh
nivra history-download --config PAPER_CONFIG \
	--start 2025-10-17 --end 2026-10-16 --interval days
```

`--interval` is `minutes`, `days` or `both` (default `both`). Without dates,
the range ends yesterday in IST and covers the twelve months before it.
Dates with observed bars or covered empty responses are reused on the next
pass. A daily answer that ends early leaves the tail eligible for retry.
Minute downloads reuse the full range of a successful response. A conflicting
bar stops the write and rolls back the request.

History reads leave headroom for other readers:
`history_download.reserve_second_reads` (default 2),
`reserve_minute_reads` (default 30) and `reserve_half_hour_reads`
(default 300).

## Backfill and pre-open preparation

The feature store needs `daily_history_sessions` (default 21) daily bars per
instrument. To fetch the missing sessions for a config, run:

```sh
nivra history-backfill --config PAPER_CONFIG
```

Backfill uses archive coverage and the reviewed NSE calendar. It requests
only missing trading-session spans. Add `--check-only` to verify every
required bar without a provider call. For a new config whose universe is
not frozen yet, add `--prepare-universe`.

After midnight IST, `history-backfill --config PAPER_CONFIG --upcoming`
can prepare the upcoming reviewed session from the current frozen universe,
even before the session pointer advances. It takes the same archive download
lock as pre-open preparation. Start it early enough to finish before that
window. A 2,760-instrument pass takes at least 57 minutes at the default pace.

With `history_preparation_enabled`, the controller runs the same acquisition
before the open. It reports coverage as `READY`, `PARTIAL` or `BLOCKED`, and
separates missing bars no further fetch can fill (`covered_empty_bars`: the
provider answered past the day, or answered no bar at all for that instrument,
as with listing or suspension gaps) from gaps an attempt may still fill
(`retryable_missing_bars`: unfetched days, and days after the last bar the
provider returned for that instrument, which may not be published yet). A
`PARTIAL` pass stops retrying for the session when it has zero
`retryable_missing_bars`, no fetch failures and at least one ready instrument. A
pass with no ready instrument cannot be admitted, so it keeps a bounded attempt
booked instead of parking the session. HTTP 429 ends the pass on its first
occurrence. A private sidecar beside the original read journal prevents
history callers from sending requests during the cooldown, including after a
restart. The cooldown is at least 10 minutes and honors longer
`Retry-After` values. After consecutive rate-limited attempts, the controller
waits at least 20 minutes. The existing cutoff and attempt limit still apply.
For other transient fetch errors, preparation skips at most
`history_preparation_max_fetch_failures` (default 25) instruments
whose fetch fails. A manual download fails on the first fetch error.

One request can span days that are already archived. If the provider has since
restated one of them, the archive refuses the whole response with
`archive_candle_conflict` and keeps its own bars. The pass continues with the
other instruments. The report lists the refused ones in
`conflicting_instruments`, sets `failure` to `archive_candle_conflicts:N`, and
leaves their missing days in `retryable_missing_bars`. Each conflict also
prints one `archive_candle_conflict` line with the instrument and dates. A
manual download or backfill finishes its pass, then exits with a failure.

The provider restates its daily history for later splits and bonuses, so a
download made after an action arrives on the new price scale. Joined to bars
archived before the action, it would read as a 50-60% one-day crash. A daily
write is refused with `archive_candle_scale_conflict` when a bar it adds
breaks scale with the archived bar next to it, or repeats an archived day on
another scale. A break is an open and a close that both move more than 35%
from the previous close, in the same direction, after the recorded actions
between the two days restate that close. The pass records the instrument in
both `conflicting_instruments` and its scale conflicts, sets `failure` to
`archive_candle_scale_conflicts:N`, and a manual download exits with
`archive_candle_scale_conflict`. The archived bars stay as they were.

To find breaks already in the archive, run:

```sh
nivra archive check-scales --config PAPER_JSON
```

It prints `{instruments, bars, breaks}`. Each break names the
`instrument_key`, `prior_day` and its restated `prior_close_paise`, and the
`day` with its `open_paise` and `close_paise`. The command exits with
`archive_daily_scale_breaks` when it finds any. A break is explained only by
an action recorded on the day the archive's scale changes. When the provider
restated bars before NSE's ex-date, recording NSE's date leaves a break on
each side of those bars. Those bars need the owner's decision; this command
does not change them.

## Coverage gaps

- A successful or empty provider response does not prove that every bar
  exists. Check coverage with `history-backfill --check-only`.
- An HTTP 400 marks the affected dates unavailable. With
  `history_skip_unavailable`, the planner skips those dates. Unavailable dates
  still count as missing. When the planner skips them, the coverage report
  counts them in `excluded_bars` and leaves them out of `retryable_missing_bars`.
- Transient provider errors leave retryable coverage. A failure cannot remove
  an observed bar or erase an earlier successful empty answer.
- Candles have no bid, ask, depth or circuit data. A candle backtest cannot
  prove intrabar fills.
- LTPC has no volume or circuit bands. Nivra never estimates volume from
  last-trade quantity.
- [Dashboard](DASHBOARD.md) minute bars mark minutes with no feed as
  `unobserved`.

## Research from archived daily bars

Run `nivra exit-backtest --config PAPER_CONFIG --output REPORT.json` to
simulate exploratory daily exits. It uses instrument ticks from the frozen
universe and accepts optional `--start` and `--end` dates. The report (schema
3) names the `price_basis` it read, the `corporate_actions` it restated with
and a `source_sha256` over the ordered per-chunk hashes of the unadjusted
bars, so a split or dividend inside the window is visible rather than
read as a price move.

Build bounded research datasets for the offline analysis runtime with this
command.

```sh
nivra archive export-daily-history --config PAPER_CONFIG NEW_DIRECTORY \
	--start 2025-10-17 --end 2026-10-16
```

The export writes dated closes and an inventory of shard hashes. It writes
the archive's source closes and does not restate them for recorded corporate
actions, so import those actions and re-export when a window spans an
ex-date. See [research](RESEARCH.md) for how the offline analysis runtime uses
them.


## Research history releases

Research can also read outside market data from the `research_history`
schema in the archive database. Live trading, the controller and the paper
book never read it. The schema holds whole releases: each row belongs to one
release, and a release is loaded, checked, made active and dropped as a unit.
Prices are whole paise as the source printed them and are never adjusted in
the database.

| Table | Holds |
| --- | --- |
| `releases` | One row per release: dataset name, the SHA-256 of its `manifest.json`, the manifest and `complete` |
| `active_releases` | The release each dataset name reads by default |
| `instruments`, `daily_bars`, `corporate_actions` | Daily cash bars, with stated splits and bonuses |
| `option_contracts`, `option_minute_bars`, `index_minute_bars` | Option and index minute bars |
| `option_lots`, `option_sessions` | The official lot of each session and expiry, and whether the session matched NSE's daily files |

An instrument key is `NSE_EQ|ISIN` for the company's newest ISIN. An
earlier stretch of prices that a demerger cut off is its own key,
`NSE_EQ|ISIN#n`, with its own corporate actions.

### Load a release

[`research_history_schema.sql`](../packaging/research/research_history_schema.sql)
creates the schema. Apply it once to a database that has TimescaleDB, and
again safely after an upgrade. `nivra archive init-research-history` applies
the copy built into the binary to the paper config's archive in one
transaction:

```sh
nivra archive init-research-history --config PAPER_JSON
# or, without the binary:
psql ARCHIVE_URL -f packaging/research/research_history_schema.sql
```

[`load_release.py`](../packaging/research/load_release.py) loads one release
directory. It needs Python 3.14 and `psql`. Run it after the close:

```sh
python3 packaging/research/load_release.py load RELEASE_DIR -- psql ARCHIVE_URL
```

The loader checks each file against the manifest's SHA-256, loads and
compresses it, compares every row with the file, and only then marks the
release complete and active. A repeat run of a complete release does nothing.
A half-loaded release is removed and loaded again. `verify` repeats the
comparison and `drop` removes a release. Release files are not in the
repository, and a dataset whose licence forbids redistribution stays on the
hosts that loaded it.

### Use a release in research

Set `autoresearch.campaign.research_history` to run the research loop on a
daily release, for example ten years of `nse_daily` (see
[configuration](../packaging/rust/CONFIGURATION.md)). The campaign pins the
release by its manifest SHA-256 when it starts. The bar job request and its
report carry the pinned `release`, and the worker refuses a request whose
release is unpinned or not daily. A 120-month `nse_daily` snapshot (4.48
million bars, 2,479 sessions) reads in about 5 s on a local TimescaleDB, inside
the 20 s snapshot budget.

### Read a release

`nivra_store::market_archive::research_history` is the only reader. Each
call opens one repeatable-read, read-only transaction, so a research job
cannot change `research_history` or the live archive, and a release made
active during a read cannot mix into it.

- A `ReleaseRef` names a dataset and, optionally, the manifest SHA-256 to pin.
  The reader resolves it to one complete release whose name matches, or fails
  with `research_history_release_missing`, `research_history_release_mismatch`,
  `research_history_release_incomplete` or
  `research_history_release_unit_mismatch`. A database without the schema
  fails with `research_history_schema_missing`.
- `read_daily_batches` and `daily_snapshot` read a daily release with the
  same rules as archive bar jobs: batches in date order, coverage, the
  `ordered_sha256` identity, and the release's splits and bonuses inside the
  window restated onto its last session. A `source` price basis across a
  recorded ex-date fails with `corporate_action_missing`.
- `read_source_batches` reads one window from exactly one source: the live
  archive, or a release when one is named. Bar jobs and campaign snapshots
  use it, so a series never mixes `public.daily_bars` with
  `research_history.daily_bars`.
- `usable_option_sessions` lists the session-expiries the release marked
  usable. `option_session_data` reads one of them whole: the lot, the
  contracts, their minute bars and the index minutes. A session marked unusable
  fails with `research_history_option_session_unusable`.

`nivra option-backtest` replays option strategies over these sessions. See
[backtest an option strategy on minute history](RESEARCH.md#backtest-an-option-strategy-on-minute-history).

## Nifty option tape

With `nifty_options.enabled`, the controller records the dated, bounded Nifty
contract master and the two source hashes from the contract API and BOD join.
Each chain poll records its original request and receipt times, the latest
fresh Nifty spot with its own clock, and the bid, ask, depth, LTP, and open
interest returned for each requested contract. While socket B streams the
chain, the poll is built every 5 s from the pushed touches instead: each row
keeps the push's own source and receipt times and the open interest from the
same Full frame, and marks a contract with no push as `no_push_received`.
Empty or invalid depth remains
visible as a missing touch. The archive also records option reads for held
positions when they supply the scanner.

Each [option chain signal](AGENT.md#option-chain-signals) writes one `gate` row:
the exact chain and signals, the thresholds, the fresh spot and the original
quotes for the listed candidates, each marked tradable or not. No model screens
the row, so its verdict is `escalate: false` with the reason `no_model_screen`.
Rows from older builds hold the gate model's verdict and ranked prospects, or no
verdict when its turn failed.

The research replay reads a bounded gate cohort, not every gate row. It keeps
one observation per holding window, samples at most 128 evenly from the first
signal to the last, and reports the dropped count with the cohort. Only the
chosen bodies are read, so the read follows the cap and not the session's
signal count.

The controller puts structured evidence on a bounded queue. The existing
archive worker encodes it and writes one row per poll, with one observation
per requested contract inside the row. Failed option reads and queue overflow
leave gap records. A process crash can lose queued option evidence. The
research stage requires a continuous poll window around each simulated trade.

Run `nivra archive option-coverage --config PAPER_CONFIG --session YYYY-MM-DD`
to see master, poll, quote, missing touch, gate, and gap counts. Option evidence
uses the archive's `option_evidence` table. See the replay policy in
[Research](RESEARCH.md#compare-option-prospect-rankings).

## Measure recorded spreads

Candles carry no bid or ask, so flat slippage understates execution cost on
thin stocks and far-from-the-money options. Measure median full bid/ask spreads
from recorded two-sided quotes into a versioned JSON model:

```sh
nivra archive measure-spreads --config PAPER_JSON \
  [--from YYYY-MM-DD] [--to YYYY-MM-DD] \
  --output SPREAD_MODEL.json
```

The command runs outside the controller cgroup in a single repeatable-read,
read-only transaction over `public.quote_obs`, `public.feed_obs` and
`public.option_evidence` (skipping zero or crossed touches):

- **Cash equities:** bucketed by instrument key and inferred liquidity tier
  (`liquid`, `mid`, `thin` from peak observed session traded value) crossed
  with IST time of day (`open` before 09:45 IST and daily-bar open stamps,
  `mid` 09:45–14:59 IST, `close` 15:00 IST onward), with hierarchical median
  fallbacks.
- **Options:** bucketed by premium band (`low` < ₹25, `mid` ₹25–₹100,
  `high` ₹100–₹250, `deep` ≥ ₹250), strike-ladder distance from ATM (`atm` 0,
  `near` 1–2, `far` 3+), and days to expiry (`expiry_day` 0, `short` 1–2,
  `medium` 3–7, `long` > 7), falling back through `(premium, moneyness)`,
  `premium`, and the overall option median.

The JSON file carries `version`, `sessions`, `session_count` and an explicit
`caveat`. Quote recording began on 25 November 2026, so small session counts
explicitly warn that the model has seen few volatile days and may understate
stress spreads. Pass the model to `nivra option-backtest --spread-model` or in
an `archive_bars` request to apply `1x` normal and `2x` double half-spreads
and record provenance in the backtest report. See
[backtest an option strategy on minute history](RESEARCH.md#backtest-an-option-strategy-on-minute-history).
