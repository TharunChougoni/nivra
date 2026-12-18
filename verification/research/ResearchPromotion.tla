---- MODULE ResearchPromotion ----
EXTENDS Naturals, FiniteSets
CONSTANTS DualRelease, Capacity, EmptyOnly

\* Two competing versions of one representative arena. A promotion row
\* is the outbox. A crash after Write leaves the same key for retry.
Ids == 1..2
VARIABLES state, looks, recent, history, written, ack, options, allow
vars == <<state,looks,recent,history,written,ack,options,allow>>
At(s) == {i \in Ids: state[i]=s}
Init == /\ state=[i \in Ids |-> "explore"] /\ looks={} /\ recent={} /\ history={}
        /\ written={} /\ ack={} /\ options \in BOOLEAN /\ allow \in BOOLEAN
Validate(i) ==
    /\ state[i]="explore" /\ Cardinality(looks)<2 /\ looks'=looks \cup {i}
    /\ \E ok,hist \in BOOLEAN:
        /\ recent'=IF ok THEN recent \cup {i} ELSE recent
        /\ history'=IF hist THEN history \cup {i} ELSE history
        /\ state'=[state EXCEPT ![i]=IF ok /\ (~options \/ hist \/ ~DualRelease) THEN "pass" ELSE "reject"]
    /\ UNCHANGED <<written,ack,options,allow>>
Move(i,to) ==
    /\ state'=[state EXCEPT ![i]=to]
    /\ UNCHANGED <<looks,recent,history,written,ack,options,allow>>
Promote(i) == /\ state[i]="pass" /\ (Capacity => At("forward")={}) /\ Move(i,"forward")
Write(i) == /\ state[i]="forward" /\ i \notin ack
            /\ written'=written \cup {i}
            /\ UNCHANGED <<state,looks,recent,history,ack,options,allow>>
Ack(i) == /\ i \in written /\ ack'=ack \cup {i}
          /\ UNCHANGED <<state,looks,recent,history,written,options,allow>>
Forward(i) == /\ i \in ack /\ state[i]="forward"
              /\ \E to \in {"eligible","demoted","retired"}: Move(i,to)
Next == (\E i \in Ids: Validate(i) \/ Promote(i) \/ Write(i) \/ Ack(i) \/ Forward(i)
                        \/ (state[i]="eligible" /\ Move(i,"demoted"))) \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars
Probation == IF allow /\ (~EmptyOnly \/ At("eligible")={}) THEN At("forward") ELSE {}
ForwardCapacity == Cardinality(At("forward"))<=1
ProbationOnlyWhenArenaEmpty == Probation # {} => At("eligible")={}
NoEligibleWithoutValidatePass == At("eligible") \cup Probation \subseteq
    (looks \cap recent \cap (IF options THEN history ELSE Ids))
OutboxOrder == ack \subseteq written /\ written \subseteq looks
OneBitBudget == Cardinality(looks)<=2 /\ looks=Ids \ At("explore")
====
