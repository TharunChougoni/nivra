# Nivra

Nivra is a paper-only algorithmic trading system for Indian equities and Nifty weekly options.
It uses model-written Luau strategies that deterministic Rust code validates, executes, and records.
Nivra places no live orders and activates no live broker trading.

Read [DIRECTION.md](docs/DIRECTION.md) for the paper-only mandate and design principles.

## What Nivra runs

- **Three funded capital sleeves:** `cash_swing` (CNC delivery equities), `cash_intraday` (MIS intraday equities), and `options` (buy-only long Nifty weekly options).
- **Deterministic execution gate:** Rust owns validation, cash accounting, statutory Indian fees, fills, protective exits, and risk latches.
- **Strict 2-second freshness:** Executable quotes must be at most 2 seconds old (`MAX_FINANCIAL_AGE`) with original receipt timestamps.
- **Embedded Luau strategies:** Strategies run inside hardened workers with Landlock, seccomp, address-space limits, and no network access.
- **18 shipped fallback strategies:** Six validated baselines per sleeve live in `strategies/` and are embedded into every binary.
- **Three pi model lanes:** `desk` selects active strategies, `research` develops and tests candidates, and `review` writes post-close memory.
- **Five-arena autonomous research loop:** `cash_swing`, `cash_intraday`, `options:open`, `options:midday`, and `options:afternoon` run Explore, Validate, and Forward stages.
- **Read-only dashboard:** A React `v2` web interface serves live session state, charts, research lineage, and health over authenticated HTTP/SSE.

## Repository layout

| Path | Contents |
| --- | --- |
| `rust/` | Eight-crate Cargo workspace (`nivra-core` through `nivra-tools`). |
| `rust/nivra-web/src/web/v2/` | React, Vite, and TypeScript source for the read-only dashboard. |
| `agent/` | TypeScript `pi` agent package, lane prompts, and skill definitions. |
| `strategies/` | Shipped Luau strategy scripts, parameter JSON files, and benchmarks. |
| `packaging/rust/` | Configuration guide, example configs, systemd units, and PostgreSQL fragments. |
| `scripts/` | Build, QA staging, pi update, release, and documentation scripts. |
| `verification/research/` | TLA+ models and TLC verification script for research state machines. |
| `docs/` | Markdown guides. Run `node scripts/build-docs.mjs` to generate local HTML in `docs/html/`. |

## Quick start

1. Install the pinned Rust toolchain (`1.95.0` from `rust-toolchain.toml`) and Node 22.19+ (Node 24 for dashboard tests).
2. Run the local verification gate from the repository root:

```sh
cargo fmt --all --check
cargo build --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
target/debug/nivra-tools test-budget
target/debug/nivra-tools check-release
```

3. Build the HTML documentation site:

```sh
node scripts/build-docs.mjs
```

Open `docs/html/index.html` in a browser to read the documentation locally.

## Documentation

Start with the [documentation index](docs/README.md) or browse the [HTML documentation site](https://tharunchougoni.github.io/nivra/).

- [Direction & Mandate](docs/DIRECTION.md) — paper-only rule and model-vs-code split.
- [Architecture](docs/ARCHITECTURE.md) — eight crates, controller loop, risk policy, and storage.
- [Strategy Contract](docs/STRATEGY.md) — three sleeves, execution gate, fees, and shipped fallbacks.
- [Market Data & Archive](docs/MARKET_DATA.md) — Upstox v3 WebSockets, TimescaleDB, and corporate actions.
- [Research Loop](docs/RESEARCH.md) — five-arena Explore, Validate, and Forward lifecycle.
- [Research Tool Examples](docs/RESEARCH_TOOLS.md) — JSON call contracts for `evaluate` and `backtest`.
- [Model Lanes](docs/AGENT.md) — pi lanes, triggers, budgets, and tool bridge.
- [Dashboard](docs/DASHBOARD.md) — pages, API routes, SSE refresh, and design system.
- [Operations](docs/OPERATIONS.md) — host setup, config changes, rollover, recovery, and releases.
- [Development & Releases](docs/DEVELOPMENT.md) — local gate, `.qa/` staging, benchmarks, and tagging.
- [Testing](docs/TESTING.md) — test layering, ignored archive tests, and TLA+ models.
- [Configuration Reference](packaging/rust/CONFIGURATION.md) — every key in `paper.json`.
