# Dashboard

The dashboard is a read-only React `v2` web application served by `nivra` at `http://127.0.0.1:8771/`.
The binary embeds the compiled Vite bundle (`rust/nivra-web/src/web/v2/bundle/`), so page load requires no Node process, CDN, or provider call.
The dashboard provides no trading controls.

## Open the dashboard

During a session, open `http://127.0.0.1:8771/` and enter the dashboard token.
When the paper worker is stopped, start the research-only dashboard instead:

```sh
nivra dashboard --token-file TOKEN_FILE [--config PAPER_CONFIG]
```

Rotate the dashboard token (minimum 32 characters, mode `0600`) and restart the service with:

```sh
nivra dashboard-token rotate --config PAPER_CONFIG [--token TOKEN]
```

## Authentication and HTTP rules

- Every `/api/v1` request requires `Authorization: Bearer <token>`. The browser stores the token in session storage.
- Allowed hosts are `127.0.0.1:8771` and optional `dashboard_public_host` over HTTPS. Other `Host` or `Origin` values fail.
- Failed authentication consumes a token bucket (`dashboard.failed_auth_per_minute`, default 30) and returns `429`.
- Query strings are capped at 2 KiB with strict UTF-8 decoding, known keys, and no duplicate keys.
- Only `POST /api/v1/backtest` uses a method other than `GET`.
- Payloads at or above `dashboard.gzip_min_bytes` (default 1,024 bytes) serve gzip-compressed when requested.
- Cached endpoints (`/api/v1/meta`, `/api/v1/health`, `/api/v1/research`, `/api/v1/research/progress`, `/api/v1/agent/transcript`) support `ETag` and `304 Not Modified`.

## Pages

Navigation groups pages into four sections (`Trade`, `Research`, `Look`, `System`).
Press **Ctrl+K** or **Cmd+K** to open the command palette for pages, sessions, theme, and instrument search.

| Group | Page | Route | Shows |
| --- | --- | --- | --- |
| Trade | Overview | `#/overview` | Equity, day P&L after fees, cash, exposure, drawdown, `MultiTimeChart`, sleeves summary, and actionable alerts. |
| Trade | Options, Intraday cash, Swing | `#/sleeve/options`, `#/sleeve/intraday`, `#/sleeve/swing` | Per-sleeve equity curve (`fromMarketOpen`), holdings, strategy runner, risk limits, and daily history. |
| Trade | Portfolio & fills | `#/portfolio` | Positions, order lifecycle, fills, and validation verdicts. |
| Research | Research | `#/research` | Five-arena loop header, arena board with sparklines, `TrajectoryChart`, candidates, families, and workspace files. |
| Research | Progress & qualification | `#/progress` | 14-night five-arena stacked chart, night plans, job states, and forward/promotion matrix. |
| Research | Scoreboard | `#/scoreboard` | Nightly shadow outcomes across 12 or 20 sealed sessions by version and sleeve. |
| Look | Charts | `#/charts`, `#/charts/<key>/<symbol>` | Interactive candlestick focus stage (Nifty, holdings with entry/target/stop guides, scanner movers, watchlist), `% vs Nifty` comparisons, and side-by-side sleeve P&L calendars. |
| Look | Instruments | `#/instruments`, `#/instruments/<key>/<symbol>` | Summary KPI cards, `Verified cash`, `Active today`, `Options & futures`, and `All captured` tabs, auto-selected price history and desk snapshot inspector, clickable option chains, and Chart/Watchlist links. |
| Look | Scanner | `#/scanner` | Current prospects, missing or stale instruments, and screen totals. |
| System | Model lanes | `#/lanes` | `desk`, `research`, and `review` lane cards, budgets, turn timeline, and full-height reader (`#/lanes/<lane>`). |
| System | Backtest lab | `#/backtest` | Offline replay of a manifest and quote events (`POST /api/v1/backtest`). |
| System | Sessions | `#/sessions` | Current and archived paper sessions. |
| System | Health | `#/health` | Both WebSockets, `key_health`, history prep, controller latency, research status, calendar, disk space, and alerts. |

Legacy routes `#/models` and `#/runs/*` redirect to `#/lanes`. `#/strategies` remains available for strategy detail views.

## Refresh and streaming

The browser opens one SSE stream at `/api/v1/events` (with held long-poll fallback `?poll=1&after=N`).

- `summary_changed` sends the summary ETag and per-projection `revisions`. The client refetches only changed projections.
- `price_batch` sends latest receipt prices every `dashboard.price_batch_interval_ms` (default 2,000 ms).
- The `dashboard-summary` thread builds snapshots off the controller thread and writes equity checkpoints to `equity.sqlite`.
- Stale held marks show inside `valuation` without overnight alerts after close.

## API routes

All routes live under `rust/nivra-web/src/web/v1/` and return JSON with `"v": 1`.

| Route | Returns |
| --- | --- |
| `GET /api/v1/meta` | Version, mode, account alias, limits, and capabilities. |
| `GET /api/v1/summary` | Phase, equity, `valuation`, cash, `sleeves`, `market_feed`, `strategy_execution`, `research_loop`, `controller_latency`, alerts, and `revisions`. |
| `GET /api/v1/portfolio` | Cash, capital, allocations, `sleeves`, marks, positions with `origin`, fees, and risk latches. |
| `GET /api/v1/fills` | Simulated fills, newest first. |
| `GET /api/v1/plans?date=` | Recorded plan actions and validation verdicts. |
| `GET /api/v1/scanner?segment=` | `prospects`, `missing`, or `screens`. |
| `GET /api/v1/instruments` | Verified cash catalog (or `scope=all` filtered by segment, kind, and query). |
| `GET /api/v1/instruments/chain` | Option chain and futures for `underlying_key` and `expiry_ms`. |
| `GET /api/v1/sessions` | Current and archived session checkpoints. |
| `GET /api/v1/health` | Feed, history, controller liveness, retention, budgets, alerts, disk space, and updater status. |
| `GET /api/v1/alerts` | Recorded alerts with original evidence. |
| `GET /api/v1/agent` | Lane turns, tool calls, usage, restarts, and per-lane totals. |
| `GET /api/v1/agent/transcript?lane=` | Folded chat exchanges from newest eight session files, capped at `transcript_max_bytes` (default 2 MiB). |
| `GET /api/v1/research` | Five-arena Explore board, candidate lineage, families, and recent turns (cached, pre-gzipped, ETag). |
| `GET /api/v1/research/progress` | 14-night history, plans, and forward matrix (cached, pre-gzipped, ETag). |
| `GET /api/v1/research/files?path=` | Safe directory listing or bounded text preview inside `<sessions_root>/research/workspace`. |
| `GET /api/v1/qualification` | Version qualification rungs by sleeve and slot. |
| `GET /api/v1/scoreboard` | Shadow session rows by version, sleeve, and date. |
| `GET /api/v1/sleeves/performance` | Daily sleeve performance and trade statistics across up to 366 sessions. |
| `GET /api/v1/desk-decisions` | Latest 150 desk choices with replay grades. |
| `GET /api/v1/selection` | Per-sleeve selection records and history. |
| `GET /api/v1/series` | `receipt-minute-bar`, `archive-minute-bar`, `archive-daily-bar`, or `account-equity`. |
| `GET /api/v1/events` | SSE event stream or long-poll fallback. |
| `GET /api/v1/backtest/example` | Synthetic replay example. |
| `POST /api/v1/backtest` | Offline replay (`409 backtest_paused_for_trading` while paper worker runs). |

## Design system

Tokens live in `rust/nivra-web/src/web/v2/src/styles/app.css` as OKLCH values on `:root` (dark default) and `:root[data-theme="light"]`.
Components use semantic names only. Tailwind default colors are disabled.

| Token | Dark OKLCH | Light OKLCH | Purpose |
| --- | --- | --- | --- |
| `--c-bg` | `0.18 0.006 75` | `0.965 0.005 75` | Page canvas |
| `--c-surface` | `0.208 0.006 75` | `0.988 0.004 75` | Panel background |
| `--c-raised` | `0.236 0.007 75` | `0.945 0.006 75` | Inputs, chips, hover rows |
| `--c-overlay` | `0.262 0.007 75` | `0.995 0.003 75` | Drawers, tooltips, palette |
| `--c-line` | `0.312 0.008 75` | `0.87 0.008 75` | Panel borders |
| `--c-text` | `0.905 0.008 75` | `0.255 0.01 75` | Primary text and figures |
| `--c-text-2` | `0.765 0.01 75` | `0.4 0.01 75` | Secondary text |
| `--c-text-3` | `0.665 0.01 75` | `0.49 0.01 75` | Captions and axis ticks |
| `--c-accent` | `0.735 0.06 245` | `0.5 0.07 245` | Focus, selection, links |
| `--c-gain` | `0.745 0.068 148` | `0.495 0.075 148` | Gains and OK states |
| `--c-loss` | `0.715 0.072 32` | `0.505 0.09 32` | Losses and faults |
| `--c-warn` | `0.79 0.072 82` | `0.52 0.08 75` | Warnings and stale marks |

Typography uses bundled variable **Inter** and system monospace with `tabular-nums` for figures.
Charts use `uPlot` (`MultiTimeChart` and `TimeChart`) with 1.5 px lines and six semantic series colors.
Motion respects `prefers-reduced-motion` (`120 ms` / `180 ms` / `220 ms`).

Do not touch `rust/nivra-web/src/web/v2/` without rebuilding and committing the bundle (see [DEVELOPMENT.md](DEVELOPMENT.md)).
