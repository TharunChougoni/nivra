---- MODULE ResearchHistoryLifecycle ----

\* Faithful finite model of:
\*   - packaging/research/load_release.py (load, verify, activate, drop)
\*   - rust/nivra-store/src/market_archive/research_history.rs (read_only, resolve_in, read_daily_batches)
\*
\* Release and partition guards:
\*   AtomicDrop           = TRUE   (load_release.py drops metadata and tables atomically)
\*   ReaderChecksComplete = TRUE   (research_history.rs:160 checks !info.complete)

CONSTANTS
    AtomicDrop,
    ReaderChecksComplete,
    PartitionPinsSource

VARIABLES
    \* Release R1 lifecycle: "absent" | "staged" | "loaded" | "verified" | "active" | "rows_deleted"
    relState,
    relComplete,     \* research_history.releases.complete
    relRowsPresent,  \* research_history.daily_bars has R1's verified rows
    relActive,       \* research_history.active_releases points to R1
    \* Partition state
    configSource,    \* settings.partition.research_history: "public" | "history"
    partitionFrozen,  \* whether partition row exists in research_memory
    partitionSource,  \* frozen manifest.release source: "none" | "public" | "history"
    readPublic,      \* partition ever read public.daily_bars
    readHistory,     \* partition ever read research_history.daily_bars
    observedIncomplete

vars == <<
    relState, relComplete, relRowsPresent, relActive,
    configSource, partitionFrozen, partitionSource, readPublic, readHistory,
    observedIncomplete
>>

Init ==
    /\ relState = "absent"
    /\ relComplete = FALSE
    /\ relRowsPresent = FALSE
    /\ relActive = FALSE
    /\ configSource \in {"public", "history"}
    /\ partitionFrozen = FALSE
    /\ partitionSource = "none"
    /\ readPublic = FALSE
    /\ readHistory = FALSE
    /\ observedIncomplete = FALSE

\* load_release.py:95 - INSERT INTO releases (...) complete defaults to false.
StageRelease ==
    /\ relState = "absent"
    /\ relState' = "staged"
    /\ relComplete' = FALSE
    /\ relRowsPresent' = FALSE
    /\ relActive' = FALSE
    /\ UNCHANGED <<configSource, partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* load_release.py:97-111 - COPY daily_bars into hypertable.
LoadReleaseRows ==
    /\ relState = "staged"
    /\ relState' = "loaded"
    /\ relRowsPresent' = TRUE
    /\ UNCHANGED <<relComplete, relActive, configSource, partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* load_release.py:114 - verify(rid) confirms digests and row counts.
VerifyRelease ==
    /\ relState = "loaded"
    /\ relState' = "verified"
    /\ UNCHANGED <<relComplete, relRowsPresent, relActive, configSource, partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* load_release.py:115 - BEGIN; UPDATE releases SET complete=true; upsert active_releases; COMMIT.
ActivateRelease ==
    /\ relState = "verified"
    /\ relState' = "active"
    /\ relComplete' = TRUE
    /\ relActive' = TRUE
    /\ UNCHANGED <<relRowsPresent, configSource, partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* load_release.py:48-49 - drop(rid) deletes hypertable rows BEFORE active_releases/releases.
DropReleaseHypertables ==
    /\ ~AtomicDrop
    /\ relState = "active"
    /\ relState' = "rows_deleted"
    /\ relRowsPresent' = FALSE
    /\ UNCHANGED <<relComplete, relActive, configSource, partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* load_release.py:50 - DELETE FROM active_releases; DELETE FROM releases.
DropReleaseMetadata ==
    /\ \/ (AtomicDrop /\ relState = "active")
       \/ (~AtomicDrop /\ relState = "rows_deleted")
    /\ relState' = "absent"
    /\ relComplete' = FALSE
    /\ relRowsPresent' = FALSE
    /\ relActive' = FALSE
    /\ UNCHANGED <<configSource, partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* Operator changes settings.partition.research_history in planner config.
ToggleConfigSource ==
    /\ partitionFrozen
    /\ configSource' = IF configSource = "public" THEN "history" ELSE "public"
    /\ UNCHANGED <<relState, relComplete, relRowsPresent, relActive,
                   partitionFrozen, partitionSource, readPublic, readHistory, observedIncomplete>>

\* research_history.rs:121-167 (resolve_in) + 217-303 (read_daily_batches)
\* A reader tries to read research_history (by pinned sha or active_releases).
ReaderReadHistory ==
    /\ relState # "absent"
    /\ (relComplete \/ ~ReaderChecksComplete)
    /\ observedIncomplete' = (observedIncomplete \/ ~(relRowsPresent /\ relState \in {"verified", "active"}))
    /\ UNCHANGED <<relState, relComplete, relRowsPresent, relActive,
                   configSource, partitionFrozen, partitionSource, readPublic, readHistory>>

FreezePartition ==
    /\ ~partitionFrozen
    /\ (configSource = "public" \/ (relActive /\ (relComplete \/ ~ReaderChecksComplete)))
    /\ partitionFrozen' = TRUE
    /\ partitionSource' = configSource
    /\ readPublic' = (readPublic \/ configSource = "public")
    /\ readHistory' = (readHistory \/ configSource = "history")
    /\ observedIncomplete' = (observedIncomplete
                              \/ (configSource = "history" /\ ~(relRowsPresent /\ relState \in {"verified", "active"})))
    /\ UNCHANGED <<relState, relComplete, relRowsPresent, relActive, configSource>>

PartitionRead ==
    /\ partitionFrozen
    /\ LET src == IF PartitionPinsSource THEN partitionSource ELSE configSource
       IN
       /\ (src = "public" \/ (relState # "absent" /\ (relComplete \/ ~ReaderChecksComplete)))
       /\ readPublic' = (readPublic \/ src = "public")
       /\ readHistory' = (readHistory \/ src = "history")
       /\ observedIncomplete' = (observedIncomplete
                                 \/ (src = "history" /\ ~(relRowsPresent /\ relState \in {"verified", "active"})))
    /\ UNCHANGED <<relState, relComplete, relRowsPresent, relActive,
                   configSource, partitionFrozen, partitionSource>>

Next ==
    \/ StageRelease
    \/ LoadReleaseRows
    \/ VerifyRelease
    \/ ActivateRelease
    \/ DropReleaseHypertables
    \/ DropReleaseMetadata
    \/ ToggleConfigSource
    \/ ReaderReadHistory
    \/ FreezePartition
    \/ PartitionRead

Spec == Init /\ [][Next]_vars

\* --- Invariants ---
NoIncompleteReleaseRead == ~observedIncomplete
SingleSourcePerPartition == ~(readPublic /\ readHistory)
====
