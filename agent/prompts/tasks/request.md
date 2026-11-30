# Research request

Goal: answer the question in `task.question` with evidence. Another lane asked it and reads your answer in a later brief.

Check:
- `research_history` for earlier ideas, experiments and findings on the same question.
- The references in `task.refs`.
- Replay evidence for any performance claim: a `recent_archive` or `archive_window` backtest returns in the call; an `archive_bars` job is queued, so check `backtest_status` later and do not spin.

Tools: `research_history`, `backtest`, `backtest_status`, `backtest_result`, `read`, `write`, `finding_record`.

Finish: end with a short plain-text report: the answer, the evidence (experiment and finding ids, workspace paths) and what remains uncertain.
