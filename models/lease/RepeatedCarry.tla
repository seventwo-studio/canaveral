---------------------------- MODULE RepeatedCarry ----------------------------
EXTENDS Naturals, LeaseClock
CONSTANTS Mutation, AllRates, WithMaintenance
VARIABLE s

D == IF WithMaintenance THEN 2 ELSE 3
P == IF WithMaintenance THEN 3 ELSE 4
M == 4
S == 1
L == 1
E == 2
OrdinaryWait == DrainBound(D,S,L,1,2,E)
PromiseWait == DrainBound(P,S,L,1,2,E)
MaintenanceWait == DrainBound(M,S,L,1,2,E)
Min(a,b) == IF a <= b THEN a ELSE b
Max(a,b) == IF a >= b THEN a ELSE b

(* One target with two voters, both needed for a loss. One promise
   suffices to carry. ReservationKernel checks the generalized quorum
   intersection and subject scoping. *)
Voters == 1..2
Init ==
    s = [deadline |-> D, tail |-> 0, challenge |-> 0, packet |-> 0, rounds |-> 0,
         ordinary |-> OrdinaryWait, maintenance |-> 0, hold |-> <<0,0>>, jumped |-> {},
         pins |-> {}, slot |-> "open", retried |-> FALSE, mixed |-> FALSE]
Live == s.deadline > 0 \/ s.tail > 0
Guarantee == s.slot = "committed" => ~Live

Tick ==
    \* A slower host extends authority. Faster controller and voter
    \* clocks only make admission possible earlier. Enabled actions
    \* can still wait, so this preserves the safety schedules.
    \E dh \in IF AllRates THEN 1..2 ELSE {1}:
     \E dc,dv1,dv2 \in IF AllRates THEN 1..2 ELSE {2}:
      s' = [s EXCEPT !.deadline = Remaining(@,dh), !.challenge = Remaining(@,dh),
                    !.packet = Remaining(@,dh), !.ordinary = Remaining(@,dc),
                    !.maintenance = Remaining(@,dc),
                    !.hold = <<Remaining(@[1],dv1),Remaining(@[2],dv2)>>,
                    !.tail = StopTail(s.deadline,@,dh,L+S)]
Wake(role) ==
    /\ role \notin s.jumped
    /\ s' = [s EXCEPT !.jumped = @ \cup {role},
                  !.ordinary = IF role = 0 THEN Remaining(@,E) ELSE @,
                  !.maintenance = IF role = 0 THEN Remaining(@,E) ELSE @,
                  !.hold = [v \in Voters |-> IF role = v THEN Remaining(@[v],E) ELSE @[v]]]

(* A same-term ordinary grant uses the LossDrain cutoff boundary.
   Granting at apply rather than send is an upper bound on its lifetime. *)
OrdinaryGrant ==
    /\ s.slot = "open" /\ s.deadline > 0
    /\ s' = [s EXCEPT !.ordinary = OrdinaryWait, !.deadline = Max(@,D),
                  !.maintenance = IF Mutation = "renew-clears-maintenance" THEN 0 ELSE @,
                  !.mixed = @ \/ (s.maintenance > 0 /\ (\E v \in Voters: s.hold[v] > 0))]

(* MaintenanceRaftTiming supplies exact applied activation with the
   complete prepare-ack set. Installing at that instant gives an upper
   bound on any deadline derived from the host's earlier preparation.
   At this boundary an applied loss and an activation cannot cross. *)
ActivateMaintenance ==
    /\ WithMaintenance /\ s.deadline > 0
    /\ (s.slot = "open" \/ (Mutation = "activation-crosses-loss" /\ s.slot = "proposed"))
    /\ s' = [s EXCEPT !.deadline = Max(@,M), !.maintenance = MaintenanceWait]
Challenge ==
    /\ s.deadline > 0 /\ s.challenge < P
    /\ s' = [s EXCEPT !.challenge = P]
Reserve(v) ==
    /\ s.challenge > 0 /\ s.slot # "committed"
    /\ (v \notin s.pins \/ Mutation = "pin-on-commit")
    /\ s' = [s EXCEPT !.hold[v] = Max(@,IF Mutation = "unscaled" THEN P + S ELSE PromiseWait),
           !.packet = Max(@,s.challenge)]
Use ==
    /\ s.packet > s.deadline /\ s.deadline > 0
    /\ s' = [s EXCEPT !.deadline = s.packet, !.packet = 0,
                  !.rounds = IF WithMaintenance THEN 0 ELSE Min(@+1,2)]
Propose ==
    /\ s.slot = "open" /\ s.ordinary = 0
    /\ (s.maintenance = 0 \/ Mutation = "omit-maintenance-check")
    /\ s' = [s EXCEPT !.slot = "proposed"]
Store(v) ==
    /\ s.slot = "proposed" /\ v \notin s.pins /\ s.hold[v] = 0
    /\ s' = [s EXCEPT !.pins = @ \cup {v}]
Overwrite ==
    /\ s.slot = "proposed" /\ s.pins # {}
    /\ s' = [s EXCEPT !.slot = "overwritten"]
ConflictApplied ==
    /\ s.slot = "overwritten"
    /\ s' = [s EXCEPT !.slot = "open", !.pins = {}, !.retried = ~WithMaintenance]
(* Only exact-prefix majority commitment can consume the stored loss.
   The negative check credits a position before it has both matches. *)
Commit ==
    /\ s.slot = "proposed" /\ (s.pins = Voters \/ Mutation = "commit-unmatched")
    /\ s' = [s EXCEPT !.slot = "committed"]
Restart(v) ==
    \* Omitting downtime overapproximates scheduling after recovery.
    s' = [s EXCEPT !.hold[v] = IF Mutation = "volatile-reservation" THEN 0 ELSE @]
Next == Tick \/ (\E role \in 0..2: Wake(role)) \/ OrdinaryGrant \/ ActivateMaintenance \/
        Challenge \/ Use \/ Propose \/ Overwrite \/ ConflictApplied \/ Commit \/
        (\E v \in Voters: Store(v) \/ Reserve(v) \/ Restart(v))
Spec == Init /\ [][Next]_s
NoRepeatedCarryLoss ==
    ~(s.rounds = 2 /\ s.retried /\ s.slot = "committed")
NoMixedAuthority ==
    ~(s.mixed /\ s.ordinary = OrdinaryWait /\ s.maintenance > 0 /\ (\E v \in Voters: s.hold[v] > 0))
NoMixedLoss ==
    ~(s.mixed /\ s.slot = "committed")
=============================================================================
