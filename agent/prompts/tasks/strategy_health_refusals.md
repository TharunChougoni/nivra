# Strategy health: refusals

Goal: separate healthy risk/sizing refusals (keep incumbent) from broken strategy behaviour (diagnose or switch).

Check:
- Read `execution_refusals` by code and count, plus `sleeves` (free cash vs deployed exposure) and `decisions`.

Decide:
- **`sleeve_cash_insufficient` or `size_below_lot`:** These are capital/sizing constraints enforced by the gate (the sleeve is already deployed or the lot exceeds trade size), NOT a strategy bug. Keep the incumbent, cite the exact refusal code and sleeve cash/exposure, and do NOT thrash between strategies for sizing refusals alone.
- **Repeated invalid orders, stale quotes, or strategy-level rejection codes:** Inspect recent `decisions` and `prospects`. If another eligible or fallback strategy suits the current regime better, switch to a fallback, or to an accepted version once `strategies.host_selection` names it as the challenger.
- If a refusal code indicates a host or script defect, queue one bounded `research` question naming the exact code.

Finish: call `strategy_select` once for cash citing the dominant refusal code, counts, and whether it is a sizing constraint or a strategy fault.
