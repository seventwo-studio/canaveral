-------------------------- MODULE DecisionRefinement ------------------------
EXTENDS Integers, FiniteSets, LossPins
CONSTANTS Old, New, Mutation
VARIABLES base, outcome, applied, retained, lossMatches, conflictMatches, checking

vars == <<base,outcome,applied,retained,lossMatches,conflictMatches,checking>>
KernelState == INSTANCE ReservationKernel WITH s <- base
Members == Old \cup New
Keys == (1..2) \X (1..2)
SelectedKey == <<1,1>>
Stage == SlotStage(base.stage # "open",outcome,applied # {})

Projected ==
    [base EXCEPT !.stage = Stage,
                 !.stored = IF KernelState!Unresolved(Stage) THEN @ ELSE KernelState!Empty,
                 !.pin = IF KernelState!Unresolved(Stage) THEN @ ELSE KernelState!Empty]
Kernel == INSTANCE ReservationKernel WITH s <- Projected

(* The selected epoch/index cannot change for this step. The matcher
   supplies authenticated same-entry evidence. A replica can retain a
   physical pin after the kernel retires the logical decision. *)
Init ==
    /\ KernelState!InvStates
    /\ outcome = CASE base.stage = "aborted" -> "conflict"
                    [] base.stage \in {"chosen","applied"} -> "loss"
                    [] OTHER -> "pending"
    /\ applied \in SUBSET Members
    /\ (outcome = "pending" \/ base.stage = "chosen") => applied = {}
    /\ base.stage = "applied" => applied # {}
    /\ retained \in SUBSET (Members \ applied)
    /\ KernelState!Unresolved(base.stage) =>
          base.pin.old \cup base.pin.new \subseteq retained
    /\ lossMatches \in [KernelState!Views -> SUBSET Members]
    /\ \A view \in KernelState!Views: lossMatches[view] \subseteq base.stored[view]
    /\ conflictMatches \in SUBSET Members
    /\ checking = TRUE

CommitLoss ==
    /\ Stage = "pending"
    /\ \A view \in KernelState!Scopes(base.phase):
           MajorityOf(lossMatches[view],KernelState!Members(view))
    /\ outcome' = "loss"
    /\ UNCHANGED <<base,applied,retained,lossMatches,conflictMatches>>

CommitConflict ==
    /\ Stage = "pending"
    /\ IF base.phase = "new" THEN MajorityOf(conflictMatches,New)
       ELSE CommitQuorum(conflictMatches,Old,New,base.phase = "joint")
    /\ outcome' = "conflict"
    /\ UNCHANGED <<base,applied,retained,lossMatches,conflictMatches>>

ApplyAt(v,position) ==
    /\ outcome # "pending" /\ v \notin applied
    /\ position = SelectedKey \/ Mutation = "wrong-key-apply"
    /\ applied' = IF position = SelectedKey THEN applied \cup {v} ELSE applied
    /\ retained' = retained \ {v}
    /\ UNCHANGED <<base,outcome,lossMatches,conflictMatches>>

Next ==
    /\ checking
    /\ CommitLoss \/ CommitConflict \/ (\E v \in Members, position \in Keys: ApplyAt(v,position))
    /\ checking' = FALSE

Spec == Init /\ [][Next]_vars
Inv == Kernel!Inv
Guarantee == Kernel!Guarantee
Simulation == [][Kernel!Next]_Projected
Persistence == [][retained \ retained' \subseteq applied']_vars
=============================================================================
