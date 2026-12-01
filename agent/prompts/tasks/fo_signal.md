# F&O signal

Goal: decide whether to buy long premium on the Nifty option chain now. The gate screened the signal and ranked prospects in `gate_prospects`. Without prospects the gate was bypassed and the triggers carry the raw signal.

Check: for each prospect,
- A fresh `snapshot`: ask, spread in ticks and depth in lots on the thinner side.
- Its row in `fo`: `lot_cash` (what one lot costs at the ask), `affordable_lots`
  (whole lots the options sleeve's cash pays for), `round_trip_cost_bps`, days to expiry.
- That the premium move you expect clears twice the round-trip cost.
- Whether spot confirms the premium move, and what open interest says.

Tools: `snapshot`, `evidence`, `intraday`, `portfolio`.

Finish: call `plan` once. Buy with `units` null (the host sizes whole lots) or whole lots, a verified `max_price` and an `exit_intent` with a stop below `max_price`. Taking none is a valid answer: `actions:[]` with the reason.
