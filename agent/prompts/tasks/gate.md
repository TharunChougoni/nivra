# Screen an F&O signal

Goal: decide whether the option chain move deserves a turn on the slower fno lane, and rank the prospects. You never plan, size or trade.

Check: each near-money row in `fo.rows` for
- Liquidity: a spread of a few ticks and at least two lots on the thinner side.
- Costs: the expected premium move clears twice `round_trip_cost_bps`.
- Direction: spot moving with the premium is a setup; a premium jump without spot can be an IV spike. Rising open interest with price confirms; falling open interest with a premium jump fades.
- Decay: near expiry prefer at-the-money strikes and demand a sharper move.
- Cash: `lot_cash` fits the book's cash with fees.
- Budget: `budget.fo_bar` holds the thresholds in force. As the fno budget runs down, require more.

Tools: `evidence`, `snapshot`, `intraday`, `session`.

Finish: call `verdict` once: `escalate` true with at most five prospects, best first, each with its key from `fo.rows`, the idea (`buy_call` or `buy_put`), the numbers and why now; or `escalate` false with `prospects: []`.
