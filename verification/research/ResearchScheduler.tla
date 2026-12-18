---- MODULE ResearchScheduler ----
EXTENDS Naturals, FiniteSets
CONSTANTS Independent, Weekend, Fence, CountNotes, RepeatPlan, LeakScore

Arenas == 1..5
VARIABLES ready, phase, advised, trials, claims, peaks, idle, quiet, turns,
          night, sealed, generation, worker, stale, visible
vars == <<ready,phase,advised,trials,claims,peaks,idle,quiet,turns,
          night,sealed,generation,worker,stale,visible>>
Init ==
    /\ ready \in SUBSET Arenas /\ phase \in {"advise","work"}
    /\ advised=0 /\ trials={} /\ claims={} /\ peaks={}
    /\ idle=0 /\ quiet=0 /\ turns=0 /\ night=1 /\ sealed=1
    /\ generation=1 /\ worker=1 /\ stale=FALSE /\ visible={}
Stopped == idle>=2 \/ turns>=3 \/ trials=ready \/ peaks=ready
\* A durable claim precedes dispatch. A crash, empty answer or outage
\* leaves no memo and the very same path into research.
Advise ==
    /\ phase="advise" /\ advised'=advised+1 /\ phase'="work"
    /\ UNCHANGED <<trials,claims,peaks,idle,quiet,turns,visible>>
Goal ==
    /\ phase="work" /\ ~Stopped /\ (Independent \/ ready=Arenas)
    /\ turns'=turns+1
    /\ \/ /\ \E i \in ready \ trials:
                  /\ trials'=trials \cup {i}
                  /\ peaks' \in {peaks,peaks \cup {i}}
                  /\ visible'=visible \cup {<<"explore",i>>}
          /\ UNCHANGED claims /\ idle'=0 /\ quiet'=0
       \/ /\ \E i \in peaks \ claims:
                  /\ claims'=claims \cup {i}
                  /\ visible'=IF LeakScore THEN visible \cup {<<"validate",i>>} ELSE visible
          /\ UNCHANGED <<trials,peaks>> /\ idle'=0 /\ quiet'=0
       \/ /\ UNCHANGED <<trials,peaks,claims,visible>>
          /\ quiet'=quiet+1 /\ idle'=IF CountNotes THEN 0 ELSE idle+1
    /\ phase'=IF RepeatPlan /\ idle'=1 THEN "advise" ELSE "work"
    /\ UNCHANGED advised
Schedule ==
    /\ night=1
    /\ \/ /\ ~Stopped /\ (Advise \/ Goal) /\ UNCHANGED <<night,sealed>>
       \/ /\ Stopped /\ night'=2 /\ sealed'=IF Weekend THEN sealed ELSE sealed+1
          /\ UNCHANGED <<phase,advised,trials,claims,peaks,idle,quiet,turns,visible>>
    /\ UNCHANGED <<ready,generation,worker,stale>>
Takeover == /\ generation=1 /\ generation'=2
            /\ UNCHANGED <<ready,phase,advised,trials,claims,peaks,idle,quiet,
                           turns,night,sealed,worker,stale,visible>>
Commit == /\ (Fence => worker=generation) /\ stale'=(worker # generation)
          /\ UNCHANGED <<ready,phase,advised,trials,claims,peaks,idle,quiet,
                         turns,night,sealed,generation,worker,visible>>
Next == Schedule \/ Takeover \/ Commit \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Schedule)
ReadyNotStalled == (night=1 /\ phase="work" /\ ~Stopped) => ENABLED Goal
WeekendKeepsSeal == sealed=1
StaleLeaseCannotCommit == ~stale
OneBrief == advised<=1
IdleRequiresEvidence == idle=quiet /\ idle<=2
Budget == trials \subseteq ready /\ claims \subseteq peaks /\ peaks \subseteq trials /\ turns<=3
ExploreOnly == visible = ({"explore"} \X trials)
NightAdvances == <>(night=2)
====
