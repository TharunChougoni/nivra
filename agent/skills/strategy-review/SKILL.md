---
name: strategy-review
description: Post-session checklist for the review lane when auditing a newly promoted or active paper strategy across any sleeve.
---

# Strategy Review Checklist

Run this checklist when reviewing a session with a newly promoted or active paper strategy (`cash_intraday`, `cash_swing`, or `options`). You are read-only: use `list`, `read`, `portfolio`, `decisions`, `evidence`, `intraday`, `session`, and `research_result` to verify facts; never claim a trade or policy change.

## 1. Verify Provenance and Qualification State

- Check `decisions` and `brief.strategies` for which strategy ran in each sleeve/slot (`accepted` library version vs `fallback:<name>`), its `strategy_id`, and its rung/forward-test progress (`forward_tests`).
- If a workspace folder exists under `strategies/<name>/` or `ideas/`, cross-check its recorded hypothesis, params, and recent findings.

## 2. Compare Live Paper Execution Against Expectations

- Inspect `brief.fills`, `brief.positions`, `decisions`, and `portfolio`: compare live trade count, fees, realized P&L, drawdown, and exit reasons (target, stop, time, flatten) per sleeve.
- Check for `execution_refusals` (`stale_quote`, `price_above_max`, `insufficient_cash`, `insufficient_depth`, risk latches) or repeated worker failures that point to bad tick rounding, tight headroom, or sizing issues.

## 3. Check Regime Fit and Concentration

- Note `brief.regime` (`label`, `session_return`, `realised_volatility`, `breadth`, `source`).
- Check whether today's P&L was driven by one outlier trade or consistent setups, and whether any fallback or promoted version struggled in today's regime.

## 4. Write Concrete Next-Session Memory

- Summarize verified **Worked**, **Failed**, and **Open Research Questions** (scoped by arena: `cash_swing`, `cash_intraday`, `options:open`, `options:midday`, `options:afternoon`) so tomorrow's desk lane and tonight's 5-arena research loop act on facts.
