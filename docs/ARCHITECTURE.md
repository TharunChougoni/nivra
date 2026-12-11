# Architecture

Nivra is a Cargo workspace plus a TypeScript pi agent package under `agent/`.
The `nivra` binary runs the paper controller and serves the dashboard. Nivra has
no live order path.

## Crates

| Crate | Owns |
| --- | --- |
| `nivra-core` | Decimal finance, fees, instruments and calendar, quotes, paper execution, risk, selection policy, and replay |
| `nivra-store` | SQLite ledger, durable journals, `research.sqlite`, writer bindings, and TimescaleDB market archive |
| `nivra-luau` | Embedded Luau VM, static AST safety review, and hardened worker containment, with no CLI |
| `nivra-research` | Research jobs, leases, the systemd/bubblewrap worker for registered analyses, Luau archive bar jobs, option backtest, and result contracts |
| `nivra-web` | Authenticated read-only HTTP/SSE dashboard server, v1 API projections, secret redaction, operational health, and the embedded React `v2` bundle |
| `nivra-engine` | Paper controller, Upstox feeds, strategy execution, sleeve rotation, pi agent lanes, autoresearch loop, rollover, and alerts |
| `nivra-cli` | Thin `nivra` and `nivra-analysis` binaries: CLI dispatch, config preflight, and signed updater |
| `nivra-tools` | Release assembly, repository checks, `live-sim`, `bar-bench`, and offline replay tools |

The paper controller and offline replay share one financial engine,
`nivra-core`. Research cannot place, size or promote a trade.

## Runtime flow

1. The controller resolves the committed session pointer and the original book
   and journal. It fences competing writers and keeps stopped or halted state.
2. It prepares the dated NSE universe from Upstox and the previous session's
   history. Coverage gaps stay explicit. Held positions are protected before
   lower-priority scanning.
3. It rotates quote batches and projects scanner prospects and historical
   features. A scanner observation is not a fill.
4. A deterministic trigger engine starts a pi lane turn from eligible
   evidence: desk for the pre-open choice, schedules, strategy health and
   quiet sessions; research and review after the close. Rust builds the brief and publishes the lane's tools. Pi
   owns the provider call, conversation, tool loop and usage report.
5. A completed desk turn can change which strategy runs. The strategy's
   actions then go through deterministic execution, which checks identity, held
   units, cash, fees and the original quote receipt, which must be at most 2
   seconds old. An accepted action is not a fill.
6. The controller seals the dated book. The review lane runs once after the
   seal, and its redacted text becomes the review memory for the next session.

Model and network work runs outside financial transactions, and protection
keeps running while a model works. A provider, schema or timeout failure ends
that event with no new trade. Corruption or lost writer authority is an
integrity incident.

## Risk policy

`nivra-core::risk` holds the paper risk contract: editable thresholds for the
book's daily loss and marked drawdown, each sleeve's own loss and drawdown
(from `sleeves`), per-order notional, per-position and concentration exposure,
committed buy and revision rates, and trailing stops.

- The existing halt authority stays the only hard halt. A daily-loss or
  drawdown breach sets a durable _reducing_ latch instead, scoped to the book
  or to one sleeve (`nivra_core::book::RiskScope`). In a latched scope buys and
  risk-increasing revisions wait for review; a sleeve latch never stops another
  sleeve's buys. Planned sells, protective exits and tighter stops are always
  admitted. The swing sleeve has no session loss limit, so only a drawdown
  latches it. Tightening a stop is never blocked by an exposure cap or a rate
  throttle.
- Limits in basis points are of the book's equity; the per-order cap is rupees.
  A policy may demand fresher quotes than the 2 s executable limit, never wider.
- The loss and drawdown limits read each holding at its last recorded mark,
  fresh or not, so an old mark keeps the loss or gain it last showed and a
  mark going stale is never itself a loss. While any mark is older than the
  policy's quote limit, coverage reports `degraded`.
- The exposure caps value a holding with an old mark at the lower of its last
  mark and its entry price, both in its own value and in the book equity the
  cap is a share of. Only the traded instrument needs a fresh quote.
- Every baseline is a comparable pair: the ledger's exact equity and the marks
  the session opened with, per sleeve as well. A loss compares like with like.
- Baselines follow capital transfers in the same call that appends the
  allocation, so a transfer is neither profit nor loss. Daily-loss latches,
  book and sleeve, lapse with the session; the marked high-water marks (the
  book's and each sleeve's) carry across the roll, so
  a lower close is measurable before any latch exists. A drawdown latch needs a
  reviewed `nivra risk-reset` unless the policy resets it when a session opens.
- Concentration groups come only from an explicit map of instrument keys.
  Nivra invents no sector or issuer data.
- Classified by the exit intent it replaces: a wider stop or a later exit is
  a risk-increasing revision and waits for the latch and the revision rate; a
  tighter stop or an earlier exit is always admitted; a higher target is not an
  action, because it never delays a protective exit.
- Rates count committed actions inside one exchange session and a bounded time
  window. A multi-level order is one action, and a rejected action changes
  nothing.

The portfolio holds one `RiskState` per book and writes it with its fills and
position changes, and both the execution gate and the shared replay entry point
ask it first. The policy is runtime-only and explicit: `PlannerConfig.risk`
attaches it via `Portfolio::attach_risk` across fresh start, restore, carry-over
and `config-apply`, a historical replay declares it in its manifest, and a run
that names none keeps the legacy gate with no risk limit. Live risk mode,
coverage, daily loss, drawdown and active latches flow from `Portfolio` to
`/api/v1/summary` and the dashboard (`Paper risk`); reviewed latch reset is
kept separate from `planner-recover` and `resume` (`config-apply` preserves any
active latch). See [strategy](STRATEGY.md).

## Where strategies will run

Today a model proposes each paper trade. The planned design has models write
strategies that a deterministic executor runs on eligible quote updates. See
[direction](DIRECTION.md).

## Durable state

| State | Where |
| --- | --- |
| Fills, planner events and plans, halt history, review memory | The original book's SQLite database, in WAL mode with `synchronous=FULL` |
| Dashboard equity checkpoints, replayed into the equity curve on restart | The session's `equity.sqlite`, written by the dashboard view builder, never by the controller thread |
| The scanner checkpoint that a restart and the agent tools read | The session's `scanner.json`, written by the rank worker at most every 30 s and on a clean stop, through a synced temporary file and a rename |
| Original receipts used for execution or protection | The original book's SQLite database, committed with the portfolio and excluded from quote compaction when the market archive is enabled |
| Bulk REST quote bodies and normalized observations | TimescaleDB when configured. The book holds ordered receipt hashes and times. Without the archive, the original quote bodies stay in the book. |
| Pushed Full-socket depth for held, shortlist and research-tape names | TimescaleDB `feed_obs`, in the same archive as the REST rows |
| Quote batches and pushed frames awaiting archive recovery | The session's bounded `archive-spool.sqlite` |
| Recorded corporate actions: ex-date, kind, share ratio or cash amount, source, payload hash | The archive's `corporate_actions` table, applied to bar and quote reads on the window's last-session scale |
| REST quote batches awaiting archive recovery | The session's bounded `archive-spool.sqlite` |
| Lane trigger batches, turn receipts, plan outcomes, usage and sessions | The book's `model/agent/` directory |
| Inputs, outputs and receipts | Hashed artifacts. Namespace, device and inode pins prevent journal resets. |
| The active dated session | `sessions_root/current.json` |
| Credentials | Private application files, outside Git and model evidence |

Research workers receive registered, hash-pinned inputs. They never get
financial writer ownership or credentials.

## Module map

| Path | Owns |
| --- | --- |
| `rust/nivra-engine/src/runtime/wide/controller.rs` | The dated paper loop |
| `rust/nivra-engine/src/runtime/market_feed/` | Upstox WebSocket (`ltpc` + `full`), quote cache, and observation batching |
| `rust/nivra-engine/src/runtime/strategy_rotation/` | Cash & options sleeve selection and comparison-backed rotation |
| `rust/nivra-engine/src/runtime/autoresearch/` | Goal-mode autonomous research loop, in-process `archive_bars`, and holdout confirmation |
| `rust/nivra-engine/src/runtime/agent/` | The pi agent client, lane runner, trigger engine and tool bridge |
| `rust/nivra-engine/src/runtime/harness/` | Lane tool schemas, argument checks and the data-tool executor |
| `rust/nivra-engine/src/runtime/planner.rs`, `planner/` | Paper policy shape and hash, and the brief's call-time evidence |
| `rust/nivra-engine/src/runtime/web_tools/` | Opt-in web search, fetch and news tools for the research lane |
| `rust/nivra-web/src/web/` | Authenticated HTTP/SSE dashboard API and the embedded React `v2` bundle |

The freshness limit is `nivra_core::market::MAX_FINANCIAL_AGE` (2 seconds).
Quote receipt timestamps are archived unchanged.

The web tools have no broker credential or order path. The strategy sandboxes
always refuse network. The research lane's own shell has the network
and is [not a sandbox](AGENT.md#research-coding-tools).

See [operations](OPERATIONS.md) and [pi agent lanes](AGENT.md).
