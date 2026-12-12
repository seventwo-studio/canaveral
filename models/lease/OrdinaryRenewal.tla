--------------------------- MODULE OrdinaryRenewal --------------------------
EXTENDS Naturals

CONSTANT Mutation
VARIABLE s

Requests == 1..2
D == 3
Horizon == 4
NoStamp == Horizon + 1
EmptyEntry == [term |-> 0, applied |-> FALSE]
Init ==
    s = [now |-> 0, term |-> 1, role |-> "leader", barrier |-> TRUE,
         effective |-> "pinned", disabled |-> FALSE, stamps |-> <<0, NoStamp>>,
         entry |-> [r \in Requests |-> EmptyEntry], inbox |-> {},
         seen |-> {}, deadline |-> D, reference |-> D]

(* A trusted consensus input: elect the other controller at most once.
   ApplyBarrier and ApplyRenewal consume durable commit and apply
   notifications, not a notification of submission or local storage. *)
Elect ==
    /\ s.term = 1
    /\ s' = [s EXCEPT !.term = 2, !.role = "leader", !.barrier = FALSE]
ApplyBarrier ==
    /\ s.role = "leader" /\ ~s.barrier
    /\ s' = [s EXCEPT !.barrier = TRUE]
Crash ==
    /\ s.role = "leader"
    /\ s' = [s EXCEPT !.role = "offline", !.barrier = FALSE]
Restart ==
    /\ s.role = "offline"
    /\ s' = [s EXCEPT !.role = "follower"]

(* The mismatch is an observed effective configuration, including a
   membership entry learned outside the normal package admission path. *)
Change(kind) ==
    /\ s.effective = "pinned" /\ ~s.disabled
    /\ s' = [s EXCEPT !.effective = kind, !.disabled = TRUE]
OverwriteChange ==
    /\ s.effective # "pinned"
    /\ s' = [s EXCEPT !.effective = "pinned"]
Pinned == s.effective = "pinned" /\ ~s.disabled

Send ==
    /\ s.now \in 1..2 /\ s.stamps[2] = NoStamp
    /\ s' = [s EXCEPT !.stamps[2] = s.now]
Propose(r) ==
    /\ s.role = "leader" /\ Pinned
    /\ s.stamps[r] # NoStamp /\ s.now < s.stamps[r] + D
    /\ s.entry[r].term < s.term
    /\ s' = [s EXCEPT !.entry[r] = [term |-> s.term, applied |-> FALSE]]
ApplyRenewal(r) ==
    /\ s.role = "leader" /\ s.barrier
    /\ s.entry[r].term = s.term /\ ~s.entry[r].applied
    /\ s' = [s EXCEPT !.entry[r].applied = TRUE]
Sign(r) ==
    /\ s.role = "leader" /\ s.entry[r].term # 0
    /\ (Pinned \/ Mutation = "ignore-effective")
    /\ ((s.barrier /\ s.entry[r].applied /\ s.entry[r].term = s.term)
        \/ Mutation = "sign-inherited")
    /\ LET grant == [request |-> r, stamp |-> s.stamps[r], term |-> s.term,
                     committedTerm |-> IF s.entry[r].applied THEN s.entry[r].term ELSE 0,
                     barrier |-> s.barrier, pinned |-> Pinned]
       IN s' = [s EXCEPT !.inbox = @ \cup {grant}]

Eligible(g) ==
    /\ g.stamp = s.stamps[g.request]
    /\ s.now < g.stamp + D
    /\ s.now < s.reference
Later(x, y) == IF x >= y THEN x ELSE y
Receive(g) ==
    /\ g \in s.inbox
    /\ LET until == (IF Mutation = "receipt-clock" THEN s.now
                      ELSE s.stamps[g.request]) + D
       IN s' = [s EXCEPT !.inbox = @ \ {g},
                         !.seen = IF Eligible(g) THEN @ \cup {g.request} ELSE @,
                         !.deadline = IF Eligible(g) THEN Later(@, until) ELSE @,
                         !.reference = IF Eligible(g) THEN Later(@, g.stamp + D) ELSE @]
Tick == s.now < Horizon /\ s' = [s EXCEPT !.now = @ + 1]

Next ==
    \/ Elect \/ ApplyBarrier \/ Crash \/ Restart
    \/ Change("joint") \/ Change("learner") \/ OverwriteChange
    \/ Send \/ Tick
    \/ \E r \in Requests: Propose(r) \/ ApplyRenewal(r) \/ Sign(r)
    \/ \E g \in s.inbox: Receive(g)
Spec == Init /\ [][Next]_s

Certified ==
    \A g \in s.inbox: g.pinned /\ g.barrier /\ g.committedTerm = g.term
Deadline == s.deadline = s.reference

NoDelayed == ~(\E g \in s.inbox: s.now >= g.stamp + D /\ s.now < s.deadline)
NoReorder ==
    ~(2 \in s.seen /\ 1 \notin s.seen /\
      (\E g \in s.inbox: g.request = 1 /\ Eligible(g)))
NoInherited ==
    ~(s.term = 2 /\ ~s.barrier /\
      (\E r \in Requests: s.entry[r].term = 1 /\ ~s.entry[r].applied))
NoTermRetry ==
    ~(\E old, new \in s.inbox: old.request = new.request /\ old.term < new.term)
NoCommittedBeforeReplyCrash ==
    ~(s.role = "offline" /\ s.inbox = {} /\
      (\E r \in Requests: s.entry[r].applied))
NoJointInFlight ==
    ~(s.effective = "joint" /\ (\E r \in Requests: s.entry[r].applied))
NoLearnerAfterRestart ==
    ~(s.effective = "learner" /\ s.role = "follower" /\
      (\E r \in Requests: s.entry[r].applied))
NoOverwrittenAfterRestart ==
    ~(s.disabled /\ s.effective = "pinned" /\ s.role = "follower")
=============================================================================
