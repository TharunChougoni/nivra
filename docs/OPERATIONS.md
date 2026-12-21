# Operations

This guide covers operator procedures for a paper host.
Every command that modifies a paper book requires `--confirm-paper-review`.
Never edit `paper.sqlite`, `current.json`, seals, or usage journals by hand.
Never print tokens, `auth.json`, or account payloads.

## Services and files

Systemd user unit files live in `packaging/rust/`.

| Unit | Purpose |
| --- | --- |
| `nivra-paper.service` | Runs `nivra preflight` then `nivra paper --config PAPER_CONFIG` (`Type=notify`, `WatchdogSec=120`, `TasksMax=256`). |
| `nivra-update.timer` / `.service` | Runs `nivra update` at `:00` and `:30`. |
| `nivra-research-loop.timer` / `.service` | Runs `nivra research-loop tick` at `:05` and `:35` when the controller is off or idle. |
| `nivra-archive-maintenance.timer` / `.service` | Exports verified quote backups and prunes old chunks daily at 11:30 UTC (17:00 IST). |
| `nivra-dashboard.service` | Optional research-only dashboard when `nivra-paper.service` is stopped. |
| `nivra-alert@.service` | Sends `restart_loop` alerts when a unit hits its start limit. |

Install the units, enable linger, and verify status:

```sh
install -d ~/.config/systemd/user
install -m 0644 packaging/rust/*.service packaging/rust/*.timer ~/.config/systemd/user/
systemctl --user daemon-reload
sudo loginctl enable-linger "$USER"
systemctl --user enable nivra-paper.service
systemctl --user enable --now nivra-update.timer nivra-research-loop.timer nivra-archive-maintenance.timer
systemctl --user is-active nivra-paper.service
```

## Check readiness

Run these checks before starting a session, after an upgrade, or after a config change:

```sh
nivra self-check --expected-version vX.Y.Z
nivra preflight --config PAPER_CONFIG
nivra readiness --config PAPER_CONFIG
nivra rollover --config PAPER_CONFIG --now RFC3339_TIME --dry-run
```

`preflight` checks config syntax, writable paths, systemd sandbox coverage, and `pi` model/credential availability without reading `auth.json`.
`readiness` inspects local turn evidence without calling any provider.

## Start and stop

- Service stop (`systemctl --user stop` or `restart`): continues the same session after restart.
- Operator stop (`nivra stop --config PAPER_CONFIG --confirm-paper-review` then stop service): keeps the book stopped until `nivra resume`.

To resume an operator-stopped open book:

```sh
nivra resume --config PAPER_CONFIG --confirm-paper-review
nivra readiness --config PAPER_CONFIG
systemctl --user start nivra-paper.service
```

## Change the planner policy

1. Back up the current config as `*.pre-<reason>`.
2. Edit a staged copy and validate it offline:

```sh
nivra planner config-check --config NEW_PAPER_CONFIG
```

3. Move the staged file into place as `PAPER_CONFIG`.
4. On an **open book**, stop, apply, resume, and restart:

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
nivra config-apply --config PAPER_CONFIG --confirm-paper-review
nivra resume --config PAPER_CONFIG --confirm-paper-review
systemctl --user start nivra-paper.service
```

On a **closed book**, leave the file in place; the next rollover reads and binds it automatically.

### Change settings outside the planner

Settings outside `planner` (such as `sleeves`, `market_archive`, and `calendar_file`) bind through `book-identity.json`.
Edit them after the close. `config-check` reports `book_binding` as `unchanged`, `changed`, or `no_book`.
Sleeve `capital` edits require opening a fresh book. They cannot roll over.

## Manage action strategies

Inspect or control `<sessions_root>/strategy-library/` while the controller runs:

```sh
nivra strategy --config PAPER_CONFIG list
nivra strategy --config PAPER_CONFIG show STRATEGY_ID
nivra strategy --config PAPER_CONFIG pin STRATEGY_ID
nivra strategy --config PAPER_CONFIG unpin [--swing]
nivra strategy --config PAPER_CONFIG disable STRATEGY_ID
nivra strategy --config PAPER_CONFIG enable STRATEGY_ID
nivra strategy --config PAPER_CONFIG rollback [--to STRATEGY_ID]
```

Owner pins override desk selections and qualification rungs. Disabling a version blocks it immediately.

## Rollover

The controller rolls over automatically before 15:00 IST when the prior book is sealed.
To preview or advance manually with the controller stopped:

```sh
nivra rollover --config PAPER_CONFIG --now RFC3339_TIME --dry-run
nivra rollover --config PAPER_CONFIG --now RFC3339_TIME --advance --confirm-paper-review
```

For carried positions on a stopped or halted book, run `--accept-stopped-carry` or `--accept-halted-carry` with `--confirm-paper-review` before advancing.
To start fresh with new sleeve capital beside a closed, flat, unhalted predecessor:

```sh
nivra rollover --config NEW_PAPER_CONFIG --open-fresh-book --confirm-paper-review
```

## Recover from a halt

`planner-recover` clears planner halts only. It refuses risk latches and non-flat open books unless `--protection-only` is passed.

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
nivra planner-recover --config PAPER_CONFIG --confirm-paper-review
nivra resume --config PAPER_CONFIG --confirm-paper-review
systemctl --user start nivra-paper.service
```

For an interrupted history preparation pass, run `nivra history-recover --config PAPER_CONFIG --confirm-paper-review` with the service stopped.

## Reset a risk latch

A daily-loss, drawdown, or sleeve-loss breach latches the scope into `REDUCING`.
Restarts, `resume`, and `config-apply` never clear a latch.
Only a reviewed reset clears it and moves the baselines forward:

```sh
systemctl --user stop nivra-paper.service
nivra risk-reset --config PAPER_CONFIG --confirm-paper-review
```

Resetting before close requires `planner.risk.allow_reset_while_open: true`.
Resetting with open positions requires `planner.risk.allow_reset_with_positions: true`.

## Run a heavy job beside the controller

Never run archive backups, backfills, maintenance, or large replays inside `nivra-paper.service`.
They refuse with `archive_inside_controller_cgroup`.
Run them in a sibling systemd scope:

```sh
systemd-run --user --scope --unit=nivra-backfill --nice=10 \
  -p MemoryHigh=512M -p MemoryMax=768M -p MemorySwapMax=0 \
  -p TasksMax=64 \
  -- nivra archive backfill-quotes --config PAPER_CONFIG --max-chunks 4
```

## Corporate actions and exchange calendars

Import reviewed corporate actions or NSE CSVs with `nivra archive import-corporate-actions` or `import-nse-actions`, then verify with `nivra archive check-scales --config PAPER_CONFIG`.
The compiled 2026 calendar is `NSE/CMTR/71775`.
Add verified future annual files using `calendar_file` or `calendar_files`; `Calendar::merge` overlays them without dropping prior coverage.

## Read controller latency

`/api/v1/summary` reports `controller_latency` as log2 microsecond histograms (`samples`, `p50_us`, `p95_us`, `p99_us`, `max_us`) for `fast_trade`, `trade_session`, `rank`, `prepare`, `history_and_readiness`, `agent`, `persist_book`, and `publish`, plus `db_size_bytes`.
Each session's `diagnostics.ndjson` (capped at 1 MB) records `startup`, `session_adopted`, `health_transition`, `failure`, `intraday_restore`, `pass_slow`, `lane_job_lost`, `shutdown`, and `risk_reset`.

## Releases and updates

Releases are static musl binaries signed with SSH (`SSHSIG`, namespace `nivra-release`).
Verify the updater config (`packaging/rust/updater.example.json`) points to `trusted_signers_file`.

```sh
nivra update --check --config UPDATER_CONFIG
nivra update --dry-run --config UPDATER_CONFIG
nivra update --tag vX.Y.Z --config UPDATER_CONFIG
```

The updater verifies signature and SHA-256 hashes, runs `self-check` and `preflight`, swaps `~/nivra-current`, restarts `nivra-paper.service`, and checks `/api/v1/health`.
On failure, it rolls back automatically to `~/nivra-previous`.
Use `--operator-stopped --confirm-paper-review` for a stopped or closed host.

## Update the pi agent on the host

Run `scripts/deploy-agent.sh` from a development host matching the paper host OS and CPU:

```sh
scripts/deploy-agent.sh --host "$PAPER_HOST" --identity "$SSH_KEY" \
  --agent-dir "$AGENT_DIR" --pi-dir "$PI_DIR" --config "$PAPER_CONFIG" \
  --reason pi-update --dry-run
```

Re-run without `--dry-run` to deploy.
The script verifies configured models offline, backs up the existing package and catalog, swaps the bundle, restarts the service, and prints a rollback command.

## Backups and alerts

Back up recorded quote sessions before pruning:

```sh
nivra archive backup-quotes --config PAPER_CONFIG --out BACKUP_DIR [--session YYYY-MM-DD]
nivra archive backup-quotes --verify BACKUP_DIR
nivra archive maintenance --config PAPER_CONFIG --apply --require-verified-backup BACKUP_DIR
```

Test webhook delivery after every install or webhook change:

```sh
nivra alert --event test --config PAPER_CONFIG
```
