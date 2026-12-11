------------------------------ MODULE LossDrain ------------------------------
EXTENDS Integers, LeaseClock
CONSTANTS Mutation, TurnoverMark, PerWindowWake
VARIABLE s

D == 3
S == 1
L == 1
A == 1
B == 2
E == 2
Wait == DrainBound(D,S,L,A,B,E)
(* On this lattice a remote host origin can be behind the controller.
   Treating its stamp as a local anchor adds the offset to apparent age. *)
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
    \E offset \in IF Mutation = "host-stamp" THEN {-Wait,0} ELSE {0}:
     s = [hostOffset |-> offset, leaders |-> 1, online |-> TRUE, barrier |-> TRUE, installAge |-> 0,
         cutoffAge |-> 0, wakeUsed |-> FALSE, cutoffWake |-> FALSE, toSend |-> 0, grant |-> 0,
         packet |-> 0, pendingApply |-> FALSE, loss |-> "none", inherited |-> FALSE, earlyInherited |-> FALSE, followerApplied |-> FALSE, renewals |-> 0,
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
    /\ (~s.wakeUsed \/ (PerWindowWake /\ ~s.cutoffWake))
    /\ s' = [s EXCEPT !.wakeUsed = TRUE, !.cutoffWake = TRUE,
                       !.installAge = IF ~s.wakeUsed THEN Age(@,E) ELSE @,
                       !.cutoffAge = IF ~PerWindowWake \/ ~s.cutoffWake THEN Age(@,E) ELSE @]
NewClockOrigin ==
    /\ s.online /\ s.loss = "none"
    /\ s' = [s EXCEPT !.online = FALSE,
            !.installAge = IF Mutation = "reuse-clock-origin" THEN @ ELSE 0,
            !.cutoffAge = IF Mutation = "reuse-clock-origin" THEN @ ELSE 0,
            !.wakeUsed = FALSE, !.cutoffWake = FALSE]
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
                          !.wakeUsed = IF PerWindowWake THEN FALSE ELSE @,
                          !.grant = IF s.pendingApply THEN @ ELSE 0,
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
    /\ s.online /\ s.barrier /\ s.cut = "both"
    /\ (s.loss = "none" \/ (Mutation = "late-predecessor" /\ s.loss = "unresolved"))
    /\ ~s.pendingApply /\ s.grant = 0 /\ s.toSend > 0
    /\ s' = [s EXCEPT !.grant = s.toSend, !.toSend = 0, !.pendingApply = TRUE, !.followerApplied = FALSE]
ApplyGrant ==
    /\ s.online /\ s.pendingApply
    /\ s' = [s EXCEPT !.pendingApply = FALSE, !.cutoffAge = 0,
          !.cutoffWake = IF PerWindowWake THEN FALSE ELSE @]
ApplyFollower ==
    /\ s.pendingApply /\ ~s.followerApplied
    /\ s' = [s EXCEPT !.followerApplied = TRUE,
          !.pendingApply = IF Mutation = "follower-sign" THEN FALSE ELSE @,
          !.packet = IF Mutation = "follower-sign" THEN Max(@,s.grant) ELSE @,
          !.grant = IF Mutation = "follower-sign" THEN 0 ELSE @]
SignGrant ==
    /\ s.online /\ ~s.pendingApply /\ s.grant > 0
    /\ s' = [s EXCEPT !.packet = Max(@,s.grant), !.grant = 0]
DeposedRequest ==
    /\ s.leaders > 1 /\ s.cut = "old-only" /\ s.toSend > 0
    /\ s' = [s EXCEPT !.attempted = TRUE, !.toSend = 0,
          !.packet = IF Mutation = "stale-sign" THEN Max(@,s.toSend) ELSE @]
Receive ==
    /\ s.packet > 0 /\ s.deadline > 0
    /\ s' = [s EXCEPT !.packet = 0, !.deadline = Max(@,s.packet),
            !.renewals = IF s.packet > s.deadline THEN Min(@+1,2) ELSE @]
ProposeLoss ==
    /\ s.loss = "none" /\ s.online /\ (s.barrier \/ Mutation = "no-barrier")
    /\ (~s.pendingApply \/ Mutation = "propose-before-apply")
    /\ (Mutation = "skip-install-wait" \/ s.installAge >= WaitUsed)
    /\ (Mutation = "ignore-grant-cutoff" \/
          (IF Mutation = "host-stamp" THEN Age(s.cutoffAge, -s.hostOffset) ELSE s.cutoffAge) >= WaitUsed)
    /\ s' = [s EXCEPT !.loss = "unresolved", !.inherited = FALSE]
(* This transition represents the matching-prefix application contract.
   The immutable unresolved loss can win through a later-term barrier,
   or a conflicting entry at its exact index can retire it. The
   rewait-inherited diagnostic delays only an inherited committed
   result; conflict retirement stays immediate. *)
ResolveLoss ==
    /\ s.online /\ s.barrier /\ s.cut = "both" /\ s.loss = "unresolved"
    /\ \E result \in {"none","committed"}:
        /\ (Mutation # "rewait-inherited" \/ result # "committed" \/ ~s.inherited \/
              (s.installAge >= Wait /\ s.cutoffAge >= Wait))
        /\ s' = [s EXCEPT !.loss = result,
                 !.inherited = result = "committed" /\ @,
                 !.earlyInherited = @ \/ (result = "committed" /\ s.inherited /\ s.installAge < Wait)]
StartReplacement ==
    /\ s.loss = "committed"
    /\ s' = [s EXCEPT !.loss = "replacement"]

Next == Tick \/ WakeJump \/ NewClockOrigin \/ Restart \/ Elect \/ Barrier \/ Route
        \/ Request \/ CommitGrant \/ ApplyGrant \/ ApplyFollower \/ SignGrant \/ DeposedRequest \/ Receive
        \/ ProposeLoss \/ ResolveLoss \/ StartReplacement
Spec == Init /\ [][Next]_s

NoTurnoverRace ==
    ~(s.leaders = TurnoverMark /\ s.attempted /\ s.renewals = 2 /\ s.loss = "replacement")
NoInheritedLoss ==
    ~(s.loss = "committed" /\ s.inherited)
NoImmediateInheritedLoss == ~s.earlyInherited
NoRenewalTail ==
    ~(s.renewals = 2 /\ s.tail > 0)
NoGrantAfterCutoff ==
    ~(s.pendingApply /\ s.installAge = Wait /\ s.cutoffAge = Wait)
=============================================================================
