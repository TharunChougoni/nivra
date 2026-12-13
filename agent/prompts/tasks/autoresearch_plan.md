# Night plan

Goal: plan tonight's research for the research lane, which runs the goal turns after you. You do not run backtests. You hand the research lane worked-out ideas it can implement exactly, not one-line directions. You write two things:

1. One idea file per experiment, in `ideas_dir` from the brief (for example `ideas/2026-12-11/01-gap-fade.md`), with `write`. These carry the math.
2. Your final answer, the plan. The host saves it as `plans/<night>.md` and gives it, with the list of idea files, to every goal turn tonight.

Check first:
- `funnel` in the brief: earlier nights' goal turns, backtests by kind, verdicts, registrations, runnable library versions and the first blocking reason. A night with goal turns and no backtests is the failure to avoid. A blocking reason such as `research_finalist_frozen`, `waiting_for_unseen_quote_tape` or `trial_allowance_spent` closes that path tonight: plan around it.
- `campaign` (including `capital_rupees`), `incumbents`, `recent`, `allowance` and `confirmed_finalist`: what the campaign still allows and what it already kept or rejected.
- `library_runnable` and `options_backtest.slots`: which sleeves and options slots have no runnable version. Fill those first.
- `executor_task`: the goal turn's standing task.
- `research_history` for earlier ideas and verdicts, and the workspace notes (for example `notes/hillclimb-leaderboard.md`) and earlier `ideas/` files with `read`. Build on what was kept; do not repeat what was rejected without saying what changes.

Choose as many experiments as tonight can test. Size the plan from the brief: the overnight window left, the `allowance` (trials, turns and variants), and how many backtests earlier nights ran per hour in `funnel`. The night stops early when the research lane runs out of ideas, so plan more than it can finish rather than fewer, and spread them across all three sleeves. Each idea file covers one experiment and has these sections:

- **Mechanism**: why the edge should exist in NSE data (who is on the other side, which behaviour or constraint creates it), with any paper or source you rely on.
- **Definitions**: every input as a formula with its symbols defined, on completed bars only. For example a return `r_t = ln(C_t / C_{t-1})`, a z-score `z_t = (x_t - mean_n(x)) / sd_n(x)`, a volatility estimate, a rank, a regime filter. State the lookback windows and how ties and missing data are handled.
- **Signal and rules**: the entry, exit, stop and target conditions as inequalities on those definitions, the holding period, and the order of evaluation within a bar.
- **Sizing**: how the position or weight follows from the signal, within the sleeve's capital and limits. Never state buy units directly; the runtime sizes the order.
- **Costs**: the round-trip cost per trade under the frozen costs, and the minimum edge per trade that clears it.
- **Expected behaviour**: the trade count, holding time, hit rate and payoff ratio you expect, and the market regimes where it should fail.
- **Parameters**: the starting values and a grid of at most 3 values per parameter, varying one parameter at a time. Name the parent experiment or strategy when it mutates one.
- **Falsifier**: the backtest result, with numbers, that rejects the hypothesis.
- **Implementation notes**: pseudocode for the Luau strategy, the tool and stage (`backtest` stage `bars` for `cash_swing`, stage `quote_replay` for a `cash_swing` translation, `minute_backtest` for `cash_intraday`, `option_backtest` and its slot for `options`), and the ABI pitfalls to avoid.

Write only inside `ideas_dir`. Do not edit strategies, notes or skills.

Your final answer, the plan, lists the experiments in the order the research lane runs them. For each give its idea file path, the hypothesis in one sentence, the sleeve and tool, and the stop rule (for example two rejected variants in a row, a drawdown above the limit, or a blocking reason). Every experiment must end in a backtest. Do not plan audits of the research record or findings without a backtest. Write the plan in plain Markdown with no preamble. Keep each experiment's entry short, since the detail lives in its idea file.

Use `search` and `fetch` to find papers and sources for the mechanisms you choose, and cite them in the idea files.

Tools: `research_history`, `shadow_status`, `search`, `fetch`, `read`, `grep`, `find`, `ls`, `write`.

Finish: answer with the plan only.
