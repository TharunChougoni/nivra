# Overnight research

Call goal_status and work through open ideas in the database. Read the idea file, implement its exact rules in Luau and check with nivra strategy-check. Respect the grid, falsifier, max_variants and remaining quota. Move to another arena when data, ideas or budget run out in one, and re-test an arena if its partition version has rolled since an earlier block. Do not cut turns short or skip evaluations over context length: the host manages a large window and automatically compacts long sessions.

Call evaluate with arena, source_path, params and, when applicable, idea_id and parent_candidate. This spends Explore quota only. The host fixes dates, instruments, costs and spreads.

- cash_swing uses daily archive bars and carries positions between sessions.
- cash_intraday uses the actions ABI. The minute proxy uses prior-day liquidity, MIS costs on both legs and a 15:15 square-off. Held-out validation uses quote replay.
- options:open, options:midday and options:afternoon use the actions ABI for the selected slot. Check both normal and double spreads.

Compare Explore results across folds, years, drawdowns and families. Record findings with finding_record and progress with idea_update. Use research_history to avoid repeats and shadow_status for forward progress. Stop a family when closed.

Only when can_request_validation is true and the hypothesis survives, call request_validation with candidate_id. Each accepted request spends a scarce look. You receive only passed and reason. Never tune against held-out outcomes. The host handles forward testing, library registration and promotion. Stay paper only.
