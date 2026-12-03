# Shared quote replay

`nivra-core::historical` streams explicit quote events through the shared paper
execution/fee engine. `nivra` owns data collection, original journals and ledger
commit; neither models nor network calls belong inside the financial engine.

```sh
target/debug/nivra-tools replay-fingerprint
target/debug/nivra-tools replay --manifest FILE --events FILE
```

Manifest: session/warmup, policy, development/training split, virtual historical
clock, seed, dated universe and exact engine/strategy/data/calendar/fee/slippage
bindings. Event NDJSON: chronological `at`, `available_at`, purpose
`protection|screen|entry`, and bounded quote observations with original source/
receipt times, depth, circuit limits and volume. Unknown identities, future
availability, invalid grids and mismatched exact hashes refuse.

The tool hashes while streaming and withholds the report on mismatch. Output
includes fills/fees/turnover, cash, flat realised P&L, drawdown and open exposure;
no missing closing quote is replaced by an invented fill. Engine fingerprints
are exact. Use the original engine to reproduce an old manifest.

The engine fingerprint covers quote freshness, fills, fees, protection, tape
decoding, and sleeve accounting. A manifest with a different engine fingerprint
is rejected with `backtest_engine_binding_mismatch` by `nivra backtest`.

Shared protection walks the bids recorded on each quote. A quote
with only the best bid supplies one level, as in existing typed archive
windows. A protective exit can fill over several receipts and keeps its
original trigger until the position is flat.
Offline reconciliation reports an unknown price match for a sell sweep's
deeper fill when the tape recorded only the best bid.

Cash strategy replay, shadow, and the paper controller use the same rules
for action sizing, fees, held exits, and session close. During a worker call,
the book processes incoming protective receipts before it evaluates the reply.
If a receipt replaces the one the strategy saw, the action loses its quote.
Replay reports an aged receipt as `quote_unavailable`. Paper and shadow
report the same aged receipt as `stale_quote`.

Each book spends its own displayed liquidity. Paper fills carry the original
quote clock so the controller can recover consumed depth after a restart.
Shadow still marks a running window interrupted if the worker restarts.
Historical replay reproduces a run by reading the tape again.

## Offline index futures ledger

Run `nivra-tools futures-ledger --terms TERMS.json --events EVENTS.ndjson`.
The terms file supplies `version: 1`, `capital`, `underlying_key`,
`underlying_symbol`, a dated `calendar`, verified `terms_authority`
(`master_revision`, `master_sha256`, `effective_from`, optional `effective_to`),
and the dated `contracts` for one index family. The book refuses any journal
event outside the effective-date window. Futures collateral belongs to this
book; `SharedWallet` proves cash equity and option sleeves cannot spend
reserved futures collateral. Admission to `replay`, `shadow`, and `paper`
passes through `evaluate_admission` (`execution_authorized` is true only after
`paper` admission), and `build_continuous_series` constructs research-only
series with recorded provenance (`execution_eligible: false`).

Every journal row supplies `id`, `at_ms`, and one `event`. A `margin` event
names the contract, the amount `per_contract`, and its source. An `order`
names the contract, signed `contracts`, a price `limit`, the fees for the
resulting fill, and an executable two-sided `quote`. The book charges the
supplied fees and fills as many whole contracts as the displayed touch allows.
An order cannot close a position and reverse it in the same fill; send the
reverse as its own order. Use separate orders and quotes to close and reopen
a roll. A deficit or
missing dated margin blocks new risk. Reducing orders can still execute.
Realised losses reduce buying power immediately. Realised gains become
available when the journal applies settlement.

A `settlement` supplies the `contract`, `price`, `reference_key`, and
`source`. Use a published contract settlement price for daily variation and
an underlying index close for final settlement. Daily variation settles
closed lots and resets open lots' bases. Expiry clears the position.
Settle every open contract and each day's realised P&L before advancing
to the next session. Recover by replaying committed journal
rows. The book ignores an exact retry and rejects a changed event with the
same ID. See the [NSE Clearing settlement price rules](https://www.nseclearing.in/clearing-settlement/equity-derivatives/settlement-price).

This command verifies accounting from supplied evidence. Controller, archive,
and shadow qualification need dated exchange inputs for contract terms,
margin, fees, and settlement.

Neither synthetic replay nor a declared provenance hash certifies a historical
strategy. Virtual receipts cannot measure real financial latency. All remaining
data/methodology qualification is tracked in
[GitHub Issues](https://github.com/TharunChougoni/nivra/issues).
