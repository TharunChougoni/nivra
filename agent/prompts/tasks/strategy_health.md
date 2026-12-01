# Strategy health

Goal: decide whether the running cash strategy should keep running. The trigger reasons say what crossed a threshold: `idle`, `losing`, `below_expectation` (behind replay), `failing`, `refusals` or `fallback_while_eligible` (a fallback runs while an accepted version could).

Check:
- `strategy_health`: idle minutes with fresh prospects, session net result and drawdown, replay gap, failure and refusal rates.
- `strategies.session_results`: every strategy that ran this session, its evaluations, action outcomes, fills and `net_pnl_after_costs`. `lost_this_session` marks one whose own after-cost net is negative. `decisions` lists the session's recorded choices with their results.
- `execution_refusals`: repeated `size_below_lot` means the sleeve cannot size the strategy's trades, not that the strategy is wrong. Keep it and say so.
- When the strategy loses or does not fit the regime, compare before you switch: start a `backtest` on `recent_archive` with shipped params for the running strategy and each configured fallback. Replays run in the background and take minutes, so read finished ones with `backtest_result` in a later turn. Choose the best net result after costs that fits the regime.

When `losing` fired and no finished replay shows the running strategy beating the alternatives after costs, switch:
- Select the next strategy in `strategies.fallback` order that has not already run and lost this session, as `strategies.session_results` shows. An eligible accepted version that suits the regime comes first.
- Regime fit alone is not a reason to keep a strategy that is losing today. A replay that was refused, failed or never ran is missing evidence, not support for the running strategy.
- If every fallback has run and lost this session, select the one with the smallest session loss.
- Switch back to a strategy you left today only with a replay result that favours it.

Tools: `decisions`, `prospects`, `backtest`, `backtest_status`, `backtest_result`.

Finish: call `strategy_select` once with the strategy that should run and a reason that cites the numbers. When you switch, name the strategy you left and its session result.
