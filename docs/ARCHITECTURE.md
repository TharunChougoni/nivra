# Architecture

Nivra is an eight-crate Cargo workspace paired with a TypeScript `pi` agent package under `agent/`.
The `nivra` binary runs the paper controller and serves the read-only dashboard.
Nivra contains no live order path.

![Nivra architecture](assets/architecture.svg)

## Workspace layering

A crate may depend only on crates below it in this table.

| Crate | Responsibility | Depends on |
| --- | --- | --- |
| `nivra-core` | Pure domain types and rules: decimal money, fees, instruments, calendar, quotes, execution, risk, and replay. | none |
| `nivra-store` | Persistence: SQLite paper books (`BookStore`), TimescaleDB market archive, and `research.sqlite`. | `core` |
| `nivra-luau` | Embedded Luau VM, static AST safety checks, and hardened worker runners. | `core` |
| `nivra-research` | Research worker: `archive_bars`, `minute_replay`, `quote_replay`, `option_backtest`, and sandboxed jobs. | `core`, `store`, `luau` |
| `nivra-web` | Authenticated read-only HTTP/SSE dashboard API, redaction, health views, and React `v2` bundle. | `core`, `store` |
| `nivra-engine` | Paper runtime: controller, feeds, strategy execution, pi lanes, autoresearch, rollover, and alerts. | `core`, `store`, `luau`, `research`, `web` |
| `nivra-cli` | Thin `nivra` and `nivra-analysis` binaries: CLI dispatch, preflight, updater, and release signing. | `core`, `store`, `luau`, `research`, `engine` |
| `nivra-tools` | Developer tools: `live-sim`, `perf-bench`, `quote-bench`, `bar-bench`, `qa-smoke`, and release checks. | all above |

Domain logic belongs in `nivra-core` as pure functions.
I/O stays in `nivra-store` or at the edge in `nivra-engine`, `nivra-web`, and `nivra-cli`.
The paper controller and offline replay share the exact same financial engine in `nivra-core`.

## Runtime controller loop

1. The controller resolves `sessions_root/current.json`, opens `paper.sqlite`, fences competing writers, and preserves stopped or halted state.
2. It prepares the dated NSE cash universe and derivative masters from Upstox and TimescaleDB history.
3. Background threads maintain the Upstox v3 LTPC and Full WebSockets, rank the universe, and persist archive batches.
4. Held protection runs first on pushed depth and bounded REST reads before new strategy observations.
5. Active Luau strategies execute inside persistent hardened workers and return typed actions.
6. The execution gate checks identity, writer generation, cash, fees, risk latches, and the 2-second quote limit before committing fills.
7. A lane coordinator dispatches `desk`, `research`, and `review` jobs to two `pi` processes without blocking the controller loop.
8. A dedicated `dashboard-summary` thread builds HTTP/SSE views from pass snapshots outside the controller lock.
9. At session close, the controller seals the book, runs the `review` lane once, and opens the nightly five-arena research loop.

Network and model work run outside financial transactions.
A model timeout, provider error, or invalid schema ends that turn with no new trade.
Corruption or lost writer authority raises an integrity incident and halts new risk.

## Risk policy

`nivra-core::risk` enforces editable limits for the book and each sleeve.

- **Hard halt:** Only integrity faults or explicit halt authority set a hard halt.
- **Reducing latches:** A daily-loss or drawdown breach sets a durable `REDUCING` latch scoped to either the book or one sleeve (`nivra_core::book::RiskScope`).
- **Protective exits stay open:** In a latched scope, buys and risk-raising revisions wait. Planned sells, protective exits, expiry closes, and tighter stops continue.
- **Sleeve isolation:** A sleeve latch never blocks another sleeve. The `cash_swing` sleeve has no session loss limit; only drawdown latches it.
- **Stale marks:** Exposure caps value a holding with an old mark at the lower of its last mark and entry price. Loss and drawdown limits use the last recorded mark. Only the traded instrument requires a fresh quote.
- **Comparable baselines:** Baselines pair ledger equity with opening marks and adjust atomically on capital transfers.
- **Rate limits:** Committed buys and risk-raising revisions are bounded inside rolling windows. Tightening a stop bypasses exposure caps and rate limits.
- **Reviewed resets:** Daily-loss latches lapse at session rollover. Drawdown latches require `nivra risk-reset --confirm-paper-review`.

## Durable state

| State | Location |
| --- | --- |
| Paper ledger (`BookStore` v2 `STRICT` tables), fills, positions, risk latches, writer authority, latency histograms | `<session>/paper.sqlite` (WAL, `synchronous=FULL`) |
| Dashboard equity checkpoints and daily sleeve performance | `<session>/equity.sqlite` (written only by `dashboard-summary`) |
| Scanner checkpoint for fast restarts | `<session>/scanner.json` (atomic rename, at most every 30 s) |
| Transient quote batches waiting for archive commit | `<session>/archive-spool.sqlite` (WAL, `synchronous=NORMAL`) |
| Normalized REST quotes, pushed Full frames, daily/minute bars, corporate actions, option evidence | TimescaleDB `public.*` (schema 7) |
| External historical datasets for research only | TimescaleDB `research_history.*` |
| Five-arena research state, candidates, evaluations, looks, forward rows, lane jobs, desk decisions | `<sessions_root>/research/research.sqlite` (schema 7) |
| Immutable frozen candidate sources and params | `<sessions_root>/research/objects/sha256/` |
| Hash-pinned accepted strategies, controls, holdouts, and qualification rungs | `<sessions_root>/strategy-library/` |
| Trigger logs, turn journals, usage, and review memory | `<session>/model/agent/` |
| Redacted startup, transition, failure, and shutdown evidence | `<session>/diagnostics.ndjson` (capped at 1 MB) |
| Active session pointer | `<sessions_root>/current.json` |

The paper book stores ledger events and archive receipt references, not bulk quote bodies.
Credentials stay in private mode-0600 files outside Git and model workspaces.

## Engine module map

| Path | Owns |
| --- | --- |
| `rust/nivra-engine/src/runtime/wide/` | Paper controller loop, preparation, trading, shutdown, and strategy execution |
| `rust/nivra-engine/src/runtime/market_feed/` | Upstox LTPC and Full WebSockets, quote cache, and protobuf decoding |
| `rust/nivra-engine/src/runtime/market_archive/` | Archive spooling, batch Postgres writes, history prep, and `option_backtest` CLI |
| `rust/nivra-engine/src/runtime/agent/` | `pi` client, coordinator, lane workers, triggers, mailbox, and playbooks |
| `rust/nivra-engine/src/runtime/harness/` | Bridged tool schemas, argument checks, and data-tool execution |
| `rust/nivra-engine/src/runtime/autoresearch/` | Five-arena loop, adviser memo, goal turns, validation, and promotion outbox |
| `rust/nivra-engine/src/runtime/rollover/` | Dated session rollover, carry admissions, and fresh-book creation |
| `rust/nivra-engine/src/runtime/strategy_library/` | Version storage, reviews, controls, swing plans, and qualification |
| `rust/nivra-engine/src/runtime/workspace/` | Persistent research workspace and embedded `RESEARCH_TOOLS.md` |
| `rust/nivra-engine/src/runtime/web_tools/` | Opt-in SSRF-guarded `search`, `fetch`, and `news` tools |

See [OPERATIONS.md](OPERATIONS.md) for deployment and [AGENT.md](AGENT.md) for model lanes.
