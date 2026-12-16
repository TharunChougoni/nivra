# Paper mandate

Nivra runs one continuing paper account. It trades long-only NSE cash equities
and ETFs, and buy-only long-premium Nifty weekly options. The objective is
profit. Futures, stock options, short options and live orders are out of scope.

With `strategy_execution` enabled and an accepted active strategy (passing the
deterministic `luau_static_check` review and executing on the persistent hardened worker),
the paper controller executes cash strategies on every scan while the pi desk lane
chooses and supervises the strategy. The lane's choice from
`strategy_execution.options_fallback`, or the first one listed, opens Nifty
options through the same worker and execution gate (see [Nifty option strategies](#nifty-option-strategies)).
[pi agent lanes](AGENT.md) describes triggers, budgets and evidence. Change the
policy through the reviewed config-apply flow in [operations](OPERATIONS.md).
See [direction](DIRECTION.md).

## Execution gate

The paper book stores one entry writer and a generation for each sleeve. With
`strategy_execution` enabled, the controller assigns cash entry authority to
the resolved strategy, including an eligible fallback. If no strategy resolves,
the cash sleeve stands down, as it does with `strategy_execution` disabled. The
options sleeve has its own writer: the running strategy from `options_fallback`.
With that list empty, `nifty_options` disabled or a lane stand-down in force, its entries stand down. Model lanes have no entry authority of their own. The swing sleeve opens risk only through the session's stored rebalance plan, so its writer is the accepted swing version that wrote that plan. When the sleeve is told to run no version (the lane stood it down, or its chosen version is demoted, disabled or fails its review), the controller stores a protective plan instead: it sells every held swing lot at the open, gated by `max_shortfall_bps` against the lot's last mark, and the next session tries again for any lot it could not sell. A desk that has made no swing choice yet leaves the lots as they are. When the sleeve switches from one swing version to another, the new version's plan comes from its own replay book, which cannot adopt lots it never bought. So its plan also sells, whole and at the open, every held swing lot its replay book does not hold, gated against that symbol's basis close. A plan that cannot price such a lot fails with `swing_plan_orphan_reference_missing`. A depth-limited buy stays pending with its ordered and filled units recorded so the opening window retries only the residual; if the window closes with a partial lot, the next nightly plan emits a delta buy for the underweight units instead of leaving the sleeve stranded.

The controller captures the writer generation before dispatching a worker
call. It checks that generation in the same SQLite
transaction that records the buy outcome. A different generation refuses the
buy with `sleeve_writer_stale`, even if the original writer has returned. A buy
without a receipt for its sleeve and writer gets `sleeve_writer_unauthorized`.
Held-lot protection and expiry handling continue during a writer change.

Deterministic code validates every intent and commits simulated fills. When
the paper config's `planner` declares a `risk` policy (such as the copyable paper defaults
in [risk.fragment.json](../packaging/rust/risk.fragment.json)), the gate
enforces per-order notional, single-position and correlation-group exposure
caps, rolling buy and stop-widening rate limits, and session daily-loss,
marked-drawdown limits, plus each sleeve's own `loss_bps` and `drawdown_bps`
from `sleeves` (see
[paper risk policy](ARCHITECTURE.md#paper-risk-policy) and
[configuration](../packaging/rust/CONFIGURATION.md#paper-risk-policy)). When a
loss limit breaches, its scope latches into `Reducing only`: a book limit
latches every sleeve, a sleeve limit only that sleeve (the swing sleeve has no
session loss limit). In a latched scope new buys and risk-raising revisions
wait while protective exits, expiry closes, planned sells and tighter stops
keep running, and other sleeves keep buying, until a reviewed
`nivra risk-reset` clears the latches. Omitting `risk` from the planner or from a
historical replay manifest preserves the legacy uncapped gate. Settled
available cash, including fees, is always binding: a delivered sale's proceeds
settle in a later session (see [fees](#fees)).

An action executes only when all of these hold:

- The instrument is on today's validated allowlist, with a verified identity,
  tick size and whole-share or whole-lot quantity. A plan's limit price, stop
  and target must each be a whole number of ticks; an off-tick limit is refused
  with `action_price_tick`.
- A sell is against held units of the same key. There is no shorting or leverage.
- The original quote receipt is no more than **2 seconds** old at execution.
  Scanner or history age never substitutes for this check.
- Only the traded instrument needs a fresh quote. A held mark older than
  **2 seconds** on another lot, in any sleeve, never refuses the order. The
  risk gate's exposure caps value such a lot at the lower of its last mark and
  its entry price, so an old gain never buys more room and an old loss still
  shrinks it. The loss and drawdown limits read every lot at its last mark. A
  protective exit still runs on the last recorded mark and keeps its original
  receipt time.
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

The option gate is separate from the cash gate. Only the
shortlist of one Nifty weekly expiry, resolved from the contract API and the BOD
join, is tradeable: the nearest weekly after the session when flat (so weekly
expiry day rolls straight to next week's expiry), or today's expiring weekly
while the book still holds a contract expiring today. Nifty weeklies expire on
Tuesday. Monthly contracts are not weekly and never enter it, so in a monthly
expiry week the shortlist is the following weekly. Each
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
the chain no longer lists keeps the entry's own contract. Protective exits,
planned sells, expiry flattening and close settlement on a held option use that
recorded contract and the configured `NSE_FO` fee schedule right after a restart
or rollover, before the option catalog is prepared; new buys still require a
fresh catalog, and a missing contract or `NSE_FO` fee schedule fails closed.

Enabling options needs an `NSE_FO` fee entry and an `NSE_FO|` quote-key prefix.

The option universe prepares from the Nifty spot on the index feed
(`index_feeds` must include the underlying key). The spot must be no more than
two seconds old by its original receipt. Until a fresh point arrives, the status
stays `waiting_for_spot`. One lot is the premium times the contract lot size (65 for Nifty), so
a ₹5,000 options sleeve can afford only premiums below about ₹76.

### Nifty option strategies

Each build ships two long-option strategies. Both pass the static review and run
in the locked worker, with no network, files or shell. They are fallbacks: they
test the options path end to end on paper and have not passed acceptance. The
tape replay and the shadow cover cash only, so there is no backtest of either.

| Name | Signal on Nifty spot | Contract | Exits |
| --- | --- | --- | --- |
| `nifty_option_orb_vwap` | The last one-minute bar closes outside the first 15 minutes' range, on the same side of the session average and with 5-minute momentum | At the money, else one strike in | 20% premium stop, 35% target, 60 minutes or 15:15 |
| `nifty_option_momentum_pullback` | In a 30-minute trend, spot gives back 20% to 60% of the move and then resumes it | Nearest the money, one strike in to two out | 20% premium stop, 30% target, 45 minutes or 15:15 |

A rise buys a call and a fall buys a put. Both strategies refuse a wide spread,
thin depth, an unaffordable lot, and a target that does not clear three times
the round-trip cost. They cap entries per day and wait 15 minutes after an exit.
The limits are in `strategies/<name>.params.json`.

The index trades no volume, so the "VWAP" filter is the average price of the
session's one-minute spot bars. The host builds the bars from the ticks it
receives and does not reload them. After a restart later than 09:15 the
breakout strategy stays out for the day, and the pullback strategy waits for 30
new bars.

The strategy runs when the depth of a contract within three strikes of the money
changes. It sees only contracts with a quote no more than two seconds old.
Rust then sizes the buy in whole lots from the options sleeve's policy, and the
gate checks the original quote, depth, cash, fees, stop and target again. The
stop, target, time exit and expiry handling run in Rust on each held quote, with
no strategy call.

The mandate admits weekly contracts and no buy on a contract's own expiry day.
When the options sleeve is flat on weekly expiry day, the shortlist rolls to the
next weekly expiry so the sleeve can keep trading; when it still holds an
expiring contract, the shortlist stays on today's expiry for exits and
settlement. In a monthly expiry week it trades the following weekly.

The desk lane chooses which of the configured strategies runs, or stands the
sleeve down. See [who enters option positions](AGENT.md#who-enters-option-positions).

`/api/v1/summary` reports this run under `strategy_execution.options`, with its
own calls, latency, actions, refusals and fills. Its `coverage.reason` says why
the strategy has nothing to act on, for example `option_spot_unavailable` or
`option_lot_unaffordable`.

## Fees

The runtime config and offline paper replay manifests need an explicit
`paper_costs` stack. A missing policy fails with `paper_costs_required`. The
stack names each Indian cash-equity cost the book pays, in statutory parts:

```json
{"paper_costs":{
  "brokerage_per_order":"0.01","brokerage_bps":"0",
  "exchange_bps":"0.307","sebi_bps":"0.01","stamp_duty_buy_bps":"0.3",
  "gst_bps":"1800","dp_charge_per_sell":"15.93",
  "stt":{
    "equity":{"delivery_buy_bps":"10","delivery_sell_bps":"10","intraday_sell_bps":"2.5"},
    "etf":{"delivery_buy_bps":"0","delivery_sell_bps":"0.1","intraday_sell_bps":"2.5"}},
  "stt_rounding":"nearest_rupee",
  "slippage_bps":"5","rounding_increment":"0.01"}}
```

| Field | Meaning |
| --- | --- |
| `brokerage_per_order`, `brokerage_bps` | Brokerage per executed order, and in bps of turnover. A zero-brokerage plan declares `0` |
| `exchange_bps` | Exchange transaction charge and IPFT contribution, each side |
| `sebi_bps` | SEBI turnover fee, each side |
| `stamp_duty_buy_bps` | Stamp duty, buy side only |
| `gst_bps` | GST on brokerage, exchange charge and SEBI fee (`1800` is 18%) |
| `dp_charge_per_sell` | Depository participant charge, once per delivered sale order |
| `stt` | STT in bps per class: a delivery purchase, a delivery sale and a sale without delivery. A purchase always pays the delivery rate |
| `stt_rounding` | `nearest_rupee` rounds STT half upward to the whole rupee (STT rule 4); `exact` charges it as computed |
| `slippage_bps` | Adverse slippage per side, applied once to the execution price. Below 10000 |
| `rounding_increment` | Upward rounding step for the whole order charge. `null` is exact |

Values are non-negative exact decimals, each rate at most 10000. Every
component is exact arithmetic. STT alone follows its statutory rounding rule;
the other components are exact and the order total rounds up to
`rounding_increment`. Prices round adversely to the tick. These are simulation
assumptions, not broker charges. See [fee research](reference/KOTAK_FEE_REVIEW.md).

The statutory class of an instrument selects its STT table: a NSE cash share
(`equity`), an exchange traded fund (`etf`), or an option premium (`option`).
A schedule with no table for the instrument's class refuses the order with
`cost_class_missing`; it never falls back to another class's rate.

A buy is charged the delivery STT because the book cannot know whether the
units will be sold the same session. A sale is classified by the lots it
closes: units bought in the same session pay the intraday STT rate, and units
held from an earlier session pay the delivery rate. A same-session round trip
therefore pays the buy's delivery STT and the sale's intraday STT; the model
never understates a round trip. STT rounds per order, while a real contract
note aggregates a session's trades per scrip, so small orders differ from the
note by up to ₹0.50.

A delivered sale's net proceeds settle in a later session: the book's ledger
holds them at once, but only `sleeve_cash` that has settled can pay for a buy,
so a same-session buy cannot spend them. A sale matched with units bought in
the same session settles at once. The book refuses such a buy with
`insufficient_cash` and reports the settled cash in its facts.

Options use a separate `paper_costs_by_segment` entry for `NSE_FO`, expressed
in the same statutory parts: ₹20 brokerage per order, ₹3.553 per crore of
exchange charge and IPFT, ₹10 per crore of SEBI fee, 0.003% stamp duty on the
buy, 0.15% STT on the sell premium, 18% GST on brokerage, exchange and SEBI,
5 bps slippage and a ₹0.01 rounding step. That reproduces the worked example
in [F&O paper costs](reference/NSE_FO_PAPER_COSTS.md) exactly (₹26.53 on the
buy and ₹39.83 on the sell of one lot bought at 100 and sold at 130). A long
option spends `premium × units` plus the F&O fee from the options sleeve.
There is no margin ledger.

Resume refuses a changed policy with `paper_cost_policy_changed`. A new
session may choose new costs. A legacy book without a stored policy needs a
reviewed `paper_cost_transition`. See [operations](OPERATIONS.md).

A sell that fills against several displayed bid levels is still one order.
The per-order brokerage, the depository charge and the rounding step apply
once, to the order's whole executed turnover, and each level pays its own bps
share. Every fill of such an order records the shared charge in `sweep`,
holding the order's `turnover`, `fee` and its `level` and `levels`, so a
reloaded book recomputes the one charge from the persisted fills. Each fill
also records `intraday_units`, the units of that fill that closed a
same-session lot. An option order whose fee exceeds its turnover returns zero
net proceeds.

### Fill reporting

Each new fill records `expected_price` (the ask for a buy, the bid for a sell)
and `slippage_bps`, the adverse difference from it. `realised_net_pnl_by_fill`
in reports gives null for buys. For a sell it gives proceeds minus fees and the
FIFO cost of the closed lots. It never changes fills or cash. A sell that
filled at several levels reports per fill: the deepest fill carries the
order's fixed charge and rounding residue.

## Research

See [research](RESEARCH.md) for the sandboxed workspace, action
strategies, after-cost replay, acceptance, registration and research jobs.
