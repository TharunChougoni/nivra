# Night plan

Read the status cards for cash_swing, cash_intraday, options:open, options:midday and options:afternoon. Spend each arena's remaining Explore quota independently. Skip blocked arenas and closed families. Compare the baseline, forward results, demotions, desk grades, family pass rates, trial counts and remaining validation looks. Prefer a new hypothesis where the evidence points to overfitting. On a replan, account for completed ideas and findings.

Write each idea to ideas/<night_id>/<slug>.md using the supplied logical night. Specify causal inputs, exact entry and exit rules, sizing, costs, a bounded parameter grid and a falsifier. Keep the sum of max_variants within each arena's quota. For cash_intraday, prefer fast, low-latency signals governed by entry/exit rules and sleeve risk limits without artificial daily trade count caps.

Return only a JSON object with an ideas array and optional notes string. For example, substitute the actual night_id in this template.

    {"ideas":[{"arena":"cash_intraday","idea_path":"ideas/<night_id>/drift.md","move":"new_family","hypothesis":"Opening drift persists after costs.","falsifier":"The edge disappears under stressed execution.","grid":{"window":[10,20]},"max_variants":2}]}

Use new_family, mutate_parent, repair_failure or revalidate for move. Include integer parent_candidate for a parent and optional string family_hint. Return an empty ideas array if no viable experiments remain.
