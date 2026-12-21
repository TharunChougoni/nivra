# Development and releases

Nivra contains three build units. Build and test on a development host, never on the paper host.

| Unit | Path | Toolchain |
| --- | --- | --- |
| Rust workspace (8 crates) | `rust/` | Rust `1.95.0` (`rust-toolchain.toml`), edition 2024 |
| Dashboard client | `rust/nivra-web/src/web/v2/` | Node 24, React, Vite, TypeScript |
| `pi` agent package | `agent/` | Node 22.19+, TypeScript |

## Local verification gate

Run these commands from the repository root before pushing to `main`:

```sh
cargo fmt --all --check
cargo build --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
target/debug/nivra-tools test-budget
target/debug/nivra-tools check-release
target/debug/nivra-tools golden-check
npm test --prefix rust/nivra-web/src/web/v2
```

Run the compiled `target/debug/nivra-tools` binary directly instead of `cargo run -p nivra-tools`.
Keep `target/` warm and do not run `cargo clean`.

## Dashboard frontend

After editing `rust/nivra-web/src/web/v2/src/`, rebuild and commit source, lockfile, and `bundle/` together:

```sh
npm ci --prefix rust/nivra-web/src/web/v2
npm run build --prefix rust/nivra-web/src/web/v2
npm test --prefix rust/nivra-web/src/web/v2
```

## Pi agent

After editing `agent/`:

```sh
npm ci --prefix agent
npm run build --prefix agent
npm test --prefix agent
```

Commit `agent/src`, `agent/test`, and `agent/package-lock.json`. Keep `agent/dist/` out of Git.

## Update pi

Pin and verify a new `pi` release on the development host:

```sh
scripts/update-pi.sh latest
```

The script pins `@earendil-works/pi-agent-core`, `@earendil-works/pi-ai`, and `@earendil-works/pi-coding-agent` to the same version, builds, and runs tests.
Follow [OPERATIONS.md](OPERATIONS.md#update-the-pi-agent-on-the-host) to deploy it.

## Local staging QA (`.qa/`)

Unit tests mock Postgres. Test major evaluator, archive, strategy, or options changes against a local clone of market data in git-ignored `.qa/`:

```sh
scripts/qa-sync.sh          # refresh .qa/ snapshot using .qa/source.env
scripts/qa-run.sh           # 5-arena Validate + library registration + option_backtest cache parity
scripts/qa-run.sh --full    # also run ignored shipped_option_strategies_backtest_loaded_releases
scripts/qa-run.sh --tla     # also run verification/research/check.sh with TLA2TOOLS
```

Run a single intraday fallback diagnostic against staging:

```sh
source .qa/env.sh
target/debug/nivra-tools qa-smoke --intraday-strategy intraday_open_breakout \
  --allow-zero-trades --output .qa/diagnostic.json
```

Never commit `.qa/` or copy live broker tokens or webhook secrets into it.

## Benchmarks and developer tools

| Tool | Purpose |
| --- | --- |
| `nivra-tools quote-bench` | Multi-session offline quote-tape benchmark for `cash_intraday` strategies. |
| `nivra-tools bar-bench` | Multi-strategy archive leaderboard for `archive_bars` strategies. |
| `nivra-tools perf-bench` | Hot-path microbenchmarks (ranking, SQLite writes, `ActionVm`, RSS). |
| `nivra-tools live-sim` | Paced synthetic tick-to-order latency simulation through hardened workers. |
| `nivra-tools qa-smoke` | Real-DB five-arena Validate and registration smoke check. |
| `nivra-tools check-release` | Checks Markdown links, `CHANGELOG.md` version, and retired words. |
| `nivra-tools test-budget` | Enforces the Rust test-count ceiling (`rust/nivra-tools/src/budget.rs`). |
| `nivra-tools golden-check` | Verifies frozen golden fixture bytes. |
| `nivra-tools release-artifact` / `release-sign` / `release-verify` | Assembles, signs, and verifies release manifests. |

Build static HTML documentation locally:

```sh
node scripts/build-docs.mjs
```

## Cutting a release

1. Update the version in `Cargo.toml`, run `cargo update --workspace`, and add the matching `## X.Y.Z` heading in `CHANGELOG.md`.
2. Run the full local gate and commit to `main`.
3. Create and push the annotated tag:

```sh
git tag -a vX.Y.Z -m vX.Y.Z && git push --atomic origin main vX.Y.Z
```

4. Build, sign, verify, and publish static musl binaries from the development host:

```sh
scripts/release.sh vX.Y.Z
```

Never move a published tag. Ship fixes as the next patch version.

## Retired words

`nivra-tools check-release` scans `rust/`, `docs/`, and `packaging/` against `rust/nivra-tools/src/retired.rs`.
Allowances in `rust/nivra-tools/retired-names.txt` may only shrink.
When a file drops occurrences, update `rust/nivra-tools/retired-names.txt` in the same commit.
