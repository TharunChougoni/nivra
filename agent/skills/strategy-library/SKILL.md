---
name: strategy-library
description: How Nivra's three paper sleeves, configured fallback baselines, and 5-arena promoted library entries work together.
---

# Strategy library: baselines, promotion, and paper selection

Nivra runs three paper sleeves across five research arenas:
- `cash_intraday` (`strategy_actions_luau_v1`)
- `cash_swing` (`archive_bars_luau_v1`, daily)
- `options:open`, `options:midday`, `options:afternoon` (`strategy_actions_luau_v1`)

Each sleeve runs an owner-pinned or desk-selected eligible/probation library version when one exists, and otherwise runs a configured fallback baseline (`fallback:<name>`).

## Where the shipped baselines live

`reference/strategies/` in the workspace is read-only and refreshed with each build. Always inspect `reference/strategies/README.md` for the full current table:
- **Configured cash intraday fallbacks (`strategy_actions_luau_v1`)**: `intraday_liquidity_surge`, `intraday_rs_rvol_leader`, `intraday_pullback_rvol`, `intraday_open_breakout`, `intraday_gap_hold_rvol`, `intraday_absorption_reversal`. (Older legacy references such as `bollinger_reversion`, `vwap_trend`, `opening_range_breakout`, etc. also remain in `reference/strategies/` for historical reference only.)
- **Configured Nifty options fallbacks (`strategy_actions_luau_v1`, `"sleeve":"options"`)**: `nifty_vol_expansion_trend`, `nifty_vol_exp_active`, `nifty_midday_breakout`, `nifty_afternoon_momentum`, `nifty_afternoon_breakout`, `nifty_open_trend_drive`.
- **Configured cash swing fallbacks (`archive_bars_luau_v1`, daily)**: `swing_regime_trend`, `swing_trend_pullback`, `swing_smooth_momentum`, `swing_low_beta_trend`, `swing_downside_capture`, `swing_high_proximity`.

## How new strategies enter the library (5-arena autoresearch only)

- **Only the 5-arena autonomous research loop registers strategies in the library**:
  1. Explore candidates with `evaluate` inside `autoresearch_goal` turns (verifying first with `nivra strategy-check --source <path> --params <path> --kind <action|bar>`).
  2. Submit strong Explore passes (`can_request_validation: true`) to `request_validation(candidate_id)`.
  3. Passing Validate promotes the candidate through the host outbox (`promotion::flush_library`), registers it in `strategy-library/`, and publishes its rung in `qualification.json` (`probation` when the arena has no eligible version and `probation_when_empty` is enabled, otherwise `candidate` until forward sessions graduate it to `eligible`).
- **Ad-hoc `backtest` does NOT register strategies**: calling `backtest` outside the 5-arena loop produces diagnostic evidence only (`registration: "promotion_required"`) and refuses windows that overlap a sealed autoresearch Validate partition.

## Forward testing and desk selection

- Use `shadow_status` to read each promoted version's forward-test sessions, trades, net P&L, drawdown, and rung state.
- The **desk lane** selects strategies for paper from `desk_menu` via `strategy_select`. The research lane never chooses the running strategy.
- A held position stays attributed to the strategy that opened it and keeps its own protective `exit_intent` until closed.
