# Research tool examples

Use `evaluate` during autonomous goal turns. The ordinary research lane can
also run diagnostic `backtest` jobs when configured. Use only the tools
offered on the current turn. Diagnostic scores cannot promote a strategy.
Every call takes one JSON object. Use only the fields listed for the tool. `params` is
always a **JSON object**, never a string and never a file path. A strategy
with no parameters uses `{}`.

The examples below use the shipped baselines and the parameter objects from
their `strategies/<name>.params.json` files. A params file may wrap the object
under `"params"` (and add `"abi"`, `"unit"`, `"version"` or `"sleeve"`); pass
only the inner object to a tool. For a strategy you wrote, pass the object
from `strategies/<name>/draft.json`.

## Evaluate a candidate

`evaluate` runs one strategy on its arena's Explore tier and returns the
daily summary, yearly net, worst drawdown, spread scenarios,
the deflated Sharpe gate, the correlation family, trial counts and whether a
validation look may be requested.

Contract:

- `arena`: one of `cash_swing`, `cash_intraday`, `options:open`,
  `options:midday`, `options:afternoon`
- `source_path`: `strategies/<name>/draft.luau`, `scratch/<name>.luau` or a
  shipped baseline `reference/strategies/<name>.luau`
- `params`: strategy parameter object
- `parent_candidate`: `null` for a baseline, or a positive candidate id from
  the same arena

The same source, params and parent on the same partition and evaluator return the
earlier result with `"repeat": true`. A new candidate spends one Explore trial
and one unit of the arena quota for the logical research night. A behavioral
duplicate returns the earlier score and restores the arena quota. It still
uses a night variant reservation.

Use `parent_comparison` to compare the child's trades, drawdown and net with
the parent. The parent must have a scored Explore result on the active
partition and evaluator. For `research_parent_unavailable`, evaluate that
baseline first. For `research_parent_mismatch`, recover the original parent
from `research_history`. The host rejects both before reserving a trial.

### Options baseline

The shipped `nifty_open_trend_drive` parameters:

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

In this hypothetical child, copy candidate 17 into a new folder and implement
a spread check in the Luau before adding `max_spread_bps`. A new parameter
alone has no effect when the code never reads it.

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

`intraday_open_breakout` runs `strategy_actions_luau_v1` on the
`minute_replay` Explore proxy:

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

`params` must be an object. The host returns `research_params_invalid` for a
string, array or `null`.

## Read and record evidence

### `goal_status`

Pass an empty object.

```json
{}
```

Returns tonight's quota left by arena, Explore peaks, recent Explore results,
closed families, forward tests and remaining budget. Use `peak_candidate`
and `tonight_peak_candidate` as IDs for `research_history`. Both refer to
passing Explore results on the active partition and evaluator.

### `research_history`

Read findings and events, optionally filtered by arena, family or candidate:

```json
{
  "arena": "options:open",
  "family": null,
  "candidate_id": 17,
  "before_id": null,
  "limit": 10
}
```

Supply all five keys and use `null` to omit a filter. With
`candidate_id`, the answer also includes the frozen candidate: its source path
and digest, parent, params object and latest scored Explore result.

### `shadow_status`

Read forward tests. Pass a strategy id prefix or `null` for all:

```json
{"strategy_id": null}
```

### `finding_record`

Record one immutable finding for a candidate or a general observation:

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

`kind` is one of `positive`, `negative`, `inconclusive`, `procedure`.

### `request_validation`

Check `can_request_validation` first. If false, read `validation_blocked`.
For example, the family may have reached its limit since a cached pass.
The request checks again at reservation time. A queued look already counts.
Use the candidate ID of a clean Explore pass.

```json
{"candidate_id": 17}
```

The answer is `{"passed": true|false|null, "reason": "..."}`. Refusals
before a reservation cost no look.

## Diagnostic backtests

`backtest` runs a strategy outside the arena protocol and returns a task id.
Both `backtest` and `evaluate` take `params` as a JSON object. The host hashes
it in canonical JSON, so key order does not change the strategy id or the
promotion identity.

### Quote-tape replay

The schema requires every field, so pass `null` for unused optional fields.
Quote replay uses the cash intraday sleeve. This example uses
`intraday_open_breakout`. Replace both selection timestamps with the exact
`recent_archive` window from the current brief. Use an earlier training
window. If a requested range intersects sealed data, stop and use Explore.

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

Replace `CURRENT_SOURCE_TEXT` with the full Luau source; the tool takes the
source text, not a file path. Read the result with:

```json
{"task_id": "replay-0123456789abcdef", "revision": 1}
```

### Archived bar backtest

Pass `dataset_id: "archive_bars"` and an inclusive IST window. This example
uses `donchian_breakout` on daily bars from 2020 through 2024:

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

`training_from_ms`/`training_to_ms` cover 2020-01-01 through 2022-12-31 IST
midnight, and `selection_from_ms`/`selection_to_ms` cover 2023-01-01 through
2024-12-31 IST midnight.

Poll `backtest_status` or read `backtest_result` with the returned task id and
revision:

```json
{"task_id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", "revision": 1}
```

Use `backtest_cancel` in the research lane for an archive bar job.
A quote replay returns `strategy_replay_cancel_unsupported`.
