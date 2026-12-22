# Research tool examples

Use `evaluate` during autonomous goal turns.
Use diagnostic `backtest` jobs only when enabled on the current turn.
Diagnostic scores never promote a strategy.

Pass one JSON object per tool call.
Always pass `params` as a JSON object, never as a string or file path.
Use `{}` when a strategy takes no parameters.

The examples below copy exact `params` objects from `strategies/<name>.params.json`.
A params file wraps parameters under `"params"`; pass only that inner object to tools.

## Evaluate a candidate

`evaluate` runs one strategy on the active arena's Explore tier.
It returns daily summaries, yearly net, worst drawdown, spread scenarios, deflated Sharpe gate, correlation family, trial counts, and validation eligibility.

Required fields:

- `arena`: `cash_swing`, `cash_intraday`, `options:open`, `options:midday`, or `options:afternoon`.
- `source_path`: `strategies/<name>/draft.luau`, `scratch/<name>.luau`, or `reference/strategies/<name>.luau`.
- `params`: strategy parameter object.
- `parent_candidate`: `null` for a baseline, or a positive candidate ID from the same arena.

A repeat of the same source, params, and parent on the active partition returns the cached result with `"repeat": true`.
A behavioral duplicate returns the earlier score and restores the arena quota.
Use `parent_comparison` to compare a child against its parent.
For `research_parent_unavailable`, evaluate the baseline first.
For `research_parent_mismatch`, read the original parent ID from `research_history`.

### Options baseline

Shipped `nifty_open_trend_drive` parameters:

```json
{
  "arena": "options:open",
  "source_path": "reference/strategies/nifty_open_trend_drive.luau",
  "params": {
    "first_entry_minute": 560,
    "last_entry_minute": 630,
    "flat_minute": 645,
    "hold_ms": 2400000,
    "stop_bps": 1600,
    "target_bps": 3500,
    "range_minutes": 10,
    "width_bps": 45,
    "expansion_pct": 140,
    "profit_lock_arm_bps": 1500,
    "profit_lock_giveback_bps": 800,
    "profit_lock_floor_bps": 500
  },
  "parent_candidate": null
}
```

For a child candidate, copy candidate `17` into a new folder and add the spread check in Luau before adding `max_spread_bps`:

```json
{
  "arena": "options:open",
  "source_path": "strategies/options_open_spread_filter/draft.luau",
  "params": {
    "first_entry_minute": 560,
    "last_entry_minute": 630,
    "flat_minute": 645,
    "hold_ms": 2400000,
    "stop_bps": 1600,
    "target_bps": 3500,
    "range_minutes": 10,
    "width_bps": 45,
    "expansion_pct": 140,
    "profit_lock_arm_bps": 1500,
    "profit_lock_giveback_bps": 800,
    "profit_lock_floor_bps": 500,
    "max_spread_bps": 6
  },
  "parent_candidate": 17
}
```

### Daily bars (`cash_swing`)

`donchian_breakout` runs `archive_bars_luau_v1` over daily bars:

```json
{
  "arena": "cash_swing",
  "source_path": "reference/strategies/donchian_breakout.luau",
  "params": {
    "capital_rupees": 1000000,
    "cost_bps": 25,
    "entry_bars": 55,
    "exit_bars": 20,
    "history_bars": 60,
    "max_gap": 0.35,
    "min_adv_rupees": 100000000,
    "min_price_rupees": 20,
    "slots": 10
  },
  "parent_candidate": null
}
```

### Cash intraday (`cash_intraday`)

`intraday_open_breakout` runs `strategy_actions_luau_v1` on the `minute_replay` Explore proxy:

```json
{
  "arena": "cash_intraday",
  "source_path": "reference/strategies/intraday_open_breakout.luau",
  "params": {
    "headroom_bps": 6,
    "flat_minute": 905,
    "last_entry_minute": 860,
    "cooldown_ms": 300000,
    "max_spread_bps": 5,
    "trail_arm_bps": 200,
    "trail_drop_bps": 45,
    "loser_cut_ms": 0,
    "loser_cut_bps": 30,
    "exit_slip_bps": 12,
    "conviction_bps": 9000,
    "promotion": {
      "order": "rising",
      "min_move_bps": 35,
      "min_relative_move_bps": 30,
      "min_range_position_bps": 7000,
      "max_volatility_bps": 45,
      "min_price": 100,
      "max_price": 5000
    },
    "hold_ms": 7200000,
    "stop_cooldown_ms": 1800000,
    "loss_exit_bps": -20,
    "max_per_symbol": 2,
    "max_stop_outs_per_symbol": 1,
    "min_runway_ms": 1800000,
    "stop_vol_mult": 8,
    "max_stop_bps": 220
  },
  "parent_candidate": null
}
```

A non-object `params` value returns `research_params_invalid`.

## Read and record evidence

### `goal_status`

Pass an empty object:

```json
{}
```

Returns arena quotas, Explore peaks, recent Explore results, closed families, forward tests, and remaining budget.
Pass `peak_candidate` or `tonight_peak_candidate` to `research_history`.

### `research_history`

Read findings and events with optional filters. Supply all five keys; use `null` to omit a filter:

```json
{
  "arena": "options:open",
  "family": null,
  "candidate_id": 17,
  "before_id": null,
  "limit": 10
}
```

When `candidate_id` is set, the response includes the frozen candidate source path, digest, parent, params, and latest Explore score.

### `shadow_status`

Read forward tests. Pass a strategy ID prefix or `null` for all:

```json
{"strategy_id": null}
```

### `finding_record`

Record one immutable finding (`kind`: `positive`, `negative`, `inconclusive`, or `procedure`; `observation` up to 1,200 chars, `scope`/`limitation`/`next_test` up to 600 chars):

```json
{
  "candidate_id": 17,
  "kind": "inconclusive",
  "observation": "Tighter spread filter cut stress losses but left only four trades.",
  "scope": "options:open Explore partition v1, 2026-01-05 through 2026-06-30",
  "limitation": "Small sample and one expiry regime.",
  "next_test": "Test the same filter on a liquid expiry week or revert to the parent."
}
```

### `request_validation`

Check `can_request_validation` first. Read `validation_blocked` when it is `false`.
Submit a clean Explore pass candidate ID:

```json
{"candidate_id": 17}
```

Returns `{"passed": true|false|null, "reason": "..."}`. Refusals before reservation spend no look.

## Diagnostic backtests

`backtest` runs outside the five-arena protocol and returns a task ID.
Both `backtest` and `evaluate` hash `params` as canonical JSON.

### Quote-tape replay

Supply every field and pass `null` for unused optional fields.
Replace `CURRENT_SOURCE_TEXT` with the full Luau source.
Use the `recent_archive` selection timestamps from the current brief.

```json
{
  "task_key": "cash-open-spread-check",
  "strategy": "intraday_open_breakout",
  "hypothesis": "Measure cost and activity for the opening breakout on closed cash tape.",
  "source": "CURRENT_SOURCE_TEXT",
  "params": {
    "headroom_bps": 6,
    "flat_minute": 905,
    "last_entry_minute": 860,
    "cooldown_ms": 300000,
    "max_spread_bps": 5,
    "trail_arm_bps": 200,
    "trail_drop_bps": 45,
    "loser_cut_ms": 0,
    "loser_cut_bps": 30,
    "exit_slip_bps": 12,
    "conviction_bps": 9000,
    "promotion": {
      "order": "rising",
      "min_move_bps": 35,
      "min_relative_move_bps": 30,
      "min_range_position_bps": 7000,
      "max_volatility_bps": 45,
      "min_price": 100,
      "max_price": 5000
    },
    "hold_ms": 7200000,
    "stop_cooldown_ms": 1800000,
    "loss_exit_bps": -20,
    "max_per_symbol": 2,
    "max_stop_outs_per_symbol": 1,
    "min_runway_ms": 1800000,
    "stop_vol_mult": 8,
    "max_stop_bps": 220
  },
  "dataset_id": "recent_archive",
  "training_from_ms": 1796063400000,
  "training_to_ms": 1796236200000,
  "selection_from_ms": 1796615100000,
  "selection_to_ms": 1796983199999,
  "archive_daily_window": null,
  "as_of_receipt_id": null,
  "archive_bars": null
}
```

Read the result with the returned task ID and revision:

```json
{"task_id": "replay-0123456789abcdef", "revision": 1}
```

### Archived bar backtest

Pass `dataset_id: "archive_bars"` with an inclusive IST window.
This example runs `donchian_breakout` from 2020 through 2024:

```json
{
  "task_key": "swing-donchian-2020-2024",
  "strategy": "donchian_breakout",
  "hypothesis": "Check the shipped 55/20 Donchian baseline over five years.",
  "source": "CURRENT_SOURCE_TEXT",
  "params": {
    "capital_rupees": 1000000,
    "cost_bps": 25,
    "entry_bars": 55,
    "exit_bars": 20,
    "history_bars": 60,
    "max_gap": 0.35,
    "min_adv_rupees": 100000000,
    "min_price_rupees": 20,
    "slots": 10
  },
  "dataset_id": "archive_bars",
  "training_from_ms": 1577817000000,
  "training_to_ms": 1672425000000,
  "selection_from_ms": 1672511400000,
  "selection_to_ms": 1735583400000,
  "archive_daily_window": null,
  "as_of_receipt_id": null,
  "archive_bars": {
    "unit": "day",
    "from": "2020-01-01",
    "to": "2024-12-31",
    "instruments": null
  }
}
```

`training_from_ms` and `training_to_ms` cover 2020-01-01 through 2022-12-31 IST midnight.
`selection_from_ms` and `selection_to_ms` cover 2023-01-01 through 2024-12-31 IST midnight.

Poll `backtest_status` or read `backtest_result`:

```json
{"task_id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", "revision": 1}
```

Use `backtest_cancel` for an archive bar job.
Quote replay returns `strategy_replay_cancel_unsupported`.
