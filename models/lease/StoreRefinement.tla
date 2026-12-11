--------------------------- MODULE StoreRefinement --------------------------
EXTENDS Integers, FiniteSets, Sequences, LossPins
CONSTANTS Old, New, Mutation
VARIABLES base, log, pins, written, scope, voter, held, checking

vars == <<base,log,pins,written,scope,voter,held,checking>>
KernelState == INSTANCE ReservationKernel WITH s <- base
SlotHost == 1
UnrelatedHost == 2
Entry(h,t) == [kind |-> "loss", subject |-> h, term |-> t]
Key(h) == <<1,h>>

Projected ==
    [base EXCEPT
        !.pin[scope] = IF Key(SlotHost) \in pins THEN @ \cup {voter} ELSE @ \ {voter},
        !.stored[scope] = IF written THEN @ \cup {voter} ELSE @ \ {voter}]
ProjectedKernel == INSTANCE ReservationKernel WITH s <- Projected

(* Select any eligible follower and scope in any pending kernel state.
   The selected index can hold neither, either or both historical pins,
   regardless of which suffix is currently present. The other host's
   reservation is independent. This is the write substep of StoreAppend. *)
Init ==
    /\ KernelState!InvStates /\ base.stage = "pending"
    /\ scope \in KernelState!Scopes(base.phase)
    /\ voter \in KernelState!Members(scope)
    /\ written = (voter \in base.stored[scope])
    /\ pins \in SUBSET {Key(SlotHost),Key(UnrelatedHost)}
    /\ (voter \in base.pin[scope]) = (Key(SlotHost) \in pins)
    /\ held \in SUBSET ({SlotHost,UnrelatedHost} \ Targets(pins))
    /\ (voter \in base.reserve[scope]) = (SlotHost \in held)
    /\ log \in {<<>>} \cup {<<Entry(h,t)>>: h \in Targets(pins), t \in 1..2}
    /\ checking = TRUE

Store(h,t) ==
    LET incoming == Merge(log,0,<<Entry(h,t)>>) IN
    /\ Mutation = "store-over-reserve" \/ MayWrite(held,log,incoming)
    /\ log' = incoming /\ pins' = StorePins(pins,log,incoming)
    /\ written' = (written \/ h = SlotHost)
    /\ UNCHANGED <<base,scope,voter,held>>

Next ==
    /\ checking
    /\ \E h \in {SlotHost,UnrelatedHost}, t \in 1..2: Store(h,t)
    /\ checking' = FALSE

Spec == Init /\ [][Next]_vars
Inv == ProjectedKernel!Inv
Simulation == [][ProjectedKernel!Next]_Projected
=============================================================================
