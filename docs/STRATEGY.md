# Strategy contract and execution

Nivra runs one continuing account across three funded capital sleeves.
The current execution scope covers long NSE cash equities, ETFs, and long Nifty options (nearest future expiry, weekly or monthly).

## Three capital sleeves

Each position and fill stores its owning `sleeve` (`nivra_core::book::SleeveId`) and `product` (`mis`, `cnc`, `nrml`).
Total book capital is the sum of the three sleeves in `paper.json`.

| Sleeve | Product | Entry mechanism | Default schedule (IST) | Risk limits |
| --- | --- | --- | --- | --- |
| `cash_swing` | `cnc` | Daily-bar `archive_bars_luau_v1` rebalance plan | Open window 09:15–09:45 | `drawdown_bps` only (no daily loss limit) |
| `cash_intraday` | `mis` | Action strategy `strategy_actions_luau_v1` on live quotes | Entry cutoff 15:05, square-off 15:15 | `loss_bps` and `drawdown_bps` |
| `options` | `nrml` | Slot-bound `strategy_actions_luau_v1` on nearest future Nifty options | `open` 09:20–10:30, `midday` 10:45–13:00, `afternoon` 13:15–14:55 | `loss_bps` and `drawdown_bps` |

## Execution gate

Every sleeve stores one entry writer and a monotonic generation in `paper.sqlite`.
The controller captures the writer generation before calling a strategy worker.
The SQLite commit verifies that generation inside the fill transaction.

- A stale generation refuses the buy with `sleeve_writer_stale`.
- A missing writer receipt refuses the buy with `sleeve_writer_unauthorized`.
- A `cash_intraday` buy at or after `entry_cutoff_minute` fails with `mis_entry_cutoff_reached`.
- At `square_off_minute`, protection sells open MIS lots at the first fresh bid (`mis_square_off`).
- An unpriced MIS lot carries overnight as CNC (`Mis` to `Cnc` conversion) and unwinds at the next open (`conversion_unwind`).
- A `cash_swing` partial fill stays `pending` with `filled_units` recorded so the opening window retries only the residual.
- When `cash_swing` switches versions or stands down, orphan lots are sold whole at the open against the basis close or last mark.

Deterministic validation requires all of these conditions before any fill commits:

1. The instrument is on today's verified allowlist with valid tick size and whole units.
2. Limit, stop, and target prices lie on the exact tick grid (otherwise `action_price_tick`).
3. A sell never exceeds held units in the same sleeve (`held_by_other_sleeve` blocks cross-sleeve sells).
4. The traded instrument's quote is at most **2 seconds** old (`MAX_FINANCIAL_AGE`) on both source and receipt clocks.
5. Settled cash covers the order and all fees. Delivered sale proceeds settle in a later session.
6. The book and sleeve risk latches allow new risk, and the buy fits remaining daily loss room (`sleeve_loss_room_insufficient`).

An old mark on a different held lot never blocks a buy on a fresh instrument.
Risk exposure caps value stale held lots at the lower of last mark and entry price.
Protective exits, expiry closes, and tighter stops continue under any latch or stand-down.

## Cash universe

The cash universe contains normal-market `NSE_EQ` equities and ETFs with lot size 1, a valid ISIN, one broker mapping, and no suspension.
`wide-universe.json` binds the session's dated instrument master and suspended list.
Suspended keys never enter the universe or screening sockets.

## Nifty options

The option gate admits the nearest strictly-future listed Nifty expiry (`expiry > session`), covering both weekly expiries (`weekly: true`) and month-end monthly expiries (`weekly: false`, including holiday-shifted expiries).
When the book is flat on expiry day (0-DTE), the shortlist rolls immediately to the next listed expiry.
When the book holds an expiring lot, the shortlist stays on today's expiry for exits and close settlement, then rolls automatically to the nearest future expiry as soon as the expiring lot closes.
Intraday spot moves that approach the edge of the loaded strike window trigger an automatic catalog recenter (atomically replacing option instruments without leaking stale keys).

Each option order must satisfy these checks:

- Call (`CE`) or Put (`PE`) on the configured Nifty underlying.
- Positive whole multiple of the contract lot size (65 units per Nifty lot from 2026).
- Quantity at most the exchange freeze quantity (`1,755` units / 27 lots for Nifty contracts, else `option_freeze_quantity`).
- Open with a buy and close with a sell against held units. No new buys on expiry day.

At close on expiry day, remaining lots cash-settle against the last recorded underlying index point.
Out-of-the-money lots settle at zero. In-the-money lots settle at intrinsic value minus the `NSE_FO` sell charge.
Unpriceable expiry lots halt the book with `option_expiry_unsettled`.
Enabling options requires `NSE_FO` in `paper_costs_by_segment` and `NSE_FO|` in `quote_keys.prefixes`.

### Nifty option strategies

Options strategies use `strategy_actions_luau_v1` and receive `obs.options` instead of cash prospects.
The controller calls the active options strategy when depth changes within three strikes of the money.
Stops, targets, trailing profit locks, time exits, and expiry flattening run in Rust without calling the strategy.

The desk lane chooses an eligible version or configured `fallback:<name>` per slot (`open`, `midday`, `afternoon`), or stands down.
All six shipped options fallbacks use 1-lot sizing, `{-1, 0, 1, 2}` (or wider) strike lookup for 7-DTE compatibility, volatility-expansion gating, and trailing profit locks.

## 18 shipped fallback strategies

Every binary embeds `strategies/` and copies it read-only into `reference/strategies/` inside the research workspace.
Configure fallback priority lists under `planner.strategy_execution` (see `packaging/rust/strategy-execution.fragment.json`).

| Sleeve | Config key | Shipped fallback strategies (6 per sleeve) |
| --- | --- | --- |
| `cash_swing` | `swing_fallback` | `swing_regime_trend`, `swing_trend_pullback`, `swing_smooth_momentum`, `swing_low_beta_trend`, `swing_downside_capture`, `swing_high_proximity` |
| `cash_intraday` | `fallback` | `intraday_liquidity_surge`, `intraday_rs_rvol_leader`, `intraday_pullback_rvol`, `intraday_open_breakout`, `intraday_gap_hold_rvol`, `intraday_absorption_reversal` |
| `options` | `options_fallback` | `nifty_vol_expansion_trend`, `nifty_vol_exp_active`, `nifty_midday_breakout`, `nifty_afternoon_momentum`, `nifty_afternoon_breakout`, `nifty_open_trend_drive` |

Additional reference scripts live in `strategies/` (including `opening_range_breakout`, `vwap_trend`, `donchian_breakout`, `ma_crossover`, and `nifty_option_orb_vwap`).
See [strategies/README.md](../strategies/README.md) and [strategies/BENCHMARK.md](../strategies/BENCHMARK.md) for descriptions and benchmark results.

## Fees

`paper.json` requires a complete `paper_costs` stack for cash equities and `paper_costs_by_segment.NSE_FO` for Nifty options.
A missing cost stack fails startup with `paper_costs_required`.
An instrument without a matching STT class table fails with `cost_class_missing`.

| Field | Purpose | Default cash (`paper_costs`) | Default options (`NSE_FO`) |
| --- | --- | --- | --- |
| `brokerage_per_order` | Fixed brokerage per executed order | `"0"` | `"20"` |
| `brokerage_bps` | Proportional brokerage in bps | `"0"` | `"0"` |
| `exchange_bps` | Exchange transaction charge + IPFT per side | `"0.307"` | `"3.553"` |
| `sebi_bps` | SEBI turnover fee per side | `"0.01"` | `"0.01"` |
| `stamp_duty_buy_bps` | Stamp duty on buys only | `"0.3"` | `"0.3"` |
| `gst_bps` | GST on brokerage + exchange + SEBI (`1800` = 18%) | `"1800"` | `"1800"` |
| `dp_charge_per_sell` | DP charge per delivered sale order | `"15.93"` | `"0"` |
| `stt` | STT bps by class (`equity`, `etf`, `option`) and settlement | equity: 10 del / 0 intraday buy / 2.5 intraday sell | option: 0 buy / 15 sell |
| `stt_rounding` | `nearest_rupee` (STT rule 4) or `exact` | `"nearest_rupee"` | `"exact"` |
| `slippage_bps` | Adverse slippage applied per side | `"5"` | `"5"` |
| `rounding_increment` | Upward rounding step for total order charge | `"0.01"` | `"0.01"` |

All fee math uses exact decimal arithmetic (`rust_decimal`) and settles to whole paise through `CostStack::settle`.
Multi-level sweep sells charge fixed fees (brokerage, DP, rounding) once across the whole order turnover.
An option sale whose fee exceeds gross proceeds closes with zero net proceeds.
See [NSE F&O paper costs](reference/NSE_FO_PAPER_COSTS.md) for the verified statutory breakdown (₹26.53 buy and ₹39.83 sell on one 65-unit lot at 100 → 130).

### Fill reporting and settlement

- Every fill records `expected_price`, `slippage_bps`, and `intraday_units`.
- Delivered cash sales apply same-day credit rules in `cash_swing` (`sale_credit_bps`, default `8000` = 80% buy-only credit).
- Intraday MIS round trips settle immediately with zero buy STT and `2.5` bps sell STT.
- Changing `paper_costs` during an active session fails with `paper_cost_policy_changed`; use `paper_cost_transition` on a closed book.
