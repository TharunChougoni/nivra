---- MODULE FullSocket ----
CONSTANTS Keys, RetainDecodeKeys
VARIABLES phase, wanted, current, decodeKeys, cached
vars == <<phase, wanted, current, decodeKeys, cached>>

Init ==
    /\ phase = "closed"
    /\ wanted = {}
    /\ current = {}
    /\ decodeKeys = {}
    /\ cached = {}

ChangeDemand ==
    /\ wanted' \in (SUBSET Keys) \ {wanted}
    /\ UNCHANGED <<phase, current, decodeKeys, cached>>

\* Link::step clears the cache and starts the Full socket with no fixed keys.
Connect ==
    /\ phase = "closed"
    /\ phase' = "before reconcile"
    /\ current' = {}
    /\ decodeKeys' = IF RetainDecodeKeys THEN decodeKeys ELSE current'
    /\ cached' = {}
    /\ UNCHANGED wanted

\* Link::reconcile finishes all subscription writes before Link::step polls.
Reconcile ==
    /\ phase \in {"before reconcile", "ready"}
    /\ phase' = "ready"
    /\ current' = wanted
    /\ decodeKeys' = IF RetainDecodeKeys /\ wanted = current
                     THEN decodeKeys ELSE current'
    /\ cached' = cached \cap current'
    /\ UNCHANGED wanted

\* A valid frame may contain any key, including an unexpected key.
Receive ==
    /\ phase = "ready"
    /\ \E key \in Keys:
        cached' = IF key \in decodeKeys THEN cached \cup {key} ELSE cached
    /\ UNCHANGED <<phase, wanted, current, decodeKeys>>

\* A failed connect leaves the socket closed. A failed subscription write or
\* poll closes it before another frame can be read.
Disconnect ==
    /\ phase # "closed"
    /\ phase' = "closed"
    /\ UNCHANGED <<wanted, current, decodeKeys, cached>>

Next == ChangeDemand \/ Connect \/ Reconcile \/ Receive \/ Disconnect
Spec == Init /\ [][Next]_vars

OnlySubscribedKeysAreCached == phase = "ready" => cached \subseteq current
====
