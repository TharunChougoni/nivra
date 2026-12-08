<div align="center">

# Nivra

**Algorithms-first paper trading and autonomous strategy research for Indian markets.**

[![CI](https://github.com/TharunChougoni/nivra/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/TharunChougoni/nivra/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TharunChougoni/nivra?color=blue)](https://github.com/TharunChougoni/nivra/releases)
[![Rust 1.95](https://img.shields.io/badge/rust-1.95-orange)](rust-toolchain.toml)
[![Paper Only](https://img.shields.io/badge/trading-paper%20only-2ea44f)](docs/DIRECTION.md)

</div>

Nivra is an experimental Rust paper-trading engine and research platform for **NSE cash equities/ETFs** and **buy-only Nifty weekly options**. Deterministic Rust owns market feeds, validation, statutory Indian fees, paper fills, and position protection; three focused LLM lanes (**Desk**, **Review**, and **Research**) research, write, backtest, and supervise strategies. Live broker orders are disabled by design.

---

## Highlights

- **Algorithms-first, low-latency execution:** Sandboxed Luau strategy workers (`nivra-luau` + Landlock, zero network) run accepted or shipped reference strategies on both funded sleeves — **Cash** (`bollinger_reversion`, `vwap_trend`, `opening_range_breakout`) and **Options** (`nifty_option_orb_vwap`, `nifty_option_momentum_pullback`) — with full stage-by-stage latency histograms from quote receipt to fill gate.
- **Three canonical model lanes (`pi` agent):**
  - **Desk** (`desk` / `portfolio` role) — supervises strategy selection across both cash and options sleeves.
  - **Review** (`reviewer` role) — grades closed sessions and approves or rejects learned research skills.
  - **Research** (`researcher` role) — runs as a full coding agent in its workspace using native `pi` tools (`bash`, `read`, `write`, `edit`, `grep`, `find`, `ls`) alongside bot-bridged backtest, archive, and research-memory tools.
- **Deterministic execution gate:** Decimal arithmetic, statutory NSE equity & option fee stacks, whole-lot sizing, single-writer sleeve fencing, proactive held-position REST quote refresh, and a strict **2-second** quote freshness bound (`MAX_FINANCIAL_AGE`).
- **TimescaleDB market archive:** Stores immutable candle, tick, option-chain, and corporate-action receipts across sessions for pre-open preparation, after-cost replay backtesting, and historical charts.
- **Live read-only React dashboard (`v2`):** Authenticated SSE workspace with browser-side live mark-to-market equity curves, per-sleeve status, strategy latency metrics, lane conversations, and research lineage.
- **Signed musl releases & guarded updater:** Static Linux musl binaries with offline Ed25519-signed manifests (`scripts/release.sh`) verified before activation.

---

## Architecture

![Nivra architecture](docs/assets/architecture.svg)

| Layer | Technology | Responsibility |
| --- | --- | --- |
| **Controller & execution gate** | Rust (`nivra-engine`, `nivra-core`) | Upstox WebSocket/REST feeds, universe & option-chain prep, paper fills, stops/targets/expiry, sleeve fencing |
| **Strategy workers** | Locked Luau (`nivra-luau`) | Landlock-isolated, no-network `strategy_actions_luau_v1` and `archive_bars_luau_v1` execution & replay |
| **Model lanes** | TypeScript (`agent/` on `pi`) | **Desk**, **Review**, and **Research** turns with isolated sessions, budgets, and tool bridges |
| **Market archive & books** | TimescaleDB + SQLite (`nivra-store`) | Market data archive in Postgres/TimescaleDB; paper ledger, journals, and research memory in SQLite |
| **Dashboard** | Rust + React/Vite (`nivra-web`) | Embedded authenticated read-only workspace served over HTTP/SSE |

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/DIRECTION.md](docs/DIRECTION.md) for the full design.

---

## Quick Start

### Prerequisites

- **Linux `x86_64`** and **Rust 1.95.0** (pinned in [rust-toolchain.toml](rust-toolchain.toml))
- **Node 22.19+** for the `pi` agent (`agent/`) and **Node 24+** for building the dashboard (`web/v2`)
- **PostgreSQL + TimescaleDB** when running a live paper book with candle history, replay backtesting, or past-session charts

### Build & offline self-check

```sh
git clone https://github.com/TharunChougoni/nivra.git
cd nivra
cargo build --workspace --all-targets --locked
target/debug/nivra self-check
```

### Run the verification gate

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
target/debug/nivra-tools test-budget
target/debug/nivra-tools check-release
```

To configure and run a paper host, follow [packaging/rust/CONFIGURATION.md](packaging/rust/CONFIGURATION.md) and [docs/OPERATIONS.md](docs/OPERATIONS.md).

---

## Shipped Reference Strategies

Nivra ships with 20+ reference strategies under [strategies/](strategies/README.md) (daily bar, minute bar, intraday cash action, and intraday Nifty weekly long-option action strategies).

| Sleeve | Default fallback strategies |
| --- | --- |
| **Cash (NSE EQ)** | `bollinger_reversion`, `vwap_trend`, `opening_range_breakout` |
| **Options (Nifty Weekly CE/PE)** | `nifty_option_orb_vwap`, `nifty_option_momentum_pullback` |

---

## Repository Layout

| Path | Responsibility |
| --- | --- |
| `rust/nivra-core` | Decimal finance, statutory fees, instruments, exchange calendar, quotes, paper execution, replay rules |
| `rust/nivra-store` | SQLite paper books, durable journals, `research.sqlite`, and TimescaleDB market archive |
| `rust/nivra-luau` | Embedded Luau VM, static AST safety check, and Landlock strategy worker containment |
| `rust/nivra-research` | Archive bar backtest engine, option backtest, and sandboxed research workers |
| `rust/nivra-web` | Authenticated HTTP/SSE dashboard API, redaction, operational health, and React `v2` bundle |
| `rust/nivra-engine` | Paper controller, market feeds, strategy execution, sleeve rotation, pi lanes, autoresearch, rollover |
| `rust/nivra-cli` | Thin `nivra` & `nivra-analysis` binaries: CLI subcommands, preflight, and signed updater |
| `rust/nivra-tools` | Release assembly, Ed25519 signing/verification, `live-sim`, `bar-bench`, test budget, and doc checks |
| `agent/` | TypeScript `pi` agent package (lanes, prompts, skills, tool bridge) |
| `strategies/` | Shipped reference strategies and benchmarks |
| `packaging/rust/` | Systemd units, configuration reference, and example configs |

---

## Documentation

- [Documentation Index](docs/README.md)
- [Direction & Roadmap](docs/DIRECTION.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Agent Lanes & Tools](docs/AGENT.md)
- [Strategy Contract & Execution](docs/STRATEGY.md)
- [Research Loop & Backtesting](docs/RESEARCH.md)
- [Dashboard](docs/DASHBOARD.md)
- [Operations & Upgrades](docs/OPERATIONS.md)
- [Development & Releases](docs/DEVELOPMENT.md)
- [Contributor & Agent Rules](AGENTS.md)

---

## Disclaimer

Nivra is experimental software built for **paper trading only**. Simulated paper fills do not guarantee real-world execution or profitability.
