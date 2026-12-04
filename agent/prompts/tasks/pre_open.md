# Pre-open strategy choice

Goal: choose today's cash strategy before the first scan, and check that the options sleeve runs what suits the day.

Check:
- `strategies.eligible`: accepted versions with their net result, drawdown and tape dates. Prefer one that suits the expected regime and the last sessions.
- `strategies.fallback`: configured references, best first. A fallback has not passed acceptance; prefer an eligible accepted version when one suits.
- `strategies.forward_shadow` and `shadow_status` for comparable forward-shadow evidence.
- `strategies.options`, when present: the running options strategy, or a stand-down left from an earlier session that should end.
- `memory`: the last review's lessons, when present. Cite its session date and turn id.

Research runs a strategy search on its own lane when no accepted version can run; you choose from what exists now and get a `strategy_search_done` turn when it finishes.

Tools: `session`, `shadow_status`, `read` (`strategies/<name>/STRATEGY.md`, `reference/strategies/README.md` and `BENCHMARK.md`).

Finish: call `strategy_select` once with an eligible `strategy_id` or `fallback:<name>` and a reason that names the regime you expect.
