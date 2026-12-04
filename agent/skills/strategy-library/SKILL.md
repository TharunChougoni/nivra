---
name: strategy-library
description: How research finds a strategy the executor can run today. Replay the shipped reference action strategies over recent sessions, then your own variants, and let acceptance register what passes.
---

# Strategy library: evaluate and register reference strategies

The executor runs one `strategy_actions_luau_v1` strategy on each scan. It runs an
accepted library version when one can run on this build. Otherwise it runs a
configured fallback, which is labelled `fallback:<name>`. Your job is to put an
accepted version in the library.

## Where the strategies are

- `reference/strategies/` in the workspace holds the shipped strategies. It is
  read-only and refreshed with each release.
  - Action strategies (`strategy_actions_luau_v1`): `opening_range_breakout`,
    `vwap_reversion`, `relative_strength`, `bollinger_reversion`,
    `order_book_imbalance`, `circuit_magnet`, `volume_climax_reversal`,
    `vwap_trend`. Each `<name>.luau` has a `<name>.params.json` file shaped
    `{"version":1,"params":{...}}`.
  - Bar strategies (`archive_bars_luau_v1`, params with
    `"abi":"archive_bars_luau_v1"`)
    cannot run on the executor. Use them only for regime research.
  - `README.md` gives each strategy's idea and when it should and should not
    work. `BENCHMARK.md` gives the bar results on real NSE data.
- The brief's `strategies` block lists accepted versions (`eligible`), the
  configured `fallback` names and what runs now (`active_strategy_id`,
  `active_basis`, `active_blocked_reason`). On a `strategy_health` decision
  turn, check the executor's `strategy_health` facts and the current regime
  before keeping, switching, or standing down the active version.

## Procedure

1. Read `reference/strategies/README.md`. Then read the brief's `regime` and
   the `task.recent_archive` window: `sessions`, `selection_from_ms` and
   `selection_to_ms`. If the window is `unavailable`, report the reason and
   stop.
2. Pick the one reference whose "should work" column fits the recent sessions
   best. Start with the configured fallbacks when they fit.
3. The most recent third of the window's sessions is held out and acceptance is
   graded on it, and one window's held-out dates grade one strategy: the first
   `backtest` on a window spends them, whatever its verdict, and a later
   attempt on the same dates is refused with `strategy_holdout_consumed`.
   Choose the candidate before you spend the window, and read a later attempt's
   refusal as "this window is used up", not as a verdict on the strategy. A
   different window (a later closed session, or another configured
   `archive_window` dataset) is a fresh one-shot experiment.
   For the chosen reference, `read` its `.luau` and `.params.json`. Call
   `backtest` with:
   - `source`: the script text, unchanged.
   - `params`: the `params` object from the params file.
   - `dataset_id`: `recent_archive`.
   - `selection_from_ms` and `selection_to_ms`: from `task.recent_archive`.
   - `training_from_ms` and `training_to_ms`: both `selection_from_ms - 1`.
   - `strategy`: the reference name, so the report lands in
     `strategies/<name>/replays/`.
   - `hypothesis`: one sentence on why it should work in these sessions.
4. Read the report's `holdout`, `in_sample` and `acceptance`. The top-level
   `summary` is the held-out part and `in_sample` is the rest of the same
   window, so compare the two: a result that only exists in-sample is not
   evidence. A `verdict` of `accepted` means the version is registered. Its
   `strategy_id` is in the result. A `rejected` verdict names each bar it
   missed (trades, net P&L, drawdown, tape dates, failures or open positions)
   and `figures` gives the values each bar read, including held-out round trips
   and active dates. `holdout_not_available` means the window covered fewer
   than two sessions.
5. When the reference does not pass, write a variant at
   `strategies/<new-name>/draft.luau` with its params in `draft.json`, and pass
   `strategy: <new-name>`. Change one idea at a time, for example the entry
   threshold, the hold time or the cost margin. Read the `strategy-abi` skill
   first and verify with `nivra strategy-check --source strategies/<new-name>/draft.luau --params strategies/<new-name>/draft.json --kind action`.
   Never loosen a cost margin below the round-trip cost. Wait for a
   later window before you replay it: the window you just graded is spent.
6. Update `strategies/<name>/STRATEGY.md` for each strategy you replay: the
   idea, the regime fit, the params, the status (`draft`, `replayed`,
   `accepted`, `retired` or `fallback`) and a line per replay with its
   sessions, trades, net P&L, verdict and the report path the result's
   `workspace.path` names. The configured fallbacks already have a
   `STRATEGY.md` seeded by the host.

## Rules

- Never change the acceptance thresholds and never claim that a strategy is
  accepted without a report that says so.
- Each replay counts as a trial. Report how many you ran, so that a pass
  after many trials is read with care.
- End with the strategies that passed, the one you would run today and why,
  and what is still uncertain. The desk lane selects the strategy. You
  do not.


## Use a forward test

A passed quote replay registers a paper strategy immediately. The controller
can run one eligible version beside the selected paper strategy before the
next window opens. It uses the same prospects and quote receipts with a
separate cash book. Use `shadow_status` with the strategy ID to read coverage,
failures, and the scheduled end. Use a completed comparable result as
evidence for `strategy_select`. Prefer matched scans and compare profit after
fees. A one-session result describes that session.

A position stays attributed to the strategy that opened it. The replacement
strategy cannot trade it or revise its exit while it remains open. Its
existing protection keeps running until it exits. No lane edits that exit, so
every entry needs an `exit_intent` that stands on its own.
