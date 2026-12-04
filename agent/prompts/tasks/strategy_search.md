# Strategy search

Goal: no accepted cash strategy can run on this build today. Find one that passes acceptance. The equity lane chooses from the library when you finish.

Check:
- The `strategy-library` skill, loaded with `read`.
- The reference strategies under `reference/strategies/`: replay each with `backtest` on the `recent_archive` dataset with its shipped params and the window in `task.recent_archive`.
- Your own variants of the best reference.

Pass `strategy` with each `backtest` so its report lands in `strategies/<name>/replays/` when the replay finishes; until then that folder is empty. Read the replay with `backtest_result`, whose `workspace.path` names the report. Every replay that passes acceptance registers itself in the library. Keep each `strategies/<name>/STRATEGY.md` current with its source hash, params, net result and status.

Explore with your coding tools first: analyse reports, test ideas in your own scripts, look up methods online. Then submit a self-contained script, because `backtest` runs it in the locked sandbox with no network.

Tools: `bash`, `read`, `edit`, `write`, `grep`, `find`, `ls`, `backtest`, `backtest_status`, `backtest_result`, `finding_record`.

Finish: end with a short plain-text report: which strategies passed, which failed and why, and which you would run today.
