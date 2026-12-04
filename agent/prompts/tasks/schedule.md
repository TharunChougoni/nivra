# Scheduled strategy review

Goal: keep the right strategy running on each sleeve. The trigger reason says when:
- `open`: the session just opened. Confirm the pre-open choice against the opening gap and breadth.
- `regime_changed`: the intraday regime label changed. Check that the running strategy suits the new regime.
- `pre_close`: the close is near. Judge the day so far; switch only when the evidence says the rest of the session needs it.
- `strategy_search_done`: research finished a strategy search. Check `strategies.eligible` for new accepted versions.

Check:
- `strategies`: `active_strategy_id`, `active_basis`, `eligible`, `active_live_outcomes`, `fallback` and `session_results`, what each strategy that ran today did after costs.
- `regime` and `strategy_health`: fills, net result, idle time, failures.
- `strategies.options`, when present: whether its strategy can still enter today (`status.coverage.spot_bars_from` and the time), and whether the regime suits it.
- `execution_refusals` for actions the gate refused.

Tools: `session`, `prospects`, `decisions`, `strategy_compare`, `strategy_comparison` (a comparison runs in the background over today's quotes; read it in a later turn).

Finish: call `strategy_select` once with the strategy that should run and a short reason. Keep the running one by selecting it again.
