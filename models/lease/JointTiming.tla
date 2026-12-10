------------------------------ MODULE JointTiming ---------------------------
EXTENDS Integers, FiniteSets, LossPins
CONSTANT Mutation
VARIABLES time, rate, stepped, view, signers, stored, loss
vars == <<time,rate,stepped,view,signers,stored,loss>>
Old == {1,2,3}
New == {2,3}
Roster == IF view = "old" THEN Old ELSE New

(* All promises concern the same challenge sent and signed at origin.
   The host's independent watchdog contract exports the worst physical
   end ticks. Voter clocks have independent fixed rates and wake jumps. *)
Clock(v) == rate[v] * time + (IF v \in stepped THEN 1 ELSE 0)
OrdinaryWait == 7
PromiseWait ==
    CASE Mutation = "unscaled" -> 3
      [] Mutation = "one-short" -> 8
      [] OTHER -> 9
Block == 2 * Cardinality(signers) >= Cardinality(Roster)
OldExecuting == time < 3 \/ (Block /\ time < 4)
Guarantee == ~(OldExecuting /\ loss)

Init ==
    /\ time = 0 /\ rate \in [Old -> 1..2] /\ stepped = {}
    /\ view \in {"old","new"} /\ signers \in SUBSET Roster
    /\ stored = {} /\ loss = FALSE
Tick == time < 4 /\ time' = time+1 /\ UNCHANGED <<rate,stepped,view,signers,stored,loss>>
Wake(v) ==
    /\ v \notin stepped /\ stepped' = stepped \cup {v}
    /\ UNCHANGED <<time,rate,view,signers,stored,loss>>
Store(v) ==
    /\ v \notin stored /\ Clock(1) >= OrdinaryWait
    /\ v \notin signers \/ Clock(v) >= PromiseWait
    /\ stored' = stored \cup {v}
    /\ UNCHANGED <<time,rate,stepped,view,signers,loss>>
ChooseLoss ==
    /\ ~loss /\ CommitQuorum(stored,Old,New,Mutation # "only-old")
    /\ loss' = TRUE /\ UNCHANGED <<time,rate,stepped,view,signers,stored>>
Next == Tick \/ ChooseLoss \/ (\E v \in Old: Wake(v) \/ Store(v))
Spec == Init /\ [][Next]_vars
NoLoss == ~loss
=============================================================================
