--------------------------- MODULE RecoveryProof ---------------------------
EXTENDS Integers, FiniteSets
CONSTANTS Voters, Hosts, Lost, Mutation
VARIABLES s, checking

Survivors == Voters \ Lost
TrustedJoint == FALSE
CheckedJoint == TRUE
OldList == Voters
NewList == Voters
JointOld == {1,2,3}
JointNew == {2,3,4}
EligibleLists == IF TrustedJoint THEN {OldList,NewList} ELSE {Voters}
CutBy(c) == \A list \in EligibleLists:
    2 * Cardinality((Survivors \ {c}) \cap list) < Cardinality(list)
ASSUME Lost \subseteq Voters /\ Survivors # {} /\
       (TrustedJoint => OldList \cup NewList = Voters) /\
       \A c \in Survivors: CutBy(c)
Original == CHOOSE h \in Hosts: \A other \in Hosts: h <= other
No == 0
NoAnchor == -1

(* One real tick is the slow-clock unit. D=1, S=1, L=1, a=1,
   b=2, E=1. The old workload may use its entire bounded stop window.
   The recovery candidate only consults its own elapsed clock. *)
Horizon == 4
RealTail == 3
Wait == 7
ClockTop == 2 * Horizon + 1
OldRuns ==
    s.cut = NoAnchor \/ s.now < s.cut + RealTail \/
    Mutation = "false-list" \/
    (Mutation = "joint-recovery" /\ s.phase = "joint" /\ ~TrustedJoint)
MayRecover(phase) == phase = "stable" \/ TrustedJoint
Physical ==
    (IF OldRuns THEN {Original} ELSE {}) \cup {s.started[c]: c \in {v \in Voters: s.started[v] # No}}
Guarantee == Cardinality(Physical) <= 1 /\ (OldRuns => s.booted = {})

WellTyped ==
    s \in [phase: {"stable","joint"}, now: 0..Horizon, cut: NoAnchor..Horizon,
           age: [Survivors -> NoAnchor..ClockTop], error: SUBSET Survivors,
           up: SUBSET Survivors,
           pledge: [Survivors -> Survivors \cup {No}],
           replies: [Survivors -> SUBSET Survivors],
           drained: SUBSET Survivors, booted: SUBSET Survivors,
           started: [Voters -> Hosts \cup {No}]]

Ages(t,cut,error,c) ==
    IF cut = NoAnchor THEN {NoAnchor} ELSE
        NoAnchor..(2 * (t - cut) + IF c \in error THEN 1 ELSE 0)

Inv ==
    /\ WellTyped /\ s.cut <= s.now
    /\ ~MayRecover(s.phase) => s.cut = NoAnchor /\ \A v \in Survivors: s.pledge[v] = No
    /\ \A c \in Survivors:
            /\ s.age[c] \in Ages(s.now,s.cut,s.error,c)
            /\ c \in s.error => s.age[c] >= 1
            /\ (s.pledge[c] = c) = (s.age[c] >= 0)
            /\ s.replies[c] \subseteq {v \in Survivors: s.pledge[v] = c}
            /\ s.started[c] # No => c \in s.booted /\ s.started[c] # Original
            /\ c \in s.drained => s.replies[c] = Survivors /\ MayRecover(s.phase) /\ s.age[c] >= Wait
    /\ \A c \in Lost: s.started[c] = No
    /\ s.booted \subseteq s.drained

ProtocolInit ==
    s = [phase |-> IF TrustedJoint THEN "joint" ELSE "stable", now |-> 0, cut |-> NoAnchor, up |-> Survivors,
         age |-> [c \in Survivors |-> NoAnchor], error |-> {},
         pledge |-> [v \in Survivors |-> No], replies |-> [c \in Survivors |-> {}],
         drained |-> {}, booted |-> {}, started |-> [c \in Voters |-> No]]

Pledge(v,c) ==
    /\ v \in s.up /\ c \in s.up
    /\ MayRecover(s.phase) \/ Mutation = "joint-recovery"
    /\ Mutation = "repeat-surrender" \/ s.pledge[v] = No
    /\ LET self == v = c /\ s.age[c] = NoAnchor IN
         s' = [s EXCEPT !.pledge[v] = c,
                        !.cut = IF self /\ s.cut = NoAnchor THEN s.now ELSE @,
                        !.age[c] = IF self THEN 0 ELSE @]

Reply(v,c) ==
    /\ s.pledge[v] = c /\ v \notin s.replies[c]
    /\ s' = [s EXCEPT !.replies[c] = @ \cup {v}]

(* The oldest possible ownership is frozen at the first self-surrender.
   Given a truly fenced half-list that event leaves fewer than a
   blocking set of possible old signers. A later candidate only waits
   longer. Old execution is a time envelope independent of seeding. *)
Drain(c) ==
    /\ c \in s.up /\ c \notin s.drained
    /\ MayRecover(s.phase) \/ Mutation = "joint-recovery"
    /\ s.replies[c] = Survivors /\ s.age[c] >= Wait
    /\ s' = [s EXCEPT !.drained = @ \cup {c}]

Seed(c) ==
    /\ c \in s.up /\ c \notin s.booted
    /\ MayRecover(s.phase) \/ Mutation = "joint-recovery"
    /\ CASE Mutation = "skip-recovery-wait" -> s.replies[c] = Survivors
         [] Mutation = "missing-reply" -> s.pledge[c] = c /\ s.age[c] >= Wait
         [] OTHER -> c \in s.drained
    /\ s' = [s EXCEPT !.booted = @ \cup {c}]

Start(c,h) ==
    /\ c \in s.booted /\ s.started[c] = No /\ h # Original
    /\ s' = [s EXCEPT !.started[c] = h]

CrashOrRestart(v) ==
    s' = [s EXCEPT !.up = IF v \in @ THEN @ \ {v} ELSE @ \cup {v},
         !.pledge = IF Mutation = "forget-surrender" /\ v \in s.up /\ v \in Survivors
                    THEN [@ EXCEPT ![v] = No] ELSE @]

EnterJoint ==
    /\ s.phase = "stable" /\ s.cut = NoAnchor /\ \A v \in Survivors: s.pledge[v] = No
    /\ s' = [s EXCEPT !.phase = "joint"]

Tick ==
    /\ s.now < Horizon
    /\ \E rates \in [Survivors -> 1..2]:
           s' = [s EXCEPT !.now = @+1, !.age = [c \in Survivors |->
                    IF s.age[c] = NoAnchor THEN NoAnchor ELSE s.age[c] + rates[c]]]

Wake(c) ==
    /\ s.age[c] >= 0 /\ c \notin s.error
    /\ s' = [s EXCEPT !.error = @ \cup {c}, !.age[c] = @+1]

Next ==
    \/ \E v,c \in Survivors: Pledge(v,c) \/ Reply(v,c)
    \/ \E c \in Survivors: Drain(c) \/ Seed(c) \/ Wake(c) \/ (\E h \in Hosts: Start(c,h))
    \/ \E v \in Survivors: CrashOrRestart(v)
    \/ Tick \/ EnterJoint

Init == ProtocolInit /\ checking = FALSE
Run == Init /\ [][Next /\ UNCHANGED checking]_<<s,checking>>

InvStates ==
    \E phase \in {"stable","joint"}, up \in SUBSET Survivors,
       pledge \in [Survivors -> Survivors \cup {No}],
       now \in 0..Horizon:
       \E cut \in NoAnchor..now, error \in SUBSET Survivors:
         /\ ~MayRecover(phase) => cut = NoAnchor /\ \A v \in Survivors: pledge[v] = No
         /\ \E age \in [Survivors -> NoAnchor..ClockTop]:
             /\ \A c \in Survivors:
                    /\ age[c] \in Ages(now,cut,error,c)
                    /\ c \in error => age[c] >= 1
                    /\ (pledge[c] = c) = (age[c] >= 0)
             /\ \E replies \in [Survivors -> SUBSET Survivors]:
                 /\ \A c \in Survivors: replies[c] \subseteq {v \in Survivors: pledge[v] = c}
                 /\ LET eligible == {c \in Survivors:
                           replies[c] = Survivors /\ MayRecover(phase) /\ age[c] >= Wait}
                    IN \E drained \in SUBSET eligible:
                        \E booted \in SUBSET drained:
                            \E choice \in [booted -> (Hosts \ {Original}) \cup {No}]:
                                s = [phase |-> phase, up |-> up, pledge |-> pledge,
                                     replies |-> replies, drained |-> drained, booted |-> booted,
                                     started |-> [c \in Voters |-> IF c \in booted THEN choice[c] ELSE No],
                                     now |-> now, cut |-> cut, age |-> age, error |-> error]

InductInit == InvStates /\ checking = TRUE
InductNext == checking /\ Next /\ checking' = FALSE
Induction == InductInit /\ [][InductNext]_<<s,checking>>
Base == Init /\ [][UNCHANGED <<s,checking>>]_<<s,checking>>
NoJointStart == s.phase # "joint" \/ \A c \in Survivors: s.started[c] = No
=============================================================================
