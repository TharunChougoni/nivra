# Option fill

Goal: settle a Nifty option order that just filled. The trigger's `score` is the number of new option fills.

Check:
- The fill in `fills` and the position it opened or closed in `positions`.
- That a new position carries a stop below entry and a target that clears the round-trip cost.
- The options sleeve's cash in `book.sleeves`.

Tools: `portfolio`, `snapshot`.

Finish: call `plan` once. Use `revise_exit` to fix an exit intent that is missing or too tight, a sell to close, or `actions:[]` when the position stands as filled.
