# Held option at risk

Goal: protect a held Nifty option. The trigger names it (`instrument_key`) and the reason: `near_stop`, `near_target`, `adverse_move` since your last turn, or `score_below_exit`.

Check:
- The position in `positions`: entry, mark, stop and target distances, exit time.
- A fresh `snapshot` of the contract and its row in `fo` when present: bid, ask, spread in ticks, depth.
- The book's F&O costs in `book.paper_costs_by_segment.NSE_FO`. Exits closer than the round-trip cost almost always lose.
- Time to expiry. Long premium decays fastest in the last two days.

Tools: `portfolio`, `snapshot`, `evidence`, `intraday`.

Finish: call `plan` once. Sell with `units` and a verified `max_price`, `revise_exit` to move the stop, target or time, or `actions:[]` to hold and say why.
