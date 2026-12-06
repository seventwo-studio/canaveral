---------------------------- MODULE CommittedClock ----------------------------
EXTENDS Naturals, FiniteSets, LossPins
CONSTANTS Mutation, Voters, Horizon, MaxTerm
VARIABLE s
vars == <<s>>

Slow == 1
Fast == 2
WakeError == 2
Cap == 5
Min(a,b) == IF a <= b THEN a ELSE b
Charge(n) == Min(Cap, IF Mutation = "undiscounted" THEN n ELSE n \div Fast)

Init ==
    s = [real |-> 0, clock |-> 0, leader |-> 1, term |-> 1, ready |-> TRUE,
         age |-> 0, phase |-> "idle", matches |-> {}, sampled |-> 0,
         expected |-> 0, delta |-> 0, origin |-> 0, commitTerm |-> 0,
         applied |-> {}, duplicate |-> FALSE, inheritedAt |-> 0, lostAt |-> 0]

(* Increments of unobserved voter clocks cancel against their later
   baselines. Only the current driver's local elapsed amount is kept. *)
Tick ==
    /\ s.real < Horizon
    /\ \E rate \in [Voters -> Slow..Fast]:
         s' = [s EXCEPT !.real = @+1, !.age = Min(Fast*(Horizon+1), @+rate[s.leader])]

(* The time source counts suspend. On an uncertain discontinuity the
   driver discards the interval instead of charging the jump. *)
Wake ==
    s' = [s EXCEPT !.age = IF Mutation = "charge-wake" THEN
                              Min(Fast*(Horizon+1),@+WakeError) ELSE 0]

Elect(v) ==
    /\ v # s.leader /\ s.term < MaxTerm
    /\ s' = [s EXCEPT !.leader = v, !.term = @+1, !.ready = FALSE,
         (* Negative: the incoming driver reuses a standby sample
            that can precede both the election and the barrier. *)
         !.age = IF Mutation = "early-baseline" THEN Fast*s.real ELSE 0,
         !.matches = {},
         !.phase = IF @ = "chosen" \/ (@ = "confirmation" /\ v \in s.matches)
                   THEN @ ELSE "idle"]

(* This is application of a fresh current-term barrier, not an
   observation that the local process believes it is leader. A chosen
   or inherited confirmation must apply, or be resolved as a conflict
   before this event. *)
ApplyBarrier ==
    /\ ~s.ready /\ s.phase = "idle"
    /\ s' = [s EXCEPT !.ready = TRUE,
                       !.age = IF Mutation = "early-baseline" THEN @ ELSE 0]

Sample ==
    /\ s.ready /\ s.phase = "idle" /\ Charge(s.age) > 0
    /\ s' = [s EXCEPT !.expected = s.clock, !.delta = Charge(s.age),
         !.sampled = s.age, !.age = 0, !.origin = s.term, !.commitTerm = 0,
         !.phase = "intent", !.matches = {}]

(* Each match stands for a distinct durable match of the exact slot.
   The current term's prefix may contain an older confirmation. *)
Match(v) ==
    /\ s.phase \in {"intent","confirmation"} /\ v \notin s.matches
    /\ s' = [s EXCEPT !.matches = @ \cup {v}]
CommitIntent ==
    /\ s.phase = "intent" /\ MajorityOf(s.matches,Voters)
    /\ s' = [s EXCEPT !.phase = "inert", !.matches = {}]
Confirm ==
    /\ s.phase = "inert" /\ s.origin = s.term /\ s.ready
    /\ s' = [s EXCEPT !.phase = "confirmation", !.matches = {}]
CommitConfirmation ==
    /\ s.phase = "confirmation" /\ MajorityOf(s.matches,Voters)
    /\ s' = [s EXCEPT !.phase = "chosen", !.matches = {}, !.commitTerm = s.term]
OverwriteInherited ==
    /\ s.phase = "confirmation" /\ s.origin < s.term
    /\ s' = [s EXCEPT !.phase = "idle", !.matches = {}]

Apply ==
    /\ s.phase = "chosen"
    /\ LET accepted == s.expected = s.clock
       IN s' = [s EXCEPT !.phase = IF s.ready THEN "reply" ELSE "idle",
         !.clock = IF accepted THEN @+s.delta ELSE @,
         !.applied = IF accepted THEN @ \cup {s.expected} ELSE @,
         !.duplicate = @ \/ (accepted /\ s.expected \in s.applied),
         !.inheritedAt = IF accepted /\ s.origin < s.commitTerm THEN s.clock+s.delta ELSE @]
Reply(lost) ==
    /\ s.phase = "reply"
    /\ s' = [s EXCEPT !.phase = "idle",
         !.lostAt = IF lost THEN s.clock ELSE @,
         !.age = IF lost /\ Mutation = "reuse-baseline" THEN s.sampled ELSE @]

(* A follower or a generic forwarding path can supply a syntactically
   valid command with current expected_at. Admission still refuses it. *)
BareTick ==
    /\ Mutation = "bare-applies"
    /\ \E voter \in Voters \ {s.leader}:
         s' = [s EXCEPT !.clock = @+1]

(* A duplicate of an already applied confirmation may be delivered.
   Only the negative check bypasses the stale expected_at refusal. *)
Replay ==
    /\ s.applied # {} /\ s.expected \in s.applied /\ s.expected # s.clock
    /\ s' = IF Mutation = "skip-expected"
            THEN [s EXCEPT !.clock = @+s.delta, !.duplicate = TRUE]
            ELSE s

Next == Tick \/ Wake \/ ApplyBarrier \/ Sample \/ CommitIntent \/ Confirm \/
        CommitConfirmation \/ OverwriteInherited \/ Apply \/ BareTick \/ Replay \/
        (\E v \in Voters: Elect(v) \/ Match(v)) \/ (\E lost \in BOOLEAN: Reply(lost))
Spec == Init /\ [][Next]_vars

NeverAhead == s.clock <= s.real
Monotonic == [][s.clock' >= s.clock]_vars
AtMostOnce == ~s.duplicate
NoInheritedThenFresh == ~(s.inheritedAt > 0 /\ s.clock > s.inheritedAt)
NoLostThenFresh == ~(s.lostAt > 0 /\ s.clock > s.lostAt)
NoCap == ~(s.delta = Cap /\ s.sampled \div Fast > Cap /\ s.clock = Cap)
=============================================================================
