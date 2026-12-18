---- MODULE ArchiveBarsBacktest ----
EXTENDS Integers

\* Faithful finite model of rust/nivra-research/src/archive_bars/{simulation.rs,book.rs}.
\* Models one folded qualification run with one instrument over 6 bars:
\*   bar 1: Training (active)
\*   bar 2: Training (embargo before Test)
\*   bar 3: Test Fold 0 (active, fresh test/stress books)
\*   bar 4: Test Fold 0 (embargo before Fold 1)
\*   bar 5: Test Fold 1 (active, carried test/stress books via enter_fold/carry)
\*   bar 6: Test Fold 1 (final bar, fills pending orders from bar 5)
\*   bar 7: Finished (stutter state Done)
\*
CONSTANTS
    SplitGuard, CarryEquity, Intraday, SquareOff,
    Capital,
    StressOrdersTestOnly,
    EnforceEmbargo,
    EnforceCashGuard

VARIABLES
    bucket, tier, equity, position, legs, bar,
    trainCash, trainHeld, trainPending,
    testCash, testHeld, testPending,
    stressCash, stressHeld, stressPending,
    trainOrderFilledInTest,
    embargoOrderExecuted

vars == <<
    bucket, tier, equity, position, legs, bar,
    trainCash, trainHeld, trainPending,
    testCash, testHeld, testPending,
    stressCash, stressHeld, stressPending,
    trainOrderFilledInTest,
    embargoOrderExecuted
>>

NoPending == [origin |-> "none", kind |-> "none"]

\* Fill rule matching Book::fill (book.rs:220-355; a CNC sale credits 80% now and holds back 20% as unsettled proceeds, never negative, settled next session):
\*   buy_ok        -> paid = 1
\*   buy_over      -> paid = 3 (> Capital = 2)
\*   sell_ok       -> proceeds = 1
\*   sell_fee_loss -> proceeds = -2 (fee > notional, tests book.rs:329)
CanFill(cash, held, kind) ==
    CASE kind = "buy_ok"        -> ~held /\ (~EnforceCashGuard \/ cash >= 1)
      [] kind = "buy_over"      -> ~held /\ (~EnforceCashGuard \/ cash >= 3)
      [] kind = "sell_ok"       -> held  /\ (~EnforceCashGuard \/ cash + 1 >= 0)
      [] kind = "sell_fee_loss" -> held  /\ (~EnforceCashGuard \/ cash - 2 >= 0)
      [] OTHER                  -> FALSE

NextCash(cash, held, kind) ==
    IF ~CanFill(cash, held, kind) THEN cash
    ELSE CASE kind = "buy_ok"        -> cash - 1
           [] kind = "buy_over"      -> cash - 3
           [] kind = "sell_ok"       -> cash + 1
           [] kind = "sell_fee_loss" -> cash - 2
           [] OTHER                  -> cash

NextHeld(cash, held, kind) ==
    IF ~CanFill(cash, held, kind) THEN held
    ELSE CASE kind \in {"buy_ok", "buy_over"}        -> TRUE
           [] kind \in {"sell_ok", "sell_fee_loss"}  -> FALSE
           [] OTHER                                  -> held

Init ==
    /\ bucket \in 0..9
    /\ tier = IF SplitGuard /\ bucket >= 7 THEN "validate" ELSE "explore"
    /\ equity=Capital /\ position=FALSE /\ legs={}
    /\ bar = 0
    /\ trainCash = Capital
    /\ trainHeld = FALSE
    /\ trainPending = NoPending
    /\ testCash = Capital
    /\ testHeld = FALSE
    /\ testPending = NoPending
    /\ stressCash = Capital
    /\ stressHeld = FALSE
    /\ stressPending = NoPending
    /\ trainOrderFilledInTest = FALSE
    /\ embargoOrderExecuted = FALSE

\* Bar 1: Split::Training (non-embargoed).
\* Simulation::on_batch calls training.on_open, strategy, stress.orders (test only), training.orders.
TrainBar ==
    /\ bar = 0
    /\ \E kind \in {"none", "buy_ok", "buy_over"} :
        LET order == IF kind = "none" THEN NoPending ELSE [origin |-> "train", kind |-> kind]
        IN
        /\ bar' = 1
        /\ trainPending' = order
        /\ stressPending' = IF StressOrdersTestOnly \/ kind = "none"
                            THEN stressPending
                            ELSE order
        /\ UNCHANGED <<trainCash, trainHeld, testCash, testHeld, testPending,
                       stressCash, stressHeld, trainOrderFilledInTest, embargoOrderExecuted>>

\* Bar 2: Split::Training (embargoed session before selection_from_ms).
\* Simulation::on_batch calls training.on_open (not stress.on_open!), then returns early if EnforceEmbargo.
TrainEmbargo ==
    /\ bar = 1
    /\ LET tFill == CanFill(trainCash, trainHeld, trainPending.kind)
           tCash == NextCash(trainCash, trainHeld, trainPending.kind)
           tHeld == NextHeld(trainCash, trainHeld, trainPending.kind)
       IN
       IF EnforceEmbargo THEN
           /\ bar' = 2
           /\ trainCash' = tCash
           /\ trainHeld' = tHeld
           /\ trainPending' = NoPending
           /\ UNCHANGED <<testCash, testHeld, testPending,
                          stressCash, stressHeld, stressPending,
                          trainOrderFilledInTest, embargoOrderExecuted>>
       ELSE
           \E kind \in {"none", "buy_ok"} :
               LET order == IF kind = "none" THEN NoPending ELSE [origin |-> "embargo", kind |-> kind]
               IN
               /\ bar' = 2
               /\ trainCash' = tCash
               /\ trainHeld' = tHeld
               /\ trainPending' = order
               /\ stressPending' = IF StressOrdersTestOnly \/ kind = "none"
                                   THEN stressPending
                                   ELSE order
               /\ UNCHANGED <<testCash, testHeld, testPending,
                              stressCash, stressHeld,
                              trainOrderFilledInTest, embargoOrderExecuted>>

\* Bar 3: Split::Test, Fold 0 (non-embargoed).
\* Simulation::on_batch calls enter_fold(0), test.on_open, stress.on_open, strategy, stress.orders, test.orders.
TestFold0Bar ==
    /\ bar = 2
    /\ LET tFill == CanFill(testCash, testHeld, testPending.kind)
           sFill == CanFill(stressCash, stressHeld, stressPending.kind)
           tCash == NextCash(testCash, testHeld, testPending.kind)
           tHeld == NextHeld(testCash, testHeld, testPending.kind)
           sCash == NextCash(stressCash, stressHeld, stressPending.kind)
           sHeld == NextHeld(stressCash, stressHeld, stressPending.kind)
           leakedTrain == (tFill /\ testPending.origin = "train")
                          \/ (sFill /\ stressPending.origin = "train")
           leakedEmbargo == (tFill /\ testPending.origin = "embargo")
                            \/ (sFill /\ stressPending.origin = "embargo")
       IN
       \E kind \in {"none", "buy_ok", "buy_over"} :
           LET order == IF kind = "none" THEN NoPending ELSE [origin |-> "test", kind |-> kind]
           IN
           /\ bar' = 3
           /\ testCash' = tCash
           /\ testHeld' = tHeld
           /\ testPending' = order
           /\ stressCash' = sCash
           /\ stressHeld' = sHeld
           /\ stressPending' = order
           /\ trainOrderFilledInTest' = (trainOrderFilledInTest \/ leakedTrain)
           /\ embargoOrderExecuted' = (embargoOrderExecuted \/ leakedEmbargo)
           /\ UNCHANGED <<trainCash, trainHeld, trainPending>>

\* Bar 4: Split::Test, Fold 0 (embargoed session before Fold 1 boundary).
\* Calls test.on_open and stress.on_open, then returns early when EnforceEmbargo = TRUE.
TestEmbargo ==
    /\ bar = 3
    /\ LET tFill == CanFill(testCash, testHeld, testPending.kind)
           sFill == CanFill(stressCash, stressHeld, stressPending.kind)
           tCash == NextCash(testCash, testHeld, testPending.kind)
           tHeld == NextHeld(testCash, testHeld, testPending.kind)
           sCash == NextCash(stressCash, stressHeld, stressPending.kind)
           sHeld == NextHeld(stressCash, stressHeld, stressPending.kind)
           leakedTrain == (tFill /\ testPending.origin = "train")
                          \/ (sFill /\ stressPending.origin = "train")
           leakedEmbargo == (tFill /\ testPending.origin = "embargo")
                            \/ (sFill /\ stressPending.origin = "embargo")
       IN
       IF EnforceEmbargo THEN
           /\ bar' = 4
           /\ testCash' = tCash
           /\ testHeld' = tHeld
           /\ testPending' = NoPending
           /\ stressCash' = sCash
           /\ stressHeld' = sHeld
           /\ stressPending' = NoPending
           /\ trainOrderFilledInTest' = (trainOrderFilledInTest \/ leakedTrain)
           /\ embargoOrderExecuted' = (embargoOrderExecuted \/ leakedEmbargo)
           /\ UNCHANGED <<trainCash, trainHeld, trainPending>>
       ELSE
           \E kind \in {"none", "buy_ok"} :
               LET order == IF kind = "none" THEN NoPending ELSE [origin |-> "embargo", kind |-> kind]
               IN
               /\ bar' = 4
               /\ testCash' = tCash
               /\ testHeld' = tHeld
               /\ testPending' = order
               /\ stressCash' = sCash
               /\ stressHeld' = sHeld
               /\ stressPending' = order
               /\ trainOrderFilledInTest' = (trainOrderFilledInTest \/ leakedTrain)
               /\ embargoOrderExecuted' = (embargoOrderExecuted \/ leakedEmbargo)
               /\ UNCHANGED <<trainCash, trainHeld, trainPending>>

\* Bar 5: Split::Test, Fold 1 (enter_fold carries test and stress books, then on_open and strategy).
TestFold1Bar ==
    /\ bar = 4
    /\ LET tFill == CanFill(testCash, testHeld, testPending.kind)
           sFill == CanFill(stressCash, stressHeld, stressPending.kind)
           tCash == NextCash(testCash, testHeld, testPending.kind)
           tHeld == NextHeld(testCash, testHeld, testPending.kind)
           sCash == NextCash(stressCash, stressHeld, stressPending.kind)
           sHeld == NextHeld(stressCash, stressHeld, stressPending.kind)
           leakedTrain == (tFill /\ testPending.origin = "train")
                          \/ (sFill /\ stressPending.origin = "train")
           leakedEmbargo == (tFill /\ testPending.origin = "embargo")
                            \/ (sFill /\ stressPending.origin = "embargo")
       IN
       \E kind \in {"none", "sell_ok", "sell_fee_loss"} :
           LET order == IF kind = "none" THEN NoPending ELSE [origin |-> "test", kind |-> kind]
           IN
           /\ bar' = 5
           /\ testCash' = tCash
           /\ testHeld' = tHeld
           /\ testPending' = order
           /\ stressCash' = sCash
           /\ stressHeld' = sHeld
           /\ stressPending' = order
           /\ trainOrderFilledInTest' = (trainOrderFilledInTest \/ leakedTrain)
           /\ embargoOrderExecuted' = (embargoOrderExecuted \/ leakedEmbargo)
           /\ UNCHANGED <<trainCash, trainHeld, trainPending>>

\* Bar 6: Final Test Fold 1 bar (fills pending orders from bar 5) and finishes simulation.
TestFinish ==
    /\ bar = 5
    /\ LET tFill == CanFill(testCash, testHeld, testPending.kind)
           sFill == CanFill(stressCash, stressHeld, stressPending.kind)
           tCash == NextCash(testCash, testHeld, testPending.kind)
           tHeld == NextHeld(testCash, testHeld, testPending.kind)
           sCash == NextCash(stressCash, stressHeld, stressPending.kind)
           sHeld == NextHeld(stressCash, stressHeld, stressPending.kind)
           leakedTrain == (tFill /\ testPending.origin = "train")
                          \/ (sFill /\ stressPending.origin = "train")
           leakedEmbargo == (tFill /\ testPending.origin = "embargo")
                            \/ (sFill /\ stressPending.origin = "embargo")
       IN
       /\ bar' = 6
       /\ testCash' = tCash
       /\ testHeld' = tHeld
       /\ testPending' = NoPending
       /\ stressCash' = sCash
       /\ stressHeld' = sHeld
       /\ stressPending' = NoPending
       /\ trainOrderFilledInTest' = (trainOrderFilledInTest \/ leakedTrain)
       /\ embargoOrderExecuted' = (embargoOrderExecuted \/ leakedEmbargo)
       /\ UNCHANGED <<trainCash, trainHeld, trainPending>>

Done ==
    /\ bar = 6
    /\ UNCHANGED vars

Bars ==
    \/ TrainBar
    \/ TrainEmbargo
    \/ TestFold0Bar
    \/ TestEmbargo
    \/ TestFold1Bar
    \/ TestFinish
    \/ Done

\* Orthogonal minute trace: close signal, next open fill, forced exit.
Minute ==
    /\ UNCHANGED <<bucket,tier>>
    /\ IF bar=1 THEN /\ position'=TRUE /\ legs'={IF Intraday THEN "MIS" ELSE "CNC"}
       ELSE IF bar=5 /\ SquareOff THEN /\ position'=FALSE /\ legs'=legs \cup {"MIS"}
       ELSE UNCHANGED <<position,legs>>
\* A unit holding marks at two. Fold 1 must start with the carried
\* equity, including unrealised gain on the last embargoed close.
Mark(c,h) == c + (IF h THEN 2 ELSE 0)
Next == /\ Bars /\ Minute
        /\ equity'=IF bar=4 /\ ~CarryEquity THEN Capital ELSE Mark(testCash',testHeld')
InstrumentSplit == (tier="explore") = (bucket<7)
ContinuousFoldEquity == bar=5 => equity=Mark(testCash,testHeld)
BothLegsIntradayClass == legs \subseteq {"MIS"}
FlatAtSquareOff == bar=6 => ~position
Spec == Init /\ [][Next]_vars

\* --- Invariants ---
NoTrainOrderFillsInTest == ~trainOrderFilledInTest
NoEmbargoLeak == ~embargoOrderExecuted
CashNonNegative == trainCash >= 0 /\ testCash >= 0 /\ stressCash >= 0
====
