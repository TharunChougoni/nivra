# Rust workspace

The Cargo workspace contains eight crates. `rust-toolchain.toml` pins Rust `1.95.0` (edition 2024). `Cargo.lock` pins all dependencies. The root `Cargo.toml` sets the workspace version (`0.29.0`).

| Crate | Responsibility |
| --- | --- |
| `nivra-core` | Pure domain rules: money, fees, instruments, calendar, quotes, execution, risk, and replay. |
| `nivra-store` | Persistence: SQLite paper books, TimescaleDB market archive, and `research.sqlite`. |
| `nivra-luau` | Embedded Luau VM, static AST checks, and hardened worker runners. |
| `nivra-research` | Research worker: `archive_bars`, `minute_replay`, `quote_replay`, and `option_backtest`. |
| `nivra-web` | Authenticated read-only HTTP/SSE dashboard API and embedded React `v2` bundle. |
| `nivra-engine` | Paper runtime: controller, feeds, strategy execution, pi lanes, autoresearch, and rollover. |
| `nivra-cli` | Thin `nivra` and `nivra-analysis` binaries, preflight, and signed updater. |
| `nivra-tools` | Offline tools: `live-sim`, `perf-bench`, `quote-bench`, `bar-bench`, `qa-smoke`, and release checks. |

See [architecture](../docs/ARCHITECTURE.md) for crate layering rules and [development](../docs/DEVELOPMENT.md) for the build and test gate.
