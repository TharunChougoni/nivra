# After the close

Goal: use the closed session to improve tomorrow's strategy evidence. Speed does not matter.

Check:
- Today's review in `task.review`, when present.
- Intraday fills and strategy acceptance over at least three recent NSE sessions with `archive_window` backtests.
- Performance across regimes over a longer training and test period with `archive_bars` jobs. Queue them with `backtest` and read the verified reports when they finish.

Keep each strategy's `strategies/<name>/STRATEGY.md` current with its source hash, costs, net result and status. The host writes your closing report to `journal/<date>/after-close.md`.

Tools: `research_history`, `backtest`, `backtest_status`, `backtest_result`, `bash`, `read`, `edit`, `write`, `finding_record`.

Finish: end with a short plain-text report of what you ran, what passed and what is still queued.
