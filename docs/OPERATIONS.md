# Operations

This guide covers the procedures you run on a paper host. Nivra trades on
paper only, and nothing here enables live orders.

With `strategy_execution` enabled and an active strategy, Rust runs the active
strategy on eligible quote updates while the pi equity lane chooses and supervises it.
The fno lane trades Nifty options; Rust validates and fills every action. See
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
systemctl --user enable --now nivra-update.timer nivra-research-loop.timer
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
systemctl --user list-timers --no-pager nivra-update.timer nivra-research-loop.timer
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
`nivra archive maintenance --config PAPER_CONFIG --dry-run` (and `--apply`; both
`backfill-quotes` and `maintenance` refuse to start inside `nivra-paper.service`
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

The controller queues `calendar_coverage_expiring` once, 30 days before the
covered end, and `calendar_coverage_expired` once after it. Both notices name
the coverage end and the circular, and neither is repeated for the same loaded
calendar, so the deadline arrives as one alert per calendar instead of a
refused rollover. A restart after the covered end still refuses until the next
year is installed. Set `calendar_source` and `calendar_file` to install a
verified year without a release:
[configuration](../packaging/rust/CONFIGURATION.md#exchange-calendar).

| Time | What the controller does |
| --- | --- |
| 08:00–09:10 | Prepares prior-session daily history, if enabled in [configuration](../packaging/rust/CONFIGURATION.md) |
| Before 15:00 | Rolls over to the next eligible session and protects carried holdings |
| 09:15–15:30 | Protects holdings, scans, runs pi decision turns on triggers and validates paper fills |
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
with `--check` to confirm that pi knows each lane model and has a credential
for each provider. It never reads `auth.json`. Under systemd it refuses a path
the unit does not grant (`preflight_unit_path_uncovered`). From a shell, set
`INVOCATION_ID=manual` or pass `--unit-file FILE` to run that check. A changed
registered research file reports `research_registered_bytes_changed`. See
[research](RESEARCH.md).

`preflight` exits non-zero only for what protection needs: a config that
parses, and a book, sessions root and ledger directory this user can write and
the unit grants. Everything else runs one lane or one research turn. A missing
binary, prompt, model or credential prints one line per finding and exits
zero, for example:

```text
preflight_degraded code=preflight_agent_auth_missing lanes=research
preflight_degraded code=preflight_agent_model_unknown lanes=fno,review
preflight_ok
```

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

The fno lane sets `models.status` (`model_roles_ready`,
`model_roles_degraded`, `model_roles_unknown` or `model_roles_blocked`). The
command exits zero only for `model_roles_ready`. Before the session's first
decision turn, and after the close when the target is the next session, a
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

The planner file sets `enabled`, `model_led` and the `agent` block with the pi
lanes, their models, budgets and timeouts. See [agent](AGENT.md) for the keys.
Any other key refuses with `planner_config_invalid`.

1. Write the new policy to a new file. Check it offline. The check calls no
   model and writes nothing.

	```sh
	nivra planner config-check --planner NEW_PLANNER --session SESSION
	```

2. Point `planner_config` in `PAPER_CONFIG` at the new file.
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
the book alone. The next rollover binds the edited planner.

When the running controller sees an edited planner or prompt, it suspends the
planner with `planner_configuration_changed_apply_required`. It does not halt
the book. Run the open-book sequence.

To schedule a change, add `effective_from` (a date) and `previous_config` (an
absolute path) to the new file. Sessions before the date use the previous file.
Run `config-check` for a session on each side of the date.

To switch a lane model, change `provider` and `id` in the lane's `model` block
and sign in to the provider in the application's pi directory. To roll back,
point `planner_config` at the previous file. Apply either change as above.

## Manage action strategies

Accepted research strategies register themselves (see
[research](RESEARCH.md#acceptance-and-the-library)). These commands read the
runtime config only to find the library. They never open a book, a broker or a
credential, and they work with the controller running:

```sh
nivra strategy --config PAPER_CONFIG list
nivra strategy --config PAPER_CONFIG show STRATEGY_ID
nivra strategy --config PAPER_CONFIG pin STRATEGY_ID
nivra strategy --config PAPER_CONFIG unpin
nivra strategy --config PAPER_CONFIG disable STRATEGY_ID
nivra strategy --config PAPER_CONFIG enable STRATEGY_ID
nivra strategy --config PAPER_CONFIG rollback [--to STRATEGY_ID]
```

An id can be a unique prefix of at least 8 characters. Each change appends to
`controls.json` and prints the new active version; entries never change.
`list` and `show` print each version's typed metadata: what it is (an
executable version), its mandate, its signal horizon, the data, ABI, engine,
risk and fee versions its evidence binds, and the deployment modes it is
eligible for. Eligibility never says the version runs; `controls.json` does.
`rollback` disables the active version and pins the eligible version
registered just before it, or `--to`. A disabled version cannot be pinned.

The paper controller runs the active version only when the planner config
holds:

```json
"strategy_execution": {"enabled": true, "fallback": ["vwap_trend"], "call_deadline_ms": 250}
```

The block is absent by default, and then the controller runs no strategy.
`fallback` names shipped action strategies from `strategies/`, best first,
that run labelled as fallback while no accepted version can run (see
[research](RESEARCH.md#fallback-strategies)). It defaults to empty. Accepting a
new script requires passing both the static Python AST check and the
`strategy_review` (or `agent.lanes.gate`) model review. At
`agent.triggers.equity.pre_open_minute` (540, 09:00 IST) on the session
day, once history is prepared, the equity lane chooses the day's strategy
and research searches for one when none is accepted.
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
and eligible. With the controller stopped, you can preview and advance one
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
lane budgets, then history coverage. Then read `model/agent/triggers.ndjson`,
`turns.ndjson` and `plans.ndjson` to see why a turn did not run or which plan
was refused.

The `execution_refusal` table in `paper.sqlite`, and each turn's
`model/<decision>/execution.json`, say why the execution gate refused an
action and which numbers it compared. An accepted empty plan is a model
abstention.
`nivra agent-turn --config PAPER_CONFIG --lane fno --dry` prints the
current brief and tools without calling a model.

## Reconstruct a closed day

The service journal can rotate before a closed day is reviewed. Each session
directory keeps its own `diagnostics.ndjson`, append-only and capped at 1 MB;
past the cap one `diagnostics_capped` line ends it. Each line has `at_ms` and
`event`:

| Event | Written when | Fields |
| --- | --- | --- |
| `startup`, `session_adopted` | The controller starts, or adopts the next session at rollover | Release version, session, process ID, book flags and health, position and fill counts, whether pi lanes run |
| `health_transition` | Book health, halt, stop or close flags, the read failure or the feed mode change | The new values |
| `failure` | The pi lanes fail a pass, or the paper runtime exits on an error | `stage` and a static `reason` code |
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

### Provision owner-owned release trust

1. Generate the release signing keypair on the owner's offline signing machine
   (never on CI, build runners, or the paper host):

   ```sh
   ssh-keygen -t ed25519 -C "nivra-release" -f ~/.ssh/nivra-release-signing
   ```

2. Copy only the public key (`nivra-release-signing.pub`) out-of-band to the
   paper host (independently of the Git remote) and write an OpenSSH
   `allowed_signers` file restricted to the `nivra-release` namespace:

   ```sh
   install -d -m 0700 ~/.config/nivra
   install -m 0600 /dev/null ~/.config/nivra/release-allowed-signers
   printf 'nivra-release namespaces="nivra-release" %s\n' \
     "$(cat nivra-release-signing.pub)" > ~/.config/nivra/release-allowed-signers
   ```

3. Provision the exact same `allowed_signers` line in GitHub repository
   settings (`Settings -> Secrets and variables -> Actions -> Variables`, named
   `RELEASE_ALLOWED_SIGNERS`, or a secret of the same name). `rust-release.yml`
   writes that owner-provisioned value to a separate trust file outside the
   asset directory and verifies `release.json.sig` against it before creating
   or updating any GitHub Release (`release_trust_missing`,
   `release_signature_missing`, `release_signature_invalid`). Trust material on
   `refs/release-assets/*` is never accepted.

4. Set `"trusted_signers_file"` in `UPDATER_CONFIG` to the paper host's
   `release-allowed-signers` absolute path. The file must be a regular
   non-symlink file owned by the service user (or root) and must not be group-
   or world-writable. If the host is still running `0.25.0`, update
   `UPDATER_CONFIG` only during the transition step below after stopping
   `nivra-update.timer`.

Preview and install:

```sh
nivra update --check --config UPDATER_CONFIG
nivra update --dry-run --config UPDATER_CONFIG
nivra update --tag vX.Y.Z --config UPDATER_CONFIG
```

`--check` validates the trust file and lists releases. `--dry-run` fetches and
verifies signature, manifest, and assets without activating. Without `--tag`
or `--sha`, the updater picks the newest stable tag. An older `--tag` is a
signed rollback with the same checks. Never move `~/nivra-current` by hand.

The updater verifies `release.json.sig` (`SSHSIG`, namespace `nivra-release`)
against `trusted_signers_file` before parsing `release.json`, checks that the
authenticated manifest binds the annotated tag, source commit, target, and paths
and SHA-256 hashes of both `nivra` and `nivra-analysis` (and their `.sha256`
files), and installs `nivra-analysis` beside `nivra`, listed in `SHA256SUMS`.
Missing or untrusted keys, missing signatures, or modified manifests fail closed
(`release_trust_missing`, `release_trust_invalid`, `release_signature_missing`,
`release_signature_invalid`) before staging or changing `~/nivra-current`. A
release staged by an older updater has no worker and still works as a rollback
target inside an activation transaction. It runs the new binary's `self-check`
and `preflight`, stops the service, swaps the pointer, restarts and checks
`/api/v1/health`. On a failure it restores the previous release and writes
`failed-update.json`, which stops that release from being retried.

### Transition an existing pre-signature host (0.25.0)

Existing published tags/assets and the currently running `0.25.0` release under
`~/nivra-current` stay untouched. Because `0.25.0` uses strict JSON schemas
without `trusted_signers_file` (`invalid_update_configuration`) or `assets` in
`release.json` (`invalid_release_manifest`), pause `nivra-update.timer` before
adding `"trusted_signers_file"` or pushing `vX.Y.Z` assets. The installed
`0.25.0` release directory (`release.json` without `assets` or `.sig`) remains
valid as `~/nivra-previous` for rollback, and its `preflight` checks
`PAPER_CONFIG` without reading `UPDATER_CONFIG`.

1. Pause the updater timer and provision `~/.config/nivra/release-allowed-signers`
   (`0600`) plus GitHub Actions `RELEASE_ALLOWED_SIGNERS` as shown above:

   ```sh
   systemctl --user stop nivra-update.timer
   ```

2. Cut, build, and offline-sign the next release `vX.Y.Z`, and publish it via
   `rust-release.yml`.
3. Download `release.json`, `release.json.sig`, and
   `nivra-x86_64-unknown-linux-musl` for `vX.Y.Z` into a clean private staging
   directory on the paper host. Verify `release.json.sig` against
   `~/.config/nivra/release-allowed-signers`, then verify that the actual
   executable file's basename and SHA-256 match the authenticated manifest
   (`release.json`) before granting execute permission or running it (with no
   dependency on `.sha256` files or the candidate binary during verification).
   Run the commands in a dedicated Bash shell so a failed check ends the shell.

   ```sh
   set -eu
   tag=vX.Y.Z
   asset=nivra-x86_64-unknown-linux-musl
   trust=~/.config/nivra/release-allowed-signers
   stage=$(mktemp -d)
   chmod 0700 "$stage"
   # Place the downloaded release.json, release.json.sig, and
   # nivra-x86_64-unknown-linux-musl for $tag inside "$stage".
   test -f "$trust"
   test ! -L "$trust"
   ssh-keygen -Y verify -f "$trust" -I nivra-release -n nivra-release \
     -s "$stage/release.json.sig" < "$stage/release.json"
   python3 -I - "$stage/release.json" "$stage/$asset" "$tag" "$asset" <<'PY'
   import hashlib, json, os, re, stat, sys

   manifest_path, bin_path, expected_tag, expected_name = sys.argv[1:5]
   with open(manifest_path, "rb") as f:
       manifest = json.load(f)
   assert manifest["tag"] == expected_tag, "release_tag_mismatch"
   assert manifest["target"] == "x86_64-unknown-linux-musl", "release_target_mismatch"
   assert expected_name == "nivra-x86_64-unknown-linux-musl", "release_asset_basename_mismatch"
   assert os.path.basename(bin_path) == expected_name, "release_asset_basename_mismatch"
   assets = manifest["assets"]
   assert isinstance(assets, dict) and expected_name in assets, "release_manifest_assets_invalid"
   expected_sha = assets[expected_name]
   assert manifest["sha256"] == expected_sha, "release_binary_hash_mismatch"
   assert re.fullmatch(r"[0-9a-f]{64}", expected_sha), "release_binary_sha_invalid"
   fd = os.open(bin_path, os.O_RDONLY | os.O_NOFOLLOW)
   with os.fdopen(fd, "rb") as f:
       st = os.fstat(f.fileno())
       assert stat.S_ISREG(st.st_mode), "release_binary_not_regular_file"
       h = hashlib.sha256()
       for chunk in iter(lambda: f.read(65536), b""):
           h.update(chunk)
   assert h.hexdigest() == expected_sha, "release_binary_hash_mismatch"
   PY
   chmod 0700 "$stage/$asset"
   ```

4. Back up `UPDATER_CONFIG` as `UPDATER_CONFIG.pre-release-signing`, add
   `"trusted_signers_file"` pointing to `~/.config/nivra/release-allowed-signers`
   (see `packaging/rust/updater.example.json`), run the verified binary's
   `update`, clean up `"$stage"`, and start `nivra-update.timer` again:

   ```sh
   cp UPDATER_CONFIG UPDATER_CONFIG.pre-release-signing
   "$stage/$asset" update --tag "$tag" --config UPDATER_CONFIG
   rm -rf "$stage"
   systemctl --user start nivra-update.timer
   ```

   Use `--operator-stopped --confirm-paper-review` if the book is
   operator-stopped. The transaction preserves the existing `0.25.0` release as
   `~/nivra-previous` for rollback, and subsequent releases update automatically
   via `nivra-update.timer`.

Activation needs all of these:

- No `~/nivra-deploy/HOLD` file, and a clock that reports NTP synchronization.
- A time outside the weekday 09:00–15:45 IST blackout, unless the NSE calendar
  says the market is closed.
- A closed, flat book that is not halted. A closed model-led book that carries
  positions overnight also qualifies.
- The installed binary passes `preflight` on the current config, because it is
  the rollback target. If not, the update refuses with
  `update_rollback_config_incompatible`.

Otherwise the updater defers with a reason such as `deferred_market_open` or
`deferred_open_positions`. A flat book that is not closed yet, while the NSE
calendar says the session is not trading, defers as
`deferred_open_book_outside_session`. This happens in the 09:00–09:15 IST
pre-open and after 15:30.

`--force-unwatched-window` accepts a short unwatched restart of an open book
and records the reason. The same session continues. A flat open book is
admitted anywhere in the blackout: as `market_open_flat` while the session
trades, and as `outside_session_flat` in the pre-open or after 15:30. A book
with positions is admitted only as before. Force never
bypasses a halt, a hold or an integrity check.

To deploy to an operator-stopped book or inside the blackout:

```sh
nivra stop --config PAPER_CONFIG --confirm-paper-review
systemctl --user stop nivra-paper.service
nivra update --tag vX.Y.Z --operator-stopped --confirm-paper-review --config UPDATER_CONFIG
```

The book must be operator-stopped and not halted, or closed and flat. The
service stays stopped. Recover or resume afterward with the new release.

| File in `~/.local/state/nivra/` | Meaning |
| --- | --- |
| `update.json` | Last updater status |
| `preflight-failure.json` | Last failed candidate preflight; a later pass clears it |
| `update-recovery.json` | The previous release could not be restored; a critical alert is sent |
| `pending-review.json` | An interrupted update needs inspection |
| `git-diagnostic.json` | Redacted Git failure details |

Keep these files and every release directory.

To add config keys, install the release that understands them first, with the
old config. Then stop the controller, apply the change, and run the new
binary's `preflight`. If the config already has keys the installed binary
cannot parse, restore the last compatible config, install, then reapply.

## Sign and publish a release offline

Private signing keys must never live on CI or build runners. For the normal CI
flow, download the `release-dist-vX.Y.Z` artifact built by `rust-release.yml`
into a clean `dist` directory on the owner's signing host. If GitHub Actions
cannot build, build on a development host after the full gate in
[AGENTS.md](../AGENTS.md) passes on the clean tagged commit:

```sh
rustup target add x86_64-unknown-linux-musl
target/debug/nivra-tools check-release
cargo build --release --locked --offline --target x86_64-unknown-linux-musl -p nivra-cli --bin nivra --bin nivra-analysis
target/x86_64-unknown-linux-musl/release/nivra self-check --expected-version vX.Y.Z
target/debug/nivra-tools release-artifact --tag vX.Y.Z \
	--binary target/x86_64-unknown-linux-musl/release/nivra \
	--analysis target/x86_64-unknown-linux-musl/release/nivra-analysis \
	--output dist
```

Inspect `dist/release.json` (`tag`, `source_commit`, `target`, `assets`), sign
`release.json` on the offline signing host, verify against the public
`allowed_signers` file, and push the immutable `refs/release-assets/vX.Y.Z`
commit:

```sh
target/debug/nivra-tools release-sign --directory dist --key ~/.ssh/nivra-release-signing
target/debug/nivra-tools release-verify --directory dist \
	--allowed-signers ~/.config/nivra/release-allowed-signers \
	--tag vX.Y.Z --source-commit "$(git rev-parse "refs/tags/vX.Y.Z^{commit}")"
asset_ref=refs/release-assets/vX.Y.Z
test -z "$(git ls-remote origin "$asset_ref")"
index=$(mktemp); rm "$index"; export GIT_INDEX_FILE="$index"
git read-tree --empty
for file in nivra-x86_64-unknown-linux-musl nivra-x86_64-unknown-linux-musl.sha256 \
	release.json release.json.sig \
	nivra-analysis-x86_64-unknown-linux-musl \
	nivra-analysis-x86_64-unknown-linux-musl.sha256; do
	git update-index --add --cacheinfo "100644,$(git hash-object -w "dist/$file"),$file"
done
export GIT_AUTHOR_NAME=nivra-release GIT_COMMITTER_NAME=nivra-release
export GIT_AUTHOR_EMAIL=release@users.noreply.github.com
export GIT_COMMITTER_EMAIL=release@users.noreply.github.com
commit=$(git commit-tree "$(git write-tree)" -m "Assets for vX.Y.Z")
git push --force-with-lease="$asset_ref:" origin "$commit:$asset_ref"
rm "$index"
gh workflow run rust-release.yml --ref main -f tag=vX.Y.Z
```

`rust-release.yml` verifies the signed asset ref and publishes the GitHub
Release (or create it with `gh release create vX.Y.Z dist/* --verify-tag` if
Actions is unavailable). Published tags and existing asset refs never move.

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
fresh quote, readiness blocked, model credential unavailable and updater
failure, and an overnight research stall. The held-quote notice fires once per
instrument per stale episode, after its mark has been old for 30 seconds. It
clears when the instrument
ticks again, and the delivery policy also deduplicates and rate-limits each
instrument, so an illiquid name cannot flood the receiver. Alerts wait in a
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

The `compacted` count identifies old rows whose original bodies were
discarded. Keep the book as historical evidence if those rows matter to you.
