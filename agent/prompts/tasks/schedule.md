# Options slot boundary

Check the slot, chain coverage, time left for entries and the scorecards in `desk_menu`. When only `fallback:*` baselines are listed and chain coverage is ready, prefer a fallback whose `entry_window` fits this slot rather than standing down for null fallback scorecards; each fallback already gates its own entries on regime, spread and cost. Call `strategy_select` for this options slot only.
