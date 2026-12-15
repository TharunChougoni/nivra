# After the close

Goal: diagnose today's sealed session across all three sleeves (`cash_intraday`, `cash_swing`, `options`) and record concrete findings for tonight's 5-arena autonomous research loop.

Check:
- Today's review in `task.review`, when present.
- `research_history` and `shadow_status` for forward-test progress, recent demotions, and earlier findings so you do not duplicate known conclusions.
- Today's paper fills, refusals, regime, and fallback/promoted strategy behavior across sleeves (using `bash` / `read` on workspace notes and `reference/strategies/` as needed).
- Note: only the overnight 5-arena `autoresearch` loop (`evaluate` -> `request_validation` -> promotion outbox) registers and qualifies strategies for paper. Ad-hoc `backtest` runs are exploratory/diagnostic only and never register a strategy into the library.

Record durable, concrete findings (execution drag, regime mismatch, drawdown drivers, missing edge) with `finding_record` so tonight's `autoresearch_plan` turn sees them. The host writes your closing report to `journal/<date>/after-close.md`.

Tools: `research_history`, `shadow_status`, `backtest`, `backtest_status`, `backtest_result`, `bash`, `read`, `edit`, `write`, `finding_record`.

Finish: end with a short plain-text report of what today's session showed, which findings you recorded, and what tonight's 5-arena research loop should investigate.
