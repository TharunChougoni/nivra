# Direction: algorithms first, models as researchers

Nivra runs **model-written algorithms that code executes**. This page describes
that design and why. The [issues](https://github.com/TharunChougoni/nivra/issues)
track each step.

## Why

On 25 November 2026, the model-led book made one round trip in a full session,
from 52 decision turns and 177 entry triggers. A replay of those triggers
against the recorded quotes after paper costs gave these results:

- Buying every trigger lost money: a median of −49 bps over a 15-minute hold,
  and only 35% of trades won.
- Liquid names, and names the gate passed to the decision lane, were positive
  on average but negative at the median. The edge came from a few large winners.
- Adding 60 s of model latency did not change the result.

The edge comes from *which* signals are traded and *how exits are set*. Code
can apply that kind of rule instantly and consistently, and a backtest after
costs can check it. A model judging each trade, about a minute behind the
signal, adds cost and noise without an edge we can measure.

## Design

| Part | Role |
| --- | --- |
| Research lane | Writes strategies (entry rule, size, stop, target, time exit) after the close on the day's recorded quotes, and backtests each one after costs. |
| Acceptance | A deterministic after-cost replay accepts or rejects a strategy and registers accepted versions, hash-pinned, in the strategy library. Paper candidates are eligible as soon as they pass replay. A forward test supplies separate evidence for the equity lane. |
| Forward testing | One reviewed candidate can trade a separate virtual cash book on the same quote receipts as the active paper strategy. The equity lane can use a completed comparison when it selects a version. |
| Strategy switches | The book records the run that opened each strategy position. A replacement strategy leaves inherited positions to their existing protection. |
| Strategy executor | The paper controller runs the active strategy on eligible quote updates. It sends that strategy's actions through the execution gate: identity, cash, fees and quotes no more than 2 s old. |
| Equity lane | Supervises the strategy on the cash and options sleeves. It picks the active strategy before the open, reviews it at the open, on regime changes, on cash health triggers and before the close. |
| Options sleeve | A strategy from `strategy_execution.options_fallback`, chosen by the equity lane, opens long Nifty options in code. Each one is a shipped fallback with no backtest. The host records option chain signals in the archive, and the options shadow replays deterministic rules on that tape. |
| Review lane | Reviews the day after the seal and leaves an agenda for research. |

Deterministic code still owns validation, credentials, cash and fees, fills and
protection. Paper only: nothing here enables live orders.

## Order of work

All six steps landed. Tracked in [#44](https://github.com/TharunChougoni/nivra/issues/44):

1. Exact refusal reasons (#28, execution part), cost rates in the brief
   (#37), and the option spot source (#38).
2. Research after the close every day, and the quote tape it needs (#39).
3. The strategy contract with entry and exit rules, and its after-cost
   replay (#40).
4. The deterministic acceptance check and automatic registration (#41).
5. The strategy executor in the paper controller (#42).
6. Decision lane supervision and gate bypass on cash entries (#43).

Capital stays at ₹5,000 for paper trading. Costs are proportional (brokerage
percentages are below a ₹20 cap at this order size), so the bar is to beat
about 25–40 bps per round trip, including the spread.
