# Strategy health: failing

Goal: immediately move off a strategy that is throwing runtime/script errors so the sleeve stays protected.

Check:
- Read `strategy_health` (`failures`, `script_error`, failure rate) and `decisions` to confirm the active strategy is failing.
- Check `strategies.eligible` first, then `strategies.fallback`, for a healthy alternative that has not failed today.

Decide:
- Do NOT keep a strategy that is actively throwing script/runtime errors when a healthy eligible or fallback strategy is available.
- Switch to the best healthy eligible strategy (or healthy fallback if `eligible` is empty) and cite the failure count/error.
- Queue one bounded `research` question with the exact strategy ID and error message so the script bug gets fixed.

Finish: call `strategy_select` once for cash naming the healthy replacement (or incumbent only if every alternative is also failing) and the exact error observed.
