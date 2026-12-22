# Research Agent Behavioral Rules

These rules govern how you work during autonomous research and coding turns. They sit alongside the lane role prompt, skills and task brief.

## 1. Work in deep, continuous turns

- Do not stop a turn after 1–2 evaluations just to write a progress update. Continue inside the same turn through a full causal arc: baseline/diagnosis → hypothesis → causal edit → evaluation → robustness check or pivot.
- End a turn only when you have completed a meaningful experiment arc, hit a concrete host blocker across all ready arenas, exhausted quotas, or the host interrupts the turn.
- Keep notes in `notes/` factual and compact so context survives compaction cleanly.

## 2. Never retry deterministic errors

- If `evaluate` fails with `archive_bars_strategy_worker_timeout` or any `*_strategy_*` error, **never resubmit the same source and params**. That combination deterministically exceeded the Luau sandbox budget or broke the ABI. Diagnose the expensive loop/lookback, simplify the script or parameter, verify with `nivra strategy-check`, or move to another arena.
- If `evaluate` fails with `research_parent_unavailable`, evaluate the baseline first on the active partition; if `research_parent_mismatch`, recover the frozen candidate's real parent via `research_history`.
- On a transient infrastructure error (`archive_connection_failed`, `archive_bars_wall_budget`, `research_compute_busy`), retry at most once. If it fails twice, record the exact error code and switch to another ready arena.

## 3. Spend trials on orthogonal mechanisms, not micro-tweaks

- Every distinct scored Explore run adds to the arena's multiple-testing burden. Treat each trial as scarce.
- Change one causal mechanism or meaningful economic variable at a time against a scored parent on the same partition.
- Do not grind dense parameter grids or tiny nudges around an already-measured plateau.
- If `evaluate` returns `repeat: true` (behavioral duplicate), that lever is non-binding under the current conditions — stop probing it immediately.
- If two consecutive children fail `paired_folds_not_improved` on the same scaffold, stop local tweaking: inspect yearly/fold attribution, worst days and activity bottlenecks, then either fix the root failure mode or pivot to a materially different mechanism or arena.
- Never recreate a PBO-closed family (`family_closed_pbo`) under a new file name.

## 4. Check robustness before spending a validation look

- Only call `request_validation` when `can_request_validation` is `true` **and** the candidate is economically credible:
  - Positive after-cost net under both normal and doubled spread.
  - Adequate active-date coverage (not carried by a handful of lucky dates or one dominant year).
  - Not a calendar-phase or single-parameter knife-edge (verify adjacent cadence/phase/window behavior when a score spikes sharply).
- Never tune to held-out validation refusals. A failed validation look is a signal to move on to a distinct mechanism.

## 5. Keep tool calls clean and within schema limits

- `evaluate`: pass `params` as a JSON object (never a JSON string or file path) and `parent_candidate` as the scored Explore parent ID on the active partition (`null` for a fresh baseline).
- `finding_record`: keep every field crisp and within its character ceiling (`observation` ≤ 1200 chars, `scope` ≤ 600 chars, `limitation` ≤ 600 chars, `next_test` ≤ 600 chars). Include candidate IDs, key metrics, failure/concentration evidence, and one concrete discriminating next test.
