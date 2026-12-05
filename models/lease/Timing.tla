------------------------------ MODULE Timing ------------------------------
EXTENDS Integers
CONSTANTS Horizon, Profile, Mutation
VARIABLE s

Lease == 2
Maintenance == 3
Stop == 1
Fastest == 2
Wait(duration) == IF Mutation = "no-margin" THEN duration
                  ELSE Fastest * (duration + IF Mutation = "no-stop-tail" THEN 0 ELSE Stop)

Init ==
    s = [t |-> 0, host |-> 0, control |-> 0, since |-> 0, seen |-> -1,
         term |-> 0, inc |-> 1, available |-> TRUE, hung |-> FALSE,
         mode |-> "running", deadline |-> Lease, stopping |-> 0,
         request |-> "empty", sent |-> 0, packetInc |-> 0,
         kind |-> "ordinary", maintenance |-> FALSE, heldSince |-> 0,
         owner |-> "old", replacement |-> FALSE,
         rev |-> 0, applied |-> 0, missed |-> FALSE,
         acceptedStale |-> FALSE, late |-> FALSE,
         slept |-> FALSE, crashed |-> FALSE, plannedDown |-> FALSE, replayed |-> FALSE, promiseUntil |-> 0, pendingCrash |-> FALSE, unseenCommit |-> FALSE]

(* Term and continuity changes reset the local wait. The same logical
   control clock can represent a new origin because these are differences.
   A durable maintenance hold restarts conservatively in the new term. *)
ChangeAuthority(up) ==
    /\ s.term < 1
    /\ s.owner = "old"
    /\ s' = [s EXCEPT !.term = @ + 1, !.since = s.control, !.seen = -1,
                      !.heldSince = s.control, !.available = up,
                      !.pendingCrash = @ \/ (s.kind = "maintenance"
                                              /\ s.request \in {"sent", "received", "round"}),
                      !.unseenCommit = @ \/ (s.maintenance /\ s.request = "reply"),
                      !.request = IF s.request \in {"sent", "received", "round"}
                                  THEN "discarded" ELSE @]

Drop == /\ s.available /\ s' = [s EXCEPT !.available = FALSE]

Regain ==
    /\ ~s.available
    /\ s' = [s EXCEPT !.available = TRUE, !.since = s.control, !.seen = -1,
                      !.heldSince = s.control]

(* An abstract aggregate certificate can only carry an already running
   host. Authority proves that a commit cannot coincide with the
   certificate's conservative expiry, including the forced-stop tail. *)
Carry ==
    /\ Profile = "promise"
    /\ s.mode = "running" /\ s.promiseUntil = 0
    /\ s' = [s EXCEPT !.promiseUntil = s.t + 2]

Tick(h, c) ==
    /\ s.t < Horizon
    /\ LET host == s.host + h
           ends == host >= s.deadline /\ s.t + 1 >= s.promiseUntil
       IN
       s' = [s EXCEPT !.t = @ + 1, !.host = host, !.control = @ + c,
             !.mode = CASE s.mode = "running" /\ ends -> "stopping"
                        [] s.mode = "stopping" /\ s.t + 1 >= s.stopping -> "idle"
                        [] OTHER -> @,
             !.stopping = IF s.mode = "running" /\ ends
                          THEN s.t + 1 + Stop ELSE @]

Sleep ==
    /\ s.mode = "running"
    /\ ~s.slept
    /\ s' = [s EXCEPT !.mode = "asleep", !.slept = TRUE]

Wake ==
    /\ s.mode = "asleep"
    /\ s' = [s EXCEPT !.mode = "idle"]

Hang ==
    /\ ~s.hung
    /\ s' = [s EXCEPT !.hung = TRUE]

CrashHost ==
    /\ ~s.crashed /\ s.mode = "running"
    /\ s' = [s EXCEPT !.mode = "idle", !.deadline = 0, !.hung = TRUE,
                      !.crashed = TRUE]

Reincarnate ==
    /\ s.inc = 1
    /\ s' = [s EXCEPT !.inc = 2, !.mode = "idle", !.deadline = 0, !.hung = FALSE]

Send ==
    /\ s.request = "empty"
    /\ Profile # "timing" \/ s.t <= 2
    /\ ~s.hung /\ s.mode # "asleep"
    /\ s' = [s EXCEPT !.sent = s.host, !.packetInc = s.inc, !.request = "sent",
                      !.kind = IF Profile = "maintenance" THEN "maintenance" ELSE "ordinary"]

Receive ==
    /\ s.available /\ s.owner = "old"
    /\ s.request = "sent"
    /\ s.packetInc = s.inc
    /\ s' = [s EXCEPT !.seen = s.control, !.request = "received"]

OpenRound ==
    /\ s.available /\ s.request = "received"
    /\ s' = [s EXCEPT !.request = "round"]

Issue ==
    /\ s.available /\ s.owner = "old" /\ s.request = "round"
    /\ s.packetInc = s.inc
    /\ s' = [s EXCEPT !.request = "reply",
                      !.maintenance = s.kind = "maintenance", !.heldSince = s.control]

Duration == IF s.kind = "maintenance" THEN Maintenance ELSE Lease
ReceiptDeadline == s.sent + Duration

Accept ==
    /\ s.request = "reply"
    /\ ~s.hung /\ s.mode # "asleep" /\ s.mode # "stopping"
    /\ Mutation = "ignore-incarnation" \/ s.inc = s.packetInc
    /\ Mutation = "receipt-clock" \/ s.host < ReceiptDeadline
    /\ s' = [s EXCEPT !.request = "consumed",
                      !.deadline = IF Mutation = "receipt-clock" THEN s.host + Duration
                                   ELSE IF ReceiptDeadline > @ THEN ReceiptDeadline ELSE @,
                      !.acceptedStale = s.inc # s.packetInc \/ s.host >= ReceiptDeadline]

DiscardExpired ==
    /\ s.request = "reply"
    /\ s.host >= ReceiptDeadline
    /\ s' = [s EXCEPT !.request = "discarded", !.late = TRUE]

(* Replay of a consumed packet is a stutter. A committed revocation of a
   different peer can be missed while this host's mesh lease is expired. *)
Replay ==
    /\ s.request = "consumed" /\ ~s.replayed
    /\ s' = [s EXCEPT !.replayed = TRUE]

Revoke ==
    /\ s.rev = 0 /\ s.host >= s.deadline
    /\ s' = [s EXCEPT !.rev = 1, !.missed = TRUE]

Apply ==
    /\ s.applied < s.rev
    /\ s' = [s EXCEPT !.applied = s.rev]

Admit ==
    /\ s.mode = "idle" /\ ~s.hung
    /\ s.host < s.deadline
    /\ Mutation = "skip-revocations" \/ s.applied = s.rev
    /\ s' = [s EXCEPT !.mode = "running"]

Loss ==
    /\ s.available /\ s.owner = "old"
    /\ s.promiseUntil = 0 \/ s.t >= s.promiseUntil + Stop
    /\ (Mutation = "no-leader-wait" /\ s.term = 1) \/ s.control - s.since >= Wait(Lease)
    /\ s.seen = -1 \/ s.control - s.seen >= Wait(Lease)
    /\ Mutation = "forget-maintenance" \/ ~s.maintenance
       \/ s.control - s.heldSince >= Wait(Maintenance)
    /\ s' = [s EXCEPT !.owner = "new"]

PlannedDown ==
    /\ s.available /\ ~s.plannedDown
    /\ s.maintenance /\ s.request = "consumed" /\ s.host < s.deadline
    /\ s' = [s EXCEPT !.available = FALSE, !.plannedDown = TRUE]

Replace ==
    /\ s.owner = "new" /\ ~s.replacement
    /\ s' = [s EXCEPT !.replacement = TRUE]

Next ==
    \/ \E h,c \in 1..Fastest: Tick(h,c)
    \/ Loss \/ Replace
    \/ /\ Profile \in {"timing", "maintenance"}
       /\ (\E up \in BOOLEAN: ChangeAuthority(up)) \/ Drop \/ Regain
    \/ Send \/ Receive \/ OpenRound \/ Issue \/ Accept \/ DiscardExpired \/ Replay
    \/ /\ Profile = "timing"
       /\ Sleep \/ Wake \/ Hang \/ CrashHost
    \/ /\ Profile = "return"
       /\ Reincarnate \/ Revoke \/ Apply
    \/ Admit \/ Carry \/ PlannedDown

Spec == Init /\ [][Next]_s
Running == s.mode \in {"running", "stopping"}
NoReplacedRunner == s.owner = "new" => ~Running
SingleRunner == ~(s.replacement /\ Running)
FreshReply == ~s.acceptedStale
CurrentRevocations == s.mode = "running" => s.applied = s.rev
CarryStaysRunning == s.t < s.promiseUntil => s.mode = "running"
NoSlowStop == ~(s.mode = "stopping" /\ s.control >= Lease
                /\ s.host < s.control /\ s.t < s.stopping)
NoPromiseCarry == ~(s.mode = "running" /\ s.host >= s.deadline /\ s.t < s.promiseUntil)
NoDuplicate == ~s.replayed
NoLateReply == ~s.late
NoReincarnatedReply == ~(s.request = "reply" /\ s.inc # s.packetInc)
NoUncommittedCrash == ~s.pendingCrash
NoPlannedDown == ~s.plannedDown
NoHostCrash == ~s.crashed
NoUnseenCommit == ~s.unseenCommit
NoMaintenanceStop == ~(s.maintenance /\ s.request = "consumed"
                        /\ s.mode = "stopping" /\ s.host = s.deadline)
NoMissedRevocation == ~(s.missed /\ s.request = "consumed"
                         /\ s.applied < s.rev /\ s.mode = "idle")
NoReplacement == ~s.replacement
NoWakeAfterDeadline == ~(s.slept /\ s.mode = "idle" /\ s.host >= s.deadline)
NoHungStop == ~(s.hung /\ s.mode = "idle" /\ s.host >= s.deadline)
=============================================================================
