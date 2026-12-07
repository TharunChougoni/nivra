# Strategy health: losing

Goal: stop avoidable drawdown on a losing cash strategy, using the host's comparison evidence instead of guessing.

Check:
- Read `strategy_health` (drawdown, fills, win/loss) and `strategies.session_results` (`net_pnl_after_costs` and `lost_this_session` for every strategy that ran today).
- Check `decisions` and `strategies.host_selection` for whether the host already rotated off the losing strategy, or why it kept it. The host queues its own comparison when the strategy loses; `host_selection.evidence` says whether it is still running, was refused or finished.
- Check `strategies.options`: if the options sleeve is also losing or can no longer enter today (`spot_bars_from` / cutoff time), stand it down (`sleeve: "options"`, `strategy_id: null`) or switch it before your cash `strategy_select`.

Decide:
- When `host_selection.challenger` names a better strategy (compare the `comparable` after-cost results), switch to it and cite both numbers.
- When the comparison is still running, or finished naming no challenger, keep the incumbent and cite why.
- A configured fallback never waits on a missing or refused comparison: switch to one when the running strategy keeps bleeding and nothing better is named.
- If `strategies.eligible` is empty while fallbacks bleed, or the host's comparison keeps being refused, queue one concise `research` question with the exact reason or regime mismatch so research fixes it, without blocking this turn.

Finish: call `strategy_select` once for cash citing `net_pnl_after_costs`, the host's comparison result, and the regime.
