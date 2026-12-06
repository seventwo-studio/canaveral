---------------------------- MODULE CommittedClock ----------------------------
EXTENDS Integers, FiniteSets, LossPins
CONSTANTS Mutation, Voters, Horizon, MaxTerm, Cap, Grain, TrackIssue
VARIABLE s
vars == <<s>>

Slow == 1
Fast == 2
WakeError == 2
Min(a,b) == IF a <= b THEN a ELSE b
Divisor == Fast*Grain
Charge(n) ==
    Min(Cap, CASE Mutation = "undiscounted" -> n \div Grain
                [] Mutation = "round-up" -> (n+Divisor-1) \div Divisor
                [] OTHER -> n \div Divisor)

Init ==
    s = [real |-> 0, clock |-> 0, leader |-> 1, term |-> 1, ready |-> TRUE,
         age |-> 0, phase |-> "idle", matches |-> {}, sampled |-> 0,
         expected |-> 0, delta |-> 0, origin |-> 0, commitTerm |-> 0,
         applied |-> {}, applications |-> 0, inheritedAt |-> 0, lostAt |-> 0,
         issuedAt |-> -1, issuedClock |-> 0]

(* A real tick is 1/Grain seconds. Each clock adds Slow..Fast counts
   per tick. The driver converts counts to whole seconds. *)
Issue ==
    /\ TrackIssue /\ s.issuedAt = -1
    /\ s' = [s EXCEPT !.issuedAt = s.real, !.issuedClock = s.clock]

(* Increments of unobserved voter clocks cancel against their later
   baselines. Only the current driver's local elapsed amount is kept. *)
TickAt(rate) ==
    /\ s.real < Horizon*Grain
    /\ s' = [s EXCEPT !.real = @+1, !.age = Min(Divisor*(Horizon+1), @+rate)]
Tick == \E rate \in Slow..Fast: TickAt(rate)

(* The time source counts suspend. On an uncertain discontinuity the
   driver discards the interval instead of charging the jump. *)
Wake ==
    s' = [s EXCEPT !.age = IF Mutation = "charge-wake" THEN
                              Min(Divisor*(Horizon+1),@+WakeError) ELSE 0]

Elect(v) ==
    /\ v # s.leader /\ s.term < MaxTerm
    /\ s' = [s EXCEPT !.leader = v, !.term = @+1, !.ready = (Mutation = "no-barrier"),
         (* Negative: the incoming driver reuses a standby sample
            that can precede both the election and the barrier. *)
         !.age = IF Mutation = "early-baseline" THEN Fast*s.real ELSE 0,
         !.matches = {},
         !.phase = IF @ = "chosen" \/ (@ = "confirmation" /\ v \in s.matches)
                   THEN @ ELSE "idle"]

(* A fresh current-term barrier applies after inherited work resolves.
   The diagnostics vary its timing and the second baseline reset. *)
ApplyBarrier ==
    /\ ~s.ready
    /\ s.phase = "idle" \/ (Mutation = "barrier-before-inherited" /\
                            s.phase \in {"confirmation", "chosen"})
    /\ s' = [s EXCEPT !.ready = TRUE,
         !.age = IF Mutation \in {"early-baseline", "straddle"} THEN @ ELSE 0]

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

Advance(expected, delta) ==
    [s EXCEPT !.clock = @+delta, !.applied = @ \cup {expected}, !.applications = @+1]

Apply ==
    /\ s.phase = "chosen"
    /\ LET accepted == s.expected = s.clock
           result == IF accepted THEN Advance(s.expected, s.delta) ELSE s
       IN s' = [result EXCEPT !.phase = IF s.ready THEN "reply" ELSE "idle",
         !.inheritedAt = IF accepted /\ s.origin < s.commitTerm THEN s.clock+s.delta ELSE @]

(* A missing receipt and an error from a post-apply leadership recheck
   have the same cursor semantics. *)
Reply(failed) ==
    /\ s.phase = "reply"
    /\ s' = [s EXCEPT !.phase = "idle",
         !.lostAt = IF failed THEN s.clock ELSE @,
         !.age = IF failed /\ Mutation = "reuse-baseline" THEN s.sampled ELSE @]

(* A follower or a generic forwarding path can supply a syntactically
   valid command with current expected_at. Admission still refuses it. *)
BareTick ==
    /\ Mutation = "bare-applies"
    /\ \E voter \in Voters \ {s.leader}:
         s' = Advance(s.clock, 1)

(* A duplicate of an already applied confirmation may be delivered.
   Only the negative check bypasses the stale expected_at refusal. *)
Replay ==
    /\ s.applied # {} /\ s.expected \in s.applied /\ s.expected # s.clock
    /\ s' = IF Mutation = "skip-expected" THEN Advance(s.expected, s.delta) ELSE s

Next == Tick \/ Issue \/ Wake \/ ApplyBarrier \/ Sample \/ CommitIntent \/ Confirm \/
        CommitConfirmation \/ OverwriteInherited \/ Apply \/ BareTick \/ Replay \/
        (\E v \in Voters: Elect(v) \/ Match(v)) \/ (\E failed \in BOOLEAN: Reply(failed))
Spec == Init /\ [][Next]_vars

(* A subset of Next for finding the tight production-cap witness.
   One term, fastest permitted clock, fixed live quorum, no failures. *)
CapFiveNext ==
    TickAt(Fast) \/ Issue \/ Sample \/ Match(1) \/ Match(2) \/
    CommitIntent \/ Confirm \/ CommitConfirmation \/ Apply \/ Reply(FALSE)
CapFiveSpec == Init /\ [][CapFiveNext]_vars

NeverAhead == Grain*s.clock <= s.real
Slack == IF Mutation = "one-cap-margin" THEN Cap ELSE 2*Cap
PerInterval ==
    s.issuedAt = -1 \/ Grain*(s.clock-s.issuedClock) <= s.real-s.issuedAt+Grain*Slack
NoTightMargin ==
    ~(s.issuedAt # -1 /\ Grain*(s.clock-s.issuedClock) = s.real-s.issuedAt+Grain*2*Cap)
Monotonic == [][s.clock' >= s.clock]_vars
AtMostOnce == s.applications = Cardinality(s.applied)
NoInheritedThenFresh == ~(s.inheritedAt > 0 /\ s.clock > s.inheritedAt)
NoLostThenFresh == ~(s.lostAt > 0 /\ s.clock > s.lostAt)
NoCap == ~(s.delta = Cap /\ s.sampled \div Divisor > Cap /\ s.clock = Cap)
=============================================================================
