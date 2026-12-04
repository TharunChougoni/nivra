# Strategy health

Goal: decide whether to keep the running cash strategy. The trigger names the reason
for review: `idle`, `losing`, `below_expectation`, `failing`, `refusals` or
`fallback_while_eligible`.

Check:
- Check `strategy_health` for idle time with fresh prospects, drawdown, the
  replay gap, and failure and refusal rates.
- Use `strategies.session_results` and `decisions` for fills, choices, and
  `net_pnl_after_costs`. `lost_this_session` marks a negative result.
- If `execution_refusals` repeatedly reports `size_below_lot`, keep the
  incumbent and cite the sleeve's trade size.
- Before switching on loss or regime, call `strategy_compare` with both
  time bounds set to `null`. Save its task ID and read `strategy_comparison`
  in a later turn. The host freezes the roster and runs all legs on the same
  bounded paper tape.
- If the last comparison was refused, names another incumbent, or is more than
  an hour old, call `strategy_compare` again this turn. Do not cite an old
  refusal as the reason to keep a losing strategy.
- Read `legs` and `retention`. `net_with_open_marks` is each strategy's result
  after costs with its open positions at their last bid. Keep the incumbent
  while the batch runs and when the host names no challenger. When
  `retention.challenger` names a strategy, cite its result and the incumbent's
  after-cost result before selecting it.

The host also rotates on session losses. Once a diagnostic is requested for
the session, the host needs the batch to name a challenger before it rotates.
Report any rotation already shown in `decisions`. Qualification belongs to the
research lane's `backtest` tool.

Finish: call `strategy_select` with a reason. A choice applies after the turn
completes successfully. For `agent_strategy_select_comparison_pending`, read
the named task when it finishes. For
`agent_strategy_select_comparison_held`, keep the incumbent and cite the
reason.
