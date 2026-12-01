# Paper mandate

Nivra runs one continuing paper account. It trades long-only NSE cash equities
and ETFs, and buy-only long-premium Nifty weekly options. The objective is
profit. Futures, stock options, short options and live orders are out of scope.

With `strategy_execution` enabled and an accepted active strategy (passing the
AST + model review gate and executing on the persistent hardened Python worker),
the paper controller executes cash strategies on every scan while the pi equity lane
chooses and supervises the strategy and the fno lane trades Nifty options. Only a
completed turn with a validated `TradePlan` reaches the paper plan.
[pi agent lanes](AGENT.md) describes triggers, budgets and evidence. Change the
policy through the reviewed config-apply flow in [operations](OPERATIONS.md).
See [direction](DIRECTION.md).

## Execution gate

Deterministic code validates every intent and commits simulated fills. When
`planner.json` declares a `risk` policy (such as the copyable paper defaults
in [risk.fragment.json](../packaging/rust/risk.fragment.json)), the gate
enforces per-order notional, single-position and correlation-group exposure
caps, rolling buy and stop-widening rate limits, and session daily-loss,
marked-drawdown and per-sleeve loss limits (see
[paper risk policy](ARCHITECTURE.md#paper-risk-policy) and
[configuration](../packaging/rust/CONFIGURATION.md#paper-risk-policy)). When a
loss limit breaches, the book latches into `Reducing only`: new buys and
risk-raising revisions wait while protective exits, expiry closes, planned sells
and tighter stops keep running. Omitting `risk` from `planner.json` or from a
historical replay manifest preserves the legacy uncapped gate. Available cash,
including fees, is always binding.

An action executes only when all of these hold:

- The instrument is on today's validated allowlist, with a verified identity,
  tick size and whole-share or whole-lot quantity. A plan's limit price, stop
  and target must each be a whole number of ticks; an off-tick limit is refused
  with `action_price_tick`.
- A sell is against held units of the same key. There is no shorting or leverage.
- The original quote receipt is no more than **2 seconds** old at execution.
  Scanner or history age never substitutes for this check.
- A held mark in the sleeve the order spends from is no more than **2 seconds**
  old, because that sleeve's equity and risk sizing read it. A stale mark in
  the other sleeve never refuses the order. A protective exit still runs on the
  last recorded mark and keeps its original receipt time.
- Operator controls allow trading.

A model, data or validation failure blocks new trades but does not halt the
book. No deterministic strategy replaces a failed or unavailable model.

### Cash universe

The cash universe is normal-market NSE EQ securities and ETFs with lot size 1,
a valid ISIN, one reviewed broker mapping and no suspension. Missing dated
evidence excludes the instrument or blocks with a reason. Provider tick,
calendar and source caveats are in
[market-source research](reference/MARKET_SOURCE_REVIEW.md).

### Nifty options

The option gate is separate from the cash gate. Only the current-week Nifty
shortlist, resolved from the contract API and the BOD join, is tradeable. Each
option order must:

- be a Call or Put on the configured Nifty underlying,
- be a positive multiple of the contract lot,
- be no larger than the contract's exchange freeze quantity (`130` units for
  the current weekly Nifty contracts). A larger order is refused with
  `option_freeze_quantity` rather than filled past the freeze; split it into
  tranches,
- open with a buy, and close with a sell against held units of the same key.

No option is opened on its expiry day or held past it. On expiry day the
runtime sells at the bid while a fresh executable quote exists. Whatever is
still held at the close is cash-settled from the clock and the contract the
entry recorded, against the expiry day's last recorded index point: an
out-of-the-money lot returns nothing, and an in-the-money lot returns its
intrinsic value less the fee schedule's sell charge. A settlement is journalled
and reported as a settlement, never as a fill. A lot that cannot be settled
halts the book. Cash liquidity, traded-value and circuit screens do not apply
to option premiums.

Each position records the contract its entry traded. A rebuilt shortlist keeps
every held strike: one the chain still lists joins the strike window, and one
the chain no longer lists keeps the entry's own contract. A held strike
therefore stays covered after a spot move or a restart.

Enabling options needs an `NSE_FO` fee entry and an `NSE_FO|` quote-key prefix.

The option universe prepares from the Nifty spot on the index feed
(`index_feeds` must include the underlying key). The spot must be no more than
two seconds old by its original receipt. Until a fresh point arrives, the status
stays `waiting_for_spot`. One lot is the premium times the contract lot size (65 for Nifty), so
a ₹5,000 options sleeve can afford only premiums below about ₹76.

## Fees

The runtime config and offline paper replay manifests need an explicit
`paper_costs` object. A missing policy fails with `paper_costs_required`. The
example policy is:

```json
{"paper_costs":{"per_order":"0.01","buy_bps":"5","sell_bps":"7",
"slippage_bps":"5","rounding_increment":"0.01"}}
```

| Field | Meaning |
| --- | --- |
| `per_order` | Simulated brokerage per order, in rupees |
| `buy_bps`, `sell_bps` | All assumed turnover charges per side, including STT, exchange, GST and stamp. At most 10000 |
| `slippage_bps` | Adverse slippage per side, applied once to the execution price. Below 10000 |
| `rounding_increment` | Upward fee rounding step. `null` means exact fees |

Values are non-negative exact decimals. Prices round adversely to the tick.
These are simulation assumptions, not broker charges. See
[fee research](reference/KOTAK_FEE_REVIEW.md).

Options use a separate `paper_costs_by_segment` entry for `NSE_FO`. The
example config models an Upstox index option order: ₹23.60 per order
(₹20 brokerage with GST), 4.50434 bps on a buy, 19.20434 bps on a sell (0.15%
STT, exchange charge, SEBI fee, GST and stamp duty), 5 bps slippage and a
₹0.01 rounding step. The derivation and its dated sources are in
[F&O paper costs](reference/NSE_FO_PAPER_COSTS.md). A long option spends
`premium × units` plus the F&O fee from the options sleeve. There is no
margin ledger.

Resume refuses a changed policy with `paper_cost_policy_changed`. A new
session may choose new costs. A legacy book without a stored policy needs a
reviewed `paper_cost_transition`. See [operations](OPERATIONS.md).

A sell that fills against several displayed bid levels is still one order.
The `per_order` charge and the rounding step apply once, to the order's whole
executed turnover, and each level pays its own bps share. Every fill of such
an order records the shared charge in `sweep`, holding the order's `turnover`,
`fee` and its `level` and `levels`, so a reloaded book recomputes the one
charge from the persisted fills. An option order whose fee exceeds its
turnover returns zero net proceeds.

### Fill reporting

Each new fill records `expected_price` (the ask for a buy, the bid for a sell)
and `slippage_bps`, the adverse difference from it. `realised_net_pnl_by_fill`
in reports gives null for buys. For a sell it gives proceeds minus fees and the
FIFO cost of the closed lots. It never changes fills or cash. A sell that
filled at several levels reports per fill: the deepest fill carries the
order's fixed charge and rounding residue.

## Research

See [research](RESEARCH.md) for the sandboxed workspace, rankers, action
strategies, after-cost replay, acceptance, registration and research jobs.
