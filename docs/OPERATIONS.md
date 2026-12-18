# Operations

This guide covers the procedures you run on a paper host. Nivra trades on
paper only, and nothing here enables live orders.

With `strategy_execution` enabled and an active strategy, Rust runs the active
strategy on eligible quote updates while the pi desk lane chooses and supervises it.
Rust validates and fills every action. No lane trades Nifty options. See
[direction](DIRECTION.md).

Commands use placeholders: `PAPER_CONFIG` is the runtime paper config,
`UPDATER_CONFIG` is the updater config, and `NEW_PLANNER` is a planner file.
Every command that changes a book needs `--confirm-paper-review`.

## Rules for every procedure

- Use the application's own credentials. Never print tokens, `auth.json`,
  account payloads or service environments. Share redacted outcomes only.
- Never edit `paper.sqlite`, `current.json`, seals, receipts or usage journals
  by hand. Never create a replacement journal or reset a quota.
- A restart never clears a stop or a halt. Only the commands in this guide do.
- A refused command leaves the original state in place. Keep its output and
  any files it wrote, and inspect them before you try again.

## Services and files

| Item | Purpose |
| --- | --- |
| `nivra-paper.service` | Runs `nivra preflight`, then `nivra paper --config PAPER_CONFIG` |
| `nivra-update.timer` | Starts `nivra-update.service` (`nivra update`) at :00 and :30 |
| `nivra-research-loop.timer` | Starts `nivra-research-loop.service` (`nivra research-loop tick`) at :05 and :35; it exits while the controller runs the loop, exits without a step until the loop's night opens (`delay_after_close_minutes` after the session close), and reports a loop stall when it runs the step |
| `nivra-archive-maintenance.timer` | Starts `nivra-archive-maintenance.service` daily at 11:30 UTC (17:00 IST, post-close) to export completed quote sessions with `nivra archive backup-quotes` and run `nivra archive maintenance --apply --require-verified-backup` in a bounded cgroup outside the controller |
| `SESSIONS_ROOT/research/` | Research record (`research.sqlite`, `objects/`), the loop's job queue and the persistent research workspace |
| `nivra-dashboard.service` | Optional research-only dashboard for when the paper service is stopped |
| `~/nivra-current` | Symlink to the installed release; only the updater moves it |
| `SESSIONS_ROOT/current.json` | Pointer to the current dated session |
| `<session>/paper.sqlite` | Ledger, control state and planner journals |
| `<session>/diagnostics.ndjson` | Redacted startup, health, failure and shutdown evidence for the day |
| `<session>/model/` | Model inputs, results, usage receipts and pi turn journals |
| `<session>/report.json`, `review.json` | Sealed close report and review |
| `~/.local/state/nivra/` | Updater status, failure and recovery records |

The unit files are in `packaging/rust/`. The paper unit sets memory, task and
file limits. A drop-in survives upgrades and can override them, so after each
install check what systemd loaded:

```sh
systemctl --user show nivra-paper.service \
	--property=MemoryHigh,MemoryMax,MemorySwapMax,TasksMax,LimitNOFILE
systemctl --user show nivra-paper.service \
	--property=Type,WatchdogUSec,NotifyAccess   # notify, 2min, main
```

`TasksMax=256` is the measured value for the paper unit: the controller runs pi,
the strategy worker, the scanner and the history threads in one cgroup, and a
lower limit fails to spawn them. `systemctl --user set-property --runtime` only
lasts until the next boot, so keep a changed value in a drop-in, not on the
running unit.

The paper unit is `Type=notify` with `WatchdogSec=120`. `nivra paper` sends
`READY=1` once the book is open and every worker is up, then `WATCHDOG=1` after
each pass and at least every 30 seconds while idle. A controller that is alive
but no longer passing is restarted by systemd instead of holding open
positions; `TimeoutStartSec=300` covers a slow book open. The loop follows the
period the manager exports in `WATCHDOG_USEC`, so a drop-in that shortens
`WatchdogSec` shortens the ping interval with it. If the notify socket
is unusable the log shows `systemd_notify_degraded reason=<code>` once and the
loop keeps running, but the unit cannot become active: fix the socket before
trusting the watchdog. Archive coverage and daily-volume reads run on their own
thread because the archive connects with a three second timeout, longer than
the two second executable-quote window; a slow or missing archive never delays
a protective exit.

The unit can write only to `~/nivra-data`, `~/.config/nivra` and
`~/.local/state/nivra`. Keep the pi `agent_dir` under `~/.local/state/nivra`.
A custom path needs a `ReadWritePaths` drop-in and `systemctl --user
daemon-reload`.

## Install the paper host services

Install the units and reload the user manager:

```sh
install -d ~/.config/systemd/user
install -m 0644 packaging/rust/nivra-paper.service \
	packaging/rust/nivra-alert@.service \
	packaging/rust/nivra-update.service packaging/rust/nivra-update.timer \
	packaging/rust/nivra-research-loop.service \
	packaging/rust/nivra-research-loop.timer \
	packaging/rust/nivra-archive-maintenance.service \
	packaging/rust/nivra-archive-maintenance.timer \
	~/.config/systemd/user/
systemctl --user daemon-reload
```

A user unit runs only while that user has a session, and a reboot opens a fresh
boot with no session. Without linger a unit that is merely `start`ed stays down
after a reboot, and its `OnFailure=` alert cannot fire either. Turn linger on
once, then enable what must survive a reboot:

```sh
sudo loginctl enable-linger "$USER"
systemctl --user enable nivra-paper.service
systemctl --user enable --now nivra-update.timer nivra-research-loop.timer \
	nivra-archive-maintenance.timer
```

`enable` writes the unit into the boot transaction; `start` alone does not.
Enable `nivra-dashboard.service` only if the research-only dashboard should
come back at boot.

Boot check. After an install, a reboot, or a cloud maintenance event, confirm
the user manager and the units came back before trusting a quiet market:

```sh
loginctl show-user "$USER" --property=Linger      # Linger=yes
systemctl --user is-enabled nivra-paper.service   # enabled
systemctl --user is-active nivra-paper.service    # active
systemctl --user list-timers --no-pager nivra-update.timer nivra-research-loop.timer \
	nivra-archive-maintenance.timer
```

An `inactive` controller with `Linger=no`, or `disabled`, is the failure this
check exists for: nothing is watching the book and no `OnFailure` alert fires.

## Run a heavy job beside the controller

The controller's cgroup carries `MemorySwapMax=256M` and holds around 190 MB at
idle with a 350 MB peak. An archive backfill, a history backfill or a strategy
replay started inside that cgroup competes with the controller for the same
memory and swap, and can stall it into reclaim during market hours. Run those
jobs in a separate transient scope with their own limits:

```sh
systemd-run --user --scope --unit=nivra-backfill --nice=10 \
	-p MemoryHigh=512M -p MemoryMax=768M -p MemorySwapMax=0 \
	-p TasksMax=64 \
	-- nivra archive backfill-quotes --config PAPER_CONFIG --max-chunks 4
```

Use the same wrapper for
`nivra archive backup-quotes --config PAPER_CONFIG --out BACKUP_DIR`,
`nivra archive maintenance --config PAPER_CONFIG --dry-run` (and `--apply --require-verified-backup BACKUP_DIR`; `backup-quotes`,
`backfill-quotes`, and `maintenance` all refuse to start inside `nivra-paper.service`
with `archive_inside_controller_cgroup`),
`nivra archive import-history --config PAPER_CONFIG HISTORY_DIR`,
`nivra history-backfill --config PAPER_CONFIG` and a strategy replay or
`strategy-lab` run on a large tape. The scope is a sibling of
`nivra-paper.service`, so a job that exceeds its own `MemoryMax` is killed by
the kernel (`MemorySwapMax=0` refuses to swap rather than thrash) while the
controller keeps its limits. Adjust `MemoryMax` for the job, never for the
controller. Batch work stays outside 09:15–15:30 when it can.

## Install a fresh paper account

A fresh account needs an explicit decision by the repository owner. Follow
[configuration](../packaging/rust/CONFIGURATION.md).

## Daily schedule

Times are IST on NSE trading days from the verified exchange calendar. The
compiled calendar is the 2026 circular `NSE/CMTR/71775`; it includes the Union
Budget Sunday (2026-02-01) and Diwali Muhurat (2026-11-08) as special sessions
and treats 2026-01-15 as a holiday. A date outside the loaded calendar refuses
at startup with `calendar_coverage_missing`.

A verified later year is layered over the compiled calendar instead of
replacing it, so installing a 2027 file keeps 2026 dates covered through
year-end rollover and extends the range to the end of 2027. Set
`calendar_source` and `calendar_file` (or `calendar_files` to stack several
annual files) to install verified years without a release: no 2027 NSE dates
ship until the exchange publishes that circular.
[configuration](../packaging/rust/CONFIGURATION.md#exchange-calendar).

The controller queues `calendar_coverage_expiring` once, 30 days before the
covered end, and `calendar_coverage_expired` once after it. Both notices name
the coverage end and the circular, and neither is repeated for the same loaded
calendar, so the deadline arrives as one alert per calendar instead of a
refused rollover. `nivra preflight` and `nivra planner config-check` print the
same `calendar_coverage_expiring` or `calendar_coverage_expired` code inside
that horizon. A restart after the covered end still refuses until the next
year is installed.

| Time | What the controller does |
| --- | --- |
| 08:00–09:10 | Prepares prior-session daily history, if enabled in [configuration](../packaging/rust/CONFIGURATION.md) |
| Before 15:00 | Rolls over to the next eligible session and protects carried holdings |
| 09:15–15:30 | Protects holdings, scans, runs desk turns on triggers and validates paper fills |
| Close | Seals the report with actual cash, fees and carried holdings |
| After the seal | Runs the pi review lane once |
| Close plus `delay_after_close_minutes` | Starts the research loop's first step, five hours after the close by default |

A controller that first starts after 09:15 still adopts the day's session
until 15:00. Carried holdings get protection at once, and new entries wait for
history. After 15:00 the day is `missed_preopen_idle` and the next trading date
rolls over normally.
No eligible evidence means no model call.

## Check readiness

Run these before a start, after an install and after a config change:

```sh
nivra self-check --expected-version vX.Y.Z
nivra preflight --config PAPER_CONFIG
nivra readiness --config PAPER_CONFIG
nivra rollover --config PAPER_CONFIG --now RFC3339_TIME --dry-run
```

`preflight` checks writable paths and the pi agent files, then runs the agent
with `--check` to confirm that pi knows each lane model, and the
`planner.autoresearch.plan.model` when one is set, and has a credential for
each provider. It never reads `auth.json`. Under systemd it refuses a path
the unit does not grant (`preflight_unit_path_uncovered`). From a shell, set
`INVOCATION_ID=manual` or pass `--unit-file FILE` to run that check. A changed
registered research file reports `research_registered_bytes_changed`. See
[research](RESEARCH.md).

`preflight` exits non-zero when config parsing, the required writable paths
or the autoresearch plan model check fail. An unavailable lane prints one line
per finding and preflight can still succeed.

```text
preflight_degraded code=preflight_agent_auth_missing lanes=research
preflight_degraded code=preflight_agent_model_unknown lanes=desk,review
preflight_ok
```

A configured plan model that pi does not know refuses the config with
`preflight_autoresearch_plan_model_unknown`. A missing credential for that
model refuses it with `preflight_autoresearch_plan_auth_missing`.

Those lanes degrade; the controller still protects open positions at their
deterministic exits, refuses new risk and reports the lane failure on the
dashboard. An agent directory the unit does not grant reports
`preflight_agent_dir_uncovered` rather than refusing the start. The service
manager logs the lines, so `journalctl --user -u nivra-paper.service` shows why
a lane is idle after a restart.

`readiness` is read-only and calls no provider. It reports models, history and
rollover separately. Each lane in `models.roles` takes its status from local
evidence only:

| Status | When | `reason` |
| --- | --- | --- |
| `blocked` | The pi runtime is missing, usage is unreadable or the daily budget is spent | For example `agent_node_unavailable` or `daily_budget_exhausted` |
| `unknown` | The lane ran no turn this session, or `turns.ndjson` is unreadable | `agent_provider_not_checked` or `agent_turns_unreadable` |
| `ready` | The lane's latest turn this session finished `ok` on its primary model | `agent_turn_ok` |
| `degraded` | The latest turn failed, was refused or aborted, or fell back | The turn's error, or `agent_fallback_used` |

`last_turn` names the evidence: turn id, time, status, error and any fallback
(from, to and reason). Configuration alone never makes a lane ready.
`credential_check` stays `not_checked` because readiness does not check model
credentials. `preflight` checks credential presence when the service starts and
names the stranded lanes; it does not refuse the start.

The desk lane sets `models.status` (`model_roles_ready`,
`model_roles_degraded`, `model_roles_unknown` or `model_roles_blocked`). The
command exits zero only for `model_roles_ready`. Before the session's first
desk turn, and after the close when the target is the next session, a
healthy pi planner reports `model_roles_unknown`.

To catch up missing daily history by hand, run
`nivra history-backfill --config PAPER_CONFIG`. Add `--check-only` to report
coverage without calling the provider. For an overnight pass, run with
`--upcoming` after midnight IST and before the regular preparation window.
This uses the current frozen universe and the shared read quota while the
controller stays running. See [market data](MARKET_DATA.md).

### Move an existing history folder to TimescaleDB

Install the archive database first; see
[market archive database](../packaging/rust/postgres/README.md). It listens on
localhost only. Reach it from another machine through an SSH tunnel, for
example `ssh -L 55433:127.0.0.1:5432 PAPER_HOST`.

Add `market_archive` to the paper configuration. Keep the database password
in the private file named by `password_file`. See
[market archive configuration](../packaging/rust/CONFIGURATION.md#market-archive).

```sh
nivra archive init --config PAPER_CONFIG
nivra archive import-history --config PAPER_CONFIG HISTORY_DIR
nivra archive check --config PAPER_CONFIG
nivra history-backfill --config PAPER_CONFIG --check-only
```

Pass the former `history_directory` as `HISTORY_DIR`. The import reads
`*.receipt.json` and `*.unavailable.json` one file at a time and preserves
the originals. Each file commits independently. After an interruption, rerun
the same command. Repeated files insert zero rows. A changed file at a
previously imported range or a conflicting bar stops the import.

## Start and stop

Start with `systemctl --user start nivra-paper.service`. The controller treats
each stop signal as one of two kinds.

| Stop | How | After restart |
| --- | --- | --- |
| Service stop | `systemctl --user stop` or `restart`, the updater, a host shutdown or a crash | The same session continues |
| Operator stop | `nivra stop`, then a stop signal | The book stays stopped until `nivra resume` |

To stop the book for review:

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
```

With the controller running, `nivra stop` writes `stop-request.json` next to
`current.json`, valid for ten minutes. The controller reads it on the next stop
signal, blocks any in-flight planner attempt and marks the book stopped. With
no controller running, `nivra stop` stops the open book directly. A closed
book refuses with `stop_session_closed`.

The controller records the stop before it archives the request. If the
controller exits with a valid request pending, the next start applies it before
any lane runs. The book stays stopped until `nivra resume`. Service shutdown
leaves the request file in place. Requests older than ten minutes are ignored.
See [reconstruct a closed day](#reconstruct-a-closed-day) for stop evidence.

To resume an operator-stopped open book after review:

```sh
nivra resume --config PAPER_CONFIG --confirm-paper-review
nivra readiness --config PAPER_CONFIG
systemctl --user start nivra-paper.service
```

`resume` refuses a closed book (`resume_session_closed`) and an edited planner
that is not applied yet (`resume_planner_config_not_applied`). A model-led book
resumes with its holdings.

## Change the planner policy

The `planner` block of `PAPER_CONFIG` sets `enabled`, `model_led` and the
`agent` block with the pi lanes, their models, budgets and timeouts. See
[agent](AGENT.md) for the keys. Any other key refuses with
`planner_config_invalid`.

1. Write the new paper config to a new file, keeping a backup of the old one
   named `*.pre-<reason>`. Check it offline. The check calls no model and
   writes nothing.

	```sh
	nivra planner config-check --config NEW_PAPER_CONFIG
	```

2. Move the new file into place as `PAPER_CONFIG`.
3. Apply it in the way that matches the book.

**Open book.** Stop, apply, then resume:

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
nivra config-apply --config PAPER_CONFIG --confirm-paper-review
nivra resume --config PAPER_CONFIG --confirm-paper-review
systemctl --user start nivra-paper.service
```

`config-apply` records the old and new policy hashes and leaves the book
stopped. It refuses a halted book
(`config_apply_halted_requires_planner_recover`) and an open position. It
refuses positions unless the book is model-led. Switching `model_led` needs a
book with no fills.

**Closed book.** `config-apply` refuses with `config_apply_book_closed`. Leave
the book alone. The controller's next rollover reads `PAPER_CONFIG` again and
binds the next session's book to it, planner included.

When the running controller sees an edited planner or prompt, it suspends the
planner with `planner_configuration_changed_apply_required`. It does not halt
the book. Run the open-book sequence.

A change takes effect when it is applied; there is no dated schedule. To
switch a lane model, change `provider` and `id` in the lane's `model` block
and sign in to the provider in the application's pi directory. To roll back,
restore the `*.pre-<reason>` backup. Apply either change as above.

### Change settings outside the planner

Each session's book is bound to every paper config setting outside
`planner`, such as `sleeves` sizing and limits, by a digest in its
`book-identity.json`. `config-apply` does not move that binding. The check in
step 1 reports it as `book_binding`:

| `book_binding` | Meaning |
| --- | --- |
| `unchanged` | Only the planner changed. Apply it as above |
| `changed` | The edit takes effect at the next session |
| `no_book` | No book is open yet. The first start binds the file |

A `changed` edit takes effect at the next rollover. The controller reads
`PAPER_CONFIG` from disk again, checks it, and binds the next session's book
to it. The current book keeps the config it was bound to, so make the edit
after the close:

- On a closed book, put the edited file in place and leave the controller
  running. A restart or a release install before the rollover is safe: the
  controller and the updater read the closed book by its own
  `book-identity.json`, and the controller's rollover then binds the edit.
- On an open book, `config-apply` refuses the edit with
  `book_config_changed_restore_backup`, a restart refuses with the same
  code, and the updater defers with `deferred_book_unreadable`. Restore the
  `*.pre-<reason>` backup, start the service if it stopped, and move the
  edited file back into place after the close.
- With the service stopped, you can instead run the reviewed advance from
  [rollover](#rollover) with the edited file on the next trading day before
  15:00. It checks the closed book against its own `book-identity.json` and
  binds the new session to the file. Then start the service.
- A rollover that cannot use the file keeps the closed book as it is. The
  controller logs `rollover_failed reason=<code>` once and the dashboard
  shows `rollover_failed_original_book_preserved_human_required`. Fix the
  file and the next pass retries.
- Sleeve `capital` funds a fresh book only. A capital edit refuses the
  rollover, in the controller and in the reviewed advance, with
  `rollover_sleeve_capital_changed`: the next book must open with the closed
  book's allocations. A restart with that file refuses with
  `sleeve_capital_mismatch`, so restore the backup. Use
  [open a fresh book](#open-a-fresh-book-beside-a-closed-one) instead.
- `sessions_root` cannot change. The rollover refuses with
  `rollover_config_sessions_root_changed`.

## Manage action strategies

Accepted research strategies register themselves (see
[research](RESEARCH.md#acceptance-and-the-library)). These commands read the
runtime config only to find the library. They never open a book, a broker or a
credential, and they work with the controller running:

```sh
nivra strategy --config PAPER_CONFIG list
nivra strategy --config PAPER_CONFIG show STRATEGY_ID
nivra strategy --config PAPER_CONFIG pin STRATEGY_ID
nivra strategy --config PAPER_CONFIG unpin [--swing]
nivra strategy --config PAPER_CONFIG disable STRATEGY_ID
nivra strategy --config PAPER_CONFIG enable STRATEGY_ID
nivra strategy --config PAPER_CONFIG rollback [--to STRATEGY_ID]
```

An id can be a unique prefix of at least 8 characters. Each change appends to
`controls.json` and prints the new active version; entries never change.
`list` and `show` print each version's typed metadata: what it is (an
executable version), its mandate, its signal horizon, the data, ABI, engine,
risk and fee versions its evidence binds, and the deployment modes it is
eligible for, and its `status`: `active`, `eligible`, `disabled`, or
`not_qualified` while it waits for its clean shadow sessions (see
[qualification](RESEARCH.md#qualification)). A pin runs a registered version
whatever its rung; the desk chooses only eligible versions. Eligibility never
says the version runs; `controls.json` does.
`pin` also takes a swing version's id: the swing sleeve then runs it
whatever its rung, for example to keep a demoted version planning its held
lots, until `unpin --swing` hands the sleeve back to the desk's choice of an
eligible version. `list` reports it as `swing_pinned`; the cash pin is
separate.
`rollback` disables the active version and pins the eligible version
registered just before it, or `--to`. A disabled version cannot be pinned.

The paper controller runs the active version only when the planner config
holds:

```json
"strategy_execution": {"enabled": true, "fallback": ["vwap_trend"], "options_fallback": ["nifty_option_orb_vwap"], "call_deadline_ms": 250}
```

The block is absent by default, and then the controller runs no strategy.
`fallback` names shipped action strategies from `strategies/`, best first,
available alongside eligible cash versions (see
[research](RESEARCH.md#fallback-strategies)). `options_fallback` lists shipped
[Nifty option strategies](STRATEGY.md#nifty-option-strategies) available for
the options slots. Both lists default to empty. The desk can stand down even
when a fallback is configured. Removing fallbacks leaves eligible versions
available. The desk chooses at `agent.triggers.desk.pre_open_minute` (540,
09:00 IST) once history is prepared, at each options slot boundary and on
each intraday cash loss step in `agent.triggers.desk.losing_steps_bps`.
Swing has one pre-open choice, which closes a minute before the open so it
reaches the plan before the plan freezes. See the
[desk guide](AGENT.md#nightly-desk-grades) for the nightly replay.
Adding it changes the policy hash, so apply it as in
[change the planner policy](#change-the-planner-policy). A running
controller reads a pin, disable, rollback, or lane choice on publication.
The replacement starts in the background and takes over when it reports
ready. A lane stand-down revokes the active choice as soon as the controller
receives it, subject to owner pins. If file notifications are unavailable,
the controller checks the library every 30 seconds. See
[how the executor runs](RESEARCH.md#in-the-paper-controller).

## Change paper costs

The runtime config needs a complete `paper_costs` object. See
[strategy](STRATEGY.md) and `packaging/rust/paper-costs.fragment.json`. A
session keeps the cost policy it started with, and a change on the same
session refuses with `paper_cost_policy_changed`.

To change costs for a continuing model-led account, save the current config
outside the session directory, set the new `paper_costs`, and add:

```json
"paper_cost_transition": {"source_session": "2026-10-16", "prior_config": "/absolute/paper-20261016.json"}
```

Every field except `paper_costs` must match the prior config. The source book
must be closed, not stopped and not halted. A book recorded before the
statutory `paper_costs` stack cannot transition; start a fresh book instead. The successor keeps cash, positions
and fills, and uses the new costs for new fills. Remove the block with the
next config change.

## Rollover

The controller rolls over by itself before 15:00 when the source book is sealed
and eligible. It reads `PAPER_CONFIG` again for the new session, so a config
edit made after the close binds the new book (see
[change settings outside the planner](#change-settings-outside-the-planner)). With the controller stopped, you can preview and advance one
rollover yourself:

```sh
nivra rollover --config PAPER_CONFIG --now RFC3339_TIME --dry-run
nivra rollover --config PAPER_CONFIG --now RFC3339_TIME --advance --confirm-paper-review
```

`--now` is required. Run it on the target date before 15:00. `--advance` needs
the preview status `rollover_ready` and takes its source from `current.json`.
If the target is already current, it returns `already_advanced` and changes
nothing. Rollover never starts the service or places an order.

Some closed books need an acceptance first. Each acceptance writes an
append-only receipt in the session directory, and a repeat returns the same
receipt.

| Closed source book | Flag before the advance |
| --- | --- |
| Flat, stopped, not halted, missing its review seal | `--acknowledge-closed-book` |
| Model-led, operator-stopped, not halted, holding positions | `--accept-stopped-carry` |
| Model-led, halted, not stopped, holding positions | `--accept-halted-carry` |

For a carried book, with the controller stopped:

```sh
nivra rollover --config PAPER_CONFIG --now "$(date --iso-8601=seconds)" --dry-run
nivra rollover --config PAPER_CONFIG --accept-stopped-carry --confirm-paper-review
nivra rollover --config PAPER_CONFIG --now "$(date --iso-8601=seconds)" --dry-run
nivra rollover --config PAPER_CONFIG --now "$(date --iso-8601=seconds)" --advance --confirm-paper-review
systemctl --user start nivra-paper.service
```

Use `--accept-halted-carry` for a halted book. The second preview must show
`rollover_ready` and `carry_admitted: true`. The successor gets the same cash,
positions, fills and fees. After a halted carry it starts halted, with entries
blocked and exits protected. A multi-day halted hold needs a new acceptance
for each closed session. If you start the controller instead of advancing, it
performs the same rollover.

An advance that is interrupted before it moves `current.json` can be rerun as
the same command. The target session directory then holds the half-written
files of that attempt, named `strategy-decision.tmp` and `carry-over.tmp`; the
rerun removes them and writes the session again, so carried positions still
reach protection. Any other file in the target directory still refuses with
`rollover_existing_book_requires_review`: inspect it before advancing.

### Open a fresh book beside a closed one

A change that the next session's book cannot carry, such as a new capital
split, starts a fresh book in the same sessions root. The closed book, its
report and the strategy library stay where they are. The source book must be
closed, flat and not halted. With the controller stopped, write a paper config
for the new session: `session`, `previous_session`, a `directory` of
`SESSIONS_ROOT/SESSION`, and the new `capital` and `sleeves`. Then run:

```sh
nivra rollover --config NEW_PAPER_CONFIG --open-fresh-book --confirm-paper-review
```

The command checks the book that `current.json` names, creates the empty
session directory, and writes an append-only `fresh-book.json` receipt there
with the predecessor's state hash, cash and fill count. It then renames
`current.json` to `current.before-SESSION.json`. A repeat returns the same
receipt. It refuses an open, holding or halted predecessor
(`fresh_book_requires_closed_flat_unhalted_predecessor`) and a session
directory that already holds a book (`fresh_book_target_not_empty`). While the
new book is waiting for its first start, `history-backfill`, `readiness` and
`research-loop` with `NEW_PAPER_CONFIG` resolve the pending session and the
predecessor's cached universe from `fresh-book.json` (`readiness` reports
`lifecycle.status: "pending_fresh_book"`), and an older config pointing at a
prior session fails explicitly with `session_pointer_pending_fresh_book`. The
next start opens a new book funded by the config's sleeves. Later rollovers
carry it as usual.

## Recover from a halt

A halt blocks new entries. Stop and inspect the book first. `planner-recover`
clears planner halts only. It refuses risk halts, non-flat open books and
missing authority, and changes nothing when it refuses. A loss limit can also
latch the book into `REDUCING` without a halt; that latch is cleared only by
[reset a risk latch](#reset-a-risk-latch), never by `planner-recover`.

| Book | Procedure |
| --- | --- |
| Open, flat | Stop, `planner-recover`, `resume`, start |
| Open, model-led, holding positions | Stop the service, `planner-recover --protection-only`, start; when flat, run the open flat procedure |
| Closed, flat | Stop the service, `planner-recover`; no resume |
| Closed, holding positions | `--accept-halted-carry` rollover; when the successor is flat, run the open flat procedure |

Open flat book:

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
nivra planner-recover --config PAPER_CONFIG --confirm-paper-review
nivra resume --config PAPER_CONFIG --confirm-paper-review
systemctl --user start nivra-paper.service
```

If the halt came from the policy, run `config-apply` before `resume`.
Recovery makes no model call and no fill, and leaves the book stopped.

`--protection-only` clears the operator stop and keeps the halt. Held positions
keep fresh two-second quotes and their exit policy. A triggered protective
exit stays active until the position is flat, even if the bid recovers.
Each pass sells into the displayed bids, best price first, up to the
available units. Options sell in whole lots across those bids. If units
remain after the pass, the book reports `held_exit_depth_insufficient`.
Each filled price level incurs its own fee. An option sale whose fees exceed
its proceeds closes the filled units with zero net proceeds.
An option still held at the close is cash-settled from the clock: worthless if
out of the money, at intrinsic less the fee schedule's charge if in the money.
The ledger records `option_expiry_settled` and the report lists the settlement
separately from the fills. If the expiry day has no recorded underlying
observation to price it, the lot is not carried and the book halts with
`option_expiry_unsettled` for review.

On a closed flat book, `planner-recover` clears only the halt. The book stays
closed, and its cash, fills and report do not change.

Some failures block the planner without a halt.
`planner_read_unavailable_no_replay` (transport, HTTP or quota failure) clears
by itself after a validated fresh quote. Data, news, configuration and
interrupted-attempt blocks stay until `planner-recover` or `config-apply`. A
failed pi turn, such as a provider error or an invalid plan, does not block the
next turn.

### Interrupted history attempt

The controller never retries an interrupted history preparation. With the
controller stopped, settle it as failed:

```sh
systemctl --user stop nivra-paper.service
nivra history-recover --config PAPER_CONFIG --confirm-paper-review
systemctl --user start nivra-paper.service
```

It settles the current session's latest incomplete attempt and writes an audit
receipt. The controller may then start a fresh attempt inside the window.

## Reset a risk latch

A daily-loss, marked-drawdown or sleeve-loss breach latches the book into
`REDUCING`: new buys and risk-raising revisions wait while protective exits,
expiry closes, planned sells and tighter stops keep running. The latch is
durable. A service restart, `nivra resume` and `nivra config-apply` never clear
it. Only a reviewed `nivra risk-reset` does, and it moves the session, sleeve
and high-water baselines to the book as it stands, so the next loss is measured
from today's equity rather than from before the breach.

The command refuses, and changes nothing, when:

| Refusal | Meaning |
| --- | --- |
| `risk_reset_confirm_paper_review_required` | `--confirm-paper-review` is missing |
| `risk_reset_no_active_latch` | no latch is active; a second reset has nothing to clear |
| `risk_reset_policy_missing` | the planner has no `risk` policy, so no key can authorise the review |
| `risk_reset_book_missing`, `risk_reset_book_unreadable`, `risk_reset_book_unwritable` | the active book cannot be read or written |
| `risk_reset_controller_busy` | another process holds the session controller lock |
| `risk_reset_book_open` | the session has not closed, and `allow_reset_while_open` is off |
| `risk_reset_positions_held` | a position is still held, and `allow_reset_with_positions` is off |

A reset before the close, or with a holding unresolved, is a policy decision.
Each exception has its own key in `PLANNER_JSON`'s `risk` block; both default to
`false`:

| Key | Allows |
| --- | --- |
| `allow_reset_while_open` | a reset before the session closes |
| `allow_reset_with_positions` | a reset while positions are still held |

Set a key only when the review covered that case. Validate and apply the edited
planner with [change the planner policy](#change-the-planner-policy).

**Closed flat book.** Review the sealed day first. Then, with the service
stopped:

```sh
systemctl --user stop nivra-paper.service
nivra risk-reset --config PAPER_CONFIG --confirm-paper-review
```

The book stays closed; its cash, fills and report do not change. The reset
lands in the book journal and in the day's `diagnostics.ndjson`. Start the
service again when the next session is ready.

**Open flat book.** A reset before the close needs `allow_reset_while_open`:

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
nivra risk-reset --config PAPER_CONFIG --confirm-paper-review
nivra resume --config PAPER_CONFIG --confirm-paper-review
systemctl --user start nivra-paper.service
```

**Held positions.** Add `allow_reset_with_positions` and review every holding
first. The new baseline carries them at their recorded marks, so a later loss
is measured from those marks. `risk-reset` never sells, fills or halts: it
changes only the latch and the baselines. A halt stays set and is cleared by
[recover from a halt](#recover-from-a-halt) as usual.

The command prints a JSON receipt with `mode_before` and `mode_after`, the
`latch_before` it cleared (with `latch_after` set to `null`), `session`,
`reset_by` (the invoking shell user) and `command`, `daily_loss_at_reset`,
`drawdown_at_reset`, `coverage_at_reset`,
`baseline_before`/`baseline_after`, `high_water_before`/`high_water_after`,
`book_closed`, `open_positions`, `prior_state_sha256`,
`current_state_sha256` and `next_step`. The same body is journalled as
`operator_risk_reset_confirmed_paper_review` and written to
`diagnostics.ndjson` as `risk_reset`.

## Diagnose a book with no fills

Check the book's stop, halt and closed flags, then `nivra readiness` and the
lane budgets, then history coverage. Then read the session's `lane_job` and
`desk_decision` rows in `research.sqlite`, and `model/agent/triggers.ndjson`
and `turns.ndjson`, to see why a turn did not run or which strategy choice was
refused.

The `execution_refusal` table in `paper.sqlite` says why the execution gate
refused an action and which numbers it compared.
`nivra agent-turn --config PAPER_CONFIG --lane desk --dry` prints the
current brief and tools without calling a model.

For an intraday sleeve with no trades, inspect `strategy_execution` in the
dashboard summary (and its `options` block for options). Check the selected
strategy, entry gates and coverage first. `observation_skips` counts ready
observations that could not call the strategy; `last_observation_skip` gives
the most recent reason and timestamp. These are process-local history, not a
current blocker: compare the timestamp with `last_call_at_ms` and current
coverage. Options coverage already reports current spot, chain and
affordability problems. A later quote can trigger another observation.

If `calls` rises, compare it with `failures` and `no_action_calls`. The latter
counts successful replies with an empty action list. For cash, compare
`last_feature_counts` with `last_prospects` from the last call. An absent
feature has zero rows. Check several observations because one sample can
miss a signal. For example, `intraday_absorption_reversal` skips a row
without `rel_volume_tod`, `session_vwap`, `circuit_distance_bps` or any of
its other required inputs. Check history coverage before changing a filter.
If the strategy returned actions, read `actions`, `refusals` and `fills`.

To reproduce a shipped fallback on the local staging partition, build the
workspace binaries, then run the following from the repository root.

```sh
source .qa/env.sh
target/debug/nivra-tools qa-smoke --intraday-strategy intraday_absorption_reversal \
  --allow-zero-trades --output .qa/absorption-diagnostic.json
```

The flag lets a quiet baseline finish the diagnostic. It leaves qualification
thresholds intact. Inspect `checks.cash_intraday_validate` for the replay mode,
calls, signals, entry refusals, superseded exits and gate result. This tests
the archived sample. Current paper activity still requires the session book.

## Read controller latency

The controller times its pass phases in microseconds and keeps one log2
histogram per stage. Bucket 0 holds 0 µs and bucket `n` holds
`2^(n-1)..2^n` µs; bucket 24 holds everything from about 8.4 s up. Once a
minute, on rollover and on a clean stop, it adds the new counts to the book's
`latency` table in a transaction of its own, never inside a fill or ledger
write. The table holds at most 25 rows per stage, so it does not grow with
time. A failed write prints `controller_latency_flush_failed` to the service
journal and the counts wait for the next minute.

`/api/v1/summary` shows the readout as `controller_latency`:

- `stages.<stage>` has `samples`, `p50_us`, `p95_us`, `p99_us` and `max_us`
  for every sample the open book holds. Each latency is the upper bound of
  its bucket, so it is at most twice the true value.
- `db_size_bytes` is the size of `paper.sqlite`, not counting its WAL.

| Stage | What it times |
| --- | --- |
| `fast_trade` | One fast trading path: pushed depth, held protection, strategy replies and a due observation |
| `trade_session` | The whole in-session trading phase of a pass, `fast_trade` included |
| `rank` | One universe rank on the rank worker |
| `prepare` | Universe and option chain preparation |
| `history_and_readiness` | History preparation and the readiness check |
| `agent` | Feeding the pass to the pi lanes |
| `persist_book` | One write of the paper book |
| `publish` | Capturing the dashboard snapshot and handing it to the `dashboard-summary` thread, which builds the view |

The universe rank runs on its own `universe-rank` thread. The controller
hands it a copy of the scanner on the `tick_ms` cadence and keeps protecting
positions and committing pushed depth while it ranks. A rank request the
worker has not started is replaced by the next one, so ranks never queue;
`discovery.rank_requests_coalesced` on the dashboard counts the replaced
requests. The finished rank updates the shortlist and the Full socket's
demand on the next pass.

The rank worker also writes the scanner checkpoint, `scanner.json` in the
session directory. At most every 30 s the controller marks a rank request as
due, and after that rank the worker writes the request's own scanner copy
through a synced temporary file and a rename. The controller never
serializes or syncs the scanner itself. A clean stop stops the worker and
then writes the newest scanner. A restart resumes from this file: market
fields younger than `metadata_preload_max_age_ms` stay preloaded and
everything else is screened again. A failed write prints
`scanner_checkpoint_failed` to the service journal, and the next due rank
writes it again. Without a `discovery` block there is no rank worker, so the
scanner is written only on a clean stop.

## Reconstruct a closed day

The service journal can rotate before a closed day is reviewed. Each session
directory keeps its own `diagnostics.ndjson`, append-only and capped at 1 MB;
past the cap one `diagnostics_capped` line ends it. Each line has `at_ms` and
`event`:

| Event | Written when | Fields |
| --- | --- | --- |
| `startup`, `session_adopted` | The controller starts, or adopts the next session at rollover | Release version, session, process ID, book flags and health, position and fill counts, whether pi lanes run |
| `health_transition` | Book health, halt, stop or close flags, a read lane's failure or the feed fallback change and hold for two passes or five seconds | The new values; `read_failure` is the held or plan failure that gates cash decisions, `read_failures` every lane's |
| `failure` | The pi lanes fail a pass, or the paper runtime exits on an error | `stage` and a static `reason` code |
| `intraday_restore` | The controller starts mid-session and rebuilds the day's bars from the archive | `status` (`restored`, `partial` or `unavailable`), the window and per-source observation counts or `reason` |
| `pass_slow` | One controller pass phase, or a whole pass, takes more than 10 s | `phase` (or `pass`) and `ms` |
| `lane_job_lost` | A pi lane job ended `failed` or `expired` | `job_id`, `session`, `lane`, `kind`, `state`, `attempts`, `reason` |
| `agent_worker_restarted`, `agent_coordinator_restarted` | A pi lane worker or the lane coordinator thread died and was started again | `worker`, `lane` |
| `shutdown` | The controller settles a stop | Stop kind, book flags, whether a decision was in flight, and the archive entry for the stop request |
| `risk_reset` | An operator clears a `REDUCING` latch with `nivra risk-reset` | Session, invoking user, modes before and after, the daily loss and drawdown at reset, book flags and open positions |
| `secret_guard`, `research_request_failed` | See [model lanes](AGENT.md#diagnostics) | |

Lines hold codes, counts and flags only, never tokens, account payloads, host
paths, quotes or model text, and each passes the transcript redaction. Writing
the file never stops the controller. A failed write prints
`diagnostics_write_failed` to the service journal. The file is new beside the
book; the book, its journals and stopped or halted state are not changed.

## Releases and updates

Releases come from this repository only, and a push to `main` does not deploy.
See [development](DEVELOPMENT.md) for tagging. The updater config names the
paper config, the Git remote (`github-nivra:` SSH host alias), and the
independently provisioned trust file (`trusted_signers_file`). See
`packaging/rust/updater.example.json`.

### One-time release signing setup

1. Generate the signing keypair on the development host (never on CI or the
   paper host):

   ```sh
   ssh-keygen -t ed25519 -C "nivra-release" -f ~/.ssh/nivra-release-signing
   ```

2. Write the public `allowed_signers` line on both the development host and the
   paper host (`0600`, inside `0700` `~/.config/nivra/`):

   ```sh
   install -d -m 0700 ~/.config/nivra
   printf 'nivra-release namespaces="nivra-release" %s\n' \
     "$(cat ~/.ssh/nivra-release-signing.pub)" > ~/.config/nivra/release-allowed-signers
   chmod 0600 ~/.config/nivra/release-allowed-signers
   ```

3. Set `"trusted_signers_file"` in `UPDATER_CONFIG` to that path (see
   `packaging/rust/updater.example.json`).

### Updating the paper host

```sh
nivra update --check --config UPDATER_CONFIG
nivra update --dry-run --config UPDATER_CONFIG
nivra update --tag vX.Y.Z --config UPDATER_CONFIG
```

The updater verifies `release.json.sig` (`SSHSIG`, namespace `nivra-release`)
against `trusted_signers_file`, checks the SHA-256 hashes of `nivra` and
`nivra-analysis`, runs `self-check` and `preflight`, swaps `~/nivra-current`
(keeping `~/nivra-previous` for rollback), restarts `nivra-paper.service`, and
checks `/api/v1/health`. On any failure it restores `~/nivra-previous` and
writes `failed-update.json`.

Without `--tag`, the updater picks the newest stable tag. An older `--tag` is a
signed rollback. Never move `~/nivra-current` by hand during normal updates.

Activation normally runs outside the weekday 09:00–15:45 IST blackout on a
closed, flat book (or a closed, settled model-led book carrying positions), with
no `~/nivra-deploy/HOLD` file and synced NTP.

To deploy to a stopped host (including a fresh uninitialized paper book) or
inside the blackout:

```sh
systemctl --user stop nivra-paper.service
nivra update --tag vX.Y.Z --operator-stopped --confirm-paper-review --config UPDATER_CONFIG
systemctl --user start nivra-paper.service
```

`--operator-stopped` admits an operator-stopped book that is not halted and
any closed book that is flat or carries settled model-led positions. Both
paths read a closed book by its own `book-identity.json`, so a config edit
made after the close does not defer the install.

`--force-unwatched-window --confirm-paper-review` accepts a brief unwatched
restart of a running flat or open book without stopping first. Force never
bypasses a halt, hold, or signature/hash check.

| File in `~/.local/state/nivra/` | Meaning |
| --- | --- |
| `update.json` | Last updater status |
| `preflight-failure.json` | Last failed candidate preflight; a later pass clears it |
| `update-recovery.json` | Previous release could not be restored; critical alert sent |
| `pending-review.json` | Interrupted update needs inspection |
| `git-diagnostic.json` | Redacted Git failure details |

To publish a new release from the development host, run
`scripts/release.sh vX.Y.Z` after tagging and pushing (see
[development](DEVELOPMENT.md#cutting-a-release)).

## Update the pi agent on the host

After [updating pi](DEVELOPMENT.md#update-pi), deploy from a clean `agent/`
on a development PC matching the host OS and CPU for native npm dependencies.
Schedule the restart outside market hours. Load the target and paths from
private inventory in `.vm/`. Use absolute host paths. `AGENT_DIR` is the
installed package root containing `dist/src/main.js`. `PI_DIR` is the separate
application directory used for credentials and the model catalog. The host
needs Node 22.19 or later on the SSH path, Bash, GNU coreutils, tar, flock
and the user systemd service. All npm work runs locally.

```sh
scripts/deploy-agent.sh --host "$PAPER_HOST" --identity "$SSH_KEY" \
  --agent-dir "$AGENT_DIR" --pi-dir "$PI_DIR" --config "$PAPER_CONFIG" \
  --reason pi-update --dry-run
```

Review the offline plan, then repeat without `--dry-run`. The script builds
and tests the committed agent, installs production dependencies in a scratch
directory and copies the bundle to a private staging directory. Before
stopping the service it runs the same offline `--check` as preflight against
every `planner.agent.lanes` model and fallback and
`planner.autoresearch.plan.model`. Deployment requires all of them to be
known and have credentials.

An old pi catalog can lack new models. The running agent disables catalog
network access. To introduce a new model, leave the current config in place
and add `--models '[{"provider":"openai-codex","id":"gpt-6.3-astra"}]'`
to the deployment. After backing up the package and catalog, the script
swaps the package, runs `pi update --models`, checks the configured and extra
models together, starts the service and verifies it is active. Change the
planner only after that succeeds. Without `--config`, the explicit list
applies to both checks. Omitting both options tests startup only.

Record the printed rollback command in `.vm/`. Each run uses a unique
`.pre-<reason>-<suffix>` backup. A failed swap, refresh, check or restart
runs the rollback automatically. For a later rollback, restore any changed
model settings first, then run the printed `bash` command on the host as
the service user. It stops the service, moves the replaced package aside
with a `.failed` suffix, restores the previous package and catalog, and
starts and checks the service. The command consumes that package backup.

## Dashboard and alerts

The paper controller serves a read-only dashboard on `127.0.0.1:8771`. Enter
the token on the login page, never in a URL. It has no trading controls. See
[dashboard](DASHBOARD.md). Run `nivra-dashboard.service` only while the paper
service is stopped, because both use the same port.

To rotate the token, run `nivra dashboard-token rotate --config PAPER_CONFIG`
and restart the service. Without `--token`, it generates a random token.

Alerts go to the HTTPS receiver in the private file that `alert_webhook_file`
names. Without the key, no alert is sent. Events include halt, stop, restart
loop, rollover blocked, missed pre-open, stale feed, a held instrument with no
fresh quote, readiness blocked, model credential unavailable, updater
failure, overnight research stall, and low free disk space (`low_disk_space`,
reported once per contiguous low-space episode when free space on the data
mount drops below `alert_low_disk_free_percent` or `alert_low_disk_free_mb`,
and also exposed under `operational_health.disk_space` on `/api/v1/health`). The held-quote notice fires once per
instrument per stale episode, after its mark has been old for 30 seconds, and
only while the trading session is active. It clears when the instrument
ticks again or the session ends, and the delivery policy also deduplicates
and rate-limits each instrument, so an illiquid name cannot flood the receiver
and carried CNC positions do not alert overnight. Alerts wait in a
local outbox of up to 64 messages and retry with backoff, so a receiver can get
a duplicate.

The controller and off-hours timer both queue a research stall notice after
two eligible nights. If the outbox is unavailable, the loop retains the notice
until it can enqueue it, even if research has resumed. Each timer pass makes
one bounded attempt to deliver a due outbox message. Failed deliveries retry
on later passes according to the outbox backoff.

Prove delivery end to end after every install and after any change to the
webhook file. The test event bypasses event dedupe and sends one notification
now, still inside the global delivery limit:

```sh
nivra alert --event test --config PAPER_CONFIG   # or the equivalent --test
```

| Output | Meaning |
| --- | --- |
| `delivered 200` | The receiver accepted the notification |
| `suppressed_by_delivery_policy` | The global limit suppressed it; the exit code still succeeds |
| `failed STATUS` | The receiver refused it with that HTTP status; the exit code fails |
| `failed 0` | No request completed: an unreadable webhook file, a bad key or a transport error |

A test event is not queued in the outbox, so a failure here is the whole
result. Check the receiving end too, not just the command: the notification
must appear in the operator's channel. A host that is down or cannot reach the
network sends nothing, so watch the book from outside as well. A passing test
only proves the transport: `nivra-alert@.service` sends `--event restart_loop`
when a unit hits its start limit, and the updater sends its own failures.

## Model archive retention

Retention packs or deletes old model run directories, and bounds closed
session books. Packing and deleting model run directories is off until you set
`dashboard.retention.pack_after_days` or `delete_after_days`, each 1 to 365,
with delete greater than pack. The controller runs retention after the close. To
run it by hand:

```sh
nivra retention --config PAPER_CONFIG --dry-run
nivra retention --config PAPER_CONFIG --apply
```

Only past sessions whose report is closed, not stopped and not halted qualify.
Packing writes `model-archive/<date>.tar.gz`. Transcripts stay readable on the
dashboard.

### Move legacy quote bodies out of closed books

Use a closed, checkpointed book. First import the quote bodies and check the
summary. Then add `--rewrite` to replace the verified bodies with archive
references and reclaim space in `paper.sqlite`.

```sh
nivra archive import-book --config PAPER_CONFIG BOOK_DIR
nivra archive import-book --config PAPER_CONFIG BOOK_DIR --rewrite
nivra archive import-universes --config PAPER_CONFIG [PATH ...]
```

### Back up recorded quotes and verify before pruning

Recorded quotes (`quote_obs`, `feed_obs`, `option_evidence`, and their
referenced `receipts`) cannot be downloaded again. Export completed sessions
into a zstd-compressed directory with a `manifest.json` of per-file SHA-256
checksums, verify the bundle, and pass `--require-verified-backup` to
maintenance so old chunks are only dropped after verification succeeds:

```sh
nivra archive backup-quotes --config PAPER_CONFIG --out BACKUP_DIR [--session YYYY-MM-DD]
nivra archive backup-quotes --verify BACKUP_DIR
nivra archive maintenance --config PAPER_CONFIG --apply --require-verified-backup BACKUP_DIR
```

The packaged `nivra-archive-maintenance.timer` runs this sequence daily after
NSE close (11:30 UTC / 17:00 IST) with `CPUQuota=50%`, `MemoryMax=768M`, and
`MemorySwapMax=0`. Override `NIVRA_ARCHIVE_BACKUP_DIR` (and `ReadWritePaths`)
in a systemd drop-in to write directly to a mounted off-host backup volume.

The `compacted` count identifies old rows whose original bodies were
discarded. Keep the book as historical evidence if those rows matter to you.
