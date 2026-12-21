# Nivra

Nivra is an autonomous algorithmic trading and strategy research system for Indian equities and Nifty weekly options.
Language models research, write, test, and select Luau strategies, while a deterministic Rust engine handles live market data, risk controls, statutory Indian fees, and order execution.

## Goal

Nivra is built to reach a fully autonomous research and live trading system.
Today the runtime operates on a realistic paper desk with real NSE WebSocket feeds, full Indian brokerage and statutory charges, adverse slippage, and statistical qualification.
Strategies earn eligibility through out-of-sample backtests and forward paper sessions before moving toward live execution.

Read [DIRECTION.md](docs/DIRECTION.md) for the architecture roadmap and design principles.

## What is built

- **Three funded capital sleeves:** `cash_swing` (CNC delivery equities), `cash_intraday` (MIS intraday equities), and `options` (Nifty weekly options across `open`, `midday`, and `afternoon` slots).
- **Low-latency Rust execution engine:** Deterministic decimal accounting, statutory NSE equity and F&O fees, whole-lot sizing, single-writer sleeve fencing, protective exits, and scoped risk latches.
- **Sandboxed Luau strategy workers:** Persistent child workers execute `strategy_actions_luau_v1` and `archive_bars_luau_v1` scripts inside Landlock and seccomp isolation with microsecond-scale dispatch.
- **18 validated baseline strategies:** Six benchmarked strategies per sleeve under `strategies/`, embedded into every binary.
- **Dual-socket market feed and TimescaleDB archive:** Dedicated Upstox v3 LTPC and Full depth WebSockets, bounded REST fallback, corporate-action scale tracking, and fast mid-session restore.
- **Five-arena autonomous research loop:** Continuous overnight Explore, 1-bit Validate, and Pocock Forward testing across `cash_swing`, `cash_intraday`, `options:open`, `options:midday`, and `options:afternoon` backed by cached replay engines (`NVABC001`, `NVMRC002`, `NVOBC001`).
- **Three `pi` model lanes:** `desk` selects active strategies per sleeve and slot, `research` develops and mutates candidates, and `review` summarizes closed sessions.
- **Real-time web dashboard (`v2`):** Embedded React workspace served over authenticated HTTP/SSE with sleeve analytics, interactive candlestick charts, instrument and option-chain inspection, scanner coverage, research lineage, and system health.

![Nivra architecture](docs/assets/architecture.svg)

## Repository layout

| Path | Contents |
| --- | --- |
| `rust/` | Eight-crate Cargo workspace (`nivra-core` through `nivra-tools`). |
| `rust/nivra-web/src/web/v2/` | React, Vite, and TypeScript source for the embedded dashboard. |
| `agent/` | TypeScript `pi` agent package, lane prompts, and skill definitions. |
| `strategies/` | Shipped Luau strategy scripts, parameter JSON files, and benchmarks. |
| `packaging/rust/` | Configuration reference, example configs, systemd units, and PostgreSQL fragments. |
| `scripts/` | Release, `.qa/` staging, `pi` deployment, and docs build scripts. |
| `verification/research/` | TLA+ state-machine models and TLC verification scripts. |
| `docs/` | Modular technical guides published to GitHub Pages. |

## Quick start

1. Install Rust `1.95.0` (pinned in `rust-toolchain.toml`) and Node 22.19+ (Node 24 for dashboard tests).
2. Build and run the verification gate from the repository root:

```sh
cargo fmt --all --check
cargo build --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
target/debug/nivra-tools test-budget
target/debug/nivra-tools check-release
```

## Documentation

Read the hosted guides at [tharunchougoni.github.io/nivra](https://tharunchougoni.github.io/nivra/) or browse the [documentation index](docs/README.md).

- [Direction](docs/DIRECTION.md) — roadmap from autonomous research on paper to live trading.
- [Architecture](docs/ARCHITECTURE.md) — eight-crate workspace, controller loop, risk policy, and storage.
- [Strategy Contract](docs/STRATEGY.md) — three sleeves, execution gate, fees, and shipped baselines.
- [Market Data & Archive](docs/MARKET_DATA.md) — Upstox v3 WebSockets, TimescaleDB, and corporate actions.
- [Research Loop](docs/RESEARCH.md) — five-arena Explore, Validate, and Forward lifecycle.
- [Research Tool Examples](docs/RESEARCH_TOOLS.md) — JSON call contracts for `evaluate` and `backtest`.
- [Model Lanes](docs/AGENT.md) — `desk`, `research`, and `review` lanes, triggers, budgets, and tools.
- [Dashboard](docs/DASHBOARD.md) — pages, API routes, SSE updates, and design tokens.
- [Operations](docs/OPERATIONS.md) — host setup, config apply, rollover, recovery, and signed releases.
- [Development & Releases](docs/DEVELOPMENT.md) — local gate, `.qa/` staging, benchmarks, and tagging.
- [Testing](docs/TESTING.md) — crate test layers, archive integration tests, and TLA+ models.
- [Configuration Reference](packaging/rust/CONFIGURATION.md) — every key in `paper.json`.
