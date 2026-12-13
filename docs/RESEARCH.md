# Research

Research writes and tests strategies away from the paper book. Nothing here
places an order or changes a running session.

A strategy is one of two kinds of script:

- A **bar strategy** (`archive_bars_luau_v1`) sets target holdings on archived
  bars. It runs in research only.
- An **action strategy** (`strategy_actions_luau_v1`) returns buys, sells and exit
  revisions. It runs in an after-cost replay, an accepted version is
  registered in the action-strategy library, and when `strategy_execution` is
  enabled the paper controller runs the active version on every scan. See
  [direction](DIRECTION.md).

| Stage | What runs today | Where |
| --- | --- | --- |
| Write | The research lane writes `strategies/<name>/draft.luau` in the workspace | [Workspace](#workspace) |
| Test | The research lane checks a script with `nivra strategy-check` | [Check a strategy](#check-a-strategy) |
| Backtest | An action strategy trades a recorded quote tape, or archived bars, after costs | [Action strategies](#action-strategies) |
| Accept | An accepted replay registers the action strategy with no operator step | [Acceptance and the library](#acceptance-and-the-library) |
| Analyse | Pre-registered analyses run in a contained worker | [Registered research jobs](#registered-research-jobs) |

## Workspace

The planner config's `workspace` block enables two private workspaces. Files
in them are untrusted evidence. They are never prices, quotes, fills or trade
authority. The trading book and its journal are outside both.

The research lane works in one persistent workspace under the sessions root,
`<sessions_root>/research/workspace/`. Everything the models write lands in
this one tree, and each strategy is documented in its own folder independent
of any market session. Only `journal/<date>/` has a date in its path. The host
rewrites `README.md`, a map of the tree, each time it opens the workspace.

| Path | Contents | Written by |
| --- | --- | --- |
| `reference/strategies/` | Shipped strategies, costs and benchmark notes, refreshed on upgrade | host, read-only |
| `strategies/<name>/STRATEGY.md` | Idea, regime fit, params and status: `draft`, `replayed`, `accepted`, `retired` or `fallback` | research |
| `strategies/<name>/draft.luau`, `draft.json` | The working source and params | research |
| `strategies/<name>/versions/<sha8>.luau`, `<sha8>.json` | Each source and params file the host backtested, named by the first 8 hex digits of its SHA-256 | host |
| `strategies/<name>/replays/<id>.json` | Replay reports, and archive bar jobs with their verified result | host |
| `strategies/<name>/live.md` | Live paper outcomes per session | host (not yet written; see below) |
| `experiments/<campaign>/<n>/` | Each overnight loop experiment: `source.luau`, `params.json`, `experiment.json` with its state and verdict | host |
| `ideas/`, `findings/` | Exports of research memory | host (not yet written) |
| `notes/<topic>.md` | Working notes, with the date inside; `notes/imported/<date>/` holds notes copied from old books | research |
| `journal/<date>/` | `review.md` and `after-close.md` for that session | host |
| `skills-proposed/<name>/SKILL.md` | Learned procedures waiting for review | research |
| `skills/` | Reviewed procedures | host |
| `scratch/` | Probes (`scratch/<name>.luau`) | research |
| `tools/` | Virtual environments, packages and clones for exploration | research |

The "written by" column is a convention for the research lane, which has a
shell in this tree. The host restores `README.md`, `reference/` and `skills/`.

The strategy library stays the hash-pinned authority for what may run;
`strategies/<name>/` is its readable mirror and the drafting area. When
`strategy_execution.fallback` names a strategy, the host seeds its folder with
status `fallback`, the shipped source and params under `versions/`, and the
idea and benchmark lines from the shipped `README.md` and `BENCHMARK.md`. It
never overwrites a `STRATEGY.md` that exists.

A `backtest` call takes an optional `strategy` name; the host keeps the
version and the report under `strategies/<strategy>/`, or under the
`task_key` when `strategy` is null. The host opens the strategy folder and
keeps the version when it accepts the call, so `replays/` is empty until a
report lands. The result's `workspace.path` names the report file, or is null
when there is no report, and `workspace.error` names a failed write; the
backtest result itself is unchanged. The overnight loop writes each experiment when it
reserves the trial and again after each step. The review and after-close
turns' text also lands in `journal/<date>/`; the book keeps its own copy.
`live.md` and the `ideas/` and `findings/` exports are reserved and not yet
written.

The review lane keeps the book's own workspace
(`<book>/<root>`, default `workspace`) with `notes/`, `skills/`, `data/`,
`reports/` and `journal/`.

On its first step the research loop copies every dated book's
`workspace/notes/` and `workspace/skills/` once into the research workspace, deduplicated by SHA-256. Book skills become proposed
drafts. Old books are never changed.

The research lane works in its workspace with pi's own coding tools: `bash`,
`read`, `write`, `edit`, `grep`, `find` and `ls`, with the internet and package
installs. See [research coding tools](AGENT.md#research-coding-tools) for the
limits and for what that shell can reach. Desk and review have read-only
bridged `list` and `read` tools in their workspace.

Exploration in the shell is not evidence. A script submitted to `backtest`, and
every strategy the paper controller runs, executes in the locked
[sandbox](#sandbox-and-action-worker) with no network and none of the packages
installed in the workspace.

`max_file_bytes` (default 1 MiB) bounds a file that `list` and `read` serve and
a script the loop submits. `max_write_bytes` (default 65,536) bounds a file the
host writes into a workspace.

## The autonomous research loop

With `planner.autoresearch.enabled`, Rust runs a bounded research loop. Rust
keeps the experiment log and the clock; pi works toward a configured goal each
turn, recording ideas and findings and running frozen backtests inline inside
the turn. A recorded rejection is a good outcome.

The record lives in `<sessions_root>/research/research.sqlite` (WAL, foreign
keys) beside immutable blobs in `research/objects/sha256/<digest>`: campaigns,
ideas, experiments with their attempts, findings, skill revisions, cell
incumbents, leases and IST-day budget reservations. Promotion and shadow
tables exist for the forward stage and stay empty for now. Both bar and
quote-replay backtests run in-process inside the turn under the shared compute
slot (no `research/jobs.sqlite` queue); only strategy Luau code executes in its
isolated `bar-worker` or `strategy-worker` process.

Ideas and findings recorded during the trading day via `idea_record` and
`finding_record` before a campaign exists are kept unattached (`campaign_id`
null for ideas; `experiment_id` and `idea_id` optional for findings) and
returned by `research_history` across sessions and campaigns. When the loop
creates or resumes a campaign, goal turns include unassigned ideas and
unattached findings in their brief; submitting an unassigned idea or recording
a matching mechanism adopts it into the active campaign.

**When it runs.** From the seal until 08:30 IST (`stop_minute`), and all day on
weekends and exchange holidays, one step after another while there is work. On
a session day the first step also waits `delay_after_close_minutes` (five hours
by default) after that session's own close from the calendar, so the overnight
data and the day's books settle first; a half day uses its earlier close, and a
day without a session never waits. The wait needs no state of its own: every
step derives it from the calendar and the clock, so a restart keeps it.
The paper controller steps it on its lane worker after lane turns, and yields
to decision work and memory pressure. When no controller runs,
`nivra-research-loop.timer` starts `nivra research-loop tick` every 30 minutes;
while the controller is up it reports
`{"status":"skipped","reason":"controller_running"}` and exits 0, and before
the night opens it reports
`{"status":"waiting","reason":"waiting_for_close_delay"}` without opening a
book or spawning the agent. Both entry points take the same SQLite lease, and
only the lease's current generation may publish a result.

**One step.** Each step makes one durable transition:

1. A new campaign freezes the archive content, calendar, universe, costs and
   the capital of the sleeve its finalists trade (`sleeves.cash_swing.capital`
   for a daily campaign, `sleeves.cash_intraday.capital` for a minute one)
   once the archive's daily bars cover the last sealed
   session, or else the newest trading session within the last five sessions
   that has full daily-bar coverage (reported as `using_previous_tape` with
   `tape_session`; if none within five sessions qualifies, the loop reports
   `waiting_for_tape`). The window is the most recent
   `campaign.development_months` complete calendar months (11 by default).
   Its last `campaign.selection_months` (3) are scored as three chronological
   folds of whole months, and the months before them are warm-up and training.
   With `campaign.research_history` the campaign reads its daily bars from that
   [research history release](MARKET_DATA.md#research-history-releases) and
   freezes the release's manifest SHA-256; every later job, scoring re-read and
   confirmation reads that same release, never the live archive. A release
   that ends before the window does waits with
   `archive_bars_months_incomplete`, naming the expected and observed months.
   Confirmation waits with `waiting_for_holdout_tape` until the pinned release
   has bars on the confirmation window's last session, so a release that ends
   before then never opens it. The confirmation report records
   `confirmation_mode`: `future_months`, or `selection_window` when
   `autoresearch.paper_holdout` confirms on the already-seen selection months.
   Every
   regular scheduled exchange date in the covered calendar must have bars. A
   verified special session, such as a Union Budget Sunday or Diwali Muhurat,
   is accepted when the archive has it and is not required when a vendor
   omits it. A gap names the missing and extra dates in the wait reason and
   in `SESSIONS_ROOT/research/loop.ndjson`. Full historical membership is
   unavailable. A price series is restated only from the corporate actions an
   operator recorded in the archive; a window that spans an ex-date with no
   recorded action is read as archived. Revised inputs receive a new content
   address, and superseded scores stay searchable as unreproducible. A
   release that changes the bar evaluator does the same: the manifest pins
   the evaluator's digest (the bar ABI, `archive_bars::SIMULATION_VERSION`,
   the experiment protocol and the Luau runtime), the next `bars` submission
   freezes the new digest, and the old evaluator's scores become
   unreproducible instead of blocking the campaign. A release that leaves the
   evaluator alone keeps every score and incumbent.
2. An unfinished experiment (for example one left reserved when compute was
   busy, or interrupted by a process crash) settles or retries in-process
   without spending another trial; a preemption or an infrastructure failure
   starts a new attempt of the same frozen experiment up to `max_attempts`.
3. Proposed skill drafts go to a review-lane turn.
4. Once the campaign reaches `goal.target_incumbents` (when non-zero) or nears
   `trial_cap`, confirmation advances. While holdout confirmation is pending
   (`reserved` or `opened`, for example waiting for `future_months`), `stage: bars`
   is held with `research_finalist_frozen` until the holdout finishes. Once
   confirmation passes (`retired` with verdict `keep`), a daily-bar finalist
   registers directly in `swing-entries/` (no `quote_replay` translation
   required), and an intraday finalist records its quote-replay wait on its own;
   in either case, remaining bar trials below `trial_cap` stay open instead of
   stalling the campaign. Once `trial_cap` is spent, a registered swing or
   translated finalist finishes cleanly (`holdout_passed` or `goal_achieved`),
   while an untranslated intraday finalist may still use its `TRANSLATION_TRIALS`.
5. With `autoresearch.plan`, the night's first turn after those checks is
   one `plan` turn on the configured model, with no fallback and in its own
   pi session under `research/pi/plan/`. It reads the funnel of earlier
   nights, the campaign, its incumbents and the library's runnable versions.
   It writes one idea file per experiment in `ideas/<night>/` of the research
   workspace, with the mechanism, formula definitions, entry and exit rules,
   sizing, costs, a parameter grid, a numeric falsifier and pseudocode. It
   answers with as many experiments as it judges the night can test, sized
   from the window left, the allowance and earlier nights' throughput, each
   with its idea file, a hypothesis, a sleeve and tool and a stop rule. The host saves the answer as
   `plans/<night>.md` in the research workspace, and every goal turn that
   night gets the plan and the list of idea files to read before it codes. The step runs once per night
   whatever happens: a failed or unanswered plan turn is recorded as the
   night's `plan_state` and the goal turns run without a plan. An unanswered
   plan turn starts no model outage backoff for the research model.
6. Otherwise a goal turn runs with the full research toolset (`idea_record`,
   `finding_record`, `backtest`, `minute_backtest`, `option_backtest`,
   `research_history`, `shadow_status`, `goal_status`, `idea_update`) to
   record hypotheses, run frozen backtests inline, and record findings.
   `goal_status` reads where the night stands: each idea file with the status
   the lane reported through `idea_update` (`open`, `promising`, `exhausted`
   or `blocked`), tonight's backtests by kind, the kept incumbents and the stop
   rule. The first goal turn of each research night (from one `stop_minute` to
   the next) gets the full prompt; later turns
   in that night's pi session get the task and plan pointers and read progress
   with these tools. After `goal.max_idle_turns` goal turns in a row (default
   2) run no backtest, the loop stops for the night with `ideas_exhausted`. Every `backtest` scores its verified
   report and commits the verdict before returning it to the turn; the brief's
   slot cycles through mutating an incumbent, revisiting a failure and a new
   family. When the night has a plan, the brief carries it as `night_plan`
   and the turn works through its experiments in order. When
   `autoresearch.goal` is omitted, the loop uses its default continuous
   objective (`target_incumbents: 0`).

**The keep rule.** The test split keeps one book across its three folds. A
fill waits for the next observed open even when that open falls in the next
fold, and pending orders carry across the boundary. Each fold's P&L is the
change in that one book over the fold's own dates, so folding the report does
not restart cash or drop a carried position. Only the training-to-test split
starts a fresh book; the runtime tells the strategy and lists that boundary
in `book_resets`. A bar book marks an open terminal position at the last
observed close and keeps the count in its report; there is no executable exit
to charge at that close. A quote replay must still end flat. Net P&L must be
positive across the three folds. The candidate must beat cash and each
available required comparator on at least two folds, with a positive median
paired after-cost difference and drawdown inside the configured limit. Ties
keep the incumbent. Each report includes daily equity, turnover, costs, worst
paired date, and a stress run with up to 10 additional bps of slippage. For
longer samples it also shows a weekly-block resampling interval. The daily
Deflated Sharpe estimate uses the raw trial count and reports when its
sample or comparability requirements are unmet.

Declare `required_warmup_sessions` and `label_horizon_sessions` in the
parameter object when the strategy requires them. The embargo withholds the
configured number of exchange sessions of strategy inputs before each fold.
The same compute lock covers both research lanes and quote replay.

**Confirmation.** The loop reserves the last trial for quote replay when
possible. It freezes at most one discovery finalist and its comparator, then
waits for the first two full months after the freeze month (or confirms
immediately on the already-seen selection months under
`paper_holdout: selection_window`). Only the host can open this window, once.
Future confirmation windows (`holdout_from > development_to`) stay sealed in
`holdout_overlaps` and `holdout_windows` across campaigns; `selection_window`
confirmations re-check already-seen dates and never seal development bars.
The report records an aggregate verdict and evidence digest. An interrupted
read retires a `future_months` confirmation as inconclusive; a
`selection_window` confirmation on a pinned `research_history` release reruns
cleanly on restart. A confirmed daily-bar finalist registers directly into the
`cash_swing` library (`swing-entries/`); a confirmed intraday finalist still
requires separate action evidence on unseen quote tape, tracked without
freezing remaining bar trials.

**Counting.** The experiment key hashes the protocol, evaluator, stage, ABI,
exact source, canonical params, frozen manifest and bar evaluator digest. A duplicate
submission returns the earlier record and spends nothing. Every reserved
experiment counts as a trial against the campaign's `trial_cap` (60), failed
and abandoned ones included, and the count never resets when a book rolls
over. Each turn reserves its worst case (`turn.calls`, `turn.usd`) against the
IST day's ceilings before the provider is asked and settles to the reported
usage once. A turn that fails keeps its worst case. On the book's own day the
research lane's daily limits also cap each turn.

**Registration.** A quote draft freezes the exact action source and
parameters before its first eligible tape session. The host uses at least
three unseen completed exchange sessions and pins the receipt high-water
mark. The candidate and its action comparator share the same tape, sizing,
costs and capital. A bar translation is a separate action experiment with its own source identity
and gets up to 3 translation trials past the campaign's `trial_cap` once the
holdout passes. For minute-bar parents, the adapter checks close-price feature
and buy/sell decision parity on common completed minute bars and tape
observations; daily-bar finalists skip minute parity and are judged by the quote
replay alone. When a hill-climbed parent has no frozen quote-replay version yet,
the translation is compared against cash.

Passing quote coverage, paired after-cost P&L, existing acceptance thresholds
and exact-source review permits direct paper registration. The desk lane
still chooses which registered version runs.

**Forward test.** Before the configured session open, the controller can
start one reviewed candidate beside the strategy chosen for the paper book.
It takes the newest eligible library entry that differs from that choice and
has no previous forward window. Keep an existing strategy selected when you
want a newly registered version to run in shadow first. The controller admits
the candidate in the last 30 seconds before the configured open. It pins the
candidate source, params, execution versions, prospect cutoff, fees, and
cash sleeve policy before the first scan. `forward_sessions_paper` sets the
number of exchange sessions. The default is one.

The shadow gets the controller's frozen prospects and original quote receipts.
It uses an independent virtual book funded by the configured cash sleeve and
its own quote depth. Its worker runs at lower priority. Busy workers skip
scans. A restart during a session, a disabled candidate, or a receipt gap
leaves an inconclusive result. The research store retains each session's
virtual book, action counts, recent action details, coverage, latency, and
failures.

Use `shadow_status` with a candidate's strategy ID, or pass null to see the
current or latest window. During the window the tool shows coverage and
failures. After the window, the decision brief and dashboard can show the
paper and shadow results side by side. A comparable result requires at least
95% coverage, matched scans, equal cash capital, and both books flat in the
one-session window. The desk lane uses the report as evidence and
selects with `strategy_select`. `forward_sessions_live` documents a separate
live policy. Nivra trades on paper.

**Cost.** The owner measured about USD 0.08 for a six-call research turn on
the paper host, so the default day of 60 turns and 200 calls stays inside
USD 8. Each turn still reserves its configured worst case first.

**Model outage.** A turn that ends in error before the model uses a tool, for
example on exhausted quota or a refused key, does not count against
`day.turns`. Its calls and cost still count. The loop waits 10 minutes, then
doubles the wait after each further failure up to two hours, and reports
`research_model_unavailable`. The wait survives a restart. The experiment or
skill draft that the turn was for stays queued.

Inspect the loop with `nivra research-loop --config PAPER_CONFIG status`, or in
`/api/v1/summary` under `research_loop`. Both show only the latest step and its
reason detail, when the loop next works (`next_work_ms`) and the configured
`close_delay_minutes`; the API also carries the durable `stall` wait and
`promotion_blocker`: where the campaign's bar incumbents wait on their way to
paper (`qualification` before a finalist is confirmed or after it is rejected,
`holdout` while its confirmation window runs, `quote_replay` once confirmed
until a quote-replay translation is kept — unless a confirmed daily swing
finalist is already registered in `swing-entries/`, `null` otherwise). Each
change of state or reason is also appended to
`SESSIONS_ROOT/research/loop.ndjson`, so you can read why the loop waited or
failed overnight.

**The night's funnel.** `research_funnel` in `research.sqlite` keeps one row
per research night, named by the sealed session that opened it, so a weekend
folds into Friday's night: goal turns, backtests by kind (`bars`,
`quote_replay`, `minute`, `option`), verdicts (scored experiments and graded
option backtests), registrations (new options and swing library versions),
runnable library versions per sleeve after the last step that did work, the
plan step's outcome and the first blocking reason. A blocking reason is the
first refused backtest (for example `research_finalist_frozen` or
`waiting_for_unseen_quote_tape`) or the first wait the schedule does not
explain (for example `waiting_for_tape`, `trial_allowance_spent`,
`swing_registration_failed` or `research_model_unavailable`). Only turns of the
loop count; a research request during the day counts toward no night.
`nivra research-loop status` and the dashboard show tonight's row and the six
nights before it as `funnel`.

**No-progress notice.** Once a night has ended, a night whose goal turns ran
no backtest of any kind and registered nothing sends one
`research_night_idle` alert through `alert_webhook_file`. Ideas and findings
are not progress: a turn can record findings about the research record all
night.

**Stall notice.** An enabled loop that waits through two eligible nights
without advancing sends one `research_loop_stall` alert through the same
`alert_webhook_file` receiver as every other event. The step that runs the loop
sends it, so it arrives whichever entry point runs: the paper controller or the
off-hours timer. It names the first night of the wait, the reason and the
reason's detail, such as the missing and extra calendar days. An eligible night
is one post-seal working window, from a session's close to the next pre-open,
so a weekend is one night. A disabled loop is never reported, and neither is a
wait the schedule or the owner explains: after 08:30, the hours between a close
and `delay_after_close_minutes`, a lease the other entry point holds, a
preempted step, the day ceilings in `autoresearch.day`, a spent trial allowance
or a completed holdout. A step that advances ends the wait and
starts a fresh count, and a night the loop was not observed in is not counted.
The alert store remembers the incident, so a later tick, a restarted controller
or the other entry point does not repeat it. A failed enqueue is retried on the
next step; the loop keeps running while alert persistence is unavailable. The
due notice is kept in the loop state as `stall_pending` until the alert store
takes it, so a step that advances before a retry succeeds cannot drop it. The
off-hours timer has no sender of its own, so each of its passes makes one
bounded delivery attempt for whatever the outbox holds, and a receiver that
refused an earlier attempt is tried again on the next pass.

Back up the record with
`nivra research-loop --config PAPER_CONFIG backup --to NEW_DIR`; it takes a
consistent SQLite copy, copies every referenced object and verifies them.
`verify --root DIR` checks a backup or the live research root.

### Backtest an option strategy on minute history

`nivra option-backtest` runs a `strategy_actions_luau_v1` options strategy,
unchanged, over the option minute bars of a
[research history release](MARKET_DATA.md#research-history-releases). It
reads the archive database named in the paper config and writes one new
report file. It never opens a paper book and never trades.

```sh
nivra option-backtest --config PAPER_CONFIG \
  --strategy strategies/nifty_option_orb_vwap.luau \
  --release nifty_options_minute [--release-sha256 MANIFEST_SHA256] \
  [--from 2024-01-01] [--to 2024-12-31] \
  [--spread-bps 10 | --spread-paise 5 | --spread-model SPREAD_MODEL.json] \
  [--capital RUPEES] \
  --output REPORT.json
```

`--params` defaults to the `.params.json` file beside the source. A params
file that names a sleeve other than `options` is refused.

The run uses the options sleeve of the config: its capital, its sizing
policy and the `paper_costs_by_segment.NSE_FO` cost stack. `--capital`
replaces the capital, and the report then says `capital_override: true`.

Each usable session runs its nearest usable expiry with the lot size that
the release recorded for that session and expiry. At the last millisecond
of each index minute, the strategy sees the same observation as a paper
options call at that instant:

- `options.spot_paise` is the minute's index close. `options.spot_bars`
  holds the session's index minutes so far, and the last one is that
  minute, still forming as it is live. `options.open_minute` is the
  configured session start.
- `options.rows` holds the contracts within three strikes of the money
  that have a bar in that minute. A quote is the bar close with the spread
  on each side. Displayed depth is the bar's volume, and `open_interest` is
  the bar's open interest when the release has it.
- `affordable_lots`, `lot_cash_paise` and `round_trip_cost_bps` use the
  sleeve's cash and cost stack, as the paper chain does.
- `book`, `positions`, `entries_today` and `last_exit_at_ms` come from the
  backtest's own book. Nothing is held overnight.

The fill model:

| Event | Fill |
| --- | --- |
| Buy | The contract's next bar open plus the spread. A buy whose fill is above its `max_price_paise` is refused and counted in `price_limit_rejections`. |
| Strategy sell | The contract's next bar open minus the spread |
| Time exit | The first bar open at or after the exit time, minus the spread |
| Stop or target | The trigger price, or the open when the bar gapped through it, minus the spread. A bar that touches both exits at the stop and counts in `ambiguous_bars`. |
| Session end | The last close minus the spread |

Fills round outward to the five-paise tick. Fees are the cost stack's
charges. Its `slippage_bps` is not applied to fills, because the spread is
the fill cost. The whole run is repeated with the spread doubled. The two
spreads run side by side, each on its own thread with its own strategy
instance, and the next session is read from the database while they run.

Pass `--spread-model SPREAD_MODEL.json` (generated by
[`nivra archive measure-spreads`](MARKET_DATA.md#measure-recorded-spreads))
instead of `--spread-bps` or `--spread-paise` to replace the flat offset with
the recorded median half-spread for each contract's premium band, strike
offset from ATM and days to expiry, evaluated at `1x` (normal) and `2x`
(double). When a spread model is used, `fill_model.spread_source` is
`recorded_spread_model`, each spread run records `spread_scale` (`normal` or
`double`), and the report carries `spread_model_version`,
`spread_model_sessions` and `spread_model_caveat`. Without `--spread-model`,
those fields are omitted and the flat spread applies unchanged.

Each call's actions pass the paper planner's checks first
(`ActionBook::check`), as a live call's do, so buys are sized in whole lots
with the sleeve's sizing policy, as the paper book sizes them. The backtest
keeps no daily loss latch, so no loss room caps a buy. A refusal only a wrong
script causes, such as a buy that names `units` or a price off the tick,
counts in `strategy_failures` and fails
[acceptance](#options-acceptance). A buy that the sleeve cannot pay for or
risk counts in `affordability_rejections`, and `entry_rejections` lists every
other refusal by code. A strategy sell may sell part of a lot. `unaffordable_observations` counts the calls where no row had one
affordable lot. Read these counts before reading zero trades as no signal.

The report says `research_only: true`. It names the release and its
manifest SHA-256, the strategy's source and params SHA-256, the session
counts (usable, run, skipped with reasons, and farther expiries not run),
the fill model, and for both spreads the trades, exits by reason, fees, net
P&L, return, maximum drawdown and the trade log. Each spread also has:

- `yearly`: one row per calendar year of the sessions run, with `sessions`,
  `trades`, `wins`, `losses`, `net_pnl` and `max_drawdown_bps`. A year's
  drawdown is measured from the highest equity reached inside that year,
  starting with the equity the year opened on.
- `worst_drawdown`: the `peak_session` that set the equity peak, the
  `trough_session` of the deepest fall below it, and its `drawdown_bps`
  (equal to `max_drawdown_bps`). It is null when equity never fell.

Standard output carries the same report without the trade logs.

#### Options acceptance

The research lane's `option_backtest` tool runs the same backtest over the
whole release at the host's spread (10 bps half-spread for `normal_spread`,
20 bps for `double_spread`); the lane cannot narrow the window or choose the
spread. It returns `acceptance: { passed, reasons }`. A strategy passes when the run
covers at least 200 sessions and, on both `normal_spread` and
`double_spread`, net P&L is above zero, it made at least 20 trades, no
strategy call failed and `max_drawdown_bps` is at most 3000. Each failed
rule is one reason, such as `double_spread_trades_below_20: 12`.

A pass on `nifty_options_minute` (2021–2026) reruns the same source, params
and slot out of sample on `nifty_options_minute_2017` (2017–2020) and returns
that run as `oos_2017`. Only a strategy that passes on both releases is
registered; a run on `nifty_options_minute_2017` alone is research only. An
options pass is not a held-out confirmation, so the night's funnel counts it
as a registration, not under `passed_holdout`.

A strategy that passes on both releases is registered in the strategy library under
`options-entries/<slot>-<strategy_id>.json`, with its source, its full report
and its static review, and the tool returns `library: { status, strategy_id }`.
It is now a candidate for its slot, in shadow. See
[who enters option positions](AGENT.md#who-enters-option-positions).

An entry whose file, source or report can no longer be read or verified is
set aside on its own: the other options versions still load, select and
qualify. The scoreboard records the set-aside version's failure code (for
example `strategy_library_source_unreadable`) as an inconclusive row each
night, so it retires under the usual failed-session rule.

#### Options shadow sessions

A candidate becomes eligible for its slot after clean shadow sessions on the
paper host's own option tape. The nightly scoreboard (see
[qualification](#qualification)) replays the options versions on their slot
of the last sealed session, one roster per sleeve under the shared rule: the
version each slot runs first, then the candidates with the fewest scored
sessions, the newest first among equals, so old versions never crowd out a
new candidate. One step reads the session's tape once and replays every
version due. The loop step reports `scoreboard_options` when it replayed.

The replay (`option_evidence`) reads the session's newest contract master and
every chain and held-lot poll from the TimescaleDB archive and runs the paper
book's rules on them:

- The strategy sees the near-the-money chain of the session's nearest
  expiry, built from the recorded quotes that are still executable (2 s), and
  spot bars built from the spot each poll carried.
- Each strategy call runs under `strategy_execution.call_deadline_ms`, the
  deadline the paper sleeve calls it under.
- Each call's actions pass the paper planner's checks first
  (`ActionBook::check`), the same checks a live call passes: no `units` on a
  buy, prices on the tick, a target above the stop, units on a sell of a held
  contract, the sizing policy and the loss room, which each buy of the call
  uses up for the next.
- A buy fills at once at the recorded ask it was decided on, and a sell at a
  fresh recorded bid. Both move by the cost stack's `slippage_bps` to the
  tick, and every fill pays the options sleeve's fees.
- Buys open only inside the slot's entry window (`options_slot_closed`
  otherwise). Held lots sell at their stop, target or time, and every lot
  sells at the slot's flatten time.
- Sizing caps each buy at the sleeve's daily loss room
  (`sleeve_loss_room_insufficient`), and once the sleeve's loss passes its
  `loss_bps` limit the latch refuses every later buy (`sleeve_risk_reducing`).
  The slot starts with the options sleeve's equity at the session open as
  cash, and the limit measures from it, as the paper book's sleeve baseline
  does. The replay reads that baseline from the paper book while the book is
  still that session's, until the next morning's rollover, and uses the
  sleeve's configured `capital` otherwise.
- One difference stays: the slot opens with the whole loss room. Live, the
  room at a slot's start is the limit less what the sleeve's earlier slots
  lost that session, and a latch an earlier slot fired refuses every later
  buy. Those slots ran other versions, so the replay does not charge their
  loss to this one.
- Sells take the touch bid whatever its depth.

Each replay writes one `scoreboard` row in `research.sqlite` with the
evidence `option_evidence`: net P&L after costs, trades, the worst drawdown
from the slot's equity peak, actions, refusals, strategy calls (one per
observation), failures, observed regime tags and `inconclusive`, the
reason the session cannot judge the version or null when it can. A buy the
loss room or the sizing could not take counts neither as an action nor as a
refusal, as in live strategy health. A session
is inconclusive, and never counts, when it has no contract master
(`option_master_missing`), it is the expiry session (`expiry_session`), or no
chain poll inside the entry window had an executable quote
(`option_tape_missing`). A version the night cannot read or replay gets a row
whose `inconclusive` is the failure code (for example
`option_evidence_price_range` for a recorded price too large to replay) with
one failure, so the night does not retry it, and `diagnostics.ndjson` logs
`stage: scoreboard` with the reason. A failure is a strategy call error or a refusal
only a wrong script causes, the codes `nivra strategy-check` fails on
(`CONTRACT_REFUSALS`, such as `action_strategy_buy_units` or
`action_price_tick`); every other refused action is a refusal. A session is
clean as for every sleeve, and P&L is recorded and is no gate.

Each version's rung for its slot follows the shared lifecycle: `eligible`
after `strategy_qualification.shadow_sessions.options` clean sessions in a
row (default 1), `retired` after `retire_after_failed_sessions` failed ones
(default 3), and `demoted` when a later session breaches the demotion rule,
judged against the accepted backtest's drawdown at the normal spread. A
retired version is not replayed again; register a new version to try again.
The desk lane and the executor run only a registered version that
`qualification.json` names eligible for its slot; `strategy_select` refuses
a candidate with `strategy_not_qualified`.

## Sandbox and action worker

Strategy and bar workers run in hardened worker processes over
length-prefixed binary frames. Before reading the first frame a worker drops
its environment, descriptors past stdio, every filesystem path (Landlock),
sockets, file opens, new processes and `ptrace` (seccomp), and caps its address
space. The Luau VM runs with no clock, files, modules, network or random
numbers, bounded by `SandboxConfig` (`memory_mb`, `wall_ms`, `max_keys`,
`max_output_bytes`) and per-call instruction limits.

An action strategy runs in a **persistent hardened worker**, the hidden
`nivra strategy-worker` command. The worker hosts one Luau VM and talks to the
controller in length-prefixed binary frames under the same hardening
(Landlock, seccomp, rlimits, cleared environment). A fault in the VM cannot
reach the process that owns the book and the held exits.

- The VM gets 16 MiB, 10 million loop steps per call and
  `strategy_execution.call_deadline_ms` (default 250 ms) per call. The script
  has no clock, files, modules or random numbers. The controller kills a worker
  that is still silent 25 ms after the deadline.
- The worker's first frame names the code it runs. After an upgrade that
  replaced the binary under a running controller, the start fails with
  `strategy_worker_build_changed` until the controller restarts.
- A failed call ends the worker. The next one starts after a backoff, and
  repeated failures quarantine it. The summary API reports the script's last
  error, with its line, as `strategy_execution.script_error`, and the time the
  last call spent in the VM as `strategy_execution.last_call_us`.
- A replay runs the same VM inside its own process, so it pays for no frames.

Before an action strategy is accepted, replayed or executed, it must pass the
deterministic **Luau static review** (`luau_static_check`): the script must
compile in the same sandboxed VM, run its top level within its limits, define
`on_observation`, and complete a bounded smoke call without runtime error. The
verdict is cached in library entries (`entry_version: 3`) bound to the exact
`source_sha256`, `runner_sha256` and `review_policy_sha256`, and verified again
before replay and execution.

Every session, the research lane also gets one `after_close` turn after the
review (see [AGENT](AGENT.md#triggers)). It writes or revises strategies from
the day's quote tape and keeps a note per strategy under `notes/`.

To ask for a strategy by hand, stop the controller and run one research turn:

```sh
nivra agent-turn --config PAPER_CONFIG --lane research \
  --research-question 'Write and check a Luau action strategy in strategies/<name>/. Report its source hash and any replay evidence.'
```

The turn uses the research lane's budget.

## Action strategies

An action strategy is a Luau script that defines `on_observation(obs)` and
returns an array of actions, or `{ actions = {...} }`. It may define
`on_start(params)`, which runs once when the script loads. It runs in the
persistent hardened [action worker](#sandbox-and-action-worker), reused across
scans per `(source_sha256, params_sha256)`, after it passes the deterministic
`luau_static_check` review. A restart loses the script's globals, so each call must be
able to act from its observation alone.

```lua
function on_observation(obs)
    local actions = {}
    for _, p in obs.prospects do
        local quote, instrument = obs.quotes[p.key], obs.instruments[p.key]
        if quote and (p.features.move_bps or 0) > 50 then
            table.insert(actions, nivra.buy {
                instrument_key = p.key,
                reference_paise = quote.ask_paise, bps = 10, tick_paise = instrument.tick_paise,
                rationale = "breakout",
                exit_intent = {
                    stop_paise = nivra.adjust_tick_paise(quote.ask_paise, -100, instrument.tick_paise, "down"),
                    time_ms = obs.at_ms + 30 * 60000,
                },
            })
        end
    end
    return actions
end
```

Every price is whole paise and every time is epoch milliseconds. `obs` is
read-only, and reading a field that does not exist is an error instead of `nil`.
The maps `quotes`, `positions`, `instruments` and `features` are the exception: a
key that is not there reads `nil`. A field that has no value reads `false`. In
Luau `0` and `""` are true, and arrays start at 1. The tables of `obs` are
reused, and each call overwrites them, so copy what you want to keep with
`table.clone`.

| Field | Contents |
| --- | --- |
| `abi`, `at_ms` | `strategy_actions_luau_v1` and the observation time |
| `params` | The strategy's parameter object. A null member is absent |
| `prospects` | Up to 20 ranked prospects, best first: `key`, `rank`, `score` and `features` by `snake_case` name. Feature prices are rupees |
| `quotes` | Depth quotes no more than two seconds old, by key: `bid_paise`, `ask_paise`, `bid_units`, `ask_units` and `at_ms`, the older of the exchange and receipt times. `last_paise` is `false`, because an executable quote is depth alone |
| `positions` | By key: `units`, `entry_paise`, `mark_paise`, `marked_at_ms` and `exit_intent` (`target_paise`, `stop_paise`, `time_ms`) |
| `instruments` | By key: `key`, `tick_paise` and `lot_size`. Only these keys may be traded |
| `book` | The strategy's sleeve: `sleeve`, `equity_paise`, `cash_paise`, `open_positions`, `max_positions`, `realised_today_paise` (net realised P&L on this IST date) and `drawdown_bps` (equity below the sleeve's allocated capital) |
| `options` | `false` for a cash strategy. See [Nifty option strategies](STRATEGY.md#nifty-option-strategies) |
| `sizing` | The sleeve's policy: `risk_per_trade_bps`, `max_position_bps` and `max_positions` |
| `costs` | Rates of the fee schedule in bps: `slippage_bps`, `brokerage_bps`, `exchange_bps`, `sebi_bps`, `stamp_duty_buy_bps` and `gst_bps`. `buy_bps` and `sell_bps` are 0 |

An amount with a fraction of a paisa rounds against the strategy: a bid, cash and
equity go down, and an ask and the cash one lot needs go up.

`options` holds `underlying_key`, `spot_paise`, `spot_age_ms`, `expiry`,
`days_to_expiry`, `expiry_day`, `atm_strike_paise`, `open_minute`,
`entries_today`, `last_exit_at_ms`, and two arrays. `spot_bars` has `minute`,
`open_paise`, `high_paise`, `low_paise` and `close_paise`. `rows` has
`instrument_key`, `option` (`"CE"` or `"PE"`), `strike_paise`, `offset`,
`lot_size`, `bid_paise`, `ask_paise`, `spread_ticks`, `depth_lots`,
`quote_age_ms`, `open_interest`, `lot_cash_paise`, `affordable_lots` and
`round_trip_cost_bps`.

An action is a table:

| Field | Contents |
| --- | --- |
| `instrument_key` | A key of `obs.instruments` |
| `side` | `"buy"`, `"sell"` or `"revise_exit"`, in any case |
| `max_price_paise`, `min_price_paise` | The limit of a buy and of a sell. `limit_price_paise` works for either |
| `units` | Shares to sell. A buy never names units |
| `conviction` | Optional on a buy: a number in (0, 1] that scales the risk budget |
| `rationale` | Text of up to 2,048 bytes |
| `exit_intent` | `target_paise`, `stop_paise` and `time_ms`. Required except on a sell |

- A buy needs a `stop_paise` below its limit. The runtime sizes the buy from the
  sleeve policy: the most shares whose loss to the stop, with both fees and exit
  slippage, fits `risk_per_trade_bps` of sleeve equity, within
  `max_position_bps`, the sleeve's cash, what the sleeve's daily loss limit
  has left today and the displayed ask depth. A wider stop buys fewer shares. A fill adds the cost policy's slippage, so leave
  headroom above the ask. See
  [capital sleeves](../packaging/rust/CONFIGURATION.md#capital-sleeves-and-sizing).
- The limit of a sell is the minimum acceptable execution price after slippage
  and tick rounding. Later actions on the same quote use the remaining depth.
- `revise_exit` takes no price and needs only the `exit_intent` fields to update.
  Omitted fields retain their values. A wider stop must fit the sleeve's
  risk budget for the whole holding.
- An add-on merges the exit fields and sizes the buy against the stop risk
  of the whole holding, including its remaining acquisition cost.

A call may return at most 32 actions. `nivra.buy` and `nivra.sell` fill in `side`
and compute the limit on the tick grid in exact arithmetic from
`reference_paise`, `bps` and `tick_paise`. A price computed in Luau can miss the
grid by a tick.

Deterministic code runs each action through the planner checks and then the
shared execution gate, the same path as a model plan. A failed call produces no
actions and one reason:

| Reason | Cause |
| --- | --- |
| `strategy_exit` | A script error, a script over its memory, or a worker that died |
| `strategy_wall_timeout` | The call ran past its deadline or its loop steps |
| `strategy_output_invalid` | The returned actions break the shape above |
| `strategy_missing_on_observation` | No `on_observation` function |
| `strategy_worker_build_changed` | The installed binary is not the running one |

A replay report lists the first 20 failures with the script's own error and line.

#### Check a strategy

```sh
nivra strategy-check --source strategies/vwap_trend.luau
```

The command compiles the script in its sandbox and runs it on a synthetic
market under the limits of a paper call. An action strategy goes through the
same observation, VM and planner checks as a paper call, for 40 cash scans, or
for 200 option scans when the params file says `"sleeve":"options"`. A bar
strategy reads 400 daily batches, or 1,500 minute batches when the file says
`"unit":"minute"`. `--params` names the parameter file, which is
`<name>.params.json` beside the source when absent. `--kind action|bar`
overrides the kind that the entrypoint implies.

It prints one JSON object. `status` is `ok` with what the script did, or `failed`
with a `code`, a `message` and the `location` as `file:line`, and then the exit
status is 1. A strategy that returned no action on the synthetic market still
passes, so read the `actions` count. The check says nothing about profit.

Use the optional `params.promotion` object to nominate cash candidates before
they have depth. Set `order` to `rising`, `falling`, or `largest_move`.
`min_move_bps` defaults to zero and sets the minimum move in that direction
over the retained price lookback. Nivra evaluates the rule once a second
and on a strategy change. A nomination keeps its slot for at least ten
seconds during the same activation. Holdings always get depth, and the
ranker fills remaining slots. Omit `promotion` to use the ranker alone.

### Strategy replay

The replay processes original, validated, two-sided quotes from archived REST
reads. This includes archived scanner metadata reads with executable depth.
A screen-only legacy tape event updates the scanner.

1. Feed the quoted touch, VWAP, volume, and book totals through the same
   per-instrument reducer as the paper scanner.
2. Run held stops, targets, and time exits on the receipt's own executable
   quotes, as the paper controller protects the keys it committed. A receipt
   that carries another name cannot price a held exit from an older quote.
3. Call the strategy when the receipt updates a selected prospect or a holding.
   Replay uses archived executable receipts as coverage for the selected keys.
4. Validate and apply the actions. Each fill consumes the displayed depth
   available on that receipt. An action applies only while its key's
   executable quote is still the one the call observed: with
   `decision_latency_ms` set, a receipt inside that window which replaces the
   quote makes the action `quote_unavailable`, as the paper controller drops
   it, and a quote aged past two seconds at the gate is refused.

The replay trades the session window the tape recorded under `execution`, so a
controller that opened or closed at a configured minute replays with the same
phase boundaries. A tape written before that field keeps the compiled
09:15–15:30 window.

Archive-window tapes carry `avg_daily_volumes` from the 35 calendar days
before the first session. A key needs at least 10 sessions to produce
`rel_volume_tod`. The reducer uses the quote's source minute to estimate the
expected cumulative volume. Quotes must be within two seconds of both their
source and receipt times. The report includes the number of prospect rows
with each feature and a fresh quote.

An archive replay ranks a bounded universe instead of the whole streamed cash
market (#57). The tape carries the most liquid prepared names by average daily
traded value over the 35 calendar days before the window's first session, each
with at least ten prepared sessions, capped at
`candidate_compute.strategy.replay_universe_size` (default 100). Every pass
starts flat, so the names a strategy holds are ones it bought from this set; a
name the set leaves out is never a prospect, a holding or a quote. The tape's
`universe` block in `tape.archive_window` names the rule, the number of names,
a digest of the keys and the configured cap, so two windows remain comparable
only when they used the same rule and cap. The ranking domain is the bounded
set, not the live universe, so a replay is a like-for-like comparison under
one rule rather than a simulation of the live ranker.

The tape is measured once before the first pass. `max_quote_events` and
`max_observations` bound that measurement: a tape over either refuses without
running with `strategy_replay_tape_receipt_limit` or
`strategy_replay_tape_observation_limit`, and the answer's
`tape.archive_window.receipts`, `tape.archive_window.observations` and
`tape.limits` give the exact size and bound. `max_tape_bytes` bounds a
book-journal tape in memory and the events an archive tape keeps from that
measuring pass. A window whose measured events fit it replays them without
reading the archive again. A larger window streams one event at a time, so it
is bounded by its receipt and observation counts instead: once its events pass
`max_tape_bytes`, the measuring pass stops building them and only counts them,
and the replay's single pass streams on the connection that measured it. A
window
with no prepared daily bars before it cannot rank a universe and refuses with
`candidate_archive_replay_universe_unavailable`.

One pass can compare several strategies (#77). The reader decodes the tape once
and feeds the same typed events to every candidate in tape order, so a
comparison of N strategies costs one read of the window instead of N, and all
of them finish together. Each candidate owns its book, selection, depth ledger
and VM, so its report is byte-identical to the report of replaying
it alone on the same window. A candidate whose source fails the review gate, or
whose parameters are invalid, is refused with its own reason and does not stop
its siblings. A pass the host stops on budget or preemption returns no report
for any candidate: a comparison never decides on partial evidence. A gated
replay's parent comparator is one such candidate, graded on the same held-out
dates from the same read.

The report is canonical JSON with no floats, so its SHA-256 identifies it. It
holds the input hashes, the session dates the strategy ran on, every fill, every trade with its exit
reason and net P&L, and every refusal code. Its `summary` gives the trade
count, the win rate, the net P&L after costs, the median trade, the worst
drawdown and the fees. Net P&L counts closed trades only, and
`open_positions` lists what is still held at the end of the tape.
`summary.book_closed` tells you whether replay reached the session close.
`action_trace` lists the first 2,000 action results in evaluation order.
Each entry pairs the observation time with its action result.
`action_trace_truncated` counts the remaining results.

Offline, replay a tape from `scanner-archive --tape`:

```sh
nivra strategy-lab replay-strategy --source strategy.luau --parameters parameters.json \
  --manifest manifest.json --events events.jsonl --output new-report.json
```

The parameters are `{"version":1}` plus these optional fields:

| Field | Default |
| --- | --- |
| `params` | `{}` |
| `capital`, `costs` | The manifest's `capital` and `paper_costs` |
| `sizing` | The shipped cash-sleeve policy: 50 bps risk, 4000 bps position cap, 3 positions, ₹200 minimum |
| `exit_policy` | None: every held stop, target and time exit executes |
| `risk_policy` | None for offline replay unless supplied. Research jobs freeze the planner's risk policy at admission. |
| `top_n` | 20 prospects by default. A call is capped at 20. |
| `decision_latency_ms` | Absent or `0`: the actions apply on the observed receipt. Set it to the time between freezing an observation and applying its actions (at most `60000`) to model the paper controller's quote re-check |
| `from_ms`, `to_ms` | The whole tape. The window limits strategy calls, not held exits |

Cash replay allocates all of `capital` to the cash intraday sleeve, whose buys
open MIS lots: MIS costs, the 15:05 entry cutoff, the 15:15 square-off and the
carry of an unpriced lot as CNC apply as they do live. Each funded sleeve
needs an explicit sizing policy when replay starts. A buy for an unfunded
sleeve is refused with `action_sleeve_unfunded`.

The command prints the summary and the `report_sha256`, which is the SHA-256
of the report file. [`fixtures/strategy/`](../fixtures/strategy/strategy.luau) has an
example strategy, tape and parameters.

In the research lane, enable `candidate_compute.strategy`:

```json
"strategy": {"enabled": true, "abi": "strategy_actions_luau_v1", "max_wall_ms": 900000,
  "max_quote_events": 500000, "max_observations": 2500000, "max_tape_bytes": 33554432}
```

`candidate_compute.strategy.decision_latency_ms` (default absent) models the
paper controller's quote re-check on a research replay too. Set it to the p50
sum of the `observation_to_submit`, `submit_to_reply`, `reply_to_book_lock`
and `book_lock_to_gate` hops that `/api/v1/summary` reports under
`strategy_execution.latency`, so every backtested action must survive the
receipts that arrive while its call runs. Absent means the replay fills at the
observed quote, the older and more forgiving model; setting it changes the
report bytes of that replay.

`max_quote_events` and `max_observations` bound a book-journal tape and the
measured size of an archive window; `max_tape_bytes` bounds the memory a
tape holds. An archive window keeps its measured events only while they fit
`max_tape_bytes` and otherwise streams its rows one event at a time, so
`max_quote_events` defaults to 500,000
and accepts up to 5,000,000, and `max_observations` defaults to 2,500,000 and
accepts up to 25,000,000. Pushed depth makes a full session about 32,000–150,000
receipts depending on universe size. Set both bounds above your multi-session
window (or omit them to use the defaults), or a replay is refused before running.

Register an archive window in `candidate_compute.datasets`. This example spans
five trading sessions in the reviewed NSE calendar.

```json
{"dataset_id":"november_window","kind":{"archive_window":{
  "from_session":"2026-11-23","to_session":"2026-11-30"
}}}
```

Use an archive window for recent intraday fill realism. Set
`candidate_compute.strategy.max_archive_window_days` to change the maximum
inclusive span. The default is 14 calendar days and the allowed range is 1
through 60.

The replay reads typed quote observations through one database cursor per
session. The cursor sorts only quote rows; instrument keys and receipt
hashes come from small per-session lookups, which keeps the database sort
narrow on a small host. It keeps one page of rows and one receipt in memory. The receipt,
observation, and byte limits apply to book-journal tapes. `max_wall_ms` (1 ms
to 30 minutes) bounds every replay.

Each event groups rows from the same receipt. Events are ordered by receipt
time and ID, and observations by instrument key. The source keeps the
archive's existing normalization rules. Capture drops rows without a valid
last price and drops all rows for duplicate instrument tokens in a receipt.
Prices, circuit limits and the session VWAP use the archive's paise precision:
they leave the archive as whole paise and reach the replay as exact prices, so
a strategy reads the same `session_vwap`, `best_bid` and `best_ask` the live
controller read from the same provider print. Replay requires both sides of
the book, an uncrossed bid and ask on the instrument's tick grid, circuit
limits, and volume. A receipt without usable observations produces no event.

The report's `events_sha256` hashes the canonical binary encoding of the
typed events, including their original receipt provenance. It is encoding
version 2 (`nivra-replay-events-v2`), which writes the session VWAP as the
same exact decimal bytes as every other price instead of as `f64` bits.
Journal manifests still verify the original tape bytes before replay. Report
digests from earlier releases use a different encoding and version.

After upgrading a schema v3 archive, run
`nivra archive backfill-quotes --config PAPER_JSON`. A window that includes
pending quote data fails with `archive_quote_backfill_required`. The command
reads the preserved receipts and fills the session VWAP as whole paise,
which is how schema 7 stores it, and the total buy and sell quantity. It
commits one TimescaleDB chunk at a time, with pages of 16
receipts and a disk-backed staging table. Since the update covers the
whole chunk, the command uses `decompress_chunk` before writing a
compressed chunk and `compress_chunk` before committing it. Rerun the
command after an interruption to resume at the first unfinished chunk.
Run it outside market hours when the current chunk has legacy data, since
the rewrite can lock that chunk. See the
[archive upgrade procedure](MARKET_DATA.md#shared-market-archive) and
[TimescaleDB rowstore conversion](https://www.tigerdata.com/docs/reference/timescaledb/hypercore/convert_to_rowstore).

The paper config must set `market_archive`. The market archive stores each
session's frozen cash instrument universe (`session_universes`), written when
the controller prepares the session or when `nivra archive import-book` or
`nivra archive import-universes` imports a book, so archive-window replays do
not require dated book directories on disk. The replay uses original receipt
times and refuses a key whose instrument metadata changes within the tape
(`candidate_archive_instrument_changed`).

Call `backtest` with the archive dataset ID. Set
`selection_from_ms` and `selection_to_ms` to cover at least three trading
sessions. Acceptance holds the most recent third of them out, so a shorter
window leaves a shorter held-out part and needs `min_trades` round trips in it; raise
`candidate_compute.strategy.recent_archive_sessions` for a strategy that trades
rarely. Use an optional `archive_daily_window` to replay the same slice on
each date. For 09:30 to 10:30 IST, pass
`{"from_minute":570,"to_minute":630}`. The start is inclusive and the end is
exclusive. The tape contains the receipts inside both windows, including the
receipts used for held exits. Without a daily slice, the full selected part of
each date is eligible. Use a configured `current_session_features` dataset ID for
a current-session diagnostic.

The result reports the selected trading dates, dates with no archived screen
or protection quotes, the tape's `events_sha256`, and the `universe` block the
tape ranked. `manifest_sha256` and `events_sha256` both cover that scoped
universe: a window recorded before the bounded universe rehashes differently,
and its stored report is the record of the wider tape. Re-run the replay to
compare a strategy under the current rule. The
archive reader pins the latest committed quote receipt ID before it reads the
window. Pass `tape.archive_window.as_of_receipt_id` back as `as_of_receipt_id`
on the same request to reproduce the tape after new batches arrive. Keep the
archived `session_universes` unchanged when reproducing a tape.

The result includes the after-cost summary and acceptance verdict. The report
is kept as `model/strategy-replays/<sha256>.json` in the book.

Tape construction and strategy calls share `max_wall_ms`. The default
is 20,000 ms. A budget stop returns `strategy_replay_wall_budget` and
progress without a report. To reduce the work, narrow the daily slice
or selection window.

### Backtest years of archived bars

Use `archive_bars` to compare a strategy across years and market regimes. Pick
`day` for long ranges or `minute` for intraday patterns. The archive must
already contain the bars. The request reads the dates you choose, within the
research job's CPU, wall time, and memory limits.

Enable `candidate_compute.strategy` and configure `market_archive` and
`paper_costs`. The controller finds `nivra-analysis` beside `nivra`; the updater
installs it there. Install the runtime from the same build as the controller.

Call `backtest` with `dataset_id: "archive_bars"` and a caller-selected
`archive_bars` window. Dates are inclusive IST dates before today. Pass
`instruments: null` to read all archived NSE cash equities in the window.

```json
{"unit":"day","from":"2020-01-01","to":"2024-12-31","instruments":["NSE_EQ|INE000000001"]}
```

You can also register a named dataset with
`"kind":{"archive_bars":{"unit":"day","from":"2020-01-01","to":"2024-12-31"}}`.
Pass that dataset ID and `archive_bars: null`.

Set the inclusive `training_from_ms` and `training_to_ms` to the training
range. Set `selection_from_ms` and `selection_to_ms` to the later test range.
Each split needs data. For daily bars, the timestamp is midnight IST on the
bar's date. For minute bars, it is the archived minute start. Exits come
from the strategy's signals. Pass `params` as a JSON-object string.

The strategy is a [Luau](https://luau.org) script under the
`archive_bars_luau_v1` contract. It runs in a `bar-worker` process that has no
network, files or environment, so it never shares memory with the process that
reads the archive. Define one global function:

```lua
function on_bars(at_ms, split, bars, execution, params, state)
    local targets = {}
    for i = 1, bars.len do
        local id, close = bars.id[i], bars.close_paise[i]
        local rising = close > (state[id] or close)
        state[id] = close
        if rising ~= (execution.held[id] ~= nil) then
            table.insert(targets, { id = id, units = if rising then params.units else 0 })
        end
    end
    return targets
end
```

Each call receives the complete batch of observed instruments at one timestamp:

| Argument | Contents |
| --- | --- |
| `at_ms` | The bar's timestamp in epoch milliseconds |
| `split` | `"training"` or `"test"` |
| `bars` | `len`, and the arrays `id`, `open_paise`, `high_paise`, `low_paise`, `close_paise` and `volume`, each with `len` rows from 1 |
| `execution` | The trusted paper book: `reset`, `cash_paise`, and the maps `held` (units) and `entry_paise` by instrument ID |
| `params` | The `params` object. A null member is absent |
| `state` | A table the script owns. It lasts from the first training batch to the last test batch |

An instrument ID is a positive integer that stays the same for the whole job,
and IDs sort as instrument keys do. Everything but `state` is read-only, and a
field that does not exist is an error instead of `nil`. `held` and
`entry_paise` are the exception: an instrument that is not held reads `nil`.
The `bars` tables are reused, so copy what you want to keep into `state`.

Return an array of targets, `{ id = <instrument ID>, units = <whole shares> }`,
or an empty array to hold. Positive units enter a long position when flat. Zero
closes the held position. An ID without a bar in the batch, a second target for
one ID, or units outside 0 to 1,000,000 fail the run. Rust checks available cash
and fills at the instrument's next observed open within the same split. The
engine releases the next batch after it has the previous targets.

Each split starts with the book's capital and an empty portfolio, and the test
split keeps that book across its folds. The first batch of a split arrives with
`execution.reset` set. Drop any simulated book in `state` then. Rolling history
and fitted parameters can stay. The report lists each split boundary in
`book_resets`. A refused buy never becomes a holding, and a sell of an unfilled
position is refused, not invented, so size from `execution` instead of from what
you asked for. The report repeats the evidence: each open holding carries the
fill that created it, and `reconciliation.unmatched_fills` stays at zero.

A call may take `sandbox.wall_ms` and 50 million loop steps. The script's memory
is `sandbox.memory_mb`, and never more than 128 MiB. A failure stops the run
with a code such as `archive_bars_strategy_runtime_error` or
`archive_bars_strategy_output_invalid`.

A translation probe checks whether a minute strategy can run on live quotes. It
passes `execution = false`, and runs the script a second time with `open_paise`,
`high_paise`, `low_paise` and `volume` set to `false`. The targets of both runs
must agree.

The fill model applies the paper schedule's adverse slippage, rounded away
from the open to whole paise with a minimum allowance of one paise. When a
request carries an optional versioned `spread_model` (built by
[`nivra archive measure-spreads`](MARKET_DATA.md#measure-recorded-spreads)),
each fill instead pays the model's bucketed cash half-spread by instrument or
liquidity tier and IST time of day at `1x` for the normal books and `2x` for
the adverse test stress (`double_spread_test`, and `adverse_slippage_folds`
when folds are set), and the report records `spread_model_version`,
`spread_model_sessions` and `spread_model_caveat`. Without `spread_model`,
flat `costs.slippage_bps` applies unchanged. It charges
paper fees on every fill. Trades at the same timestamp compete for cash in
instrument key order. A gap can delay a fill until a later observed bar. Open
positions at the end are marked to their last observed close and reported
separately from realized P&L. The report gives bar and fill counts, fees, and
P&L for each split. It records the source, parameters, and input bar hashes.
The script has no clock or random numbers, so the same archive data reproduces
the report. The worker reads one archive snapshot per job.

A row whose open, high, low or close is not a positive price is dropped at
the read boundary under `archive_bars_zero_price_bar`. It never marks a
holding, fills an order or divides a return. `coverage.rejected` counts those
rows, and a rejected row makes the read incomplete.

`coverage` reports what the read used: observed days and bars, first and last
day, and the requested instrument count. With an explicit instrument list it
also names `missing_days` (the market traded, the request has no bar) and
`partial_days` (only some requested keys traded). A weekday with no bar for
any instrument is counted in `closed_weekdays` as a holiday or market-wide
gap instead of being blamed on the request. Long lists are cut to 32 dates;
`missing_days_total` and `partial_days_total` keep the full count. A date
missing this way is never treated as a flat session. The report also names
`price_basis` and the `corporate_actions` it restated the bars with, plus the
`source_sha256` of the unadjusted rows. See
[corporate actions](MARKET_DATA.md#corporate-actions).

`backtest` returns a task ID and revision. Poll `backtest_status` and read
the verified report with `backtest_result`. Its evidence is `bar_level` and
its acceptance verdict is `research_only`. The report assumes the modeled
fill at open. Spread, queue priority, liquidity and historical universe
membership are outside the model. Prices are restated from recorded corporate
actions, so a window without them is read exactly as archived. Use quote-tape
replay to qualify a strategy for the
library. Keep the test split fixed when comparing strategies. If you tune
using the test result, choose a later untouched split for a new assessment.

To exercise the worker with a small synthetic archive, build all targets,
set `NIVRA_ARCHIVE_TEST_URL` to a local TimescaleDB, and run:

```sh
cargo test -p nivra-cli --bin nivra --locked archive_bar_job_replays_closed_splits -- --ignored --test-threads=1
```

The fixture needs a systemd user bus. To time the large
fixtures, build `nivra-analysis` with `cargo build --release --locked -p
nivra-cli --bin nivra-analysis`. Set `NIVRA_ARCHIVE_BAR_PERF=day` or
`NIVRA_ARCHIVE_BAR_PERF=minute` on the test command and add `--nocapture`.
The timer starts after the synthetic rows are committed and covers submission
through verified report retrieval.

### Benchmark the bar strategy library

`nivra-tools bar-bench` runs every bar strategy in a directory through the
same `archive_bars` engine, against an archive URL and a password file you
name. A bar strategy is a `<name>.luau` file with a `<name>.params.json`
file that holds `{"abi":"archive_bars_luau_v1","unit":"day","params":{...}}`.
Use `"minute"` as the unit for a minute strategy. The bench calls the
engine directly, with no research job queue, and runs two strategies at a
time, the most workers the paper host has memory for. It writes a Markdown
leaderboard of return, Sharpe, maximum drawdown, turnover, trades and fees for
each split, and with `--json` all metrics and the report hashes. A second table
gives each run's total time, the part of it spent waiting for the strategy, and
the strategy process's peak memory. Training runs from `--from` to the day
before `--test-from`, and the test runs from `--test-from` to `--to`. See
[the library benchmark](../strategies/BENCHMARK.md) for the commands and
the results on the local archive copy.

To check the bench itself, build all targets and point `NIVRA_ARCHIVE_TEST_URL` at a Postgres
server with a password in the URL. The test creates and drops its own
database:

```sh
NIVRA_ARCHIVE_TEST_URL=postgresql://postgres:PASSWORD@127.0.0.1:5432/postgres \
  cargo test -p nivra-tools --locked bench_ranks -- --ignored
```

### Acceptance and the library

When the research `backtest` finishes a strategy replay, deterministic code
checks the stored report. It refuses a report whose bytes do not hash to
`report_sha256` (`report_hash_mismatch`), that cannot be read
(`report_invalid`), that is not `strategy_actions_luau_v1` version 1
(`report_abi_unsupported`), that is not `paper_only`
(`report_not_paper_only`), whose source does not hash to `source_sha256`
(`source_hash_mismatch`), or whose fill ledger traded an instrument outside
the long-only NSE cash mandate (`report_mandate_mismatch`).

#### The held-out part

A replay window is split into the part the strategy was built on and a part it
is graded on. The host cuts the window from the tape's own session coverage,
never from the strategy's calls: the most recent third of the covered sessions
(integer division, at least one) is held out, and the rest is in-sample. A date
with no archived quotes is not covered and is neither held out nor graded. A
window that covers fewer than two sessions has no holdout. The rule is
`most_recent_third_v1`; the split dates are IST session dates and the boundary
is the IST midnight of the first held-out session. Nothing in `backtest` lets a
caller choose the split, and a report whose split does not match the rule over
its own dates is refused (`holdout_split_invalid`).

Each part is a separate run in one pass over the tape, beside the parent
comparator, and each starts with the sleeve's capital and an empty portfolio,
so a position cannot straddle the boundary. A replay therefore reads its tape
once and `max_wall_ms` covers every run. A position the in-sample run still
holds at the boundary is
closed by its protective or time exit on a later receipt, exactly as the paper
controller would; the held-out pass never sees that position.

The kept report is the held-out run. It also carries the in-sample run's
summary, tape block, failures and `report_sha256`, and that in-sample report is
kept beside it under `model/strategy-replays/`. The report's `holdout` block
names the rule, the held-out sessions, their millisecond window, and the
held-out closed round trips and active dates. Acceptance recomputes those two
figures from the report's fill ledger and refuses a report that disagrees
(`holdout_figures_mismatch`).

Acceptance grades money, risk and trade count on the held-out part and tape
coverage and strategy failures on the whole window. The planner config's
optional `strategy_acceptance` block sets the bars:

| Field | Default | Graded on | Rejected with |
| --- | --- | --- | --- |
| `min_trades` | 10 closed round trips | held-out | `too_few_trades` |
| `min_net_pnl` | `"0"`. Net P&L after costs must be above it | held-out | `net_pnl_too_low` |
| `max_drawdown_bps` | 300 bps of the replay capital | held-out | `drawdown_too_deep` |
| `min_tape_dates` | 3 distinct session dates with a strategy call | whole window | `too_few_tape_dates` |
| `max_failure_bps` | 100 bps of strategy calls | whole window | `too_many_strategy_failures` |

A report that still holds a position at the end of either part is rejected with
`open_positions_at_end`, because its net P&L counts closed trades only. The
drawdown bar is a fraction of capital, so it keeps its meaning when the paper
capital changes. `min_net_pnl` cannot be below zero.

`min_trades` counts closed round trips, not fills: a position opened and fully
exited is one trade however many partial sells it took. Acceptance recounts
them from the report's `fills`, so a self-reported `summary.trades` cannot
inflate the count, and a trade on a date with only a strategy call is not
traded activity.

A refusal lists every rule the report misses, in the order above, together with
`figures`: the held-out round trips, sell fills, net P&L, drawdown in bps,
active dates, the whole window's call dates and failure rate, open positions,
and the in-sample result. The result returns
`{"verdict":"rejected","reasons":[...],"thresholds":{...},"figures":{...}}` or
`{"verdict":"accepted","strategy_id":...,"registration":"registered"}`, with
the thresholds used. An accepted strategy is registered with no operator step.

#### One held-out date grades one strategy

`<sessions_root>/strategy-library/holdouts.json` records the held-out dates
every completed replay was graded on, whatever the verdict, with its
`strategy_id`, source and report hashes, window, verdict and time. A replay
whose held-out dates already graded a different `strategy_id` is refused before
it runs, with `strategy_holdout_consumed` and the earlier record. The same
source and params may be replayed to reproduce their verdict. A window that has
already been graded therefore cannot be used to try another parameter set;
wait for a later closed session, which moves the `recent_archive` window and
its holdout.

#### The library

The library sits beside the dated session books, at
`<sessions_root>/strategy-library/`, so no session archive holds it:

| Path | Contents |
| --- | --- |
| `entries/<strategy_id>.json` | Schema v3: source, report, review hashes & verdict, `params`, author lane, model and turn, summary, tape dates, verdict and thresholds, plus the typed `metadata` below |
| `sources/<source_sha256>.luau` | The exact source bytes |
| `reports/<report_sha256>.json` | The accepted replay report |
| `reviews/<source_sha256>.json` | Cached passing deterministic `luau_static_check` review bound to source, runner and review-policy digests |
| `controls.json` | The owner's pin, disable, enable and rollback log, plus desk-lane `lane_select` entries |
| `holdouts.json` | The held-out dates each strategy was graded on, with its verdict and hashes |
| `qualification.json` | Each version's qualification rung, published by the nightly scoreboard (see [qualification](#qualification)) |

`strategy_id` is the SHA-256 of the canonical `{abi, source_sha256, params}`.
Every entry carries typed metadata derived from its own report at
registration and re-derived from the stored report on every read, so an
entry never states more than its report proves:

| Field | Meaning |
| --- | --- |
| `kind` | What the version is: `executable` here. A bar strategy runs on archived bars and cannot produce an accepted action replay, so it cannot register, and a hand-written entry of another kind fails the read |
| `mandate` | What it trades: the long-only NSE cash mandate (`cash_equity`), evidenced by the report's own fill ledger |
| `signal_horizon` | When a signal must execute: on the receipt it observed (`observed_receipt`, what the paper controller runs) or up to a bounded `decision_latency_ms` after the observation froze (`delayed_receipt`) |
| `versions` | The digests the evidence binds: the action ABI, the tape manifest and event stream (`data`), the engine fingerprint, the frozen risk policy digest (`null` is the legacy uncapped gate), and the fee schedule digest |
| `modes` | Where the version may run: `research` (replays, diagnostics, the sandbox), `shadow` (a forward window beside the paper book) and `paper` (the paper book). Exactly what the kind authorizes; only an executable version's `paper` places orders |

The modes record where a version may run; its qualification rung records
whether it may run yet. The control log determines what runs.
Registering the same source and `params` again returns the current
acceptance. A reacceptance on the current build can replace an older
acceptance under the same ID. Each read verifies the hashes and metadata. The active
version is the owner's pin when it is registered and enabled, whatever its
rung, else the desk lane's last `lane_select` choice of an eligible version,
configured fallback or `null` to stand down, else the newest eligible one. Each `lane_select` records the digest of the execution
settings it was made under (`strategy_execution`, `exit_policy` and `risk`)
and counts only under those settings. Changing one of them clears an earlier
lane choice or stand-down; editing research, acceptance, autoresearch or agent
settings keeps it. Owner pins, rollbacks and
disables always override lane selections. To pin, disable or roll back a version, see
[operations](OPERATIONS.md#manage-action-strategies).

#### Qualification

Every version moves through one lifecycle: `candidate`, then `eligible`, then
`demoted`, or `retired` for a candidate that keeps failing. A version that
passed its sleeve's backtest and holdout enters the library as a candidate. The desk menu, the lane's `strategy_select` and the
sleeve's newest-eligible fallback take only eligible versions; the desk's
choice of a candidate is refused with `strategy_not_qualified`.

| Rung | Intraday cash | Swing | Options |
| --- | --- | --- | --- |
| Backtest | Quote replay on recorded tape | Ten years of daily bars | Option candle backtest on minute history, per slot |
| Holdout | Most recent third, each date graded once | Selection months | None |
| Shadow | Nightly quote replay of the session's tape | Dry run of the plan at the session's open | Nightly replay of the slot on the session's option tape |
| Paper | Live | Live | Live, per slot |

The nightly scoreboard runs at the start of each research loop step, under
the research compute slot, for the last sealed session. It scores only
versions registered before that session opened, so a version is never
graded on a day it was built on, and at most
`strategy_qualification.scoreboard_max_versions` per sleeve: the running
versions (one per options slot), then half the other places (rounded up)
for the candidates scored on the fewest sessions, the newest first among
equals, then eligible versions by their last result. Places one class
cannot fill go to the other, so ten eligible versions never crowd a new
candidate out. Disabled, refused, demoted and retired versions are left out
before the cut and take no place. An options version is scored per slot:
one id registered for two slots is two versions. The roster reads only rows
from before the session, so every step on it picks the same versions. Each
step scores one batch; a step that finds every row written does no replay.

- **Intraday cash.** Up to four versions run in one pass over the session's
  tape, as a comparison does, from open to close. A book still on that
  session reads its own journal; any session reads the market archive. The
  comparison's date seals do not apply, because every version scored was
  frozen before the session.
- **Swing.** The version's plan for the session is built as the controller
  builds it before the open, from daily bars through the previous session.
  Its orders run at the session's official open from the replay book's
  holdings and cash, with sells first, the sleeve's `sale_credit_bps` and
  `max_shortfall_bps`, and the book is marked at the official close. Each
  fill takes the cost stack's slippage off the open, as live prices a
  quote, and a buy the buying power cannot cover in full is sized down, as
  live sizes it. An order the open cannot fill at all is a refusal. A plan
  the strategy itself fails to build (a Luau error or invalid output) is one
  failed call; any other error building it leaves the session inconclusive.
  The step waits until the archive holds the session's daily bars.
- **Options.** Every options version due replays its slot of the session's
  recorded option tape in one step; see
  [options shadow sessions](#options-shadow-sessions). The step waits while
  the archive cannot be read.

Each version, sleeve, options slot and session gets one `scoreboard` row in
`research.sqlite`: net P&L after costs, closed round trips, worst drawdown
in bps of the sleeve's capital, actions and refusals, strategy calls and
failures, and `inconclusive`: the reason the session cannot grade the
version, such as data that did not cover it, or null when it can. The scoreboard records the regime tags observed during the session. A session is clean when it is conclusive,
has no strategy failure and refuses no more than
`strategy_qualification.max_refusal_bps` (default 2000) of its actions. As
in live strategy health, an intraday buy refused only because the sleeve had
no room (every slot taken, the cash or the loss room spent) counts neither
as an action nor as a refusal: a full sleeve refuses it on every call. P&L
is not a gate.

When nothing is left to score, the step derives every version's rung from
its rows into the `qualification` table, with the reason and the time the
version reached it, and publishes the rungs to `qualification.json`. A
candidate becomes eligible after `shadow_sessions` clean sessions in a row;
an unclean conclusive session starts the count again, and an inconclusive
one neither counts nor resets it. A candidate retires after
`retire_after_failed_sessions` sessions with a strategy failure, an
inconclusive session whose run failed included, and is not replayed again;
an inconclusive session without a failure never retires one. A retired
version stays retired. An eligible version is demoted by the
first later session whose failures exceed `demote.max_failure_bps` of its
calls, or whose drawdown exceeds the larger of `demote.min_drawdown_bps`
and `demote.drawdown_multiple_of_holdout` times its holdout drawdown. An
intraday or options session's drawdown is its own. A swing version holds positions
across sessions, so its drawdown is the largest fall of its summed shadow
P&L over its latest `demote.swing_drawdown_sessions` sessions since it
became eligible, never one close. A version with no holdout drawdown on
record is demoted only for failures. A swing version's holdout drawdown is
the `holdout_max_drawdown_bps` in its library summary, written at
registration, or the `score.max_drawdown_bps` of its kept holdout report.
An options version's is its accepted backtest's `max_drawdown_bps` at the
normal spread. A demoted version stays demoted. The choice watch notices a new
`qualification.json`, so the controller resolves its choice again. See
[configuration](../packaging/rust/CONFIGURATION.md#strategy-qualification).

### In the paper controller

With `strategy_execution` enabled in the planner config (see
[operations](OPERATIONS.md#manage-action-strategies)), the paper controller
runs the active version on executable updates for covered prospects and
holdings.

1. The controller processes pushed held depth and completed held reads before
   it applies returned strategy actions. A dedicated REST reader supplies
   held depth on its own two-second deadline.
2. The controller looks up at most the report's `top_n` covered prospects,
   capped at 20. It includes the current holdings, their exit intents, fresh
   quotes, cash, and costs in the same observation.
3. The controller dispatches the observation non-blockingly to a `StrategyHost`
   pool holding the active live worker (with non-blocking hot swap on strategy
   changes and immediate revocation on stand-down or disable), keeping the main
   controller loop unblocked and bounded per call by
   `strategy_execution.call_deadline_ms` (default 250 ms). While a call is in
   flight, the controller keeps one pending observation request and takes a
   fresh snapshot when the worker can accept it.
4. A worker reply notifies the controller immediately. The controller takes
   the book transaction, rechecks the current choice and the worker generation,
   and applies actions against the current book. The gate checks the original
   source and receipt ages after the lock. An action can use only the remaining
   units on its original receipt. A fill records the `strategy_id` where a
   model fill records a decision ID.

`/api/v1/summary` reports `strategy_execution.coverage`. `nominated` counts
strategy nominees and `covered` counts nominees with fresh, valid pushed
depth. `fresh_prospects` follows the reported `source` of `full` or `rest`.

The summary API reports the last 256 completed calls under
`strategy_execution.latency`. Each hop reports its sample count and p50, p95,
and p99 in milliseconds. `switch_to_first_call` measures the time from
controller receipt of a changed choice to the first submission for that choice.
Calls without an action contribute observations and worker timings.
Gate and end-to-end timings use the exact quote for each
action that reaches the execution gate, including refused actions.

The controller runs a version only when its report names this build's
`engine_sha256` and `adapter_sha256` AND its review record matches the current
`source_sha256`, `runner_sha256` and `review_policy_sha256` (plus passes the
compile check). Otherwise it reports `strategy_engine_changed`,
`strategy_adapter_changed`, `strategy_review_changed` or
`strategy_review_unsafe`. Published decisions and library changes notify the
controller to resolve the selection again. A 30-second refresh covers missed
notifications.

Core modules own the source lists for `engine_sha256`. They cover receipt
freshness, fills, fees, risk, tape decoding, and sleeve accounting. Changing
`MAX_FINANCIAL_AGE` alone makes an earlier report ineligible. To requalify a
strategy, run `backtest` with the current build, the same source and parameters,
and an eligible held-out window. Acceptance refreshes the report under the
existing `strategy_id`.

#### Fallback strategies

`strategy_execution.fallback` lists shipped action strategies from
`strategies/`, best first. The desk may choose a listed fallback
even when a qualified version is available. With no desk choice or pin the
controller uses the first fallback if no eligible version can run. A fallback has
not passed acceptance, so it is labelled everywhere: its actions, fills and
refusals carry `fallback:<name>` in place of a `strategy_id`, the
`strategy_actions` tick records `"basis":"fallback"`, the decision brief
shows `active_basis: "fallback"` with the reason for the fallback, and
the dashboard says so. It goes through the same planner checks, execution
gate, costs and freshness checks as an accepted version.

An owner pin still wins; a pin on a version that cannot run here runs
nothing. A lane stand-down (`null`) runs nothing, fallback included. An empty
list, the default, runs nothing until a version is accepted. The planner
refuses a name that is not a shipped `strategy_actions_luau_v1` script with
`strategy_fallback_invalid`.

The options sleeve has its own list, `strategy_execution.options_fallback`. The
desk lane picks a listed fallback or an eligible version for the requested
slot, or stands down. With no choice the first reviewed fallback runs. See
[Nifty option strategies](STRATEGY.md#nifty-option-strategies).

The swing sleeve has its own list, `strategy_execution.swing_fallback`, naming
shipped daily `archive_bars_luau_v1` references (`strategies/<name>.luau` with
`"unit":"day"`). When no accepted swing version has been chosen yet (or when the
desk explicitly picks `fallback:<name>`), the controller builds today's opening
rebalance plan from the first reviewed swing fallback using trailing archived
daily bars. A lane stand-down or a refused accepted swing choice still stores a
protective exit plan instead of falling back.

Every build embeds `strategies/`. The lane workspace holds a read-only copy
under `reference/strategies/`, rewritten when the shipped bytes change.

A failed call, or a failure to read the library, trades nothing and never
halts the book. Each change of failure reason adds one `strategy_failure` row
to the book's `ticks` and one `failure` line with stage `strategy` to
`diagnostics.ndjson`. Every action's outcome is kept in the book's
`strategy_action` table. Gate refusals also go to `execution_refusal` (see
[agent](AGENT.md#execution-refusals)).

## Replay and evaluation

Replay measures what a strategy would have earned on recorded quotes. Every
replay uses original quote receipts. It never interpolates a missing price or
fills a gap with a later quote.

### In the research lane

With `research_tools.candidate_compute.enabled` and
`candidate_compute.strategy.enabled`, the research lane has `backtest`,
`backtest_status`, `backtest_result` and `backtest_cancel`. `backtest` takes a
strategy source, params, a hypothesis, training and selection windows, and a
`dataset_id`. Pass `null` for unused fields that the tool schema allows to be
null.

- A `current_session_features`, `archive_window` or `recent_archive` dataset
  starts a [strategy replay](#strategy-replay) as a background job and answers
  with a `task_id`. A replay of at least two sessions is split into an
  in-sample part and a [held-out part](#the-held-out-part), and only the
  held-out part can register the strategy. Check it with `backtest_status` (`queued`, `running`,
  `finished`, or `abandoned` when the controller stopped before it finished)
  and read the report with `backtest_result`. One worker thread per process
  runs the replays in order: a request queues behind the running job, waits for
  the research compute slot to free and then runs at a lower CPU priority than
  the controller. A queue holds the running replay plus seven waiting ones per
  book and refuses more with `strategy_replay_queue_full`; a replay that never
  gets the slot ends `research_compute_busy` after 15 minutes. The job records
  itself in the research workspace when it finishes. `backtest_cancel` refuses
  a replay.
- `recent_archive` is a rolling archive window over the most recent
  `candidate_compute.strategy.recent_archive_sessions` (3, at most 20) closed
  trading sessions within `max_archive_window_days`. It needs no dated
  dataset. The selection window must fall inside those sessions; the
  `strategy_search` task gives the exact `selection_from_ms` and
  `selection_to_ms`. A replay on the current build replaces an acceptance
  made on an older engine or adapter under the same `strategy_id`.
- `archive_bars` queues a [bar job](#backtest-years-of-archived-bars). Poll
  it with `backtest_status` and read it with `backtest_result`.

When upgrading the planner config, remove the retired keys from
`research_tools.candidate_compute`. Remove `abi`, `replay`, `max_result_bytes`,
`limits`, `helper_path`, `unit_open_files`, `execution`, and `observation`.
Keep `candidate_compute.strategy.abi` for strategy replays. Existing paper
strategy entries carry the previous build's adapter hash. Run a new replay
with this build and use the accepted entry for paper execution.

### Offline commands

To export a closed session's quote tape as a capture, stop the controller and
run:

```sh
nivra scanner-archive --config PAPER_CONFIG --tape --output NEW_DIRECTORY \
  [--key INSTRUMENT_KEY ...]
```

It writes `manifest.json` and `events.jsonl` from the book's original quote
receipts, with their original receipt times. Each `--key` keeps only that
instrument's observations. A full day can exceed the replay input limits, so
pass the keys you test. The manifest counts compacted receipts it skipped and
the `quote_tape_gap` ticks by reason. The output directory must not exist.

Replay an action strategy over the capture with
[`strategy-lab replay-strategy`](#strategy-replay). Reports bind the exact
input hashes and are always new files.

## Registered research jobs

A registered job runs a fixed analysis that an operator reviewed in advance.
Each entry in `research_tools.registrations` pins an `analysis_id`, a
`dataset_id`, the code, runtime and input files by path and SHA-256, and
resource limits. A model picks an analysis and dataset by ID. It cannot supply
code, paths, limits or credentials.

| Tool | Lanes | Effect |
| --- | --- | --- |
| `analysis` | desk, research, review | Queue a registered analysis. Returns a task and revision, not a result |
| `research_status` | desk, research, review | Read the task state |
| `research_result` | desk, research, review | Read the bounded, verified result |
| `research_cancel` | research | Request cancellation of that revision |

The controller runs queued work at a lower priority than desk turns, so a
long analysis never holds a desk turn. A finished task produces one
research event. That event is evidence only. It changes no ranking and
authorizes no fill.

`research_tools.task_ttl_ms` (default six hours, including queue time) limits a
task's life. Each revision is immutable. Nivra never relaunches an interrupted
or ambiguous attempt, and never refunds a quota.

### Worker containment

The research worker claims jobs from the queue. Each job runs
in Bubblewrap inside a transient systemd user unit, with fixed arguments and no
shell, network, home, credentials or trading files. Inputs are read-only, and
`/workspace` is a size-capped tmpfs. CPU, memory, tasks, output and run time
are limited. The queue records job, lease and attempt before launch. Output is
imported only after the unit's cgroup is empty, and only for the exact job and
input hashes. Failed jobs keep their artifacts. Missing containment makes the
worker unavailable, never a plain subprocess.

Archive bar jobs use the same queue, lease, and systemd limits. The trusted
`nivra-analysis` worker reads the archive directly inside its transient systemd
unit and spawns the hardened Luau `bar-worker` child process (rlimits,
Landlock, seccomp). The strategy receives bar batches over binary frames and
has no archive connection, filesystem access or credentials; neither Bubblewrap
nor Python is used.

The `nivra-analysis` runtime supports two registered analyses. `shared_core_backtest_v1` replays an
exact manifest and quote events. `daily_history_summary_v1` gives descriptive,
unadjusted statistics from daily closes exported by
`nivra archive export-daily-history`. See [market data](MARKET_DATA.md#research-from-archived-daily-bars).

### Commands

```sh
nivra research-enqueue --queue QUEUE --catalog CATALOG --request REQUEST
nivra research-accept --result RESULT --code CODE --runtime RUNTIME \
  --input INPUT --split SPLIT --observation OBSERVATION
```

`research-enqueue` only queues a job. `research-accept` judges a finished
result. Neither one activates a strategy.

### Re-register a stale runtime

A registration pins its runtime file by path. If you prune the release
directory that held `nivra-analysis`, the registration fails with
`research_runtime_unreadable`. To fix it, edit the config while no session is
running:

1. Choose a retained path that holds `nivra-analysis`.
2. Update `runtime_file` and `runtime_sha256` in that registration of the
   reviewed planner config. Keep the original config for rollback.
3. Apply it through the reviewed config-apply flow in
   [operations](OPERATIONS.md).
4. Run `nivra preflight --config PAPER_CONFIG` and check for `preflight_ok`.
5. Run `nivra readiness --config PAPER_CONFIG` and check that
   `research.status` is `ready`.

## Arena protocol for developers

The engine still uses campaigns. The new Rust libraries define the next
protocol for cash swing, cash intraday and the three options slots. They do
not change the research loop or register strategies by themselves.

For an existing database, stop campaign writers before the eventual cutover
and call `nivra_store::research_v3::migrate_file` on the SQLite file. It takes
a private SQLite snapshot at `<file>.pre-v3-migrate` before adding the tables.
It refuses to overwrite an existing backup. For an already backed-up
connection from `research_memory::Store::into_connection`, use
`ArenaStore::new`. Both entry points preserve the legacy SQLite schema version
and tables. Import runs once. Later campaign activity would be missing from
the imported counts, so use a disposable copy for development.

Every legacy experiment counts toward cash swing. Minute backtests count
toward cash intraday. Each options slot inherits the entire options count
because the legacy funnel did not identify slots. These trials count as
independent until new return series are available. The exposure ledger
includes campaign ranges and conservatively marks the known history through
2026 for arenas with trials. Check `was_exposed` before describing a range as
untouched. A pinned `nifty_options_minute_2017` block within 2017–2020 is a
historical challenge. Include both historical spread scores when using it.

Use the coordinator lease to reserve evaluations. Recompute families from
common-date returns with `cluster_ledger`. For validation, obtain a grant
with `authorize_validate`, then reserve before reading any data. Outstanding
reservations occupy budget. The family limit rounds down, so a budget below
three permits no looks at the default 40% cap. Use `Gates::alpha` with the
partition budget for the weekly bootstrap. Pass only the gate decision and
reason to the agent. Keep diagnostics in the research record.

A promotion starts in forward testing. Retry pending library registrations
until acknowledged. Replay ordered forward rows through `forward_test` and
report `statistically_confirmed` separately. A demoted or retired version
cannot return to testing. Freeze a new candidate for changed code or parameters.

### Research evaluators

The arena libraries expose common evidence while the campaign coordinator
continues to use its existing tools. Pin the request, data and evaluator
digest for each run. A cancellation returns `decision_preempted` and produces
no partial score.

- `archive_bars::report_evidence` reads the test summary as the first fold.
  Later folds carry cash, marks and the running peak. Only the final fold
  determines remaining positions. The optional instrument split filters
  training and test input before either book or the strategy sees it. The
  source snapshot still covers the full requested window.
- `option_backtest::run_blocks` accepts a primary request and optionally an
  earlier challenge with the same strategy, costs, sizing and spread rules.
  Each block starts fresh. Evidence orders daily results by date, including
  idle sessions, and keeps both spread scores and acceptance per block.
- `minute_replay` is a fast Explore proxy for cash action scripts. Supply a
  pinned instrument master and a prior session of raw minute bars. It ranks
  by the previous observed session's sum of close times volume and intersects
  the top names with the requested tier. Strategies see completed minutes.
  Orders use the first eligible open after the decision delay. The last
  completed bar's volume supplies opening depth. Protection follows open,
  low, high, close. Both spread runs use the paper MIS book. Missing depth
  that prevents square-off invalidates the run.
- Cash intraday validation needs recorded quotes. Autonomous quote manifests
  freeze `decision_latency_ms` and `replay_universe_size` at submission.
  `quote_replay::report_evidence` reads a full stored report and scores the
  held-out leg. It contributes one normal scenario. A doubled-spread score
  requires a separate stress run.
