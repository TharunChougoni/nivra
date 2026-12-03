# Model lanes

Nivra runs models through pi in five lanes. Each lane has its own pi session
directory (`model/agent/pi/<lane>/`), its own prompt (`agent/prompts/<lane>.md`)
and its own model and budget under `agent.lanes.<lane>`. Pi owns providers,
conversation sessions, tool calls, compaction and usage reports. Rust owns
everything else: it chooses when a turn runs, builds the brief, publishes and
executes the tools, enforces budgets and validates plans. Paper only. No lane
can place an order or read a broker credential.

With `strategy_execution` enabled, code executes cash entries from the running
strategy and the equity lane chooses and supervises that strategy. The fno
lane trades Nifty options. The gate screens F&O signals for the fno lane
([DIRECTION](DIRECTION.md)).

| Lane | Owns | Ends each turn with |
| --- | --- | --- |
| `equity` | Cash strategy supervision: the pre-open choice, the open and pre-close reviews, `regime_changed`, `strategy_health`, `quiet` | `strategy_select` (never null while fallbacks are configured) |
| `fno` | Gated `fo_signal`, option fills, option position risk | `plan` (Nifty options only) |
| `gate` | Optional. Screens `fo_signal` batches for `fno` | `verdict`: escalate with ranked F&O prospects, or drop |
| `research` | Requests, `strategy_search`, after-close, agenda, drift and the research loop | A short report and workspace files |
| `review` | Once, after the session seal | Memory carried into the next session |

### Playbooks

Every trigger kind has a playbook: the lane that answers it, the goal, what to
check, which tools to use and the call that ends the turn with its allowed
values. The registry is
[playbooks.rs](../rust/nivra-cli/src/runtime/agent/playbooks.rs) and the text
is `agent/prompts/tasks/<kind>.md` (the gate screens under `tasks/gate.md`).
The brief's `playbooks` list carries the playbook of each trigger kind in the
turn, once each. The brief carries the trigger facts and ids; the model reads
the rest with its tools. The lane prompts hold identity and rules only.

Each lane's brief carries its own facts. Equity briefs carry `strategies`,
`strategy_health` and `execution_refusals`. Fno and gate briefs carry `fo`,
the near-the-money option chain, and fno briefs the gate's
`gate_prospects` and undelivered `research_updates`. Research briefs carry
`research`, the research loop's state and budget.

The `decisions` tool reads the book's own decision journal for the session:
the strategy choices the equity lane recorded, the fno lane's plan attempts,
and each record's fills and net result after fees. Equity briefs carry the
same per-strategy results as `strategies.session_results`.

## Configure the lanes

The lanes live in the planner's `agent` block. The paper controller needs
`"mode": "paper"` and an `fno` lane. A `gate` lane needs an `fno` lane. Without
an `equity` lane, strategy supervision turns are skipped with
`agent_lane_not_configured` and the executor runs the library's choice alone.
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
([triggers.rs](../rust/nivra-cli/src/runtime/agent/triggers.rs)) reads one
observation per scan cycle. Each trigger fires once. Triggers that arrive while
a turn runs merge into the next batch for their lane. The worker runs one turn
at a time: fno first, then equity, research and review. A waiting fno or
equity trigger aborts a running research or review turn with
`agent_preempted`.

| Trigger | Lane | Fires when |
| --- | --- | --- |
| `position_risk` | Fno | A held Nifty option comes within `fno.proximity_bps` (50) of its stop or target, falls `fno.adverse_move_bps` (150) since the last fno turn, or ranks below `fno.exit_score` (off by default) |
| `fill` | Fno | New Nifty option fills appear |
| `fo_signal` | Fno, screened by the gate | The Nifty option chain moves: `spot_move`, `premium_move` or `oi_shift` past its threshold while a near-money contract is tradable. See [F&O triggers](#fo-triggers) |
| `pre_open` | Equity | Once per session at `equity.pre_open_minute` (09:00 IST) before the open, with `strategy_execution` enabled, once history, universe and book are ready. Equity chooses today's strategy with `strategy_select` |
| `strategy_health` | Equity | A running strategy is idle with fresh prospects, losing, behind replay, or often failing or refused. Also fires when the executor is blocked or on fallback with an eligible version available |
| `schedule` | Equity | With `strategy_execution` enabled: within 30 minutes of the open, at `equity.pre_close_minute` (15:00), on `regime_changed` (`equity.regime_cooldown_ms`, 5 min), and `strategy_search_done` after research finishes a strategy search |
| `quiet` | Equity | No fill for `equity.quiet_ms` (30 min) during the session, with strategy execution on and equity budget left |
| `request` | Research | A lane queued a research request |
| `after_close` | Research | Once per session, after the seal, when the review turn has finished, failed or been skipped |
| `strategy_search` | Research | Once per session, with the `pre_open` turn or the open, when no accepted strategy runs and research budget is left. It runs on research after equity's choice; the task carries the `recent_archive` window and research replays one shipped reference over the window and registers it when it passes (skill `strategy-library`). A window's held-out dates grade one strategy, so a replay spends them and the next attempt needs a later window. When it finishes, equity gets a `strategy_search_done` turn |
| `agenda` | Research | The review finished and left text |
| `seal` | Review | The session is reported and sealed |

### Strategy health

Health triggers run during the session when strategy execution is enabled and
the equity lane has budget. Each reason has its own cooldown. Reasons in
one scan share an equity turn.

- `idle` means no fill or exit revision for 15 minutes of fresh prospects.
  The clock starts with the first fresh prospect and resets after a fill, an
  exit revision, or a gap of over a minute between prospect observations.
  The latest prospect must still have executable depth within two seconds.
- `losing` means the strategy lost at least 100 basis points of cash sleeve
  capital, or the sleeve fell at least 150 basis points from its observed
  session peak. The peak adjusts for cash allocations and starts when the
  controller observes the sleeve during the session.
- `below_expectation` means strategy P&L trails replay by 75 basis points.
  Rust divides replay return by the number of tape dates and scales it by
  the fraction of the session elapsed since the strategy was activated.
- `failing` means at least half the last 20 completed calls failed, with at
  least five completed calls. `refusals` means at least half the actions in
  those calls were refused, with at least five actions evaluated.
- `fallback_while_eligible` means a reviewed version meets current build
  requirements while the executor is on fallback or blocked. A deliberate
  lane stand-down does not trigger this reason.

The equity brief's `strategy_health` block reports the active basis,
applied actions since activation, refusal counts by code, idle minutes, and
cash sleeve drawdown. It names one eligible strategy when available. Session P&L includes fees and marks for cash lots the
strategy opened today. Sell proceeds follow the opening lot, including when
protection sells the position. P&L and replay comparison are unavailable
until the strategy opens a lot. The call and idle windows reset on switch or
restart. Tune thresholds in the [planner configuration](../packaging/rust/CONFIGURATION.md#strategy-execution-settings).

`strategies.session_results` lists every strategy that ran this session, with
the evaluations and action outcomes the executor journaled, its fills, its
`net_pnl_after_costs` and whether it `lost_this_session`. Net P&L is marked
after fees and slippage and FIFO attributed to the decision that opened each
entry, so a protection or manual exit counts against the strategy that
entered. The list is built from the book's `strategy_actions` journal, the
library's `controls.json` choices and the book's fills, so a switch of
strategy, a disabled library entry or a restart does not erase the day's
rotation evidence. The call and idle windows above still reset on switch.

### Rotation runs in code

A strategy that ran and lost this session rotates without waiting for a model.
When `losing` fires and the brief's own `session_results` say the running
strategy opened inventory and lost it, the host records the rotation itself,
before that scan's lane turn: the first alternative that has not lost this
session (a runnable accepted version first, then the configured fallbacks in
order), else the alternative with the smallest session loss. Equal losses keep
the running strategy, so the book never flips between equals. The control log
entry carries no turn ID and its reason names both after-cost results, and
`triggers.ndjson` gets a `rotation` line with `from` and `to`.

The health rule spends no model budget, so it keeps evaluating after the
equity lane's daily calls or cost are spent: a spent budget suppresses the
turn, never the trigger or the rotation. The thresholds live in the agent
settings, so the rotation runs wherever the health trigger does; a book with
no `agent` block has no health evaluation and keeps the library's choice.

Once the equity lane submits a diagnostic comparison, the host and the lane
use the latest batch to judge a switch for that session. Both keep the running
strategy while a comparison is pending or when the batch is refused, abandoned,
stale, frozen for a different incumbent or policy, or inconclusive. For host
loss rotation, the next `losing` trigger checks the evidence again. The host
records the reason once per state in
`<sessions_root>/strategy-rotation/<session>.json`. A host loss rotation that
holds the incumbent also records `rotation_held` in `triggers.ndjson`.
A complete batch can name a challenger only when every leg produced comparable
evidence. Owner pins and disables remain authoritative.

Every rotation decision also writes one per-sleeve selection record to
`<sessions_root>/strategy-rotation/selection/cash.json` and a `selection` line
to `triggers.ndjson`. It carries the decision cutoff, the incumbent and whether
it was still eligible, the challenger the comparable result named, the compared
window and the paired after-cost result on the legs' common dates, the cash
baseline a stand-down keeps, the decision itself (keep, stand down or switch)
with a durable reason, and the next session boundary the sleeve is reviewed at.
The selector only accepts comparison evidence that was available at the cutoff,
keeps the incumbent on a tie or partial evidence, stands the sleeve down when
no eligible incumbent or challenger can take new risk, and never overrides an
owner pin; a rotation the selector refuses clears the session's hold because
the record carries the reason instead. Cash is the only sleeve so far. Before
this selector is promoted over the loss rule, its policy is frozen and compared
walk-forward against today's rotation with a fixed incumbent and cash.

### Compare the cash strategies

`strategy_compare` returns a task ID and plan hash. The host freezes up to four
cash strategies in order. It starts with the running strategy, then adds
configured fallbacks and runnable accepted versions. Each leg starts with the
configured cash sleeve capital and uses the same costs and execution policy.

The batch uses receipts from the current and previous paper sessions committed
by the host cutoff. The journal watermark also excludes receipts inserted
later with an older timestamp. The diagnostic omits prepared daily-volume
baselines from the market archive. Pass `null` for both time bounds to compare
the full available tape. A narrowed window is useful for diagnosis and holds
the incumbent for selection.

Read `strategy_comparison` with the task ID. A finished batch gives the
observed window, after-cost results, leg refusals, and the host's
`retention.reason`. A date reserved by a research campaign or spent by the
strategy library gives `comparison_window_protected`. Research reservations
remain protected when autoresearch is off. Candidate qualification uses
`backtest` and its single-use ledger.

### F&O triggers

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
first value seen, the value the last trigger fired on, or the value at the
last fno turn.

| Reason | Fires when |
| --- | --- |
| `spot_move` | Spot moved `spot_move_bps` (30) and some near-money contract is tradable |
| `premium_move` | A tradable contract's mid premium moved `premium_move_bps` (1,500) |
| `oi_shift` | A tradable contract's open interest changed `oi_shift_pct` (10 %) |

Each instrument and reason then waits `cooldown_ms` (10 min). F&O triggers
fire only in the open phase, and on expiry day not from
`expiry_day_last_minute` (13:30). The thresholds scale by
`1 + threshold_rise × spent` (`threshold_rise` 1), so they double once the
fno lane's budget is spent. Index futures are not in the runtime
universe, so the gate screens options only.

The `after_close` turn (reason `post_close`) does not depend on review text.
When the review leaves an agenda, both triggers run as one turn, and the task
carries the review. The task asks the lane to write or revise strategies from
the day's quote tape and backtest them after costs. Rust creates
`model/agent/research-after-close.json` before the turn starts, so a restart
never runs it twice. A spent research budget skips it with
`agent_budget_exhausted`, like any other turn.

A due fno or gate turn is skipped, never invented, when the book is not
trading, or when there is no ranking, no held position and no fill. A due
equity turn is skipped outside the pre-open and trading phases. Any turn
is skipped when its lane is not configured or its budget is spent. Each
outcome goes to `triggers.ndjson` as `fired`, `dispatched`, `skipped`,
`deferred`, `gated` or `gate_bypassed`.

### Gate routing

With a gate lane, an fno batch made only of `fo_signal` triggers runs on
the gate first. The gate brief carries the chain as `fo` and the thresholds in
force as `budget.fo_bar`. The gate calls `verdict` with `escalate`, a reason
and up to five `prospects`, best first. Each prospect names an `NSE_FO` key,
an idea (`buy_call` or `buy_put`), the evidence and why it qualifies.

The host keeps a prospect only when its key is in the current option universe
and its idea matches the contract, drops duplicates and anything past five,
and takes the strike, expiry and lot size from the universe. The tool result
lists each dropped key with its reason (`prospect_not_in_option_universe`,
`prospect_idea_mismatch`, `prospect_duplicate`, `prospect_limit` or
`prospect_invalid`).

On `true`, the same batch runs next on the fno lane, and its brief lists
the kept prospects as `gate_prospects` next to the same `fo` chain. The
fno lane alone decides whether to buy, how many lots and with which
exits, through the normal `plan` and execution gate. On `false`, the batch
ends. A gate turn that fails or gives no verdict escalates without prospects.
The `gated` line in `triggers.ndjson` records the verdict and its prospects.

Any batch with an option fill or option position risk goes straight to the
fno lane. When the gate budget is spent, F&O batches bypass the gate. When
the fno budget is spent, the gate does not run.

The fno lane and the gate work on Nifty options only. Cash entries
belong to the strategies: an accepted `entry_version: 2` library version that
has passed the AST + `strategy_review` gate and runs in the persistent hardened
Python worker without bubblewrap (an owner override documented in
[research](RESEARCH.md#sandbox-and-action-worker)), or a configured fallback.
The equity lane chooses and supervises them: `pre_open`, `open`,
`regime_changed`, `pre_close`, `strategy_search_done`, `strategy_health` and
`quiet` run on equity, which ends each turn with `strategy_select`. While
`strategy_execution.fallback` lists a fallback, some strategy always runs:
`strategy_select` with `null` is refused with
`agent_strategy_select_fallback_required`, and an earlier stand-down keeps the
first fallback running. A choice takes effect only after the turn that made it
completes ok: a failed, aborted or cut-off turn leaves the running strategy
alone and the turn journal records what it wanted. A switch while a replay or
comparison is queued or running returns `agent_strategy_select_comparison_pending`
with the task IDs. Read those jobs with `backtest_status` or
`strategy_comparison`. Once the diagnostic finishes, the lane can keep the
incumbent or select its named challenger. Other switches return
`agent_strategy_select_comparison_held` with the reason. A cash `buy` in an fno
plan is refused with `agent_fno_options_only`. Sells and `revise_exit` on cash
holdings still pass.

## Tools

Rust publishes a JSON schema per tool and lane, and only for tools the planner
config enables. A call to a tool outside the lane fails with
`agent_tool_not_in_lane`.

| Tool | Lanes | Purpose |
| --- | --- | --- |
| `evidence`, `snapshot`, `prospects`, `rank`, `features`, `portfolio`, `session` | All | Frozen evidence, fresh quotes, scanner rows, ranking, features, cash and holdings, clock and trigger |
| `intraday` | All | Minute bars from the scanner store; only with `planner.decision_evidence` |
| `decisions` | Fno, equity, research, review | This session's recorded decisions: strategy choices, plan attempts, each one's fills and net result after costs, and what each strategy that ran did |
| `analysis`, `research_status`, `research_result` | Fno, equity, research, review | Queue and read registered analysis tasks and research answers |
| `list`, `read` | Fno, equity, research, review | Read the workspace. Equity reads the research workspace (strategy documents, references and notes) |
| `plan` | Fno | Submit the paper plan (cash buys refused with `agent_fno_options_only`) |
| `strategy_select` | Equity | Pick an eligible action strategy from the library or a configured fallback as `fallback:<name>`, with a reason; `null` stands down only when no fallback is configured. Only with `strategy_execution.enabled`. Applies after a successful turn. A switch follows the session's comparison once requested. Owner pins and disables apply, and runnable accepted versions take priority over fallbacks |
| `research` | Fno | Queue a research request with up to eight `refs` |
| `verdict` | Gate | Escalate the F&O batch with up to five ranked prospects, or drop it |
| `write`, `install`, `run` | Research | Write workspace files, install an allowlisted, hash-matched file into `tools/`, run a `scratch/<name>.py` ranker in the no-network sandbox |
| `backtest`, `backtest_status`, `backtest_result` | Equity, research | Strategy backtests: a quote-tape replay queues behind the running replay and answers with a task ID, and an `archive_bars` run queues in the research queue; read the result when the job finishes |
| `backtest_cancel` | Research | Cancel a queued backtest |
| `strategy_compare`, `strategy_comparison` | Equity | Run and read the [cash strategy diagnostic](#compare-the-cash-strategies). Available with `research_tools.candidate_compute.strategy.enabled` |
| `research_history` | Equity, research | Read the persistent research record; only with `planner.autoresearch.enabled` |
| `idea_record`, `finding_record` | Research | Record an idea or a finding; only with `planner.autoresearch.enabled` |
| `quotes`, `research_cancel` | Research | Archived quote receipts, cancel a request |
| `search`, `fetch`, `news` | Fno, equity, research | Opt-in web tools under `planner.web_tools`; each call is logged in `model/web-tools.ndjson` |

An autonomous research-loop turn publishes only the tools of its step (see
[the research loop](RESEARCH.md#the-autonomous-research-loop)). Its `backtest`
takes an idea id, a workspace script, params and a stage; the host freezes
everything else. A skill review turn on the review lane gets `skill_verdict`.

Per-tool row limits live under `planner.tools`. A `plan` action is `buy`,
`sell` or `revise_exit`. A buy's time exit is a future Unix epoch millisecond.
Research results are advisory and never place, size or promote a trade.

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
turn's `session.skills_dir`. Research reads the persistent research workspace
(`<sessions_root>/research/workspace/skills/`); the other lanes read their
book's workspace (`<book>/workspace/skills/`). Shipped skills win a name
collision. Each skill uses YAML frontmatter with a lowercase-hyphen `name` and
a non-empty `description`.

- Lanes that have the `read` tool (`fno`, `equity`, `research`, `review`) receive
  `<available_skills>` in their system prompt and load matching skills with
  `read` when needed. Default skills cover `autoresearch`, `strategy-abi`,
  `backtest-methodology`, `regime-check`, `strategy-library` and
  `strategy-review`.
- The research lane drafts learned procedures at
  `skills-proposed/<name>/SKILL.md`. A draft never reaches discovery on its
  own: a review-lane turn approves or rejects it and Rust writes approved
  revisions into `skills/`. The agent reloads skills at the start of each
  turn.
- Invalid or colliding skill files emit `skill_diagnostic` turn events and
  stderr warnings and never abort or block a turn.

### Research requests

Requests sit in `model/agent/requests.sqlite`. At most `max_open_requests` (4)
are open, and each expires after `request_ttl_ms` (2 hours). One research pass
answers up to four requests, one turn each. A finished answer goes into the
next fno brief. A failed or preempted turn fails its request, which never
runs again. The queue event records the turn ID, and the session's
`diagnostics.ndjson` gets a `research_request_failed` line with the turn ID,
request ID, turn error (`agent_preempted` for a preemption) and the queue
outcome. If publishing an answer fails, the turn reports
`agent_research_answer_failed` and the artifact stays for audit.

The review lane runs once per session, after the seal. Rust saves its redacted
text to `model/agent/memory.json`. The next session's briefs carry it after
Rust checks the previous session's closed paper report.

## Budgets

Each lane has a daily allowance per session date in `model/agent/usage.json`.

- `daily_calls` counts provider calls, not turns. Pi reports one call per model
  response, so every tool round in a turn adds a call.
- `daily_cost_usd` counts the cost pi reports, fallback usage included.
- Rust aborts a running turn with `agent_budget_exhausted` as soon as either
  limit is reached. The lane then runs no more turns that day.
- `max_tool_calls` caps tool calls per turn. Further calls return
  `agent_tool_budget_exhausted`.
- A turn cut off by a crash is charged once from its last usage checkpoint.

A lane budget limits model spend only, never positions, losses or exposure. A
spent equity budget skips its turns, but the deterministic rules keep running:
the strategy health trigger still fires and a strategy that ran and lost this
session still rotates (see [Rotation runs in code](#rotation-runs-in-code)).

The equity budget pays for strategy supervision: the pre-open choice, the open
and pre-close reviews, `regime_changed`, `strategy_health` and `quiet`. The fno
budget pays for Nifty options: gated signals, option fills and option risk.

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
| Abort, preemption, budget or turn deadline | No |

The agent rewinds the session to before the brief and runs the brief once on
the fallback. If Rust already served a tool call in the turn, it aborts with
`agent_fallback_refused`. The turn journal records `fallback` with `from`,
`to`, `reason` and the bounded error. The fallback is part of the planner
policy, so set it before the session starts.

## Plan binding

Before a decision turn, Rust reserves a claim that binds the portfolio hash,
policy hash, input hash, trigger, model and fallback, and a deadline of
`turn_timeout_ms`. When the turn completes, Rust commits the plan only if all
of these still hold, and refuses it otherwise:

| Refusal | Cause |
| --- | --- |
| `agent_paper_decision_expired` | The claim deadline passed |
| `agent_paper_portfolio_changed` | Cash, positions, fills or exit intents changed |
| `agent_paper_policy_changed` | The planner policy on disk changed |
| `agent_paper_turn_binding_invalid` | Turn ID, model, input or policy hash differs |
| `agent_paper_instrument_revision_changed` | The allowlist changed |
| `agent_paper_outside_session` | The book stopped, halted, closed or left the session window |
| `agent_paper_output_secret_refused` | The plan held credential-shaped text (see [Diagnostics](#diagnostics)) |

A committed plan is validated again at execution. A changed portfolio records
`portfolio_changed` and a changed policy records `policy_changed`; neither
fills. Execution uses the original quote receipt and the two-second freshness
gate. An interrupted decision is recorded and never replayed.

### Execution refusals

The execution gate can refuse a validated action, for example on a stale
quote or an ask above `max_price`. The book stores each refusal in the
`execution_refusal` table, keyed by its source, with the action and the
numbers the check used. The source is `decision` with the decision ID, or
`strategy` with `<strategy_id>@<observation ms>` for an action from the
[strategy executor](RESEARCH.md#in-the-paper-controller). A turn's
`execution.json` carries the same numbers as `facts`.

The next equity brief lists the five latest refusals in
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

A `stale_position_mark` refusal names the held instrument in
`stale_instrument_key` and its `sleeve`. Only a stale mark in the order's own
sleeve refuses it; a stale mark in the other sleeve does not (#66).

## Failures

A provider, schema or timeout failure means no trade for that trigger and
never halts the book. A corrupt `usage.json`, identity mismatch or failed
durable write is an integrity failure. Protection and fills stay deterministic.

## Diagnostics

The secret guard refuses a plan or research request that holds
credential-shaped text, and redacts research answers, review memory and turn
journal lines. Each time it matches, the session's `diagnostics.ndjson` gets a
`secret_guard` line naming the site (`decision_plan`, `research_request`,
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

A field path such as `$.actions[0].rationale` locates the match. Model keys
that are not short plain identifiers appear as `?`.

## Check an agent

Build and test the agent with the [pi agent gate](../AGENTS.md). Then:

| Command | What it does |
| --- | --- |
| `nivra preflight --config PAPER_CONFIG` | Checks node, entry, modules, prompts and the agent directory, and that pi knows every lane model and fallback and has a credential for each. It does not read credentials. |
| `nivra agent-check --config AGENT_SETTINGS --fixture fixtures/agent-check.json` | Runs an fno turn, its research request and the next fno turn through the real agent against pi's scripted fake provider. The fixture's sleeves fund a scratch book and its optional `options` catalog lets the plan buy a Nifty option; the report shows the units the host sized for each buy. No network, no stored book. |
| `nivra agent-turn --config PAPER_CONFIG --lane fno --dry` | Prints the brief and published tools. Starts no agent. |
| `nivra agent-turn --config PAPER_CONFIG --lane research --research-question 'QUESTION'` | Runs one real research turn on that question against the current book. Needs the controller stopped. Uses the lane budget. Without `--dry`, an fno turn prints its plan and never executes it. |
| `nivra agent-shadow-report --config PAPER_CONFIG` | Reports trigger coverage and gaps from the journals. |
| `nivra probe --config PAPER_CONFIG` | Checks the broker read path. |

To register a ranker that a research turn wrote, take the source hash from the
sandbox run and use `nivra planner register-ranker` with `--planner`,
`--session`, `--sessions-root`, `--script`, `--expected-sha256` and `--author-model`.
See [STRATEGY](STRATEGY.md) and [RESEARCH](RESEARCH.md).

## Files in the book's `model/agent/` directory

| File | Contents |
| --- | --- |
| `triggers.ndjson` | Fired, dispatched, skipped and gated triggers |
| `turns/<turn-id>/` | The turn's archived tool calls and events |
| `plans.ndjson` | Plan outcomes |
| `usage.json` | Daily spend per lane |
| `requests.sqlite` | The research request queue |
| `memory.json` | The review text |
