# Development and releases

The repository has three build units:

| Unit | Path | Toolchain |
| --- | --- | --- |
| Rust workspace, eight crates | `rust/` | Rust `1.95.0` from `rust-toolchain.toml`, edition 2024 |
| Dashboard client | `rust/nivra-web/src/web/v2` | Node 24, React, Vite and TypeScript |
| pi agent | `agent/` | Node 22.19 or later, TypeScript |

Build and test on a development host, never on the paper host.

## Local gate

Run the full gate before you commit to `main`. Run it from the repository root,
in this order:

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

Strategies run in the embedded Luau VM, so the test suite needs no
external Python or bubblewrap installation. [Testing](TESTING.md) has the test rules.

If you changed files under `agent/`, also run the pi agent gate:

```sh
npm ci --prefix agent
npm run build --prefix agent
npm test --prefix agent
```

Commit `agent/src`, `agent/test` and the lockfile, but not `agent/dist`.

## Update pi

From the repository root on the development PC, run one of these commands.

```sh
scripts/update-pi.sh latest
scripts/update-pi.sh 1.10.0 --pi-dir "$PI_DIR" --check-models '[{"provider":"openai-codex","id":"gpt-6.3-astra"}]'
```

The script resolves `latest` through npm, pins pi-agent-core, pi-ai and
pi-coding-agent to the same exact version, verifies the installed versions,
then builds and tests the agent. The optional offline check uses the agent's
`--check` against the application's pi directory (default `~/.pi/agent`).
It requires a known model and a credential for each provider.

Review the diff and commit both manifests under `agent/`. Add `--commit` to
commit just those files automatically after success. This option requires
clean manifests and skips an empty commit. Then follow
[the paper host procedure](OPERATIONS.md#update-the-pi-agent-on-the-host).

## Dashboard client

Rust embeds the committed `bundle/` with `include_bytes!`, so Node is not a
runtime dependency. After you change client source or dependencies, rebuild
before you compile Rust:

```sh
npm ci --prefix rust/nivra-web/src/web/v2
npm run build --prefix rust/nivra-web/src/web/v2
```

Commit the source, the lockfile and the generated `bundle/` together. `npm test`
checks that the bundle manifest matches the source, so a stale build fails.

## Keep builds fast

- Reuse one clone and its `target/` directory. A fresh clone or worktree
  starts cold, at about 3 minutes. Do not run `cargo clean`.
- Use all cores. Do not set `CARGO_BUILD_JOBS=2`. Lower the job count only on
  a small, shared or memory-starved host. Allow about 0.3 to 0.5 GiB per rustc
  job, plus more while linking.
- Run one heavy build at a time.
- Build every target once with `--all-targets`. A separate
  `cargo build --workspace` is redundant, and a plain build after the tests
  rebuilds `tokio` because the dev `test-util` feature differs.
- Run `target/debug/nivra-tools` directly. `cargo run -p nivra-tools` resolves
  features for one package and recompiles shared dependencies.
- Keep `target/` on a local SSD, using `CARGO_TARGET_DIR` if needed. Set
  `CARGO_INCREMENTAL=0` for a clean gate run, and leave it unset while you edit.

While you edit, check only the crate you changed:

```sh
cargo check -p nivra-cli
cargo test -p nivra-cli --lib
```

Build musl only for a release, once, on the tagged commit. Never run tests on
musl, and never build a GNU `--release`, because it is never shipped. The
release profile uses thin LTO and `codegen-units = 16`.

## Branches

Push directly to `main` after the gate passes. Delete a branch once its work is
in `main`. Update the guides in the same commit as the behavior they describe.

## Cutting a release

Publish releases from this repository only, and only when a release is
requested. The version in `Cargo.toml`, the `## X.Y.Z` changelog heading and
the annotated tag `vX.Y.Z` must match on the same commit.

1. Bump the workspace version in `Cargo.toml`, run `cargo update --workspace`,
   add the `## X.Y.Z` heading in `CHANGELOG.md`, and run the local gate.
2. Commit, create the annotated tag, and push `main` and the tag together:

   ```sh
   git tag -a vX.Y.Z -m vX.Y.Z && git push --atomic origin main vX.Y.Z
   ```

3. Build, sign, verify and publish the musl release directly from the
   development host:

   ```sh
   scripts/release.sh vX.Y.Z
   ```

   This compiles the static musl `nivra` and `nivra-analysis` binaries, runs
   `self-check`, signs `release.json` with `~/.ssh/nivra-release-signing`,
   verifies the signature against `~/.config/nivra/release-allowed-signers`,
   pushes `refs/release-assets/vX.Y.Z`, and publishes the GitHub Release with all
   six files.

### Immutable tags and assets

- Never move a published tag. Ship a fix as the next patch version.
- Once `refs/release-assets/vX.Y.Z` exists, its assets never change.
- A tag never starts a paper or live session.

## Tools

| Command | Purpose |
| --- | --- |
| `nivra-tools check-release` | Changelog and version, Markdown links and retired words |
| `nivra-tools test-budget` | Check the Rust test budget |
| `nivra-tools golden-check` | Verify frozen fixture bytes |
| `nivra-tools bar-bench` | Leaderboard of every bar strategy over an archive ([research](RESEARCH.md#benchmark-the-bar-strategy-library)) |
| `nivra-tools release-artifact` | Assemble unsigned release assets and `release.json` |
| `nivra-tools release-sign` | Sign `release.json` in a verified release directory (`release.json.sig`) |
| `nivra-tools release-verify` | Verify `release.json.sig`, manifest bindings, and asset hashes |
| `nivra-tools replay`, `replay-fingerprint` | Offline shared replay ([reference](reference/SHARED_REPLAY.md)) |
| `nivra self-check --expected-version vX.Y.Z` | Offline check of a built binary |
| `nivra backtest` | Offline quote backtest |

## Retired words

`check-release` fails when a file under `rust/`, `docs/` or `packaging/` holds
more retired words than its line in `rust/nivra-tools/retired-names.txt` allows.
The word list is in `rust/nivra-tools/src/retired.rs`. An allowance only
shrinks. When a file loses occurrences, lower its line in the same commit, or
regenerate the file with `nivra-tools retired-names`.
