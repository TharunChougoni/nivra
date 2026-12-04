# Ranker drift

Goal: a live ranker's hit rate drifted from its backtest. The trigger names the ranker (`instrument_key` is `ranker:<name>`) and the gap in `score`.

Check:
- The ranker's experiments and findings in `research_history`.
- A replay over the most recent sessions: is the gap real or a small sample?
- Whether the regime changed since the backtest window.

Tools: `research_history`, `backtest`, `backtest_result`, `bash`, `finding_record`.

Finish: end with a short plain-text report: whether the drift is real, the evidence and what you recorded.
