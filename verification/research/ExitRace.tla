---- MODULE ExitRace ----
EXTENDS Naturals
CONSTANT IgnoreSignal
VARIABLES signalHeld, held, protected, remaining, phase, filled, superseded, failed
vars == <<signalHeld, held, protected, remaining, phase, filled, superseded, failed>>
Init ==
    /\ signalHeld \in BOOLEAN /\ held = signalHeld /\ protected = FALSE
    /\ remaining = 2 /\ phase = "signal"
    /\ filled = 0 /\ superseded = 0 /\ failed = 0
Delay ==
    /\ phase = "signal" /\ phase' = "execute"
    /\ protected' \in BOOLEAN /\ (protected' => held)
    /\ held' = (held /\ ~protected')
    /\ UNCHANGED <<signalHeld,remaining,filled,superseded,failed>>
Exit ==
    /\ phase = "execute" /\ remaining > 0
    /\ remaining' = remaining - 1
    /\ held' = FALSE
    /\ IF held
       THEN /\ filled' = filled + 1 /\ UNCHANGED <<superseded,failed>>
       ELSE IF (IgnoreSignal \/ (signalHeld /\ protected)) /\ superseded = 0
            THEN /\ superseded' = 1 /\ UNCHANGED <<filled,failed>>
            ELSE /\ failed' = failed + 1 /\ UNCHANGED <<superseded,filled>>
    /\ UNCHANGED <<signalHeld,protected,phase>>
Next == Delay \/ Exit \/ (remaining = 0 /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)
NoFalseExcuse == superseded > 0 => (signalHeld /\ protected)
NoDoubleExit == filled + superseded <= 1
Accounting == remaining + failed + filled + superseded = 2
CorrectGrade == remaining = 0 => (failed = IF signalHeld THEN 1 ELSE 2)
Completes == <>(remaining = 0)
====
