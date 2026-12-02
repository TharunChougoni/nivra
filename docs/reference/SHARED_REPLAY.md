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

Neither synthetic replay nor a declared provenance hash certifies a historical
strategy. Virtual receipts cannot measure real financial latency. All remaining
data/methodology qualification is tracked in
[GitHub Issues](https://github.com/TharunChougoni/nivra/issues).
