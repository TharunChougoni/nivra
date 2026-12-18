---
name: backtest-methodology
description: "Backtest discipline for Nivra's 5-arena research loop: Explore vs Validate tiers, arena evaluators, costs always on, lookahead/survivorship avoidance, and trial-count/DSR control."
---

# Backtest Methodology

## 5-Arena Evaluators (`evaluate` / `request_validation`)

All strategy qualification goes through the 5-arena `autoresearch` loop (`evaluate` on Explore, `request_validation` on held-out Validate):

- **`cash_swing` (`archive_bars_luau_v1`, daily)**: Evaluates over pinned daily archive bars with CNC delivery costs and settlement rules. On `execution.reset` in forward chronology, clear only open positions/orders/timers and preserve price ring buffers so long lookbacks stay warm across split boundaries.
- **`cash_intraday` (`strategy_actions_luau_v1`)**: Explore uses `minute_replay` (prior-day liquidity, MIS costs on both legs, 15:15 square-off). Note that `minute_replay` supplies `bid_paise`, `ask_paise`, `prospects[].features`, and synthetic spread floors. The quote lacks `last_paise`. Read `session_vwap` in rupees from the prospect features when present — build signals from ABI-guaranteed fields. Held-out Validate uses recorded quote replay when every session is covered across at least eight ISO weeks, and held-out `minute_replay` on the 30% unseen instruments until then.
- **`options:open`, `options:midday`, `options:afternoon` (`strategy_actions_luau_v1`)**: Evaluates Nifty options over pinned option-minute releases for the specific slot under both normal and double spreads, plus a separate historical regime check on Validate.
- Verify syntax, sandbox rules, and contract compliance locally before calling `evaluate`:
  `nivra strategy-check --source <path> --params <path> --kind <action|bar>`

## Diagnostic Ad-Hoc Replays (`backtest`)

- Ad-hoc `backtest` is for one-off diagnostics only; it never registers a strategy into `strategy-library/` and refuses windows overlapping sealed Validate partitions.

## Costs, Bias, and Multiple-Testing Discipline

- **Costs always on**: Every evaluation applies the configured `paper_costs` statutory stack (brokerage, exchange, SEBI, stamp duty, GST, STT, DP charge, slippage, spread). Reject setups whose target cannot clear round-trip spread + costs with margin.
- **No lookahead / no survivorship bias**: Use only information available at `at_ms`. Never assume future closes or hand-pick symbols post-hoc.
- **Deflated Sharpe (DSR) & trial discipline**: Spraying dozens of noisy one-shot scripts inflates effective trial count (`n_eff`) and makes DSR harder for every subsequent candidate to pass. Analyze data in Python first (`bash`), start from economically sound mechanisms or shipped baselines in `reference/strategies/`, keep parameters minimal, and iterate causally on promising leads rather than brute-forcing random guesses.
- **Validate looks are scarce**: Only call `request_validation(candidate_id)` when `evaluate` passes Explore (`can_request_validation: true`) with robust fold/year consistency and clean drawdown.
