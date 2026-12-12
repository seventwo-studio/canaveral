----------------------------- MODULE RecoveryEpoch ---------------------------
EXTENDS Integers, FiniteSets, Sequences, RecoveryScenarios
CONSTANTS Voters, Old, New, Listed, Hosts, Horizon, Joint, Schedule, Mutation
VARIABLES s, step

Original == CHOOSE h \in Hosts: \A other \in Hosts: h <= other
Lease == 2
PromiseWindow == 3
Stop == 1
Wait == PromiseWindow + Stop
No == 0
Replica == [up |-> TRUE, fence |-> FALSE, pledge |-> No, epoch |-> 1, inc |-> 1,
            clean |-> TRUE, current |-> TRUE, applied |-> 0]
Record == [approved |-> FALSE, at |-> 0, replies |-> {}, booted |-> FALSE,
           snapshot |-> -1, started |-> No]
Reply == [from |-> No, to |-> No, position |-> 0]

Init ==
    /\ step = 0
    /\ s = [now |-> 0, node |-> [v \in Voters |-> [Replica EXCEPT !.applied = v]],
         candidate |-> [c \in Voters |-> Record],
         packet |-> {}, oldUntil |-> Lease, carriedUntil |-> 0, rejected |-> {},
         phase |-> IF Joint THEN "joint" ELSE "stable"]

Act(op,a,b) ==
    /\ step < Len(Schedule)
    /\ \E p \in Schedule[step+1]: p[1] = op /\ (p[2] = No \/ p[2] = a)
                                            /\ (p[3] = No \/ p[3] = b)
Survivors == Old \ Listed
OldLive == s.now < (IF s.oldUntil >= s.carriedUntil THEN s.oldUntil ELSE s.carriedUntil) + Stop
CanOldPromise(v) ==
    LET x == s.node[v] IN
    x.up /\ ~x.fence /\ x.epoch = 1 /\ x.pledge = No
Physical == (IF OldLive THEN {Original} ELSE {}) \cup
            {s.candidate[c].started: c \in {k \in Voters: s.candidate[k].started # No}}
Guarantee == Cardinality(Physical) <= 1 /\
             (OldLive => \A c \in Voters: ~s.candidate[c].booted)
(* Physical is a set of hosts, so it cannot count two groups or two starts
   on one host. A voter takes part in at most one recovery of an epoch. *)
SingleRecovery == Cardinality({c \in Voters: s.candidate[c].booted}) <= 1

Fence(v) ==
    /\ Act("fence",v,No) /\ v \in Listed
    /\ s' = [s EXCEPT !.node[v].up = FALSE, !.node[v].fence = TRUE]

Fault(v,up) ==
    /\ Act(IF up THEN "restart" ELSE "crash",v,No) /\ s.node[v].up # up
    /\ s' = [s EXCEPT !.node[v].up = up]

(* The operator presents a fixed fenced roster, not a read of peer
   processes from the candidate. A false attestation is the exception. *)
Approve(c) ==
    /\ Act("approve",c,No) /\ c \in Survivors /\ s.node[c].up /\ s.node[c].pledge = No
    /\ Mutation = "joint-recovery" \/ s.phase = "stable"
    /\ Mutation = "false-list" \/ (\A v \in Listed: s.node[v].fence)
    /\ 2 * Cardinality(Survivors \ {c}) < Cardinality(Old)
    /\ s' = [s EXCEPT !.node[c].pledge = c, !.candidate[c].approved = TRUE,
         !.candidate[c].replies = {[Reply EXCEPT !.from = c, !.to = c, !.position = s.node[c].applied]},
         !.candidate[c].at = s.now]

Surrender(v,c) ==
    /\ Act("surrender",v,c) /\ v \in Survivors /\ c \in Survivors /\ v # c
    /\ s.node[v].up /\ s.node[v].epoch = 1 /\ s.node[v].pledge = No
    /\ s.candidate[c].approved
    /\ s' = [s EXCEPT !.node[v].pledge = c,
                        !.packet = @ \cup {[Reply EXCEPT !.from = v, !.to = c,
                                                            !.position = s.node[v].applied]}]

Receive(m) ==
    LET c == m.to IN
    /\ Act("receive",c,m.from) /\ s.node[c].up /\ s.candidate[c].approved
    /\ s' = [s EXCEPT !.packet = @ \ {m}, !.candidate[c].replies = @ \cup {m}]

Promise(v) ==
    /\ Act("promise",v,No) /\ CanOldPromise(v)
    /\ LET membership == IF s.phase = "joint" THEN New ELSE Old
       IN v \in membership /\ Cardinality(membership) = 2
    /\ s.now < s.oldUntil \/ s.now < s.carriedUntil
    /\ s' = [s EXCEPT !.carriedUntil = s.now + PromiseWindow]

Seed(c) ==
    LET q == s.candidate[c] IN
    /\ Act("seed",c,No) /\ q.approved /\ ~q.booted /\ s.node[c].up
    /\ Mutation = "missing-reply" \/ {r.from: r \in q.replies} = Survivors
    /\ Mutation = "skip-recovery-wait" \/ s.now >= q.at + Wait
    /\ LET chosen == CHOOSE r \in q.replies:
              \A peer \in q.replies: r.position >= peer.position
       IN s' = [s EXCEPT !.candidate[c].booted = TRUE, !.candidate[c].snapshot = chosen.position,
                         !.node[c].epoch = 2, !.node[c].applied = 0]

Start(c,h) ==
    /\ Act("start",c,h) /\ s.candidate[c].booted /\ s.candidate[c].started = No
    /\ h \in Hosts \ {Original}
    /\ s' = [s EXCEPT !.candidate[c].started = h]

Join(c,v) ==
    /\ Act("join",c,v) /\ s.candidate[c].booted /\ s.node[v].up /\ s.node[v].epoch = 1
    /\ s' = [s EXCEPT !.node[v].epoch = 2, !.node[v].inc = @ + 1,
                        !.node[v].applied = 0, !.node[v].clean = FALSE, !.node[v].current = FALSE]

Clean(v) ==
    /\ Act("clean",v,No) /\ s.node[v].epoch = 2 /\ ~s.node[v].clean /\ s.node[v].up
    /\ s' = [s EXCEPT !.node[v].clean = TRUE]

Promote(c,v) ==
    /\ Act("promote",c,v) /\ s.candidate[c].booted
    /\ s.node[v].epoch = 2 /\ s.node[v].clean /\ ~s.node[v].current
    /\ s' = [s EXCEPT !.node[v].current = TRUE]

OldCommand(v) ==
    /\ Act("old-command",v,No)
    /\ s.node[v].epoch # 1 \/ s.node[v].inc # 1
    /\ s' = [s EXCEPT !.rejected = @ \cup {v}]

ActNext ==
    \/ /\ step < Len(Schedule) /\ Act("skip",No,No) /\ UNCHANGED s
    \/ /\ Act("tick",No,No) /\ s.now < Horizon /\ s' = [s EXCEPT !.now = @ + 1]
    \/ \E m \in s.packet: Receive(m)
    \/ \E v \in Voters:
          Fence(v) \/ Fault(v,TRUE) \/ Fault(v,FALSE) \/ Approve(v) \/ Promise(v)
          \/ Seed(v) \/ Clean(v) \/ OldCommand(v)
          \/ (\E c \in Voters: Surrender(v,c) \/ Join(c,v) \/ Promote(c,v))
          \/ (\E h \in Hosts: Start(v,h))
Next == ActNext /\ step' = step + 1
Spec == Init /\ [][Next]_<<s,step>>

NoDuplicatePhysical == Cardinality(Physical) <= 1
NoReturnedVoter == ~\E v \in Listed:
    s.node[v].epoch = 2 /\ s.node[v].inc = 2 /\ s.node[v].current /\ v \in s.rejected
NoRecoveredSnapshot == s.candidate[1].snapshot < 2
NoContinuedSplit == ~(s.now = 6 /\ OldLive /\ \A c \in Voters: ~s.candidate[c].booted)
=============================================================================
