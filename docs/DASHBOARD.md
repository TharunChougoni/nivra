# Dashboard

The dashboard is a read-only React workspace for watching a paper session. The
`nivra` binary serves it from committed static assets at `/` on
`127.0.0.1:8771`. Page load makes no Node, CDN or provider call. The dashboard
has no trading controls.

## Open the dashboard

The paper worker serves the dashboard for its running session. Open
`http://127.0.0.1:8771/` and enter the dashboard token.

To use the Backtest lab without a session, start the research-only dashboard.
It shows no controller state. Stop the paper worker first, because both bind
the same port.

```sh
nivra dashboard --token-file TOKEN_FILE [--config PAPER_CONFIG]
```

The token file must hold at least 32 characters. With `--config`, the
dashboard uses that config's `dashboard` settings and `dashboard_public_host`.

To replace the token, run the command below and restart the service. It writes
32 random bytes as hex, or the token you pass, to the token file with mode
`0600`.

```sh
nivra dashboard-token rotate --config PAPER_CONFIG [--token TOKEN]
```

## Authentication and request rules

- Every `/api/v1` route needs `Authorization: Bearer <token>`. The browser
  keeps the token in session storage for the tab. **Lock** clears the token,
  the loaded data and the chart cache.
- The server accepts the `Host` `127.0.0.1:8771`. If the config sets
  `dashboard_public_host`, it also accepts that host over HTTPS. It refuses
  any other `Host` or `Origin`.
- Failed authentication draws from a token bucket of
  `dashboard.failed_auth_per_minute` attempts (default 30). An empty bucket
  returns `429` with `Retry-After`.
- Query strings are limited to 2 KiB, strict UTF-8 percent decoding, known
  keys and no duplicate keys. Errors are `{"v":1,"error":"<code>"}`.
- Only `POST /api/v1/backtest` accepts a method other than `GET`. Unknown
  paths return `404`.
- A pool of `dashboard.workers` threads (default 4) serves a queue of
  `dashboard.queue` requests (default 16). A full queue returns `503 busy`
  with `Retry-After: 1`.

The static login page and assets carry no account data. `/SOURCES.md` and
`/LICENSES.txt` list the vendored sources and licences.

## What you see

The unlock screen asks for the dashboard token. After that, a fixed sidebar
(a drawer on a phone) lists the nine pages. The top bar shows the controller
condition, the mode, the last tick age, the stream state, the IST clock, the
session picker, refresh, the evidence drawer and lock. A strip of streamed
prices under it sets the watched instrument. **Ctrl+K** or **Cmd+K** opens
the command palette for pages, sessions, refresh, theme and lock. Typing two
or more letters also searches the whole instrument catalog; choosing an
instrument opens it on the Instruments page (`#/instruments/<key>`).
The evidence drawer shows the identity, clocks, report revisions and any
report that failed to load.

The mode chip shows **Paper**, **Live trading** or **Mode unknown**. The dashboard
shows **Live** only when the meta and summary responses agree on live mode.
A missing or contradictory report shows **Mode unknown**.

| Group | Section | Route | Shows |
|---|---|---|---|
| Trade | Overview | `#/overview` | Equity, day P&L net of fees, fees, cash, exposure, drawdown, fills and model spend. Equity chart, lane activity, positions and alerts. Each capital sleeve names who may open new risk there (or why it stands down), its risk mode, exposure, how old its held marks are, and any lots an earlier version left behind. |
| Trade | Options, Intraday cash, Swing | `#/sleeve/options`, `#/sleeve/intraday`, `#/sleeve/swing` | Money, execution and history for one sleeve. |
| Trade | Portfolio & fills | `#/portfolio` | Positions, order lifecycle, fills and plans with their validation verdicts. |
| Research | Progress & qualification | `#/progress` | Research nights, jobs and qualification by sleeve. |
| Research | Scoreboard | `#/scoreboard` | Shadow outcomes by version and session. |
| Look | Charts | `#/charts` | Nifty, holdings, local watchlist, indices and results calendars. |
| Look | Instruments | `#/instruments` | The verified cash catalog, captured instrument metadata and option chains. |
| System | Model lanes | `#/lanes` | Cards for the desk, review and research lanes, and for any other lane an older journal holds turns of, with each role's budget left today, a timeline of turns, why lanes woke up and recent turns grouped by role and book, research campaign or review. Each turn row shows what the model asked for beside what the host did about it: the desk lane's applied or discarded strategy choice, or, in an older journal, a plan's actions with the paper desk's decision. A request whose outcome the journal does not hold reads **Not reported**. Hovering a row shows the per-action verdicts and the turn's recorded hashes (pi session file, prompt and answer SHA-256). Choosing a lane or turn opens `#/lanes/<lane>`: a full-height reader of that lane's conversation (a research turn's Markdown prompt as written, a desk or review brief as labelled rows when it is JSON, with the raw JSON one toggle away; reasoning; grouped tool calls; the answer as formatted text; and turn details). Close, Escape or Back return to the overview. |
| Research | Idea lineage & notes | `#/research` | The research loop with its step, when it next works, today's budget, campaign and latest experiment; research turns, each opening the research conversation; the idea lineage view, which traces each idea from its hypothesis through its graded qualifying trials (version digests, frozen tape and evaluator, attempts, review, registration, shadow and selection) beside the campaign's trials and holdout metadata, plus the newest diagnostic comparisons as metadata; a read-only browser over the research workspace that lists folders and renders Markdown files (strategy documents, notes, journals); and the trigger journal, newest first. |
| Look | Scanner | `#/scanner` | The current prospects, missing or stale instruments and screen totals for NSE cash equities. |
| Legacy link | Strategies | `#/strategies` | The strategy run on each scan: its author, accepted result, recent actions, gate refusals and fills. A forward test beside it, with coverage, skipped scans and the two books' outcomes side by side. An options strategy panel, when one is configured, with what it watches and why it waits. Also strategy references from the scanner and the registered research library. The research loop moved to `#/research`. |
| System | Backtest lab | `#/backtest` | Offline replay of a manifest and its quote events. |
| System | Sessions | `#/sessions` | Current and archived paper sessions. |
| System | Health | `#/health` | Feed (both sockets: the price stream and the depth stream with its fresh quotes), history, controller, research, calendar and alert status. |

The old routes `#/models` and `#/runs/*` open `#/lanes`. The pi lanes are
desk, research and review. Model lanes lists every turn the journal
holds, research included; `#/research` holds that lane's loop, budget and
record. See [agent lanes](AGENT.md) and
[direction](DIRECTION.md).

The Research loop and record mark failed, invalid, and abandoned experiments
as faults. The trigger journal displays a matching trigger name and reason once.

How the dashboard treats evidence:

- It shows a value only when a report recorded it. A missing value reads
  **Not reported**. The dashboard never fills a gap with zero or a guess.
- An order shows five stages: intent, validated, submitted, acknowledged and
  filled. Only a fill record marks it filled. An acknowledgement is never
  shown as a fill.
- Charts use the recorded receipt times. The browser's clock never replaces a
  quote time.
- Minute bars come from quote receipts, not exchange OHLCV. A `no_trade`
  minute draws as a flat step. An `unobserved` minute, such as during a feed
  outage, breaks the line and is shaded.
- Past sessions and multi-day instrument history load on demand from the
  TimescaleDB market archive when `market_archive` is configured, without
  holding historical series in controller memory. Today's live view keeps
  streaming from controller memory over SSE.
- A failed read clears that section's financial values instead of showing
  stale ones.

## Refresh

The browser opens one server-sent event stream at `/api/v1/events`. If the
stream fails, it falls back to a held long poll. The stream is gzipped when
the browser accepts gzip.

The stream carries two frame types:

- `summary_changed` carries the summary ETag and `revisions`, a content hash
  for each projection: `portfolio`, `fills`, `plans`, `scanner`, `sessions`,
  `health`, `alerts`, `agent` and `agent_turns`. The browser refetches only
  the projections whose hash changed. The server sends a changed revision at
  most once a second, and `scanner` at most once every 15 seconds. With no
  change, it still sends the summary every 5 seconds.
- `price_batch` carries the latest receipt price of recently observed
  instruments, every `dashboard.price_batch_interval_ms` (default 2000). A
  new stream gets a full frame. Later frames carry only instruments whose
  receipt moved.

**Refresh**, a stream gap and returning to the tab refetch every projection.

The controller publishes the summary at most once a second. A pass that comes
sooner publishes it anyway when the status line, the book's halt, stop or
close flags, its fills or positions, a read lane's failure, the archive writer
or the lanes' state changed.

Publishing costs the controller only a snapshot: a copy of the portfolio and
its own small status values. The `dashboard-summary` thread builds the view
from that snapshot with its own read-only connection to the book, reads the
strategy library, research ledger and updater files, records the equity
checkpoint, then encodes the summary and stores the view for the other
routes. A snapshot the thread has not started is replaced by the next one. A
view that fails to build prints `dashboard_view_failed` to the service journal
once per reason and the dashboard keeps the last view; trading never waits
on it.

Only the controller loop sends `summary_changed`. Stream heartbeats and
`price_batch` frames keep flowing when the loop stalls. If no
`summary_changed` arrives for 15 seconds (three summary refreshes), the browser
reads the summary and health directly. When health reports the controller
stale, the state banner says the controller has stopped updating and names its
last update time. The browser clock never decides this. The next `summary_changed` clears the banner.

## API routes

All routes live in `rust/nivra-web/src/web/` and return JSON with
`"v":1`. List routes take `cursor` and `limit` and return `next`.

| Route | Returns |
|---|---|
| `GET /api/v1/meta` | Version, paper or live mode, account alias, broker roles, dashboard limits and capability names. |
| `GET /api/v1/summary` | Session phase, identities, readiness, equity, `valuation`, cash, `sleeves`, counts, feed and alerts, `controller_latency` (see [controller latency](OPERATIONS.md#read-controller-latency)), plus `revisions`. Built once per trading loop. |
| `GET /api/v1/portfolio` | Cash, capital, the allocation ledger, `sleeves`, marks, positions, fees and book state. |
| `GET /api/v1/fills` | Simulated fills, newest first. |
| `GET /api/v1/plans?date=` | Recorded plan actions, execution verdicts and planner status for the loaded session. |
| `GET /api/v1/scanner?segment=prospects\|missing\|screens` | Scanner rows, coverage and reasons for missing instruments. |
| `GET /api/v1/instruments` | The verified NSE cash catalog. Add `scope=all` for captured metadata, filtered by `market_segment`, `kind` and `q`. |
| `GET /api/v1/instruments/chain?underlying_key=&expiry_ms=` | The call, strike and put chain and matching futures for one underlying and expiry. Optional `market_segment`. |
| `GET /api/v1/sessions` | Current and archived session checkpoints. |
| `GET /api/v1/health` | Readiness, feed and history state, controller liveness, retention, model budgets, alerts and updater status. |
| `GET /api/v1/alerts` | Alerts with their original evidence. |
| `GET /api/v1/series?kind=receipt-minute-bar&instrument=&from=&to=` | Minute bars from quote receipts, with classified gaps and `watermark_ms`. |
| `GET /api/v1/series?kind=archive-minute-bar&instrument=&from=&to=&limit=` | Paged minute bars from the market archive (`minute_bars` where present or `quote_obs` bucketed by minute). Max range 14 days; max `limit` is `series_max_points`. |
| `GET /api/v1/series?kind=archive-daily-bar&instrument=&from=&to=&limit=` | Paged daily bars from `daily_bars` in the market archive. Max range 366 days; max `limit` is `series_max_points`. |
| `GET /api/v1/series?kind=account-equity&from=&to=` | The current session's recorded cash, equity, mark basis and whether that checkpoint used older held marks. Each point includes `sleeves`, a map from sleeve to `equity` and `stale_marks`. Restart restores checkpoints from the session’s `equity.sqlite`. Rows from before the upgrade have null `sleeves`. Freshness is unknown for older checkpoints that lack the metadata. |
| `GET /api/v1/agent` | pi lane turns, newest first, with tool calls, usage, restarts, trigger counts and per-lane totals. Each turn carries its canonical `role` (`portfolio`, `researcher` or `reviewer`; `null` on older rows) and the evidence the journal recorded: the plan's requested actions with the host's per-action verdicts, the desk lane's recorded strategy choice, the paper desk's decision joined from `plans.ndjson` by turn id, and the book, campaign or review ID, the evidence cutoff, the remaining lane or autonomous research budget after the turn, and the recorded hashes. A fact the journal does not hold is null, never inferred. `limit` is 1 to 200, default 50. |
| `GET /api/v1/research` | Research-lane turns (newest 50), the trigger journal (newest 100 rows: event, lane, time and the trigger kinds and reasons), and the research record's newest 30 ideas with their experiments and findings, read from `research.sqlite` opened read only. `memory.unavailable` with a reason when the record does not exist. The `lineage` block follows each idea to its status: campaigns with trial use and holdout metadata only (window, state and a verdict after retirement), the experiments' attempts and frozen source, params, tape and evaluator digests, shadow windows and incumbent cells, plus the newest ten diagnostic comparisons from `strategy-comparison-jobs` as job status metadata. |
| `GET /api/v1/research/files?path=` | One folder listing or one text file under `<sessions_root>/research/workspace`. The path is relative; hidden names, `..` and symbolic links are refused. Folders list up to 500 entries, folders first. Text files (`.md`, `.txt`, `.json`, `.luau`, `.py`, `.csv`, `.yaml`, `.yml`, `.toml`, `.ndjson`) return up to 512 KiB; other files return no text. |
| `GET /api/v1/agent/transcript?lane=` | One lane's newest eight session files as chat exchanges, capped at `transcript_max_bytes` with `truncated` set when the cap cuts a page. `limit` is 1 to 50, default 20. System prompts are not served. |
| `GET /api/v1/selection?cursor=&limit=` | The `desk` array gives the newest settled desk decision per sleeve in the current session’s retained trigger journal. It is independent of selection pagination. The per-sleeve selection record: `latest` is the record file the next scan and a restart read, one per sleeve, and `history` is every decision the host rotation or a desk lane turn journalled to `triggers.ndjson`, newest first. Each row carries the cutoff, incumbent and challenger, each leg's after-cost result, drawdown and fees on the legs' common dates, the cash baseline, the decision and its durable reason, the lane `turn_id` when a lane made the call, and the next review. Read only: a refresh never starts a replay, a comparison or a model turn. `limit` is 1 to 100, default 50. |
| `GET /api/v1/events` | The event stream. `?poll=1&after=N` is the long-poll fallback. |
| `GET /api/v1/backtest/example` | A labelled synthetic backtest input. |
| `POST /api/v1/backtest` | Runs an offline replay. Returns `409 backtest_paused_for_trading` unless the research-only dashboard serves it. |

The **Capital sleeves** panel on Overview shows Nifty options (`options`),
Intraday stocks (`cash_intraday`) and Swing stocks (`cash_swing`). Each
section has its own session equity curve, holdings, strategy, applicable risk
limits and last desk decision. A missing desk record reads **Not reported**.
The selection result appears separately because a desk request can be refused.

Each row of `sleeves` reports allocated `capital`, `cash`, marked `equity`,
`pnl`, `exposure` and `open_positions`, plus these details:

- `entries` says whether any writer may open new risk in that sleeve
  (`status` is `active` or `standing_down`). `reason` is the host's own code
  when it stands down: a book halt, an operator stop, an active risk latch,
  `no_strategy_run_here` when strategy execution is on but no run holds the
  sleeve, `strategy_execution_off`, `no_swing_plan_today` when the swing
  sleeve has no rebalance plan for the session, or `swing_protective_exits`
  when no swing version may run and the session's plan only sells the held
  lots. `writers` lists the entry paths
  that may write it now: a `strategy_run` with its `strategy_id` and `basis` (the
  run's id is the accepted version). The swing sleeve's writer is the accepted
  version whose rebalance plan is stored for the session. The separately displayed `assignment`
  identifies the registered writer and generation even while entries are
  paused.
- `risk` repeats the book's risk `mode` and the `latches` that pause this
  sleeve: book latches (`scope: "book"`) and the sleeve's own
  (`scope: {"sleeve": ...}`). Another sleeve's latch never shows here, and a
  sleeve with none reads `active`.
- `evidence` gives the sleeve's held-mark age: `oldest_mark_age_ms` is null
  when it holds nothing, `stale_marks` counts marks outside the executable
  bound, and `max_age_ms` is that bound.
- `inherited_positions` counts held lots whose opening run is not the sleeve's
  current strategy run. It is null when no strategy run writes the sleeve.

`GET /api/v1/portfolio` gives each held lot in `positions` an `origin`: the run
that opened it, read from the position or its opening fill. A lot that the
current run did not open is one an earlier version left behind. Each lot also
carries its recorded `exit_intent` and the `mark` with `marked_at`.

Expand a holding under its sleeve for **Price since entry**. The first point
is the lot’s `opening_fill` (`at` and `price`), traced through additions,
partial sales, splits and bonuses. A split or bonus scales the opening price
to the lot's current units, so it reads against post-split marks. The last point uses the book’s mark and its receipt time.
Same-day charts use receipt minutes, with archive history when the feed
started late. Overnight charts use archived minute bars, switching to daily
bars after five days. The chart flags truncated history and missing bars.
If the opening fill cannot be traced, the chart reports it missing.

`valuation` says whether the reported equity is a fresh valuation. Its
`marks_fresh` is false when a held mark sits outside the two-second executable
bound, and it lists the `stale_instruments`, `stale_mark_count`,
`oldest_mark_age_ms` and `max_age_ms`. The equity itself stays the recorded
mark, never a guess. Each stale held instrument also appears as a warning alert
in the summary's `alerts` while the trading session is active; sleeping and
post-close views keep the stale marks in `valuation` without overnight alerts.
The equity chart labels a checkpoint taken from older marks as an older
valuation instead of drawing it as fresh.

`meta`, `health` and the lane routes support ETag revalidation. Financial
projections are `no-store` or `private, no-cache`.

The controller journal records `equity_checkpoint_write_failed` when a
checkpoint stays in memory but cannot be saved to `equity.sqlite`. If a restore
fails, the journal records `equity_checkpoint_restore_failed` and the dashboard
continues with the checkpoints it could load.

## Backtest lab

Paste a manifest and its quote events in NDJSON. The shared replay engine
checks the engine and data hashes, the order of events, identities, fees,
slippage and open exposure. It does not turn candles into quotes and does not
invent a closing fill. The manifest is limited to 512 KiB and the events to
4 MiB. The compute deadline is `dashboard.backtest_timeout_ms` (default 3000).

The browser keeps at most ten reports and can export each one as JSON. For the
same replay on the command line, run:

```sh
nivra backtest-fingerprint
nivra backtest --manifest MANIFEST --events EVENTS
```

[Shared replay](reference/SHARED_REPLAY.md) describes the formats.

## Settings

The `dashboard` block of the paper config holds these keys. A key at its
default is left out of the serialized config. The config loader validates the
range of each key.

| Key | Default | Effect |
|---|---:|---|
| `workers` | 4 | HTTP worker threads. |
| `queue` | 16 | Requests waiting for a worker. |
| `gzip_min_bytes` | 1024 | Smallest response that is gzipped. |
| `backtest_timeout_ms` | 3000 | Backtest compute deadline. |
| `sse_max_streams` | 3 | Concurrent event streams. Extra clients use long poll. |
| `sse_heartbeat_ms` | 15000 | Event stream heartbeat. |
| `sse_write_timeout_ms` | 30000 | Timeout for one stream write. |
| `longpoll_hold_ms` | 25000 | Long-poll hold time. |
| `transcript_max_bytes` | 2097152 | Cap on one assembled transcript response in bytes. |
| `transcript_text_max_bytes` | 16384 | Cap on transcript text per field. |
| `transcript_args_max_bytes` | 4096 | Cap on tool arguments per call. |
| `series_max_points` | 2000 | Points in one series response. |
| `series_max_range_ms` | 86400000 | Longest `from` to `to` span. |
| `equity_max_points` | 4096 | Maximum account-equity checkpoints held in memory. |
| `equity_sample_interval_ms` | 15000 | Least time between equity checkpoints. |
| `price_batch_instruments` | 24 | Instruments in a full `price_batch` frame. |
| `price_batch_interval_ms` | 2000 | Time between `price_batch` frames. |
| `failed_auth_per_minute` | 30 | Failed authentication attempts allowed per minute. |
| `retention.pack_after_days` | off | Pack raw model archives after this many days. |
| `retention.delete_after_days` | off | Delete raw model archives after this many days. |
| `model_prices.*` | none | INR per million input, output and cached tokens, for cost figures. |
| `instrument_catalog` | none | Leave unset for the NSE BOD archive. Set `source` to `"complete"` for the complete-market BOD capture. |

The config still accepts `history_read_max_bytes`, `history_max_files` and
`blob_slice_max_bytes` so that existing config hashes stay the same. The
workspace does not use them.

[Operations](OPERATIONS.md) describes archive retention.

## Design system

The workspace is a calm, low-contrast trading desk. It is dark first. Colour
separates meaning, not decoration. Every token lives in
`src/styles/app.css` as an OKLCH value on `:root`. The light theme is the
same token set with other values under `[data-theme="light"]`. Components
use only the semantic names.

### Palette

Neutrals carry one warm tint (hue 75, chroma 0.006 to 0.010). Nothing is pure
black or white. Surfaces step up in lightness by about 0.03 and separate with
hairline borders. Accents keep chroma at or below 0.08. Contrast is the WCAG
ratio against the token named in the column.

| Token | Dark (OKLCH) | vs `bg` | vs `surface` | Use |
|---|---|---:|---:|---|
| `bg` | 0.180 0.006 75 | 1.00 | 1.06 | Page canvas |
| `surface` | 0.208 0.006 75 | 1.06 | 1.00 | Panels |
| `raised` | 0.236 0.007 75 | 1.13 | 1.07 | Hover rows, inputs, chips |
| `overlay` | 0.262 0.007 75 | 1.22 | 1.15 | Palette, drawers, tooltips |
| `line-subtle` | 0.268 0.007 75 | 1.24 | 1.17 | Row dividers |
| `line` | 0.312 0.008 75 | 1.44 | 1.36 | Panel borders |
| `line-strong` | 0.400 0.009 75 | 2.04 | 1.93 | Input borders, chart axes |
| `text` | 0.905 0.008 75 | 14.17 | 13.41 | Figures, titles, body |
| `text-2` | 0.765 0.010 75 | 8.91 | 8.43 | Secondary text, labels |
| `text-3` | 0.665 0.010 75 | 6.16 | 5.83 | Metadata, captions, axis ticks |
| `text-4` | 0.540 0.010 75 | 3.71 | 3.51 | Placeholders and non-essential marks only (3:1) |
| `accent` | 0.735 0.060 245 | 8.07 | 7.64 | Focus, selection, links (dusty blue) |
| `accent-soft` | 0.290 0.028 245 | — | — | Selected row and active nav fill |
| `gain` | 0.745 0.068 148 | 8.53 | 8.07 | Gains, OK status (sage) |
| `loss` | 0.715 0.072 32 | 7.24 | 6.85 | Losses, faults (clay) |
| `warn` | 0.790 0.072 82 | 9.69 | 9.17 | Warnings, stale data (ochre) |
| `live` | 0.760 0.080 62 | 8.62 | 8.15 | Live mode label only |
| `live-band` | 0.300 0.040 62 | — | — | Live mode band only |

Each status colour has a `-soft` fill at L 0.28 for chips and row tints, and
always comes with an icon and a word. Gains and losses always carry a sign.
Live mode shows one ochre **Live trading** chip in the top bar, with the
order broker and account on hover, and the brand line reads **Live desk**.
The owner chose this over a page-wide band and frame. Paper mode shows a quiet
neutral **Paper** chip.

The light theme is a token swap. Choose it from the command palette, and
the browser remembers the choice. It uses the same hues: `bg` 0.965, `surface` 0.988, `text`
0.255 (14.25:1), `text-3` 0.490 (5.66:1), `accent` 0.500 0.070 245 (5.37:1),
`gain` 0.495 0.075 148 (5.35:1) and `loss` 0.505 0.090 32 (5.53:1).

### Type, space and shape

- **Fonts.** Inter (variable, Latin subset, bundled as `inter.woff2`) for
  the interface and system monospace for hashes, identifiers and code. All
  figures use `tabular-nums`, so numeric columns align right.
- **Type scale** (px, size/line height): 12/16 caption and eyebrow, 13/20
  table and dense text, 14/20 body, 16/24 panel title, 20/28 page title,
  28/32 key figure, 34/40 equity figure. Weights are 400, 500 and 600.
  Eyebrow labels are 12 px, 500, with 0.04em tracking.
- **Spacing** follows a 4 px grid: 4, 8, 12, 16, 20, 24, 32, 40, 48. Panels
  pad 16 (20 at 1440 and wider). Page gutters are 16 on a phone, 24 on a
  laptop and 32 on a desktop. Grid gaps are 12 to 16.
- **Radii:** 4 chips, 6 controls, 10 panels, 14 dialogs and chat bubbles, full
  for status dots and pills.
- **Elevation.** Panels are flat with a hairline border. Popovers add
  `0 8px 24px` at 35 % neutral black. Dialogs and drawers add `0 24px 64px`
  at 45 %. Shadows are never coloured.
- **Layout.** Fixed 232 px navigation from 1024 px, a drawer below it. Content
  uses a 12-column grid with 16 px gaps and a maximum width of 1600 px.
  Below 640 px, everything stacks into one column and tables scroll
  inside their panel.

### Motion and effects

Durations are 120 ms (hover, press), 180 ms (fades, expand and collapse) and
220 ms (drawers, dialogs). Entrances ease out with
`cubic-bezier(0.22, 1, 0.36, 1)`. Exits take 120 ms and ease in. Nothing
bounces. `prefers-reduced-motion` turns every effect off, through
`MotionConfig reducedMotion="user"` and the CSS media query.

| Effect | Purpose | Where |
|---|---|---|
| Soft canvas vignette (L +0.02 radial at the top) | Anchors the chrome | Page background |
| Scrim with 3 px backdrop blur | Focus on the overlay | Command palette, drawers |
| Neutral elevation shadow | Separates floating layers | Popovers, tooltips, dialogs |
| Shared-layout indicator | Shows where you are | Active navigation item, tab underline |
| Staggered fade and 4 px rise, 30 ms apart | Orients on a route change | Panels on first render of a route |
| Number tween, 280 ms | Shows a value changed without a flash | Key figures |
| Chart reveal, 320 ms clip from left | Shows that a series loaded | Line charts, first draw only |
| Hover sheen (one lightness step) | Shows what is clickable | Rows, nav items, buttons |
| Live dot, 2.4 s opacity breath | Shows the stream is live | Stream status, in-progress model turn |
| Skeleton shimmer, 1.6 s | Shows content is coming | Loading panels |

The live dot and the skeleton shimmer are the only looping effects. If an
effect draws the eye more than the data in a screenshot review, it is
toned down or removed.

### Charts

Charts use uPlot (loaded on first use as `uPlot.esm.js`) and the same
tokens. Grid lines use `line-subtle` and axes use `line-strong` with
`text-3` tick labels at 12 px. Series are 1.5 px lines in `series-1` to
`series-6` (L 0.72, C 0.062 at hues 245, 148, 82, 320, 195 and 32). Fills
are a 12 % to 0 % vertical wash of the line colour. Unobserved spans break
the line and are shaded with `raised`. Every chart has a text summary for
screen readers and a designed empty state.

## Change the frontend

The source is in `rust/nivra-web/src/web/v2`: Vite, React and strict
TypeScript. The built `bundle/` is committed and embedded in the binary.
After a frontend change, run the
[dashboard frontend gate](../AGENTS.md) and commit the source, the lockfile
and the bundle together.

To work against a synthetic trading day, run the command below. It serves the
workspace on `127.0.0.1:5173` with a fixture API. Unlock it with any 64-hex
token. The fixture API never enters the built bundle.

```sh
npm run dev:mock --prefix rust/nivra-web/src/web/v2
```

## Research progress and scores

Open **Progress & qualification** for the latest 14 recorded nights, the
latest plan and outstanding or lost lane jobs across the ledger. New nights count successful quote and swing confirmations and options
acceptance separately from library registrations. Nights recorded before
research schema v5 show a dash for that pass count. The running count
is current. A pin belongs to one cash sleeve. A disabled version keeps its
historical stage. Waiting days start when the version reached its stage.

**Scoreboard** shows 12 or 20 scored session dates, newest first. Select a
cell for costs-adjusted results and market conditions. A question mark means
inconclusive, a cross marks a strategy failure or recorded rule breach, and a
dash means no score. A cell before the version's first scored session is
blank and reads **Not on the scoreboard yet**. Each cell is named by its
session and what it shows. The read-only routes are `/api/v1/research/progress`,
`/api/v1/qualification` and `/api/v1/scoreboard`. The last accepts sleeve,
stage, sessions, limit (up to 100 versions) and cursor.

## Sleeve money and execution

Open a sleeve from Overview or use `#/sleeve/options`, `#/sleeve/intraday`
or `#/sleeve/swing`. Money shows the session change from opening equity,
the last five sessions when known, and the result since allocation. The
account and sleeve curves retain their recorded marks. The loss line sits
at the sleeve's equity less its remaining loss room. Swing has no daily
limit. Execution shows the sleeve
runner or swing rebalance. History shows daily results by exchange date.

`/api/v1/sleeves/performance` reads up to 366 prior session directories.
The dashboard worker keeps one `sleeve_day` row per session in the
session's `equity.sqlite`:

- `opening`: each sleeve's equity when the session's first sample was
  taken, less the capital moved in that session so far. It is written once,
  so a later transfer or a reviewed risk reset never changes it.
- `transfers`: each sleeve's allocations dated that session.
- `marks`: the latest sample of each sleeve.
- `close`: the sealed book's sleeves, written once at the seal.

A sleeve's day is close (or the latest marks) less opening less
transfers. Overview's **Today after fees** and each sleeve's today use the
same opening. A session without a row falls back to its last sleeve
checkpoint and the previous session's close. Sealed sessions are read
once per dashboard process; a session that is busy or unreadable shows as
a gap and is read again on the next request. Observed options runners are
kept in `slot_runner`.

**Deepest fall from a peak** sums the daily results from the first
session's opening and reports the largest fall below their running peak,
so a transfer or a larger allocation is never a fall. Completed trades run
from flat to flat, including fees, option expiry settlements and the units
and cash of corporate actions. A sale larger than the tracked lot (for
example, a split the book does not show) drops that lot uncounted. A
sleeve whose trade record cannot be read shows no trade statistics; the
other sleeves and the daily results still load. Partial sales and open
lots stay out of the win rate. Slot results are completed trades closed in
that window. `/api/v1/desk-decisions` lists the latest 150 choices with
available replay grades. A failure returns a bounded reason, for example
`performance_history_unavailable`.

## Charts

Charts loads when opened. The configured Nifty underlying supplies the main
candles, and the configured index keys supply the other index panels. Options
triangles match entries and exits to the same minute or exchange date.
Move the pointer or use the arrow keys to align the panels. **% vs Nifty**
subtracts the benchmark return from each instrument's return, starting at
their first shared bar. Missing pairs leave a gap.

The watchlist saves up to 12 catalog symbols in this browser. Remove a
symbol with its × button. Since entry starts at the oldest open holding.
The wall runs up to three price reads at once. A refresh keeps the bars
on screen and reads each instrument again from its last bar; daily ranges
are read once per session. It uses receipt bars for one
day where available and limits archive reads to 14 days of minute bars or
366 days of daily bars. The server's point limit also applies.
