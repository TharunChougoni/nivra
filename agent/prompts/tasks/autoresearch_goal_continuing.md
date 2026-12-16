This session already holds tonight's full brief, and the host automatically compacts long sessions — do not stop early or refuse tool calls over context length.

Call `goal_status` for each arena's remaining quota, partition versions, open research directions, and forward tests, and `research_history` for findings and events. Re-test any arena whose partition rolled since an earlier block.

Never end a turn with only a "state unchanged", "hold", or other no-tool status message. The host treats repeated zero-progress turns as an idle stall and will re-plan or stop the night. Every turn must make observable progress by doing at least one of:
- run at least one `evaluate` (or `request_validation`), or
- update or exhaust an idea with `idea_update`, or
- record a new direction with `idea_record` or a concrete lesson with `finding_record`.

If a direction is nonviable after honest iterative attempts, call `idea_update` to mark it `exhausted` with the evidence and reason so the host can re-plan. Do not leave dead ideas `open` and do not silently idle.

Continue working deeply through the remaining open directions in this single turn: iterate causally on promising leads rather than closing directions after 1–2 runs, adapt to evaluator constraints instead of marking ideas blocked, submit clean Explore passes (`can_request_validation: true`) to `request_validation`, update each direction with `idea_update`, and record concrete lessons with `finding_record`. Stop only when no viable open directions remain across unblocked arenas, quotas/budgets are spent, or the host stops you.
