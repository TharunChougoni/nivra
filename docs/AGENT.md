# Model lanes

Nivra runs models through pi in three lanes. Each lane has its own pi session
directory (`model/agent/pi/<lane>/`), its own prompt (`agent/prompts/<lane>.md`)
and its own model and budget under `agent.lanes.<lane>`. Pi owns providers,
conversation sessions, tool calls, compaction and usage reports. Rust owns
everything else: it chooses when a turn runs, builds the brief, publishes and
executes the bot's tools, enforces budgets and validates choices. Paper only.
No lane has a tool that places an order. The desk and review lanes have only
bridged tools. The research lane also has pi's own coding tools, with a shell
and the internet; read [what that shell can reach](#research-coding-tools).

With `strategy_execution` enabled, code executes cash entries from the running
strategy and the desk lane chooses and supervises that strategy. The options
executor opens positions under an eligible version or a configured fallback.
The desk chooses one for the requested slot or stands down
([Nifty option strategies](STRATEGY.md#nifty-option-strategies)). Held options
keep their stops, targets and expiry handling ([DIRECTION](DIRECTION.md)).

| Lane | Role | Owns | Ends each turn with |
| --- | --- | --- | --- |
| `desk` | `portfolio` | Pre-open choices, option slots and intraday cash loss steps | `strategy_select` for the requested sleeve and slot |
| `research` | `researcher` | Requests, `strategy_search`, after-close, agenda and the research loop | A short report and workspace files |
| `review` | `reviewer` | Once, after the session seal | Memory carried into the next session |

Each line of `turns.ndjson` and each turn in `/api/v1/agent` carries the lane and
its role.

### Playbooks

Every trigger kind has a playbook: the lane that answers it, the goal, what to
check, which tools to use and the call that ends the turn with its allowed
values. The registry is
[playbooks.rs](../rust/nivra-engine/src/runtime/agent/playbooks.rs) and the text
is `agent/prompts/tasks/<kind>.md`.
The brief's `playbooks` list carries the playbook of each trigger kind in the
turn, once each. The brief carries the trigger facts and ids; the model reads
the rest with its tools. The lane prompts hold identity and rules only.

Each lane's brief carries its own facts. Desk briefs carry `strategies`,
`strategy_health`, `execution_refusals` and undelivered `research_updates`.
Research briefs carry
`research`, the research loop's state and budget.

The `decisions` tool reads the book's own decision journal for the session:
the strategy choices the desk lane recorded, any saved plan attempts, and
each record's fills and net result after fees. Desk briefs carry the
same per-strategy results as `strategies.session_results`.

## Configure the lanes

The lanes live in the planner's `agent` block. The paper controller needs
`"mode": "paper"` and a `desk` lane; a policy without one is refused with
`pi_paper_desk_lane_required`. `research` and `review` are optional. Any other
lane name is refused with `planner_config_invalid`.
Start from [agent-settings.example.json](../packaging/rust/agent-settings.example.json)
and the [configuration guide](../packaging/rust/CONFIGURATION.md).

| Field | Rule |
| --- | --- |
| `node`, `entry`, `agent_dir`, `prompts` | Absolute paths. `entry` is `agent/dist/src/main.js`. `prompts` is optional; the agent reads `<lane>.md` from it, or from `agent/prompts/`. |
| `pass_env` | Up to 16 variable names passed to the agent. Only `PATH` and these are inherited; `HOME` is set to `agent_dir`. |
| `lanes.<lane>.model` | `provider`, `id` and optional `thinking`: `off`, `minimal`, `low`, `medium`, `high` or `xhigh`. |
| `lanes.<lane>.fallback` | Optional second model. It must differ from `model`. |
| `daily_calls`, `daily_cost_usd` | Required, positive. See [Budgets](#budgets). |
| `turn_timeout_ms` | 1,000 to 3,600,000. Default 180,000. |
| `max_tool_calls` | 1 to 200. Default 40. |
| `compact_at_tokens` | Optional, 32,000 to 2,000,000. See [Compaction](#compaction). |
| `triggers` | Optional trigger thresholds. See [Triggers](#triggers). |
| `background_idle_ms` | 10,000 to 86,400,000. Default 600,000. How long the background pi process may sit idle before it stops. See [Lane jobs](#lane-jobs). |

### Agent directory

`agent_dir` holds the application's own pi `auth.json` and optional
`models.json`. Rust never reads it. Never use an interactive pi directory.
The paper unit runs with `ProtectHome=read-only`, so keep the directory under
the state root the unit can write:

```sh
install -d -m 0700 AGENT_DIR
PI_CODING_AGENT_DIR=AGENT_DIR pi auth login openai-codex
PI_CODING_AGENT_DIR=AGENT_DIR pi auth login mistral --api-key
```

## Triggers

Rust's trigger engine
([triggers.rs](../rust/nivra-engine/src/runtime/agent/triggers.rs)) reads one
observation per controller pass, on the lane coordinator thread. Each trigger
fires once and becomes a durable [lane job](#lane-jobs) before any turn runs.
Two pi processes serve the lanes: the desk's own, and a background one that
research, review and the research loop share in turn, research first. A desk
turn never waits behind research, and no turn is preempted.

| Trigger | Lane | Fires when |
| --- | --- | --- |
| `pre_open` | Desk | Once per session at `desk.pre_open_minute` (09:00 IST) before the open, with `strategy_execution` enabled, once history, universe and book are ready. Desk chooses today's strategy with `strategy_select` |
| `strategy_health` | Desk | Once per intraday cash loss step in `desk.losing_steps_bps` (default 100 and 200). A loss that crosses several steps in one pass starts one turn, at the highest step, and spends the lower ones |
| `schedule` | Desk | Once per options slot at entry start, with up to 15 minutes to respond and never past the slot's last entry minute. The pre-open options choice answers for the opening slot, so the opening slot asks again only when the pre-open turn did not fire |
| `request` | Research | The desk lane queued a research request |
| `after_close` | Research | Once per session, after the seal, when the review turn has finished, failed or been skipped |
| `strategy_search` | Research | Once per session, with the `pre_open` turn or the open, when no accepted strategy runs and research budget is left. It runs on research after desk's choice; the task carries the `recent_archive` window and research replays one shipped reference over the window and registers it when it passes (skill `strategy-library`). A window's held-out dates grade one strategy, so a replay spends them and the next attempt needs a later window. The next scheduled desk turn sees newly eligible versions |
| `agenda` | Research | The review finished and left text |
| `seal` | Review | The session is reported and sealed |

### Strategy health

Pre-open jobs ask separately for funded swing, intraday cash and enabled
options (opening slot). Swing freezes at the open, so its job closes a
minute before the open and the host's deadline answer still reaches the
plan. Each later options slot starts another review. The intraday sleeve's loss from opening equity, in basis
points of its allocation, spends each configured step once even across
restarts and strategy changes. With three slots and two losses this gives
seven turns. A loss can queue a diagnostic comparison.

### Rotation runs in code

The desk chooses one strategy from `desk_menu` or stands down with null.
The menu pairs eligible versions and configured references with available
backtest and holdout evidence, ten recent scoreboard sessions, marked paper
results and sessions matching today's regime. It also includes the incumbent's
result today and the latest cash comparison. Missing evidence stays missing.
No margin or switch cap applies. Owner pins, disables, review and build
checks, and risk latches still govern execution.

The host handles worker failures independently of pi. At least five calls
and a failure rate of 50% in the last twenty calls trigger a different
reviewed fallback or stand-down. The host never hands a sleeve to a fallback
that already failed in it this session: once every fallback has failed, the
sleeve stands down. When the book refuses that handover, for example because
the window passed or the book was busy, the host posts it again a minute
after the refusal while the strategy still fails. When the desk puts a
failing strategy back, the host answers it again. A missed deadline keeps
the eligible incumbent, otherwise uses a configured fallback that has not
failed today or stands down, and is answered once. Host choices use the mailbox and
record their authority and reason. A host stand-down or fallback passes a
risk latch, since it only lowers risk.

### Options rotation

Only a choice for the requested slot can apply. Protection and flattening
continue across slot handoffs.

### Compare the cash strategies

The host's comparison freezes up to four cash strategies in order. It starts
with the running strategy, then adds configured fallbacks and runnable accepted
versions. Each leg starts with the configured cash sleeve capital and uses the
same costs and execution policy. It needs
`research_tools.candidate_compute.strategy.enabled` and shares the replay
compute slot.

The batch streams today's session from the market archive, from the open to the
host cutoff: REST reads, pushed depth and prepared daily volumes. The archive's
receipt watermark at submission excludes anything written later. The tape
carries the `replay_universe_size` most liquid names, like a
[strategy replay](RESEARCH.md#strategy-replay), so a strategy's result
here differs from what it did live over the whole market. A book without a
market archive reads its own quote journal instead, in memory and within
`max_tape_bytes`.

Each leg is judged on `net_with_open_marks`: its cash, plus what it still holds
at the last bid on the tape, less its starting capital. Strategies hold
something through most of a session, so waiting for every leg to be flat would
leave no answer before the close. The mark values a holding and never fills one.

A finished batch gives the observed window, after-cost results, leg refusals,
and the host's `retention.reason`. A date reserved by a research campaign or
spent by the strategy library gives `comparison_window_protected`. Research
reservations remain protected when autoresearch is off. Candidate
qualification uses `backtest` and its single-use ledger.

### Option chain signals

The host records moves on the Nifty option chain in the market archive. They
start no turn and open no position.

With `nifty_options.enabled` and the option universe ready, each scan builds
the near-the-money chain: the contracts within `strikes_near` strikes of the
strike closest to the fresh Nifty spot, with a depth read no older than 5 s.
Each row carries the spread in ticks, the depth in lots on the thinner side,
the open interest from the same REST read, the cash one lot needs at the ask
with the buy fee, the lots the options sleeve's cash affords (the same
`Portfolio::sleeve_cash(Sleeve::Options)` budget execution sizes the buy
from) and the round-trip cost (fees and slippage on both legs plus the
spread, in bps of the mid premium).

A contract is tradable when its spread is at most `max_spread_ticks`, its
depth at least `min_depth_lots`, one lot is affordable and the round-trip
cost is at most `max_cost_bps`. Each move is measured from a reference: the
first value seen, or the value the last signal fired on.

| Reason | Fires when |
| --- | --- |
| `spot_move` | Spot moved `spot_move_bps` (30) and some near-money contract is tradable |
| `premium_move` | A tradable contract's mid premium moved `premium_move_bps` (1,500) |
| `oi_shift` | A tradable contract's open interest changed `oi_shift_pct` (10 %) |

Each instrument and reason then waits `cooldown_ms` (10 min). Signals fire only
in the open phase, and on expiry day not from `expiry_day_last_minute` (13:30).
A scan with a signal writes one `gate` row to the option archive: the chain,
the signals, the thresholds, the spot and each listed contract's original quote
([option tape](MARKET_DATA.md#nifty-option-tape)). A chain that cannot be built
writes `fo_chain_unavailable` to `triggers.ndjson` once per reason. The
thresholds live under `agent.triggers.fo`.

### After the close

The `after_close` turn (reason `post_close`) does not depend on review text.
When the review leaves an agenda, both triggers run as one turn, and the task
carries the review. The task asks the lane to write or revise strategies from
the day's quote tape and backtest them after costs. Rust creates
`model/agent/research-after-close.json` before the turn starts and writes the
lane job that claimed it into the file. A restart never runs the turn for
another job, and a failed attempt still runs it on the job's next attempt. A
spent research budget skips it with `agent_budget_exhausted`, like any other
turn.

### Lane jobs

Every trigger is a row in the `lane_job` table of
`<sessions_root>/research/research.sqlite` before any turn runs
([jobs.rs](../rust/nivra-engine/src/runtime/agent/jobs.rs)). A trigger counts
as fired only after its row commits: one that cannot be written, for example
while another writer holds the record, fires again on the next pass. A row has its
session, lane, trigger, state (`queued`, `running`, `done`, `failed` or
`expired`), attempts (3 at most), deadline and an idempotency key. A second
trigger with the same key (kind, reason and instrument) supersedes the queued
row in place. The desk takes one job at a time. The background worker takes due jobs of its lane as one batch
and marks it `running` first.

| Deadline | Job |
| --- | --- |
| The open | `pre_open` |
| 15 minutes after it fired, and never past the close | Every other desk job |
| `research.request_ttl_ms` after it fired | `request` |
| 12 hours after it fired | Every other research and review job |

A turn is aborted when its job's deadline passes. How each attempt ends:

| Ending | Job |
| --- | --- |
| The turn completed ok | `done` |
| The agent crashed, hung or broke the protocol, or the turn failed otherwise | `queued` again after the agent's restart backoff (at least 2 s), `failed` after the third attempt |
| The deadline passed | `expired` |
| The lane's budget is spent | `failed` |
| A desk job outside the pre-open and trading phases, or on a halted, stopped or closed book | `expired` |
| The provider's quota or rate limit, or the agent restarting | `queued` again without spending the attempt |

The coordinator keeps each attempt's ending, and the triggers it starts,
until `research.sqlite` records them, and tries again on every pass while the
record is busy or failing. A `running` job that no worker holds and no kept
ending names, for example after an error between its claim and its hand-off,
goes back to the queue with reason `lane_job_unheld`; past its deadline it
then expires.

Each `failed` or `expired` job writes `lane_job_lost` to `diagnostics.ndjson`
and queues one `lane_job_lost` alert through `alert_webhook_file`. A stop
leaves running jobs `running`. The next start puts this session's running
jobs back in the queue without spending an attempt, expires every earlier
session's open jobs with an alert, and keeps the once-a-session triggers
and each loss step spent from the session's jobs. A coordinator that exits
stops and joins both workers before its replacement resumes those jobs.
After a request job settles, the coordinator counts the remaining requests
again before starting another job.

The coordinator restarts a worker whose thread died and runs its batch
again. A circuit breaker per model provider, shared by all lanes,
parks a provider after a turn ends on a quota, usage or rate limit (1 minute,
doubling to 30 minutes on each trip in a row). A lane whose model's provider
is parked runs on its `fallback` model, or waits until the breaker resets; a
success closes it. The desk's process runs for the session; the background
process starts on demand and stops after `background_idle_ms`.

The controller only publishes a snapshot of each pass: shared pointers to the
book copy, the universe, the ranking and the scanner copy the last universe
rank took. The coordinator fires triggers, runs the host's sleeve rotation and
falls back to the market regime from that snapshot. Each worker builds its
turn's evidence, brief and menu itself, from the snapshot and a read-only
connection to the book. Only the option chain signals, which read the live
scanner, run on the controller.

### Who enters cash positions

Cash entries belong to the strategies: an accepted schema-v3 library version that
has passed the deterministic `luau_static_check` review gate and runs in the
persistent hardened [action worker](RESEARCH.md#sandbox-and-action-worker), or a configured fallback.
The desk supervises new entries through [the desk mailbox](#the-desk-mailbox).
A stand-down leaves existing lots under protection.

### The desk mailbox

A desk turn never changes the book. Each `strategy_select` of a turn that
completed ok becomes a `pending` row in the `desk_decision` table of
`research.sqlite` ([mailbox.rs](../rust/nivra-engine/src/runtime/agent/mailbox.rs)):
session, sleeve, slot, the job and turn, the trigger, the hash of the strategy
menu the brief offered, the choice and its reason, the sleeve's writer
generation the desk read, and `valid_until_ms`, the job's deadline. The turn
journal records the selection as `pending` with its `decision_id`.

At the top of each controller pass with a decision waiting, and once a
minute for decisions `nivra agent-turn` posted, the controller applies or
refuses each pending row, oldest first. It reads the mailbox through one
connection it keeps for the session, so an empty mailbox costs one read and
no write:

| Refusal | When |
| --- | --- |
| `desk_decision_session_ended` | The decision belongs to an earlier session |
| `desk_decision_out_of_window` | Its `valid_until_ms` passed: a pre-open choice still pending at the open is never applied |
| `desk_decision_book_not_trading` | The book is halted, stopped or closed |
| `desk_decision_risk_latched` | A book or sleeve risk latch blocks the sleeve. A host stand-down or fallback is not refused for a latch |
| The library's own code, such as `strategy_fallback_not_configured` | The choice is no longer on the menu or eligible, or an owner control overrides it |
| `desk_decision_superseded` | The sleeve no longer runs the strategy the decision was made against: another decision for it applied first, or an owner control moved it |
| `swing_plan_frozen` | The swing plan already exists |
| `desk_decision_stale_generation` | The sleeve's executor took a new writer since the desk read it |

An applied decision is written to the book's `desk_applied` table, keyed by
the decision ID, in the transaction that checks the generation in
`sleeve_writer`; then the library records the lane selection. The research
row becomes `applied` or `refused` with its code, and `triggers.ndjson` gets a
`desk_decision` line. A crash between the two writes leaves the row pending;
the next pass finds it in `desk_applied`, records the lane selection if the
library does not hold it yet, and settles the row `applied`. Each decision
records the incumbent it was made against (`incumbent`): the desk's from its
`strategy_select` call, the host's when it posts.

### Who enters option positions

The desk lane also supervises the options sleeve. When `nifty_options` is
enabled and the options executor runs, the desk
brief has `strategies.options`: the running strategy, the configured list, the
lane's standing choice, live outcomes, and the executor's state, chain coverage
and counters. `coverage.spot_bars_from` is the minute its index bars start. A
controller that starts mid-session rebuilds the day's index and cash bars
from the archive (option-poll spots, REST and pushed last-trade prices) at
their original receipt times, so a restart keeps the opening range when the
archive answers. When it cannot, the bars start at the restart and
`spot_bars_from` shows it; `diagnostics.ndjson` records `intraday_restore`.
`strategies.options.eligible` lists the accepted options versions that are
eligible for their slot, newest first, each with its backtest's net P&L,
trades and drawdown on both spreads
([options acceptance](RESEARCH.md#options-acceptance)). A version is eligible
after its clean shadow sessions
([options shadow sessions](RESEARCH.md#options-shadow-sessions)).
`strategy_select` with `sleeve: "options"` takes an eligible id (or a unique
prefix of eight or more characters), a configured strategy as
`fallback:<name>`, or `null` to stand the sleeve down. The options executor
runs a chosen accepted version until an owner disables it or its review goes
stale; it then runs the first configured strategy and reports why. Without an
options executor it fails with `agent_strategy_select_options_disabled`.

Each turn chooses for the requested sleeve and slot.

The choice, a stand-down included, stays in force across sessions until the
lane makes another one or the planner policy changes. With no choice in force,
the first strategy in the list that passes the static check runs.

## Tools

Rust publishes a JSON schema per tool and lane, and only for tools the planner
config enables. A call to a tool outside the lane fails with
`agent_tool_not_in_lane`.

| Tool | Lanes | Purpose |
| --- | --- | --- |
| `evidence`, `snapshot`, `prospects`, `rank`, `features`, `portfolio`, `session` | All | Frozen evidence, fresh quotes, scanner rows, ranking, features, cash and holdings, clock and trigger |
| `intraday` | All | Minute bars from the scanner store; only with `planner.decision_evidence` |
| `decisions` | All | This session's recorded decisions: strategy choices, any saved plan attempts, each one's fills and net result after costs, and what each strategy that ran did |
| `analysis`, `research_status`, `research_result` | All | Queue and read registered analysis tasks and research answers |
| `list`, `read` | Desk, review | Read the workspace. Desk reads the research workspace (strategy documents, references and notes) |
| `strategy_select` | Desk | Choose an eligible version or configured `fallback:<name>` for the requested sleeve and slot in `desk_menu`. Supply a reason. Choose the incumbent to keep it or `null` to stand down. The controller applies valid decisions from successful turns subject to owner controls and risk latches. Manual inspection turns cannot select a strategy. |
| `research` | Desk | Queue a research request with up to eight `refs` |
| `bash`, `read`, `write`, `edit`, `grep`, `find`, `ls` | Research | pi's own coding tools in the research workspace. They are not bridged: see [research coding tools](#research-coding-tools) |
| `backtest`, `backtest_status`, `backtest_result` | Desk, research | Strategy backtests: a quote-tape replay queues behind the running replay and answers with a task ID, and an `archive_bars` run queues in the research queue; read the result when the job finishes |
| `backtest_cancel` | Research | Cancel a queued backtest |
| `research_history` | Desk, research | Read the persistent research record; only with `planner.autoresearch.enabled` |
| `idea_record`, `finding_record` | Research | Record an idea or a finding; only with `planner.autoresearch.enabled` |
| `quotes`, `research_cancel` | Research | Archived quote receipts, cancel a request |
| `search`, `fetch`, `news` | Desk, research | Opt-in web tools under `planner.web_tools`; each call is logged in `model/web-tools.ndjson` |

An autonomous research-loop turn publishes only the bridged tools of its step
(see [the research loop](RESEARCH.md#the-autonomous-research-loop)), beside the
coding tools when it runs on the research lane. Its `backtest`
takes an idea id, a workspace script, params and a stage; the host freezes
everything else. A skill review turn on the review lane gets `skill_verdict`.

Per-tool row limits live under `planner.tools`. Research results are advisory
and never place, size or promote a trade.

### Research coding tools

Every research turn carries `native_tools.cwd`, the research workspace, which
Rust creates before the turn. The agent then starts the pi session in that
directory and enables pi's `read`, `bash`, `edit`, `write`, `grep`, `find` and
`ls` beside the bridged tools. The lane can run Python, use the internet,
clone repositories and install packages. The switch is the planner's
`workspace.enabled`; without a workspace the research lane has only bridged
tools. There is no other setting.

- **Other lanes stay bridge-only.** Rust sends `native_tools` only for
  `research`, and the agent refuses it on any other lane with
  `protocol_native_tools_refused`. It also refuses a bridged tool that repeats
  a native name (`protocol_tool_duplicate`).
- **Strategies stay locked.** The compile check, the model review and the
  no-network [sandbox and action worker](RESEARCH.md#sandbox-and-action-worker)
  apply to every script that `backtest` or the paper controller runs. Packages
  installed in the workspace do not exist there.
- **Learned skills stay reviewed.** The shell can write `skills/`, so Rust
  resets it to the approved revisions before each research and desk turn that
  has a research record. If it cannot, the turn runs on the shipped skills and
  logs `agent_workspace_skills_unavailable`.
- **Journal.** Each native call is in the turn's `tool_calls` with
  `"native": true`; a failed one has the error `native_tool_failed`. Arguments
  are in the turn's `events.ndjson` and outputs in the pi session file.
- **Limits.** `max_tool_calls` counts bridged calls only. The turn's
  `turn_timeout_ms`, `daily_calls` and `daily_cost_usd` bound native work, and
  an abort kills the running command and its process group. Commands share the
  service unit's memory and task limits with the controller.

The shell is not a security boundary. Commands run as the service user. They
get a clean environment with `HOME` set to the workspace, so `pass_env` values
and pi's home directory are not handed to them, but the user's files remain
readable: the broker token file, `agent_dir/auth.json`, the paper book and the
strategy library. The lane prompt tells the model to leave them alone. Nothing
else does. The lane also reads untrusted web pages, so treat a credential this
user can read as exposed to the research model.

### Web fetch targets

The web tools read untrusted public pages, so `fetch` admits only an absolute
public HTTPS URL with no credentials, no fragment and the default port. It
resolves the host, refuses the target when **any** resolved address is
loopback, link-local, private, unique-local, carrier-grade NAT, multicast,
unspecified or an instance-metadata endpoint (`169.254.169.254`,
`169.254.170.2`, `100.100.100.200`, `192.0.0.192`, `168.63.129.16`,
`fd00:ec2::254`), and then connects to exactly the addresses it checked, so a
host name cannot re-resolve to a private address between the check and the
connect. `search` and `news` use the same checks for their configured
endpoints.

A redirect is followed one hop at a time, at most four hops, and every hop is
checked the same way before the next request. A redirect's fragment is dropped
before its target is checked, because it is never sent to the server. The byte
and time caps and the redaction of fetched text apply after the last hop. A
refusal is a snake_case code that names the reason and never repeats the URL
or its query string:
`web_fetch_scheme_unsupported`, `web_fetch_credentials_refused`,
`web_fetch_fragment_refused`, `web_fetch_host_invalid`,
`web_fetch_port_refused`, `web_fetch_private_address`,
`web_fetch_metadata_address`, `web_fetch_dns_failed`,
`web_fetch_redirect_refused` or `web_fetch_redirect_count_exceeded`.

### Skills

The agent loads pi `SKILL.md` procedures from two locations: committed defaults
under `agent/skills/` and the workspace `skills/` directory Rust names in each
turn's `session.skills_dir`. Research and desk read the persistent research
workspace (`<sessions_root>/research/workspace/skills/`); review reads its
book's workspace (`<book>/workspace/skills/`). Shipped skills win a name
collision. Each skill uses YAML frontmatter with a lowercase-hyphen `name` and
a non-empty `description`.

- Every lane has a `read` tool, so each receives `<available_skills>` in its
  system prompt and loads matching skills with `read` when needed. Default skills cover `autoresearch`, `strategy-abi`,
  `backtest-methodology`, `regime-check`, `strategy-library` and
  `strategy-review`.
- Rust resolves every bridged `read`. It takes a workspace-relative path or
  an absolute path that canonicalizes strictly inside the lane's workspace or
  the shipped skills beside the agent entry (`agent/skills` for
  `agent/dist/src/main.js`), so a skill's `<location>` reads as listed. A miss
  returns `error`, `readable_roots` and `nearest` (the closest existing
  directory and its entries) instead of a bare code. (The research lane reads
  with pi's own native `read`.)
- The research lane drafts learned procedures at
  `skills-proposed/<name>/SKILL.md`. A draft never reaches discovery on its
  own: a review-lane turn approves or rejects it and Rust writes approved
  revisions into `skills/`. The agent reloads skills at the start of each
  turn.
- Invalid or colliding skill files emit `skill_diagnostic` turn events and
  stderr warnings and never abort or block a turn.

### Research requests

Requests sit in the `lane_messages` and `lane_message_events` tables of
`<sessions_root>/research/research.sqlite`, scoped by session. At most
`max_open_requests` (4)
are open, and each expires after `request_ttl_ms` (2 hours). One research pass
answers up to four requests, one turn each. A finished answer goes into the
next desk brief. A crash or shutdown puts the request back in the queue with
reason `interrupted`. The third interruption across jobs and restarts fails
the request with `attempts_exhausted`. Other failed turns end their requests
immediately. Requests can still expire before their next turn. The queue
event records the turn ID, and the session's `diagnostics.ndjson` gets a
`research_request_failed` line with the turn ID, request ID, error and queue
outcome. If publishing an answer fails, the turn reports
`agent_research_answer_failed` and the artifact stays for audit.

The review lane runs once per session, after the seal. Its job claims
`model/agent/review-claimed.json` the same way, so a review cut off by a crash,
a timeout or a provider error runs again on the job's next attempt. Rust saves its redacted
text to `model/agent/memory.json`. The next session's briefs carry it after
Rust checks the previous session's closed paper report.

## Budgets

Each lane has a daily allowance per session date in `model/agent/usage.json`.

- `daily_calls` counts provider calls, not turns. Pi reports one call per model
  response, so every tool round in a turn adds a call.
- `daily_cost_usd` counts the cost pi reports, fallback usage included.
- Rust aborts a running turn with `agent_budget_exhausted` as soon as either
  limit is reached. The lane then runs no more turns that day.
- `max_tool_calls` caps bridged tool calls per turn. Further calls return
  `agent_tool_budget_exhausted`. Research's coding tools do not count.
- A turn cut off by a crash is charged once from its last usage checkpoint.

A spent desk budget fails its jobs with an alert. The host still handles
operational failures and deadlines. The desk budget covers pre-open choices,
options slots and intraday cash loss steps.

## Nightly desk grades

After the seal, the shared nightly scoreboard grades the desk after the cash,
swing and options shadow replays and before research. Grading holds the
research compute lock and checks memory pressure. For each applied desk choice it reads the book
frozen at application and replays the chosen and prior strategy over the same
window. The window ends at the next decision for that sleeve and slot, the
slot's flatten time or session close. Cash uses recorded quotes, options use
recorded chain and held-lot polls, and swing uses the official open and close
with the same holdings, sale credit and shortfall rules. Stand-down leaves
protection in force, including the swing plan to sell held lots at the open.
Both replays start from the same book and pay their own fees, including the
exits a switch causes, so no further switch charge applies. A keep is
recorded with an advantage of zero without a replay. The book is saved for
grading before the controller takes the book's write lock; a save that
fails is logged as `desk_grade_basis_failed` and the grade records
`desk_grade_basis_missing`. Host decisions are not graded.

`research.sqlite` keeps each `desk_grade` by decision ID. Missing evidence
is inconclusive. Keeps are recorded and excluded from the alert calculation.
The verdict covers the latest ten sessions with a comparable changed choice
(a switch or stand-down with a replayed advantage); keep-only sessions do
not use up the window. With fewer than ten such sessions the verdict is
`insufficient_evidence`. A negative total advantage across them is `poor`,
and the first `poor` night of a streak raises `desk_underperformance`
through the owner alert channel; later nights of the same streak are noted
in diagnostics only. It never changes authority. The report is a step of its
own once every desk choice of the session is graded (`desk_report` in the
research loop's report), and `research.sqlite` keeps it in `desk_report`
only after the alert went out: a step cut off after the last grade, or a
failed webhook, reports on the next step instead of losing the alert.

## Compaction

`compact_at_tokens` sets the context size at which pi compacts a lane session,
for the primary and fallback models alike. Pi keeps the most recent fifth of
the threshold, at least 20,000 tokens, and summarizes the rest. Without it, pi
compacts 16,384 tokens short of the model's context window, so a long-context
model pays for a nearly full context on every call.

## Fallback

A turn moves to the fallback model only when the primary fails before any
model output or tool call.

| Primary failure | Fallback |
| --- | --- |
| Quota, usage or rate limit still failing after pi's retries (`quota`) | Yes |
| Authentication or entitlement failure, such as 401 or 403 (`auth`) | Yes |
| Another provider rejection that pi does not retry (`rejected`) | Yes |
| Timeout, 5xx, network error or context overflow | No |
| Abort, shutdown, budget or turn deadline | No |

The agent rewinds the session to before the brief and runs the brief once on
the fallback. If Rust already served a tool call in the turn, it aborts with
`agent_fallback_refused`. The turn journal records `fallback` with `from`,
`to`, `reason` and the bounded error. The fallback is part of the planner
policy, so set it before the session starts.

## Saved plans

No lane submits trade plans. A plan that an older build saved stays in the
book's journal. The controller still checks its portfolio and policy hashes and
its writer generation before any buy, and the first `config-apply` retires it.

## Execution refusals

The execution gate can refuse an action, for example on a stale
quote or an ask above `max_price`. The book stores each refusal in the
`execution_refusal` table, keyed by its source, with the action and the
numbers the check used. The source is `decision` with the decision ID, or
`strategy` with `<strategy_id>@<observation ms>` for an action from the
[strategy executor](RESEARCH.md#in-the-paper-controller). A turn's
`execution.json` carries the same numbers as `facts`.

The next desk brief lists the five latest refusals in
`execution_refusals`, newest first:

```json
{"at_ms":1760600002001,
 "source":{"kind":"decision","id":"owner-decision-1","index":0},
 "action":{"side":"buy","instrument_key":"NSE_EQ|INE000000001","units":2,"max_price":"101"},
 "reason":"stale_quote","reason_text":"the quote was older than the freshness bound",
 "facts":{"quote_age_ms":2001,"receipt_age_ms":2001,"max_age_ms":2000}}
```

`facts` holds only the numbers the failed check compared: quote, receipt or
mark age against `max_age_ms`; `ask` and `price_with_costs` against
`max_price`; `units` against `depth_units`, `affordable_units` (with `cash`)
or `held_units`; the minute against the session window. It never holds a
quote payload, a credential or model text.

An old mark on a held lot never refuses a buy. Only the traded instrument's
own quote must be fresh (`stale_quote`).

## Failures

A provider, schema or timeout failure means no trade for that trigger and
never halts the book. A corrupt `usage.json`, identity mismatch or failed
durable write is an integrity failure. Protection and fills stay deterministic.

## Diagnostics

The secret guard refuses a strategy choice or research request that holds
credential-shaped text, and redacts research answers, review memory and turn
journal lines. Each time it matches, the session's `diagnostics.ndjson` gets a
`secret_guard` line naming the site (`strategy_select`, `research_request`,
`research_answer`, `review_memory` or `turn_journal`), `blocked` or
`redacted`, and the turn ID. Each match records the pattern class, the JSON
field path, the string's length and the match offset in bytes, never the
matched text:

| Class | Matches |
| --- | --- |
| `secret_key_field` | A credential key such as `token` or `api_key`; `field` is the object that held it |
| `bearer_prefix`, `sk_prefix` | `Bearer ` or `sk-` anywhere in a string |
| `oauth_access_word`, `oauth_refresh_word` | `access_token` or `refresh_token` in a string |
| `private_key_block` | A PEM private key header |
| `credential_assignment` | A credential key followed by `=` or `:`; the offset is the separator |

A field path such as `$.question` locates the match. Model keys
that are not short plain identifiers appear as `?`.

## Check an agent

Build and test the agent with the [pi agent gate](../AGENTS.md). Then:

| Command | What it does |
| --- | --- |
| `nivra preflight --config PAPER_CONFIG` | Checks node, entry, modules, prompts and the agent directory, and that pi knows every lane model and fallback, and the autoresearch plan model, and has a credential for each. It does not read credentials. |
| `nivra agent-check --config AGENT_SETTINGS --fixture fixtures/agent-check.json` | Runs a desk turn, its research request and the next desk turn through the real agent against pi's scripted fake provider. Each desk turn selects a strategy on a scratch book, and the research turn writes a file and runs a shell command in a scratch workspace. No network, no stored book. |
| `nivra agent-turn --config PAPER_CONFIG --lane desk --dry` | Prints the brief and published tools. Starts no agent. |
| `nivra agent-turn --config PAPER_CONFIG --lane research --research-question 'QUESTION'` | Runs one real research turn on that question against the current book. Needs the controller stopped. Uses the lane budget. |
| `nivra probe --config PAPER_CONFIG` | Checks the broker read path. |

See [STRATEGY](STRATEGY.md) and [RESEARCH](RESEARCH.md) for how a strategy a
research turn wrote becomes a library version.

## Files in the book's `model/agent/` directory

| File | Contents |
| --- | --- |
| `triggers.ndjson` | Strategy rotations, selection records, applied and refused desk decisions, and option chain failures. Lane jobs live in `research.sqlite` |
| `turns/<turn-id>/` | The turn's archived tool calls and events |
| `usage.json` | Daily spend per lane |
| `memory.json` | The review text |
