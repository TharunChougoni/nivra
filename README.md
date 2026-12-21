<div align="center">

# nivra.

**Autonomous algorithmic research and trading platform for Indian markets.**

[![CI](https://github.com/TharunChougoni/nivra/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/TharunChougoni/nivra/actions/workflows/ci.yml)
[![Docs](https://github.com/TharunChougoni/nivra/actions/workflows/pages.yml/badge.svg?branch=main)](https://tharunchougoni.github.io/nivra/)
[![Release](https://img.shields.io/github/v/release/TharunChougoni/nivra?color=49658c)](https://github.com/TharunChougoni/nivra/releases)
[![Rust 1.95](https://img.shields.io/badge/rust-1.95-77c08a)](rust-toolchain.toml)

[Documentation](https://tharunchougoni.github.io/nivra/) · [Architecture](docs/ARCHITECTURE.md) · [Strategy Contract](docs/STRATEGY.md) · [Research Loop](docs/RESEARCH.md) · [Dashboard](docs/DASHBOARD.md)

</div>

---

Nivra combines a **low-latency Rust execution engine** with **autonomous LLM strategy research** for NSE cash equities and Nifty weekly options.
Language models research, author, mutate, and select Luau strategies; deterministic Rust code owns live market data, statutory Indian fees, risk controls, and order execution.

## Vision

Nivra is built to reach a fully autonomous research and live trading system:

1. **Deterministic execution foundation:** Real Upstox v3 WebSocket feeds, exact NSE equity and F&O statutory fee stacks, strict 2-second quote freshness, isolated capital sleeves, and auditable SQLite + TimescaleDB persistence.
2. **Autonomous research and forward qualification (active):** A continuous overnight five-arena research loop (`Explore` → `1-bit Validate` → `Pocock Forward`) that discovers and proves Luau strategies after costs on a realistic paper desk.
3. **Live execution graduation:** Transitioning statistically proven strategies to live broker trading once forward sessions sustain durable after-cost edge.

---

## Architecture

![Nivra architecture](docs/assets/architecture.svg)

### Three Funded Capital Sleeves

| Sleeve | Product | Strategy ABI | Schedule (IST) | Shipped Baselines (6 per sleeve) |
| --- | --- | --- | --- | --- |
| **`cash_swing`** | `CNC` | `archive_bars_luau_v1` | Open rebalance `09:15–09:45` | `swing_regime_trend`, `swing_trend_pullback`, `swing_smooth_momentum`, `swing_low_beta_trend`, `swing_downside_capture`, `swing_high_proximity` |
| **`cash_intraday`** | `MIS` | `strategy_actions_luau_v1` | Entries until `15:05`, flat `15:15` | `intraday_gap_hold_rvol`, `intraday_open_breakout`, `intraday_pullback_rvol`, `intraday_rs_rvol_leader`, `intraday_liquidity_surge`, `intraday_absorption_reversal` |
| **`options`** | `NRML` | `strategy_actions_luau_v1` | `open`, `midday`, `afternoon` slots | `nifty_open_trend_drive`, `nifty_midday_breakout`, `nifty_afternoon_momentum`, `nifty_afternoon_breakout`, `nifty_vol_expansion_trend`, `nifty_vol_exp_active` |

### Key Capabilities

- **Dual-socket market feed & archive:** Dedicated Upstox v3 LTPC (2,809 cash equities + indices) and Full depth WebSockets with `TCP_NODELAY`, bounded REST fallback, sequence-ordered quotes, 32× batched TimescaleDB ingestion, and corporate-action scale integrity.
- **Hardened Luau strategy workers:** Persistent child processes (`nivra-luau`) isolated with Landlock, seccomp, 16 MiB memory caps, and microsecond-scale dispatch (`p50 ~1 ms` receipt-to-observation).
- **Five-arena autonomous research loop:** Nightly search across `cash_swing`, `cash_intraday`, `options:open`, `options:midday`, and `options:afternoon`, powered by SHA-256-verified binary replay caches (`NVABC001`, `NVMRC002`, `NVOBC001`) and 1×/2× spread stress testing.
- **Three `pi` model lanes (`agent/`):** `desk` chooses active strategies per sleeve and slot, `research` writes and mutates Luau strategies with native coding tools, and `review` writes structured post-close memory.
- **Embedded React `v2` dashboard (`nivra-web`):** Authenticated HTTP/SSE interface with gzip + `ETag` caching, live sleeve analytics, interactive candlestick charts, instrument and option-chain inspection, scanner coverage, 5-arena research trajectories, and operational health.
- **Formal verification & staging QA:** Seven TLA+ state-machine models under `verification/research/`, offline Ed25519-signed static musl releases (`scripts/release.sh`), and a local `.qa/` real-archive staging harness.

---

## Quick Start

Install Rust `1.95.0` ([rust-toolchain.toml](rust-toolchain.toml)) and Node `22.19+` (Node `24` for dashboard tests), then run the local build and verification gate:

```sh
git clone https://github.com/TharunChougoni/nivra.git
cd nivra
cargo build --workspace --all-targets --locked
target/debug/nivra self-check
```

Run the full verification gate:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
target/debug/nivra-tools test-budget
target/debug/nivra-tools check-release
```

---

## Repository Layout

| Path | Owns |
| --- | --- |
| `rust/nivra-core` | Pure financial rules: decimal money, statutory Indian fees, instruments, calendar, quotes, risk latches, execution gate |
| `rust/nivra-store` | SQLite `BookStore` v2 ledgers, `research.sqlite` 5-arena store, TimescaleDB market archive |
| `rust/nivra-luau` | Embedded Luau VM, static AST safety checks, Landlock + seccomp strategy workers |
| `rust/nivra-research` | `archive_bars`, `minute_replay`, `quote_replay`, `option_backtest`, binary caches, sandboxed runners |
| `rust/nivra-web` | Authenticated HTTP/SSE API, redaction, gzip/ETag caching, embedded React `v2` dashboard |
| `rust/nivra-engine` | Runtime controller, WebSocket feeds, strategy host, `pi` lane coordinator, autoresearch loop, rollover |
| `rust/nivra-cli` | `nivra` and `nivra-analysis` binaries, preflight, signed updater |
| `rust/nivra-tools` | `quote-bench`, `bar-bench`, `perf-bench`, `live-sim`, `qa-smoke`, release signing, doc/budget checks |
| `agent/` | TypeScript `pi` agent package, lane prompts, and skill definitions |
| [`strategies/`](strategies/README.md) | 18 shipped Luau baseline strategies, parameter files, and benchmark reports |
| [`packaging/rust/`](packaging/rust/CONFIGURATION.md) | Configuration reference, example configs, systemd units, PostgreSQL config |
| [`verification/research/`](verification/research/README.md) | TLA+ models and TLC verification scripts |

---

## Documentation

Browse the searchable documentation site at **[tharunchougoni.github.io/nivra](https://tharunchougoni.github.io/nivra/)** or open any guide directly:

| Section | Guides |
| --- | --- |
| **Overview** | [Direction](docs/DIRECTION.md) · [Documentation Index](docs/README.md) · [Changelog](CHANGELOG.md) |
| **Architecture & Config** | [Architecture](docs/ARCHITECTURE.md) · [Configuration Reference](packaging/rust/CONFIGURATION.md) · [Rust Workspace](rust/README.md) |
| **Trading & Data** | [Strategy Contract](docs/STRATEGY.md) · [Market Data & Archive](docs/MARKET_DATA.md) · [NSE F&O Paper Costs](docs/reference/NSE_FO_PAPER_COSTS.md) |
| **Research & Agents** | [Research Loop](docs/RESEARCH.md) · [Research Tool Examples](docs/RESEARCH_TOOLS.md) · [Model Lanes](docs/AGENT.md) |
| **Dashboard & Ops** | [Dashboard](docs/DASHBOARD.md) · [Operations](docs/OPERATIONS.md) · [Development & Releases](docs/DEVELOPMENT.md) · [Testing](docs/TESTING.md) |
