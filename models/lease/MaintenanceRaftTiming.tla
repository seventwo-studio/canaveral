-------------------------- MODULE MaintenanceRaftTiming ----------------------
EXTENDS Naturals, LeaseClock, FiniteSets
CONSTANT Mutation
VARIABLE s
Hosts == 1..2
D == 3
M == 5
S == 1
L == 1
E == 2
Outage == 1
OrdinaryW == DrainBound(D,S,L,1,2,E)
MaintenanceW == DrainBound(M,S,L,1,2,E)
Max(a,b) == IF a >= b THEN a ELSE b
Init ==
    s = [deadline |-> <<D,D>>, tail |-> <<0,0>>, left |-> <<0,0>>,
         slot |-> "empty", offer |-> 0, inherited |-> FALSE, turnover |-> FALSE,
         prepared |-> {}, ack |-> {}, stale |-> {}, armed |-> {},
         install |-> OrdinaryW, hold |-> 0, jumped |-> FALSE, revoked |-> FALSE,
         confirmation |-> <<0,0>>, confirmed |-> {}, planned |-> 0]

Live(h) == s.deadline[h] > 0 \/ s.tail[h] > 0
Guarantee == s.revoked => \A h \in Hosts: ~Live(h)
SafePlannedShutdown ==
    s.planned > 0 => s.confirmed = Hosts /\ (\A h \in Hosts: s.deadline[h] > 2*s.planned)
ExactInstallation == s.armed # {} => s.prepared = Hosts

Tick ==
    \E d1,d2,dc \in 1..2:
      LET elapsed == <<d1,d2>>
      IN s' = [s EXCEPT !.deadline = [h \in Hosts |-> Remaining(@[h],elapsed[h])],
                   !.left = [h \in Hosts |-> Remaining(@[h],elapsed[h])],
                   !.tail = [h \in Hosts |-> StopTail(s.deadline[h],@[h],elapsed[h],L+S)],
                   !.install = Remaining(@,dc), !.hold = Remaining(@,dc),
                   !.planned = Remaining(@,1),
                   !.confirmation = [h \in Hosts |-> Remaining(@[h],dc)]]
Wake ==
    /\ ~s.jumped
    /\ s' = [s EXCEPT !.jumped = TRUE, !.install = Remaining(@,E), !.hold = Remaining(@,E),
                      !.confirmation = [h \in Hosts |-> Remaining(@[h],E)]]
Elect ==
    /\ ~s.revoked /\ s.planned = 0
    /\ s' = [s EXCEPT !.install = OrdinaryW, !.turnover = TRUE, !.jumped = FALSE, !.confirmation = <<0,0>>, !.confirmed = {},
         !.inherited = @ \/ s.slot = "activating",
         !.hold = IF Mutation = "forget-inherited-hold" THEN 0
                  ELSE IF s.slot = "active" THEN MaintenanceW ELSE @]

(* Offer and activation each require an exact committed prefix before
   local application exposes authority. A conflict at the earlier
   position cannot impersonate the later activation. *)
AppendOffer ==
    /\ ~s.revoked /\ s.offer < 2 /\ s.slot \in {"empty","offer"}
    /\ \A h \in Hosts: s.deadline[h] > 0
    /\ s' = [s EXCEPT !.slot = "intent", !.offer = @+1, !.left = <<0,0>>,
         !.stale = @ \cup s.prepared, !.prepared = {}, !.ack = {}]
ApplyOffer ==
    /\ s.slot = "intent" /\ ~s.revoked
    /\ s' = [s EXCEPT !.slot = "offer"]
Prepare(h) ==
    /\ s.slot = "offer" /\ h \notin s.prepared /\ s.deadline[h] > 0
    \* Take the latest possible local stamp, an upper bound on the
    \* receiver's original stamp for this offer.
    /\ s' = [s EXCEPT !.prepared = @ \cup {h}, !.left[h] = M]
Acknowledge(h) ==
    /\ s.slot = "offer" /\ h \notin s.ack
    /\ (h \in s.prepared \/ (Mutation = "replay-ack" /\ h \in s.stale))
    /\ s' = [s EXCEPT !.ack = @ \cup {h}]
AppendActivation ==
    /\ s.slot = "offer" /\ s.ack = Hosts /\ ~s.revoked
    /\ s' = [s EXCEPT !.slot = "activating"]
ApplyActivation ==
    /\ s.slot = "activating"
    /\ s' = [s EXCEPT !.slot = "active",
        !.hold = IF Mutation = "unscaled-maintenance" THEN M ELSE MaintenanceW]
ApplyConflict ==
    /\ s.slot \in {"intent","activating"}
    /\ s' = [s EXCEPT !.slot = IF @ = "intent" THEN "empty" ELSE "offer", !.inherited = FALSE]
Install(h) ==
    /\ s.slot = "active" /\ s.deadline[h] > 0 /\ s.left[h] > s.deadline[h]
    /\ s' = [s EXCEPT !.armed = @ \cup {h}, !.deadline[h] = s.left[h]]
(* The exact installation reply supplies a conservative usable
   interval at the controller. Charge a fast host and age the
   budget on the controller's clock. *)
Confirm(h) ==
    /\ s.slot = "active" /\ h \in s.armed \ s.confirmed /\ s.deadline[h] > 0
    /\ s' = [s EXCEPT !.confirmed = @ \cup {h},
         !.confirmation[h] = (s.deadline[h]-1) \div 2]
Plan ==
    /\ s.slot = "active" /\ s.planned = 0 /\ ~s.revoked
    /\ (s.confirmed = Hosts \/ Mutation = "missing-shutdown-ack")
    /\ (Mutation = "expired-shutdown-ack" \/
          (\A h \in s.confirmed: s.confirmation[h] >= Outage))
    /\ s' = [s EXCEPT !.planned = Outage]
Lose ==
    /\ ~s.revoked /\ s.slot \notin {"intent","activating"}
    /\ s.install = 0 /\ s.hold = 0
    /\ s' = [s EXCEPT !.revoked = TRUE]
Next == Tick \/ Wake \/ Elect \/ AppendOffer \/ ApplyOffer \/ AppendActivation \/
        ApplyActivation \/ ApplyConflict \/ Plan \/ Lose \/
        (\E h \in Hosts: Prepare(h) \/ Acknowledge(h) \/ Install(h) \/ Confirm(h))
Spec == Init /\ [][Next]_s
NoPlannedShutdown == ~(s.planned > 0)
NoInheritedActivation ==
    ~(s.inherited /\ s.turnover /\ s.armed = Hosts /\
       (\E h \in Hosts: s.tail[h] > 0) /\ ~s.revoked)
NoReplayedOffer ==
    ~(s.offer = 2 /\ s.stale = Hosts /\ s.armed = Hosts)
=============================================================================
