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
- Read `strategies.host_selection`: the host's last cash decision, the
  comparison it read and the reason it stands. `comparable` pairs the
  incumbent's and the challenger's after-cost results on the dates they
  share. When `challenger` names a strategy, cite both results before
  selecting it. Keep the incumbent while the comparison runs and when the host
  names no challenger.

The host queues its own comparisons, at the close and on session losses, and
rotates in code. A switch to an accepted strategy needs the challenger its
comparison named; a fallback or a stand-down does not wait on a missing or
refused comparison. Report any rotation already shown in `decisions`.
Qualification belongs to the research lane's `backtest` tool.

Finish: call `strategy_select` with a reason. The host ratifies the choice
after the turn completes successfully. For
`agent_strategy_select_comparison_held`, keep the incumbent and cite the
reason.
