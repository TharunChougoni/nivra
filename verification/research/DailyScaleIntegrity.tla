---- MODULE DailyScaleIntegrity ----
\* Faithful finite model of:
\*   - rust/nivra-store/src/market_archive/writer.rs (write_candles, insert_candles, insert_bars)
\*   - rust/nivra-store/src/market_archive/scale.rs (check_daily_write, overlap_rescaled)
\*   - rust/nivra-core/src/corporate/scale.rs (scale_break)
\*
\* Models one instrument with two adjacent trading days {1, 2} and two scales {"old", "new"}.
\* A recorded corporate action on day 2 explains an ("old" -> "new") jump between day 1 and day 2.
\*
\* Two real code paths are modeled faithfully against HEAD (9d890966):
\*   1. Intra-batch mixed scale: scale.rs:108 filters `.filter(|pair| pair[0].1 != pair[1].1)`,
\*      skipping adjacent bars that share the same receipt_id.
\*      Controlled by CheckIntraBatch (FALSE at HEAD).
\*   2. Concurrent disjoint READ COMMITTED writes: writer.rs:383 uses `db.transaction()`
\*      (PostgreSQL default READ COMMITTED) with no per-instrument/table advisory lock.
\*      Tx1 writes day 1 ("old") and Tx2 writes day 2 ("new") concurrently; neither sees the
\*      other's uncommitted bar during check_daily_write, so both commit!
\*      Controlled by SerializeDailyWrites (FALSE at HEAD).

CONSTANTS
    CheckIntraBatch,
    SerializeDailyWrites,
    AllowSingleBatchMixed

VARIABLES
    \* Committed daily_bars: day 1 and day 2 each hold "none" | "old" | "new"
    committed,
    \* Whether a corporate action on day 2 is committed in corporate_actions
    actionRecorded,
    \* Two concurrent write_candles transactions:
    \*   w1 writes day 1 on "old" (receipt 1)
    \*   w2 writes day 2 on "new" (receipt 2)
    \*   states: "idle" | "inserted" | "checked" | "committed" | "aborted"
    w1,
    w2,
    \* Whether one single-receipt mixed batch {1: "old", 2: "new"} was tried
    mixedDone

vars == <<committed, actionRecorded, w1, w2, mixedDone>>

\* Scale break exists between day 1 and day 2 iff both exist on different scales
\* without a recorded corporate action explaining ("old" -> "new").
HasUnrecordedBreak(d1, d2, act) ==
    /\ d1 # "none"
    /\ d2 # "none"
    /\ d1 # d2
    /\ ~(act /\ d1 = "old" /\ d2 = "new")

LockFree ==
    ~SerializeDailyWrites \/ (w1 \notin {"inserted", "checked"} /\ w2 \notin {"inserted", "checked"})

Init ==
    /\ committed = [d \in {1, 2} |-> "none"]
    /\ actionRecorded = FALSE
    /\ w1 = "idle"
    /\ w2 = "idle"
    /\ mixedDone = FALSE

\* Operator imports the corporate action (1:1 bonus / 1:2 split on day 2).
RecordAction ==
    /\ ~actionRecorded
    /\ actionRecorded' = TRUE
    /\ UNCHANGED <<committed, w1, w2, mixedDone>>

\* Single write_candles batch containing both day 1 ("old") and day 2 ("new") under one receipt_id.
\* scale.rs:108 only checks pairs with pair[0].1 != pair[1].1 (different receipt_id).
WriteMixedSingleBatch ==
    /\ AllowSingleBatchMixed
    /\ ~mixedDone
    /\ committed[1] = "none" /\ committed[2] = "none"
    /\ LockFree
    /\ IF CheckIntraBatch /\ HasUnrecordedBreak("old", "new", actionRecorded)
       THEN /\ mixedDone' = TRUE
            /\ UNCHANGED <<committed, actionRecorded, w1, w2>>
       ELSE /\ committed' = [d \in {1, 2} |-> IF d = 1 THEN "old" ELSE "new"]
            /\ mixedDone' = TRUE
            /\ UNCHANGED <<actionRecorded, w1, w2>>

\* Tx1 (write_candles for day 1 on "old"): BEGIN + insert_bars(day 1, "old").
W1Insert ==
    /\ w1 = "idle"
    /\ committed[1] = "none"
    /\ LockFree
    /\ w1' = "inserted"
    /\ UNCHANGED <<committed, actionRecorded, w2, mixedDone>>

\* Tx1 runs check_daily_write under READ COMMITTED: sees its own day 1 ("old") + committed[2].
W1Check ==
    /\ w1 = "inserted"
    /\ IF HasUnrecordedBreak("old", committed[2], actionRecorded)
       THEN w1' = "aborted"
       ELSE w1' = "checked"
    /\ UNCHANGED <<committed, actionRecorded, w2, mixedDone>>

\* Tx1 commits day 1 ("old").
W1Commit ==
    /\ w1 = "checked"
    /\ w1' = "committed"
    /\ committed' = [committed EXCEPT ![1] = "old"]
    /\ UNCHANGED <<actionRecorded, w2, mixedDone>>

\* Tx2 (write_candles for day 2 on "new"): BEGIN + insert_bars(day 2, "new").
W2Insert ==
    /\ w2 = "idle"
    /\ committed[2] = "none"
    /\ LockFree
    /\ w2' = "inserted"
    /\ UNCHANGED <<committed, actionRecorded, w1, mixedDone>>

\* Tx2 runs check_daily_write under READ COMMITTED: sees committed[1] + its own day 2 ("new").
W2Check ==
    /\ w2 = "inserted"
    /\ IF HasUnrecordedBreak(committed[1], "new", actionRecorded)
       THEN w2' = "aborted"
       ELSE w2' = "checked"
    /\ UNCHANGED <<committed, actionRecorded, w1, mixedDone>>

\* Tx2 commits day 2 ("new").
W2Commit ==
    /\ w2 = "checked"
    /\ w2' = "committed"
    /\ committed' = [committed EXCEPT ![2] = "new"]
    /\ UNCHANGED <<actionRecorded, w1, mixedDone>>

Done ==
    /\ w1 \in {"committed", "aborted"} \/ (committed[1] # "none" /\ w1 = "idle")
    /\ w2 \in {"committed", "aborted"} \/ (committed[2] # "none" /\ w2 = "idle")
    /\ (~AllowSingleBatchMixed \/ mixedDone \/ committed[1] # "none" \/ committed[2] # "none")
    /\ actionRecorded
    /\ UNCHANGED vars

Next ==
    \/ RecordAction
    \/ WriteMixedSingleBatch
    \/ W1Insert
    \/ W1Check
    \/ W1Commit
    \/ W2Insert
    \/ W2Check
    \/ W2Commit
    \/ Done

Spec == Init /\ [][Next]_vars

\* --- Invariant ---
\* An unrecorded scale break between adjacent bars is never accepted into daily_bars.
NoMixedScaleAccepted ==
    ~HasUnrecordedBreak(committed[1], committed[2], actionRecorded)
====
