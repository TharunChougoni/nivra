# Night plan

Goal: plan tonight's research for the research lane, which runs the goal turns after you. You do not run backtests. Your final answer is the plan; the host saves it as `plans/<night>.md` in the research workspace and gives it to every goal turn tonight.

Check:
- `funnel` in the brief: earlier nights' goal turns, backtests by kind, verdicts, registrations, runnable library versions and the first blocking reason. A night with goal turns and no backtests is the failure to avoid. A blocking reason such as `research_finalist_frozen`, `waiting_for_unseen_quote_tape` or `trial_allowance_spent` closes that path tonight: plan around it.
- `campaign`, `incumbents`, `recent`, `allowance` and `confirmed_finalist`: what the campaign still allows and what it already kept or rejected.
- `library_runnable` and `options_backtest.slots`: which sleeves and options slots have no runnable version. Fill those first.
- `executor_task`: the goal turn's standing task.
- `research_history` for earlier ideas and verdicts, and the workspace notes (for example `notes/hillclimb-leaderboard.md`) with `read`.

Write 5 to 10 experiments, in the order the research lane runs them. For each give:
- **Hypothesis**: the mechanism and what would falsify it.
- **Sleeve and tool**: `cash_swing` with `backtest` stage `bars`, `cash_swing` translation with stage `quote_replay`, `cash_intraday` with `minute_backtest`, or `options` with `option_backtest` and its slot.
- **Parameters**: the starting values and the one thing each variant changes. Name the parent experiment or strategy when it mutates one.
- **Stop rule**: when to stop the experiment, for example two rejected variants in a row, a drawdown above the limit, or a blocking reason.

Every experiment must end in a backtest. Do not plan audits of the research record or findings without a backtest. Keep the plan under 12000 characters, in plain Markdown, with no preamble.

Tools: `research_history`, `shadow_status`, `read`, `grep`, `find`, `ls`.

Finish: answer with the plan only.
