# Nivra documentation

This index organizes all guides by application area.
Browse the [HTML documentation site](https://tharunchougoni.github.io/nivra/) on GitHub Pages.
Run `node scripts/build-docs.mjs` to build a local HTML copy under `docs/html/` (`docs/html/index.html`).

## Overview

- [Project README](../README.md) — capabilities, repository layout, and quick start.
- [Direction](DIRECTION.md) — paper-only mandate and why algorithms execute instead of models.
- [Changelog](../CHANGELOG.md) — unreleased changes and upgrade notes. Earlier history is in Git tags.

## Architecture and runtime

- [Architecture](ARCHITECTURE.md) — eight-crate workspace layering, runtime loop, risk policy, and durable state.
- [Configuration](../packaging/rust/CONFIGURATION.md) — all `paper.json` keys, defaults, and example fragments.

## Trading and market data

- [Strategy contract and execution](STRATEGY.md) — three sleeves, execution gate, statutory Indian fees, and 18 fallbacks.
- [Market data and archive](MARKET_DATA.md) — Upstox LTPC and Full WebSockets, REST fallback, TimescaleDB, and corporate actions.
- [NSE F&O paper costs](reference/NSE_FO_PAPER_COSTS.md) — verified statutory charge rates and worked option example.
- [Strategy library seeds](../strategies/README.md) — catalog of shipped Luau scripts and parameters.
- [Strategy benchmarks](../strategies/BENCHMARK.md) — measured backtest leaderboards on real NSE data.

## Research and model lanes

- [Research loop and backtesting](RESEARCH.md) — five-arena protocol, Explore/Validate/Forward stages, evaluators, and sandboxes.
- [Research tool examples](RESEARCH_TOOLS.md) — exact JSON payloads for `evaluate`, `backtest`, and evidence tools.
- [Model lanes](AGENT.md) — `desk`, `research`, and `review` pi lanes, triggers, budgets, and tool bridge.
- [Research verification](../verification/research/README.md) — TLA+ models and TLC invariants.

## Dashboard

- [Dashboard](DASHBOARD.md) — React `v2` pages, API endpoints, authentication, SSE refresh, and design tokens.

## Operations, development, and testing

- [Operations](OPERATIONS.md) — systemd services, config apply, rollover, halt recovery, risk resets, and updates.
- [Development and releases](DEVELOPMENT.md) — local build gate, `.qa/` staging QA, benchmarks, and signed musl releases.
- [Testing](TESTING.md) — crate test layering, ignored integration tests, `live-sim`, and budget limits.
- [Rust workspace](../rust/README.md) — crate summary and toolchain pin.
- [Fixture provenance](../fixtures/README.md) — synthetic and captured fixture sources.
