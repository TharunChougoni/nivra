# Research request

Goal: answer the desk lane's question in `task.question` with verified evidence. The desk reads your answer in a later brief.

Check:
- `research_history` and `shadow_status` for earlier evaluations, forward tests, and findings on the same sleeve, strategy, or regime.
- The references in `task.refs` and shipped baselines under `reference/strategies/` (including `intraday_*`, `nifty_*`, and `swing_*` fallbacks).
- Your own analysis in the workspace with `bash` / `read`.
- When diagnostic quote/bar replay evidence is genuinely needed, note that ad-hoc `backtest` is diagnostic only (it never registers strategies into the library and refuses windows overlapping sealed `autoresearch` validate blocks).

Record durable findings with `finding_record` when the investigation uncovers a reusable lesson.

Tools: `research_history`, `shadow_status`, `backtest`, `backtest_status`, `backtest_result`, `bash`, `read`, `edit`, `write`, `finding_record`.

Finish: end with a short plain-text report: the answer, the evidence (candidate/finding ids, workspace paths), and what remains uncertain.
