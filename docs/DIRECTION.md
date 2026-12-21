# Direction: paper-only algorithmic execution

Nivra executes model-written Luau algorithms through deterministic Rust code.
Models research, write, test, and select strategies.
Models never place orders directly.

## Hard rules

- **Paper only.** Nivra has no live order path and no live broker activation.
- **Secrets stay private.** Never log, print, or commit tokens, `.env*` files, auth state, account payloads, or `data/`.
- **Deterministic ownership.** Rust owns validation, cash, fees, fills, protective exits, and risk latches.
- **Fresh quotes only.** Executable quotes must be at most 2 seconds old (`MAX_FINANCIAL_AGE`) with original receipt timestamps.
- **No invented data.** Never invent instrument identifiers, lot sizes, holidays, or prices.

## Why code executes instead of models

Early paper sessions routed live intraday triggers to a model for trade-by-trade approval.
A replay of 52 turns and 177 entry triggers on 25 November 2026 showed two facts:

- Buying every trigger lost money after costs (median -49 bps over 15 minutes, 35% wins).
- Adding 60 seconds of model latency did not change the outcome; edge came from signal rules and exits.

Code applies rules in microseconds and backtests verify those rules after costs.
Calling a model per trade adds latency, cost, and noise without measurable edge.

## Split of responsibilities

| Component | Role |
| --- | --- |
| Research lane (`research`) | Writes Luau strategies after the close and tests candidates in the five-arena research loop. |
| Arena qualification | Applies deterministic after-cost gates, holdout checks, and Pocock forward tests before marking a version eligible. |
| Desk lane (`desk`) | Selects an eligible strategy or configured fallback per sleeve and slot, or stands down. |
| Strategy executor | Runs the active Luau strategy in a hardened worker on eligible quote updates. |
| Execution gate | Checks instrument allowlist, held units, cash, fees, risk latches, and 2-second quote freshness. |
| Review lane (`review`) | Runs once after the session seal and writes redacted memory for the next session. |
| Options sleeve (`options`) | Runs long-only Nifty weekly option strategies chosen for `open`, `midday`, and `afternoon` slots. |
| Cash sleeves (`cash_swing`, `cash_intraday`) | Run CNC daily-bar swing plans and MIS intraday action strategies in isolated capital ledgers. |

## Core design defaults

- Registered strategies generate paper actions; models research, write, and select them.
- Each position and fill records its owning `sleeve` (`options`, `cash_intraday`, `cash_swing`) and `product` (`mis`, `cnc`, `nrml`).
- A strategy switch leaves inherited positions under their existing protective exits or orphan-sell plans.
- Costs include statutory Indian charges and adverse slippage. Strategies must beat costs and spreads to qualify.
- See [GitHub Issues](https://github.com/TharunChougoni/nivra/issues) for tracked engineering work.
