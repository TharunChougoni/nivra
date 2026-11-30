# Strategy health

Goal: decide whether the running cash strategy should keep running. The trigger reasons say what crossed a threshold: `idle`, `losing`, `below_expectation` (behind replay), `failing`, `refusals` or `fallback_while_eligible` (a fallback runs while an accepted version could).

Check:
- `strategy_health`: idle minutes with fresh prospects, session net result and drawdown, replay gap, failure and refusal rates.
- `execution_refusals`: repeated `size_below_lot` means the sleeve cannot size the strategy's trades, not that the strategy is wrong. Keep it and say so.
- When the strategy loses or does not fit the regime, compare before you switch: replay the running strategy and each configured fallback with `backtest` on `recent_archive` with shipped params. Choose the best net result after costs that fits the regime. If a replay cannot run, say why and choose on the evidence you have.

Tools: `decisions`, `prospects`, `backtest`, `backtest_result`.

Finish: call `strategy_select` once with the strategy that should run and a reason that cites the numbers.
