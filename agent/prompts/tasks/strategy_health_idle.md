# Strategy health: idle

Goal: determine whether staying flat is correct for the current regime or whether the running strategy is missing valid setups.

Check:
- Read `strategy_health` (idle duration, fresh prospects count, evaluations, actions emitted), `regime`, and `execution_refusals`.
- Read `strategies.options` (if present): check `status.coverage.spot_bars_from` and the current IST time. If the active options strategy can no longer enter today (e.g. `nifty_option_orb_vwap` missed 09:15–09:30 or past 14:00) and another options fallback can still enter, switch options; otherwise stand it down if no valid entry remains.

Decide:
- If the market is `range/low_vol` or `weak` and no strategy would cleanly clear costs, staying idle is disciplined — keep the incumbent and state why.
- If prospects are fresh, the regime is active (`trend`/`high_vol`), and the running strategy is emitting zero valid actions while another eligible or fallback strategy fits the regime: call `strategy_compare` (`from_ms: null, to_ms: null`) so the next turn can grade whether a challenger actually beat the incumbent on today's tape.

Finish: call `strategy_select` once for cash citing idle time, fresh prospect count, regime, and any queued comparison.
