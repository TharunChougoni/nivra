---
name: autoresearch
description: "The autonomous research loop: falsifiable ideas, Luau strategies, frozen evaluation, keep rule, trial allowance, and continuous goal-driven hill-climbing. Load it when the brief kind is autoresearch_goal, autoresearch_proposal or autoresearch_interpretation."
---

# Autonomous research loop

Nivra runs a research loop from the seal until 08:30 IST, and all day when the
exchange is closed. Rust owns the record, the clock and the evaluator. You own
one hypothesis and one editable strategy per turn. A recorded rejection is a
good outcome.

## What the host freezes

The campaign in the brief fixes the dates, the universe, the cash sleeve's
capital, the paper costs, the chronological folds and the comparator. You
cannot change them. `backtest` in an autonomous turn takes
only the idea id, the workspace script path, its params and the stage.

Your coding tools (`bash`, `read`, `write`, `edit`, `grep`, `find`, `ls`) and
the internet are yours for exploration in the workspace. The submitted script
still runs in the locked sandbox with no network, so keep it self-contained.
A score you compute yourself is not a trial and not evidence.

## Continuous goal-driven hill-climbing (`autoresearch_goal`)

When the brief kind is `autoresearch_goal`, you run a **continuous autonomous
hill-climbing session** rather than stopping after one experiment. The host
gives you up to a 5-hour window, all research tools (`research_history`,
`idea_record`, `finding_record`, `backtest`, `shadow_status`, `option_compare`)
plus full shell tools (`bash` with `nivra`, `python3`, `numpy`, `pandas`,
`scipy`, `sqlite3`).

1. **Orient once:** Read `research_history` once at the start of the session so
   you know current incumbents, prior winners/losers, and recorded findings. Do
   not re-read skill files repeatedly across iterations.
2. **Explore & design freely:** Use your shell tools to inspect prior reports,
   analyze failure modes, or prototype ideas before spending a trial.
3. **Inline hill-climb loop:** Repeat autonomously without ending the turn:
   - Record a falsifiable hypothesis with `idea_record` (name
     `parent_experiment_id` when mutating an incumbent or refining a promising
     near-miss).
   - Write `strategies/<name>/draft.luau`, `draft.json`, and `STRATEGY.md`, and
     verify with `nivra strategy-check --source ... --params ... --kind bar`.
   - Call `backtest`: in goal mode, `stage: "bars"` runs the full frozen
     evaluator inline (~13 s for 10 years of `nse_daily`) and returns the scored
     verdict (`keep`/`reject`, `net_pnl`, `max_drawdown_bps`, `campaign_progress`)
     immediately in the tool result.
   - Immediately call `finding_record` with what the verdict taught, then decide
     your next move:
     - **Climb:** If an experiment was kept or came close (strong P&L, drawdown
       slightly over limit), mutate one specific mechanism (e.g. volatility
       scaling, exposure throttle, trend/breadth filter, stop/exit rule) to climb
       higher on after-cost return and lower drawdown.
     - **Pivot:** When a family stalls or lacks edge, pivot to a genuinely
       distinct mechanism/family.
4. **End state:** Keep iterating autonomously until
   `campaign_progress.incumbents >= goal.target_incumbents` AND you have
   hill-climbed the strongest incumbent(s) until improvement plateaus — or until
   `trials_left == 0`, `preempted: true`, or the overnight window closes.

## A proposal turn

1. Read `research_history`. Look for the incumbent of the cell you work on,
   earlier losers with the same mechanism and recorded findings.
2. Work on the brief's `slot`:
   - `mutate_incumbent`: change exactly one thing in an incumbent and name it
     as `parent_experiment_id` with comparator `parent`.
   - `revisit_failure`: take a recorded failure and fix its cause with a
     distinct mechanism, not a parameter nudge.
   - `new_family`: a new mechanism in a family with no incumbent. Families in
     `closed_families` had three scored non-improvements; leave them.
3. Call `idea_record` before you write code: the mechanism, what would
   falsify it, the family (`trend`, `reversal`, `breakout` or a new slug) and
   the regime you expect (`trend`, `range` or `unknown`, decided only from
   information available at decision time).
4. Write the Luau strategy at `strategies/<name>/draft.luau`, its params in
   `strategies/<name>/draft.json` and its idea in `strategies/<name>/STRATEGY.md`.
   For stage `bars`, implement `on_bars(at_ms, split, bars, execution, params, state)`
   from `archive_bars_luau_v1` (`bars.len` counts rows of 1-based arrays `bars.id`,
   `open_paise`, `high_paise`, `low_paise`, `close_paise`, `volume`; `execution`
   carries `cash_paise`, `held`, `entry_paise`, and `reset`; return `{ id = id, units = units }`
   targets where `0` exits, or `{}` to hold). For stage `quote_replay`, implement
   `on_observation(obs)` from `strategy_actions_luau_v1`. Read `strategy-abi` and
   verify the draft with `nivra strategy-check --source strategies/<name>/draft.luau --params strategies/<name>/draft.json --kind <bar|action>`
   before submitting.
5. Call `backtest` once. Stage `bars` queues one bounded job and the verdict
   reaches your next turn: end the turn. Stage `quote_replay` replays recorded
   quotes inside the call and returns the verdict; a replay that passes
   acceptance registers in the strategy library as every replay does.

## The keep rule

The host keeps an experiment only when, on identical dates, universe, costs
and capital:

- its pooled net P&L after costs across three chronological folds is strictly
  positive,
- its median paired difference beats cash, its pinned parent and the cell
  incumbent, with wins on at least two folds (ties keep the incumbent),
- its drawdown stays within the acceptance limit, and
- a quote replay ends flat. A bar run marks open holdings at the last close
  and reports the open count.

A keep replaces the cell incumbent. Everything else is recorded and stays
searchable. As the campaign nears its trial cap, the host freezes at most one
finalist and reads two unseen months once before any translation.

## The trial allowance

Every scored variant spends one trial of the campaign allowance (60 by
default), including failed and abandoned runs. Changing a parameter after you
saw a score is a new trial. An identical submission returns the earlier record
and spends nothing. The day also has ceilings on new variants, turns, model
calls and cost. When the allowance or the day's budget is spent, the loop
waits; it never resets the count because a date or a book rolled over.

## An interpretation turn

The verdict in the brief is final. Record what it teaches with
`finding_record`: the observation, where it holds, its limitation and the
next test. Negative and inconclusive findings are as useful as positive ones.
When the status is `invalid` and `repair_allowed` is true, fix the cause in a
new script version and call `backtest` once more with the same idea id. Keep
a line in `strategies/<name>/STRATEGY.md` that cites the experiment and
finding ids. The host keeps each experiment's source, params and verdict in
`experiments/<campaign>/<n>/`.

## Learned procedures

When a procedure worked on two distinct experiments, draft it at
`skills-proposed/<name>/SKILL.md` with `name`, `description` and
`findings: <ids>` frontmatter. A review-lane turn approves or rejects it and
the host installs approved revisions under `skills/`. Shipped skill names are
reserved. Never write a performance claim as a procedure.
