# Direction

Nivra is building toward an autonomous research and live trading system for Indian equities and Nifty weekly options.
Language models handle research, strategy authoring, and portfolio supervision.
Deterministic Rust code executes approved Luau strategies and owns market feeds, risk controls, statutory fees, and position management.

## Roadmap to live execution

Nivra progresses through three stages:

1. **Deterministic execution foundation:** Build a low-latency Rust runtime with exact Indian cost stacks, real NSE WebSocket data, strict quote freshness, isolated sleeves, and auditable SQLite and TimescaleDB records.
2. **Autonomous research and forward proof (current stage):** Run continuous overnight five-arena research (`Explore` -> `Validate` -> `Forward`) on a realistic paper desk so strategies prove durable after-cost edge across unseen market sessions.
3. **Live trading graduation:** Enable live broker execution behind explicit owner approval once qualified strategies sustain positive risk-adjusted returns across forward sessions.

## Why code executes instead of models

Early paper sessions routed live intraday triggers to a model for trade-by-trade approval.
A replay of 52 turns and 177 entry triggers on 25 November 2026 showed two results:

- Buying every trigger lost money after costs (median -49 bps over 15 minutes, 35% win rate).
- Adding 60 seconds of model latency did not improve outcomes; edge came from signal rules and exit management.

Compiled Luau rules execute in microseconds and replay identically against historical data after costs.
Models add the most value off the hot path: researching market structure, writing and mutating strategies, reviewing sessions, and choosing which qualified strategy runs in each regime.

## System roles

| Component | Role |
| --- | --- |
| Research lane (`research`) | Writes and mutates Luau strategies after the close and evaluates them in the five-arena loop. |
| Arena qualification | Runs deterministic after-cost gates, holdout validation, and Pocock sequential forward tests to graduate eligible versions. |
| Desk lane (`desk`) | Selects an eligible strategy or baseline fallback per sleeve and slot, or stands down when conditions are unfavorable. |
| Strategy executor | Runs active Luau strategies inside persistent hardened workers on live quote updates. |
| Execution gate | Verifies instrument allowlists, cash, statutory fees, risk latches, writer generations, and 2-second quote freshness. |
| Review lane (`review`) | Summarizes closed sessions and writes structured memory for the next trading day. |
| Options sleeve (`options`) | Trades Nifty weekly options across `open`, `midday`, and `afternoon` entry windows. |
| Cash sleeves (`cash_swing`, `cash_intraday`) | Run CNC daily-bar swing portfolios and MIS intraday action strategies in isolated capital ledgers. |

## Core design principles

- **Code owns the hot path:** Validation, cash accounting, statutory fees, fills, protective exits, and risk latches stay deterministic in Rust.
- **Fresh market state:** Executable quotes use original receipt timestamps within a 2-second freshness bound (`MAX_FINANCIAL_AGE`).
- **Real instruments and costs:** Every symbol, lot size, holiday, price, and fee comes from verified exchange and broker records.
- **Sleeve isolation:** Each position and fill binds to its owning `sleeve` (`options`, `cash_intraday`, `cash_swing`) and `product` (`mis`, `cnc`, `nrml`), with independent risk latches and capital tracking.
- **Clean strategy handovers:** Switching strategies leaves inherited positions under their existing protective exits or opening rebalance plans.
- **Tracked work:** Open engineering items live in [GitHub Issues](https://github.com/TharunChougoni/nivra/issues).
