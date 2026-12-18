---- MODULE ResearchLedger ----
EXTENDS Naturals, FiniteSets
CONSTANTS KeepTrials, UniqueLook, BoundLooks, CodeGrant, LabelExposure, RequireParent, CountInvalid

\* Two candidates, two date blocks, one look then two looks. Reservations
\* count against the cap until the score and look commit together.
VARIABLES part, tried, trials, pending, spent, reads, exposed, fresh, prior, deployed, invalid, claimed
vars == <<part,tried,trials,pending,spent,reads,exposed,fresh,prior,deployed,invalid,claimed>>
Ids == 1..2
Budget == part
Candidates == {t[2]: t \in tried}
Init == /\ part=1 /\ tried={} /\ trials=0 /\ pending={} /\ spent={}
        /\ reads={} /\ exposed={1} /\ fresh={} /\ prior={} /\ deployed=FALSE /\ invalid={} /\ claimed=0
Explore(i) ==
    /\ <<part,i>> \notin tried
    /\ ((RequireParent /\ i=2) => <<part,1>> \in tried)
    /\ tried'=tried \cup {<<part,i>>} /\ trials'=IF i \in Candidates THEN trials ELSE trials+1
    /\ UNCHANGED <<part,pending,spent,reads,exposed,fresh,prior,deployed,invalid,claimed>>
Reserve(i) ==
    /\ <<part,i>> \in tried /\ i \notin pending
    /\ (UniqueLook => <<part,i>> \notin spent)
    /\ (BoundLooks => Cardinality(pending)+Cardinality({x \in spent:x[1]=part}) < Budget)
    /\ pending'=pending \cup {i} /\ claimed'=claimed+1
    /\ exposed'=exposed \cup {part}
    /\ UNCHANGED <<part,tried,trials,spent,reads,fresh,prior,deployed,invalid>>
Read(i) ==
    /\ (CodeGrant => i \in pending) /\ reads'=reads \cup {<<part,i>>}
    /\ UNCHANGED <<part,tried,trials,pending,spent,exposed,fresh,prior,deployed,invalid,claimed>>
Score(i) ==
    /\ i \in pending /\ <<part,i>> \in reads
    /\ pending'=pending \ {i} /\ spent'=spent \cup {<<part,i>>}
    /\ invalid' \in {invalid, invalid \cup {<<part,i>>}}
    /\ UNCHANGED <<part,tried,trials,reads,exposed,fresh,prior,deployed,claimed>>
Roll ==
    /\ part=1 /\ pending={} /\ part'=2
    /\ prior'=exposed
    /\ fresh'=IF LabelExposure THEN {1,2} \ exposed ELSE {1,2}
    /\ UNCHANGED <<tried,trials,pending,spent,reads,exposed,deployed,invalid,claimed>>
Deploy ==
    /\ ~deployed /\ deployed'=TRUE /\ trials'=IF KeepTrials THEN trials ELSE 0
    /\ UNCHANGED <<part,tried,pending,spent,reads,exposed,fresh,prior,invalid,claimed>>
Next == Deploy \/ Roll \/ (\E i \in Ids: Explore(i) \/ Reserve(i) \/ Read(i) \/ Score(i)) \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars
ScoredParent == \A p \in 1..2: <<p,2>> \in tried => <<p,1>> \in tried
LifetimeTrialsMonotone == trials = Cardinality(Candidates)
ClaimCount == claimed = Cardinality(pending) + Cardinality(IF CountInvalid THEN spent ELSE spent \ invalid)
OneLookPerCandidatePerPartition == \A i \in pending: <<part,i>> \notin spent
LooksWithinBudget == Cardinality(pending)+Cardinality({x \in spent:x[1]=part}) <= Budget
ValidateReadsOnlyByCode == reads \subseteq spent \cup ({part} \X pending)
ExposedNeverFreshValidate == fresh \cap prior = {}
====
