# Strategy health: losing

Goal: stop avoidable drawdown on a losing cash strategy, using graded comparison evidence instead of guessing.

Check:
- Read `strategy_health` (drawdown, fills, win/loss) and `strategies.session_results` (`net_pnl_after_costs` and `lost_this_session` for every strategy that ran today).
- Check `decisions` for whether the host already rotated off a losing strategy, and whether an open `strategy_compare` task from this session is already running or completed.
- Check `strategies.options`: if the options sleeve is also losing or can no longer enter today (`spot_bars_from` / cutoff time), stand it down (`sleeve: "options"`, `strategy_id: null`) or switch it before your cash `strategy_select`.

Decide:
- If a recent comparison (< 60 min old, same incumbent, not refused) finished: call `strategy_comparison` and read `legs` and `retention`.
  - When `retention.challenger` names a better strategy (compare `net_with_open_marks` after costs), switch to it and cite both numbers.
  - When `retention.challenger` is null, keep the incumbent and cite why.
- If no comparison exists for this incumbent, or the last one was refused or is > 60 min old while losses deepen: call `strategy_compare` (`from_ms: null, to_ms: null`) now and keep the incumbent until the next turn reads `strategy_comparison`.
- If `strategy_compare` itself fails repeatedly (e.g. `not_dispatched`) or `strategies.eligible` is empty while fallbacks bleed: queue one concise `research` question with the exact failure reason or regime mismatch so research fixes it, without blocking this turn.

Finish: call `strategy_select` once for cash citing `net_pnl_after_costs`, the comparison task/result, and the regime.
