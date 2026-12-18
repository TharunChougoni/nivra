# Research verification

Set `TLA2TOOLS` to the absolute path of a TLA+ tools jar. Run
`verification/research/check.sh` with Java and Bash. The script copies the
models into a temporary directory, checks each configuration and requires
each deliberately broken configuration to fail its named invariant.

```mermaid
stateDiagram-v2
    [*] --> Recover
    Recover --> Settle: Lease acquired
    Settle --> Allocate: Drain validations and publish promotions
    Allocate --> Advise: Configured and unclaimed
    Allocate --> Research: No adviser or already claimed
    Advise --> Research: Memo saved or unavailable
    Research --> Research: Score, validation claim or first idle turn
    Research --> Wait: Budget, no quota, peaks, failures or second idle turn
    Wait --> Recover: Next window
```

| Model | Implementation and scope | Bounds |
| --- | --- | --- |
| ResearchScheduler | Coordinator advance, plan claim, progress snapshot, goal peaks and generation fencing of evaluation commits | All 32 ready subsets, one trial per arena, a validation claim on a peak, three turns, two idle turns, a takeover and a weekend transition. A missing memo and a successful memo both enable research. Weak fairness assumes the scheduler runs and turns terminate. |
| ResearchLedger | Store reservation, exposure, scoring and partition rollover | A baseline and a child on two partitions. A scored parent must precede its child on each partition. Assumes a passing Explore for a grant. One and two looks respectively. Lifetime trials count unique candidate identities across rolls. A pending claim turns into one spent look even on an invalid strategy. |
| ResearchPromotion | Validation, dual options release, forward capacity, registration outbox, probation and eligibility | Two candidates, one capacity slot, crash before acknowledgement. Statistical tests are boolean inputs. |
| ArchiveBarsBacktest | Bar simulation, split, embargo, order and cash isolation, intraday square-off | One instrument, six bars and bounded cash. |
| ExitRace | Delayed cash sells in minute replay | One symbol, two exit requests, with and without a holding at signal time and an intervening protective exit. Ignoring the original position wrongly excuses an invalid sell. |
| ResearchHistoryLifecycle | Pinning one archive release across partition reads, loading and dropping | One release and one partition. |
| DailyScaleIntegrity | Corporate action and scale checks during concurrent writes | Two dates, two writers and two scales. |

A finding without a score must leave the idle count higher. Enabling
`CountNotes` instead resets it on the first idle turn. Enabling `RepeatPlan`
allows a second claim after one idle turn. Enabling `LeakScore` exposes a
validation score after a passing trial. Disabling `Fence` lets a stale worker
commit after takeover. Losing trial history on deploy and promoting an
options candidate on only one release also break their respective negative controls. Allowing a child before its baseline violates `ScoredParent`. The ledger checks also reject dropping invalid claims, reading before a grant, overspending, reusing exposed data as fresh and repeating a look.

These are bounded protocol checks. They do not prove Rust refines the model,
predict model choices, verify natural language, or prove profitability. The
scheduler abstracts individual validation scores, market paths, SQL failures,
per-provider billing and the wall clock. The Rust coordinator tests exercise
plain text, missing guidance, repeated evidence, a different held-out Sharpe
and the logical night. The Luau tests and staging replays exercise the ABI
and actual strategy code. Run the [test gate](../../docs/TESTING.md) and
`scripts/qa-run.sh` for those checks. Staging completion means the engines ran.
Read the separate promotion verdict before claiming any candidate qualified.
