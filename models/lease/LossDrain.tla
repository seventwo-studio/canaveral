------------------------------ MODULE LossDrain ------------------------------
EXTENDS Naturals, LeaseClock
CONSTANTS Mutation, TurnoverMark
VARIABLE s

D == 3
S == 1
L == 1
A == 1
B == 2
E == 2
Wait == DrainBound(D,S,L,A,B,E)
WaitUsed ==
    CASE Mutation = "equal-rates" -> D + S + L + E
      [] Mutation = "omit-stop-tail" -> B * (D + L) + E
      [] Mutation = "omit-wake-error" -> Wait - E
      [] OTHER -> Wait
Min(a,b) == IF a <= b THEN a ELSE b
Max(a,b) == IF a >= b THEN a ELSE b
Dec(a,b) == IF a > b THEN a-b ELSE 0
Age(a,b) == Min(a+b,Wait)
Init ==
    s = [leaders |-> 1, online |-> TRUE, barrier |-> TRUE, installAge |-> 0,
         cutoffAge |-> 0, wakeUsed |-> FALSE, toSend |-> 0, grant |-> 0,
         packet |-> 0, pendingApply |-> FALSE, loss |-> "none", inherited |-> FALSE, renewals |-> 0,
         deadline |-> D, tail |-> 0, cut |-> "both", attempted |-> FALSE]

Live == s.deadline > 0 \/ s.tail > 0
Authorised == s.loss \in {"committed","replacement"}
Guarantee == Authorised => ~Live

(* The physical stop primitive includes up to L real ticks to initiate,
   then S host units. The supported lattice has a slow rate of 1, so a
   tail of L+S real ticks is the exact worst case on that lattice. Every
   earlier physical stop is an observational refinement for this check. *)
Tick ==
    \E dh,dc \in A..B:
        s' = [s EXCEPT !.installAge = Age(@,dc), !.cutoffAge = Age(@,dc),
              !.toSend = Dec(@,dh), !.grant = Dec(@,dh), !.packet = Dec(@,dh),
              !.deadline = Dec(@,dh),
              !.tail = IF s.deadline > 0 /\ dh >= s.deadline
                       THEN L+S ELSE Dec(@,1)]
WakeJump ==
    /\ ~s.wakeUsed
    /\ s' = [s EXCEPT !.wakeUsed = TRUE, !.installAge = Age(@,E),
                                              !.cutoffAge = Age(@,E)]
NewClockOrigin ==
    /\ s.online /\ s.loss = "none"
    /\ s' = [s EXCEPT !.online = FALSE,
            !.installAge = IF Mutation = "reuse-clock-origin" THEN @ ELSE 0,
            !.cutoffAge = IF Mutation = "reuse-clock-origin" THEN @ ELSE 0,
            !.wakeUsed = FALSE]
Restart ==
    /\ ~s.online
    /\ s' = [s EXCEPT !.online = TRUE]
Elect ==
    /\ s.online
    \* The incoming leader may have an older local sample of an already
    \* applied predecessor. Its installation anchor covers that gap.
    /\ \E localAge \in {s.cutoffAge,Wait}:
           s' = [s EXCEPT !.leaders = Min(@+1,TurnoverMark), !.barrier = FALSE,
                          !.installAge = 0, !.cutoffAge = localAge,
                          !.inherited = @ \/ s.loss = "unresolved"]
(* An exact committed current-term boundary has inherited all committed
   predecessors. An earlier uncommitted append cannot signal ApplyGrant. *)
Barrier == s.online /\ ~s.barrier /\ s' = [s EXCEPT !.barrier = TRUE]
Route ==
    \E r \in {"both","old-only","none"} \ {s.cut}: s' = [s EXCEPT !.cut = r]
Request ==
    /\ s.deadline > 0 /\ s.cut # "none" /\ s.toSend < D
    /\ s' = [s EXCEPT !.toSend = D]

(* Commit is the Raft refinement boundary, not a local submit or match.
   A grant retains only its remaining host-clock value. Superseded
   packets with a smaller original deadline cannot extend execution. *)
CommitGrant ==
    /\ s.online /\ s.barrier /\ s.cut = "both" /\ s.loss = "none"
    /\ ~s.pendingApply /\ s.toSend > 0
    /\ s' = [s EXCEPT !.grant = s.toSend, !.toSend = 0, !.pendingApply = TRUE]
ApplyGrant ==
    /\ s.online /\ s.pendingApply
    /\ s' = [s EXCEPT !.pendingApply = FALSE, !.cutoffAge = 0,
          !.packet = Max(@,s.grant), !.grant = 0]
DeposedRequest ==
    /\ s.leaders > 1 /\ s.cut = "old-only" /\ s.toSend > 0
    /\ s' = [s EXCEPT !.attempted = TRUE, !.toSend = 0,
          !.packet = IF Mutation = "stale-sign" THEN Max(@,s.toSend) ELSE @]
Receive ==
    /\ s.packet > 0 /\ s.deadline > 0
    /\ s' = [s EXCEPT !.packet = 0, !.deadline = Max(@,s.packet),
            !.renewals = IF s.packet > s.deadline THEN Min(@+1,2) ELSE @]
ProposeLoss ==
    /\ s.loss = "none" /\ s.online /\ s.barrier
    /\ ~s.pendingApply
    /\ (Mutation = "skip-install-wait" \/ s.installAge >= WaitUsed)
    /\ (Mutation = "ignore-grant-cutoff" \/ s.cutoffAge >= WaitUsed)
    /\ s' = [s EXCEPT !.loss = "unresolved", !.inherited = FALSE]
(* This transition represents the matching-prefix application contract.
   The immutable unresolved loss can win through a later-term barrier,
   or a conflicting entry at its exact index can retire it. *)
ResolveLoss ==
    /\ s.online /\ s.barrier /\ s.cut = "both" /\ s.loss = "unresolved"
    /\ \E result \in {"none","committed"}:
           s' = [s EXCEPT !.loss = result,
                 !.inherited = result = "committed" /\ @]
StartReplacement ==
    /\ s.loss = "committed"
    /\ s' = [s EXCEPT !.loss = "replacement"]

Next == Tick \/ WakeJump \/ NewClockOrigin \/ Restart \/ Elect \/ Barrier \/ Route
        \/ Request \/ CommitGrant \/ ApplyGrant \/ DeposedRequest \/ Receive
        \/ ProposeLoss \/ ResolveLoss \/ StartReplacement
Spec == Init /\ [][Next]_s

NoTurnoverRace ==
    ~(s.leaders = TurnoverMark /\ s.attempted /\ s.renewals = 2 /\ s.loss = "replacement")
NoInheritedLoss ==
    ~(s.loss = "committed" /\ s.inherited)
NoRenewalTail ==
    ~(s.renewals = 2 /\ s.tail > 0)
NoGrantAfterCutoff ==
    ~(s.pendingApply /\ s.installAge = Wait /\ s.cutoffAge = Wait)
=============================================================================
