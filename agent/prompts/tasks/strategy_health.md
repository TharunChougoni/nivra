# Strategy health

Goal: decide whether the running cash strategy should keep running. The trigger reasons say what crossed a threshold: `idle`, `losing`, `below_expectation` (behind replay), `failing`, `refusals` or `fallback_while_eligible` (a fallback runs while an accepted version could).

Check:
- `strategy_health`: idle minutes with fresh prospects, session net result and drawdown, replay gap, failure and refusal rates.
- `strategies.session_results`: every strategy that ran this session, its evaluations, action outcomes, fills and `net_pnl_after_costs`. `lost_this_session` marks one whose own after-cost net is negative. `decisions` lists the session's recorded choices with their results.
- `execution_refusals`: repeated `size_below_lot` means the sleeve cannot size the strategy's trades, not that the strategy is wrong. Keep it and say so.
- When the strategy loses or does not fit the regime, compare before you switch: start a `backtest` on `recent_archive` with shipped params for the running strategy and each configured fallback. Replays queue behind the running one and take minutes, so read finished ones with `backtest_result` in a later turn. Choose the best net result after costs that fits the regime.

The host owns the losing rotation:
- When `losing` fires and `strategies.session_results` says the running strategy ran and lost this session, the host has already rotated in this scan: to the first alternative that has not lost this session (a runnable accepted version first, then `strategies.fallback` in order), else to the smallest session loss. That control record carries no turn id and its reason names both after-cost results. If a comparison replay the lane started is still running, the rotation waits and `triggers.ndjson` logs `rotation_deferred`; `strategies.active_strategy_id` still names the running strategy.
- A switch is refused with `agent_strategy_select_comparison_pending` while a replay you started this session is still queued or running; the error names the task ids. Read them with `backtest_status` and choose next turn. Selecting the running strategy again is not a switch and needs no comparison.
- Your choice applies only when this turn completes ok. A failed or abandoned turn changes nothing.

Advice for the choice:
- Regime fit alone is not a reason to keep a strategy that is losing today. A replay that was refused, failed or never ran is missing evidence, not support for the running strategy.
- If every fallback has run and lost this session, prefer the one with the smallest session loss unless a finished replay favours another.
- Switch back to a strategy you left today only with a replay result that favours it.
- The host rotates without spending lane budget. When the brief shows a host rotation you disagree with, say why and select again with the evidence.

Tools: `decisions`, `prospects`, `backtest`, `backtest_status`, `backtest_result`.

Finish: call `strategy_select` once with the strategy that should run and a reason that cites the numbers. If a switch is refused because a comparison replay is still running, keep the running strategy this turn and switch next turn. When you switch, name the strategy you left and its session result.
