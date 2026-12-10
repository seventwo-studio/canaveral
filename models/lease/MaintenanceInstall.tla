--------------------------- MODULE MaintenanceInstall ------------------------
EXTENDS Naturals
CONSTANT Mutation
VARIABLE s

Hosts == {1,2}
Ordinary == 3
Maintenance == 5
Tail == 2
Outage == 2
Horizon == 9
Max(a,b) == IF a >= b THEN a ELSE b
Init ==
    s = [now |-> 0, controller |-> TRUE, staged |-> FALSE, committed |-> FALSE,
         prepared |-> {}, ack |-> {}, active |-> FALSE, confirmed |-> {},
         request |-> 0, deadline |-> [h \in Hosts |-> Ordinary],
         hold |-> Ordinary, loss |-> FALSE, plannedUntil |-> 0]

Stage ==
    /\ s.controller /\ ~s.staged /\ ~s.committed /\ s.now < Ordinary
    /\ s' = [s EXCEPT !.staged = TRUE, !.request = s.now]
Commit ==
    /\ s.controller /\ s.staged /\ ~s.committed
    /\ s' = [s EXCEPT !.committed = TRUE, !.staged = FALSE,
          !.deadline = IF Mutation = "commit-arms"
                       THEN [h \in Hosts |-> Max(@[h],s.request+Maintenance)] ELSE @]

(* A prepared supervisor journals a prospective deadline without
   changing its timer. Retries can reproduce the acknowledgement. *)
Prepare(h) ==
    /\ s.committed /\ h \notin s.prepared /\ s.now < Ordinary
    /\ s' = [s EXCEPT !.prepared = @ \cup {h}]
Ack(h) ==
    /\ s.controller /\ h \in s.prepared \ s.ack /\ s.now < Ordinary
    /\ s' = [s EXCEPT !.ack = @ \cup {h}]
Activate ==
    /\ s.controller /\ s.committed /\ ~s.active /\ ~s.loss
    /\ (s.ack = Hosts \/ (Mutation = "partial-ack" /\ s.ack # {}))
    /\ s' = [s EXCEPT !.active = TRUE, !.hold = Max(@,s.now+Maintenance)]
Use(h) ==
    /\ s.active /\ s.now < s.deadline[h] /\ s.now < s.request+Maintenance
    /\ s' = [s EXCEPT !.deadline[h] = Max(@,s.request+Maintenance)]
Confirm(h) ==
    /\ s.controller /\ s.active /\ s.deadline[h] > Ordinary /\ s.now < s.deadline[h]
    /\ h \notin s.confirmed
    /\ s' = [s EXCEPT !.confirmed = @ \cup {h}]
Plan ==
    /\ s.controller /\ s.active /\ s.plannedUntil = 0
    /\ (s.confirmed = Hosts \/ Mutation = "missing-shutdown-ack")
    /\ (Mutation = "expired-shutdown-ack" \/
          (\A h \in s.confirmed: s.now + Outage < s.deadline[h]))
    /\ s' = [s EXCEPT !.controller = FALSE, !.plannedUntil = s.now + Outage]
Crash ==
    /\ s.controller
    /\ s' = [s EXCEPT !.controller = FALSE, !.staged = FALSE]
Restart ==
    /\ ~s.controller
    /\ s' = [s EXCEPT !.controller = TRUE]
Tick ==
    /\ s.now < Horizon
    /\ s' = [s EXCEPT !.now = @ + 1]
Lose ==
    /\ s.controller /\ ~s.loss
    /\ s.now >= s.hold + (IF Mutation = "ignore-tail" /\ s.active THEN 0 ELSE Tail)
    /\ s' = [s EXCEPT !.loss = TRUE]

Next == Stage \/ Commit \/ Activate \/ Plan \/ Crash \/ Restart \/ Tick \/ Lose \/
        (\E h \in Hosts: Prepare(h) \/ Ack(h) \/ Use(h) \/ Confirm(h))
Spec == Init /\ [][Next]_s
LeaseUnchanged ==
    s.ack # Hosts => \A h \in Hosts: s.deadline[h] = Ordinary
Guarantee ==
    s.loss => \A h \in Hosts: s.now >= s.deadline[h] + Tail
SafePlannedShutdown ==
    s.plannedUntil > 0 =>
        s.confirmed = Hosts /\ (\A h \in Hosts: s.deadline[h] > s.plannedUntil)
NoCrashBeforeCommit == ~(~s.controller /\ ~s.committed /\ s.request > 0)
NoCrashBeforeAck == ~(~s.controller /\ s.committed /\ s.ack = {1} /\ s.prepared = Hosts)
NoMaintenanceOutage ==
    ~(s.plannedUntil > s.now /\ ~s.controller /\ s.now >= Ordinary /\
      (\A h \in Hosts: s.now < s.deadline[h]))
NoMaintenanceTail ==
    ~(s.active /\ (\E h \in Hosts: s.deadline[h] > Ordinary /\
      s.now >= s.deadline[h] /\ s.now < s.deadline[h]+Tail))
=============================================================================
