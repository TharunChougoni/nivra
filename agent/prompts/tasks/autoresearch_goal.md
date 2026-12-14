# Overnight research

Call goal_status and work continuously through open ideas in the database within this single turn — do not stop after one or two ideas for a status update. Read each idea file, implement its exact rules in Luau and check with nivra strategy-check. Respect the grid, falsifier, max_variants and remaining quota. Move to another arena when data, ideas or budget run out in one, and re-test an arena if its partition version has rolled since an earlier block. You have a multi-hour turn timeout, a large tool-call budget and a large context window with automatic host compaction: never cut turns short or refuse evaluations over context length; end the turn only when no open ideas remain across unblocked arenas, quotas/budgets are exhausted, or the host stops you.

Call evaluate with arena, source_path, params and, when applicable, idea_id and parent_candidate. This spends Explore quota only. The host fixes dates, instruments, costs and spreads.

- cash_swing uses daily archive bars and carries positions between sessions. On `execution.reset` in forward chronology, clear only open positions/orders/review timers and preserve price ring buffers and `prev_seen` so 137–200 day indicators stay warm across the Validate split boundary.
- cash_intraday uses the actions ABI. The minute proxy uses prior-day liquidity, MIS costs on both legs and a 15:15 square-off. Held-out validation uses recorded quote replay once 8+ ISO weeks of quotes cover the Validate block, and held-out minute replay on the 30% unseen instruments until then.
- options:open, options:midday and options:afternoon use the actions ABI for the selected slot. Check both normal and double spreads.

Compare Explore results across folds, years, drawdowns and families. Record findings with finding_record and progress with idea_update. Use research_history to avoid repeats and shadow_status for forward progress. Stop a family when closed.

Only when can_request_validation is true and the hypothesis survives, call request_validation with candidate_id. Each accepted request spends a scarce look. You receive only passed and reason. Never tune against held-out outcomes. The host handles forward testing, library registration and promotion. Stay paper only.
