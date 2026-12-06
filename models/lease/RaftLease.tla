----------------------------- MODULE RaftLease -----------------------------
EXTENDS Integers, FiniteSets, Sequences, RaftScenarios, LossPins
CONSTANTS Voters, Hosts, Horizon, Mutation, Schedule, MaxSteps
VARIABLES nodes, host, net, cut, now, step, owner, running, storedLoss
vars == <<nodes, host, net, cut, now, step, owner, running, storedLoss>>

OldHost == CHOOSE h \in Hosts: \A other \in Hosts: h <= other
MaxIndex == 3
Lease == 2
Stop == 1
PromiseWindow == 4
IsQuorum(vs) == 2 * Cardinality(vs) > Cardinality(Voters)
EmptyMatch == [v \in Voters |-> 0]
Replica == [term |-> 1, voted |-> 0, leader |-> FALSE, candidate |-> FALSE,
            ballots |-> {}, match |-> EmptyMatch, log |-> <<>>, commit |-> 0,
            applied |-> 0, clock |-> 0, pin |-> {}, pinClock |-> EmptyMatch,
            promiseUntil |-> 0, up |-> TRUE, anchor |-> 0, grantCutoff |-> 0,
            assignment |-> OldHost, request |-> -1]
Host == [clock |-> 0, validUntil |-> Lease, physicalUntil |-> Lease + Stop, certVoter |-> 0, certUntil |-> 0,
         ordinaryUntil |-> Lease]
Packet == [kind |-> "", from |-> 0, to |-> 0, term |-> 0, previous |-> 0,
           prevTerm |-> 0, entries |-> <<>>, index |-> 0, stamp |-> 0]

Init ==
    /\ nodes = [v \in Voters |-> [Replica EXCEPT !.leader = v = 1, !.voted = 1,
                                             !.pinClock = [i \in 1..MaxIndex |-> 0]]]
    /\ host = Host /\ now = 0 /\ step = 0 /\ net = {} /\ cut = {}
    /\ owner = OldHost /\ running = {} /\ storedLoss = {}

Allow(op,a,b) ==
    /\ step < MaxSteps
    /\ IF Schedule = <<>> THEN TRUE
       ELSE step < Len(Schedule) /\
         \E p \in Schedule[step+1]: p[1] = op /\ (p[2] = 0 \/ p[2] = a)
                                            /\ (p[3] = 0 \/ p[3] = b)
Delivered(m) == m \in net /\ <<m.from,m.to>> \notin cut
Max(a,b) == IF a >= b THEN a ELSE b
TermAt(xs,i) == IF i = 0 THEN 0 ELSE xs[i].term
Leader(c) == nodes[c].up /\ nodes[c].leader
Pinned(c) ==
    IF Mutation \in {"timed-pin","legacy-gates"}
    THEN \E i \in nodes[c].pin: nodes[c].clock < nodes[c].pinClock[i]
    ELSE nodes[c].pin # {}

(* Each normal grant and loss consumes the next slot after the local
   applied prefix. A no-op barrier is the only append allowed here
   across an inherited unresolved lease-sensitive slot. *)
Heartbeat(c) ==
    LET m == [Packet EXCEPT !.kind = "heartbeat", !.from = OldHost, !.to = c,
                            !.stamp = host.clock] IN
    /\ Allow("heartbeat",c,0) /\ m \notin net
    /\ net' = net \cup {m}
    /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

HearHeartbeat(m) ==
    /\ Allow("request",m.to,0) /\ Delivered(m) /\ Leader(m.to)
    /\ nodes' = [nodes EXCEPT ![m.to].request = m.stamp]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

AppendGrant(c) ==
    LET x == nodes[c] IN
    /\ Allow("grant-entry",c,0) /\ Leader(c)
    /\ Len(x.log) < MaxIndex /\ x.applied = Len(x.log)
    /\ x.request >= 0 /\ x.assignment = OldHost
    /\ nodes' = [nodes EXCEPT ![c].log =
          Append(@,[term |-> x.term, kind |-> "grant", stamp |-> x.request, target |-> OldHost]),
          ![c].request = -1]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

AppendLoss(c,h) ==
    LET x == nodes[c] i == Len(x.log) + 1
        cutoff == IF Mutation = "ignore-grant-cutoff" THEN x.anchor
                  ELSE Max(x.anchor,x.grantCutoff)
    IN /\ Allow("loss",c,0) /\ Leader(c) /\ h # OldHost
       /\ i <= MaxIndex /\ x.applied = Len(x.log) /\ x.assignment = OldHost
       /\ Mutation \in {"early-append","legacy-gates"} \/ x.clock - cutoff >= Lease + Stop
       /\ Mutation = "leader-over-promise" \/ x.clock >= x.promiseUntil
       /\ nodes' = [nodes EXCEPT ![c].log =
              Append(@,[term |-> x.term, kind |-> "loss", stamp |-> 0, target |-> h]),
              ![c].pin = @ \cup {i}, ![c].pinClock[i] = x.clock + 1]
       /\ storedLoss' = storedLoss \cup {<<i,c>>}
       /\ UNCHANGED <<host,net,cut,now,owner,running>>

AppendBarrier(c) ==
    LET x == nodes[c] IN
    /\ Allow("barrier",c,0) /\ Leader(c) /\ Len(x.log) < MaxIndex
    /\ nodes' = [nodes EXCEPT ![c].log = Append(@,[term |-> x.term, kind |-> "barrier", stamp |-> 0, target |-> 0])]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

SendAppend(c,v,i) ==
    LET x == nodes[c]
        m == [Packet EXCEPT !.kind = "append", !.from = c, !.to = v, !.term = x.term,
                     !.previous = i, !.prevTerm = TermAt(x.log,i),
                     !.entries = SubSeq(x.log,i+1,Len(x.log)), !.index = x.commit]
    IN /\ Allow("propose",c,v) /\ Leader(c) /\ v # c /\ m \notin net
       /\ net' = net \cup {m}
       /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

StoreAppend(m) ==
    LET v == m.to x == nodes[v]
        sent == SubSeq(x.log,1,m.previous) \o m.entries
        next == Merge(x.log,m.previous,m.entries)
        added == LossWrites(x.log,next)
        reply == [Packet EXCEPT !.kind = "ack", !.from = v, !.to = m.from,
                                !.term = m.term, !.index = Len(sent), !.entries = sent]
    IN /\ Allow("store",m.from,v) /\ Delivered(m) /\ x.up
       /\ Mutation = "stale-append" \/ m.term >= x.term
       /\ m.previous <= Len(x.log) /\ TermAt(x.log,m.previous) = m.prevTerm
       /\ Prefix(SubSeq(x.log,1,x.commit), next)
       /\ Mutation = "follower-over-promise" \/ added = {} \/ x.clock >= x.promiseUntil
       /\ nodes' = [nodes EXCEPT ![v].term = Max(x.term,m.term),
                        ![v].voted = IF m.term > x.term THEN 0 ELSE @,
                        ![v].leader = FALSE, ![v].candidate = FALSE, ![v].log = next,
                        ![v].commit = Max(x.commit, IF m.index <= Len(sent) THEN m.index ELSE Len(sent)),
                        ![v].pin = StorePins(@,x.log,next),
                        ![v].pinClock = [i \in 1..MaxIndex |->
                              IF i \in added THEN x.clock + 1 ELSE x.pinClock[i]]]
       /\ net' = (net \ {m}) \cup {reply}
       /\ storedLoss' = storedLoss \cup {<<i,v>>: i \in added}
       /\ UNCHANGED <<host,cut,now,owner,running>>

HearAppend(m) ==
    LET c == m.to x == nodes[c] IN
    /\ Allow("ack",m.from,c) /\ Delivered(m) /\ Leader(c)
    /\ m.term = x.term /\ Prefix(m.entries,x.log)
    /\ nodes' = [nodes EXCEPT ![c].match[m.from] = Max(@,m.index)]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

(* Raft commits a current-term index from its local replication matches.
   The prefix, including inherited entries, commits with that index.
   Neither this action nor application performs a new lease check. *)
CommitPrefix(c,i) ==
    LET x == nodes[c] IN
    /\ Allow("commit",c,0) /\ Leader(c) /\ i > x.commit
    /\ x.log[i].term = x.term
    /\ Mutation = "commit-minority" \/ IsQuorum({c} \cup {v \in Voters: x.match[v] >= i})
    /\ nodes' = [nodes EXCEPT ![c].commit = i]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

Apply(c) ==
    LET x == nodes[c] i == x.applied + 1 IN
    /\ Allow("apply",c,0) /\ x.up /\ i <= x.commit
    /\ LET entry == x.log[i]
           grant == [Packet EXCEPT !.kind = "grant", !.from = c,
                                   !.to = entry.target, !.stamp = entry.stamp]
           placement == [Packet EXCEPT !.kind = "placement", !.from = c,
                                       !.to = entry.target, !.index = i]
       IN /\ nodes' = [nodes EXCEPT ![c].applied = i, ![c].pin = ApplyPins(@,i),
               ![c].grantCutoff = IF entry.kind = "grant" THEN x.clock ELSE @,
               ![c].assignment = IF entry.kind = "loss" THEN entry.target ELSE @]
          /\ owner' = IF entry.kind = "loss" THEN entry.target ELSE owner
          /\ net' = CASE x.leader /\ entry.kind = "grant" -> net \cup {grant}
                      [] entry.kind = "loss" -> net \cup {placement}
                      [] OTHER -> net
    /\ UNCHANGED <<host,cut,now,running,storedLoss>>

UseGrant(m) ==
    LET expiry == (IF Mutation = "receipt-clock" THEN host.clock ELSE m.stamp) + Lease IN
    /\ Allow("grant",m.from,0) /\ Delivered(m) /\ m.to = OldHost
    /\ host' = IF host.clock < expiry
          THEN [host EXCEPT !.validUntil = Max(@,expiry), !.ordinaryUntil = Max(@,expiry),
                            !.physicalUntil = Max(@,expiry+Stop)]
          ELSE host
    /\ net' = net \ {m}
    /\ UNCHANGED <<nodes,cut,now,owner,running,storedLoss>>

Start(m) ==
    /\ Allow("start",m.to,0) /\ Delivered(m)
    /\ m.to # OldHost /\ m.to \notin running
    /\ running' = running \cup {m.to}
    /\ net' = net \ {m}
    /\ UNCHANGED <<nodes,host,cut,now,owner,storedLoss>>

Campaign(c,t) ==
    LET x == nodes[c] IN
    /\ Allow("campaign",c,0) /\ x.up /\ t = x.term + 1 /\ t <= 3
    /\ nodes' = [nodes EXCEPT ![c].term = t, ![c].voted = c, ![c].leader = FALSE,
                        ![c].candidate = TRUE, ![c].ballots = {c}, ![c].match = EmptyMatch]
    /\ net' = net \cup {[Packet EXCEPT !.kind = "election", !.from = c, !.to = v,
                 !.term = t, !.entries = x.log]: v \in Voters \ {c}}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

UpToDate(sent,local) ==
    LET a == TermAt(sent,Len(sent)) b == TermAt(local,Len(local)) IN
    a > b \/ (a = b /\ Len(sent) >= Len(local))

Ballot(m) ==
    LET v == m.to x == nodes[v] IN
    /\ Allow("ballot",m.from,v) /\ Delivered(m) /\ x.up
    /\ m.term > x.term \/ (m.term = x.term /\ x.voted = 0)
    /\ UpToDate(m.entries,x.log)
    /\ nodes' = [nodes EXCEPT ![v].term = m.term, ![v].voted = m.from,
                             ![v].leader = FALSE, ![v].candidate = FALSE]
    /\ net' = (net \ {m}) \cup {[Packet EXCEPT !.kind = "ballot",
                                     !.from = v, !.to = m.from, !.term = m.term]}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

HearBallot(m) ==
    LET c == m.to x == nodes[c] IN
    /\ Allow("hear",m.from,c) /\ Delivered(m) /\ x.up /\ x.candidate /\ x.term = m.term
    /\ nodes' = [nodes EXCEPT ![c].ballots = @ \cup {m.from}]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

Install(c) ==
    LET x == nodes[c] IN
    /\ Allow("install",c,0) /\ x.up /\ x.candidate /\ IsQuorum(x.ballots)
    /\ nodes' = [nodes EXCEPT ![c].leader = TRUE, ![c].candidate = FALSE, ![c].anchor = nodes[c].clock]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

Challenge(v) ==
    LET m == [Packet EXCEPT !.kind = "challenge", !.from = OldHost, !.to = v,
                              !.stamp = host.clock] IN
    /\ Allow("challenge",v,0) /\ host.clock < host.validUntil /\ m \notin net
    /\ net' = net \cup {m}
    /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

Promise(m) ==
    LET v == m.to x == nodes[v] IN
    /\ Allow("promise",v,0) /\ Delivered(m) /\ x.up /\ ~Pinned(v)
    /\ nodes' = [nodes EXCEPT ![v].promiseUntil = Max(@,x.clock + PromiseWindow + Stop)]
    /\ net' = (net \ {m}) \cup {[m EXCEPT !.kind = "promise",
                                    !.from = v, !.to = OldHost]}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

UsePromise(m) ==
    LET expiry == m.stamp + PromiseWindow IN
    /\ Allow("use",m.from,0) /\ Delivered(m) /\ host.clock < host.validUntil
    /\ host.clock < expiry
    /\ host' = [host EXCEPT !.validUntil = Max(@,expiry),
                              !.physicalUntil = Max(@,expiry + Stop),
          !.certVoter = IF expiry >= host.certUntil THEN m.from ELSE @,
          !.certUntil = Max(@,expiry)]
    /\ net' = net \ {m}
    /\ UNCHANGED <<nodes,cut,now,owner,running,storedLoss>>

Fault(c,up) ==
    /\ Allow(IF up THEN "restart" ELSE "crash",c,0) /\ nodes[c].up # up
    /\ nodes' = [nodes EXCEPT ![c].up = up, ![c].leader = FALSE,
               ![c].candidate = FALSE, ![c].ballots = {}, ![c].match = EmptyMatch,
               ![c].pin = IF Mutation = "volatile-pin" THEN {} ELSE @]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

Tick ==
    /\ Allow("tick",0,0) /\ now < Horizon
    /\ now' = now + 1
    /\ nodes' = [c \in Voters |-> [nodes[c] EXCEPT !.clock = @ + 1]]
    /\ host' = [host EXCEPT !.clock = @ + 1]
    /\ UNCHANGED <<net,cut,owner,running,storedLoss>>

Act ==
    \/ Tick
    \/ /\ Schedule # <<>> /\ Allow("skip",0,0)
       /\ UNCHANGED <<nodes,host,net,cut,now,owner,running,storedLoss>>
    \/ \E m \in net:
          (CASE m.kind = "append" -> StoreAppend(m)
             [] m.kind = "ack" -> HearAppend(m)
             [] m.kind = "election" -> Ballot(m)
             [] m.kind = "ballot" -> HearBallot(m)
             [] m.kind = "heartbeat" -> HearHeartbeat(m)
             [] m.kind = "grant" -> UseGrant(m)
             [] m.kind = "challenge" -> Promise(m)
             [] m.kind = "placement" -> Start(m)
             [] OTHER -> UsePromise(m))
          \/ (Allow("drop",m.from,m.to) /\ net' = net \ {m}
                      /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>)
    \/ \E c \in Voters:
          AppendGrant(c) \/ Heartbeat(c) \/ AppendBarrier(c) \/ Install(c) \/ Campaign(c,nodes[c].term+1)
          \/ Challenge(c) \/ Fault(c,TRUE) \/ Fault(c,FALSE)
          \/ (\E i \in DOMAIN nodes[c].log: CommitPrefix(c,i))
          \/ Apply(c) \/ (\E h \in Hosts: AppendLoss(c,h))
          \/ (\E v \in Voters, i \in 0..Len(nodes[c].log): SendAppend(c,v,i))
    \/ \E a,b \in (Voters \cup Hosts):
          /\ a # b /\ Allow("flip",a,b)
          /\ cut' = IF <<a,b>> \in cut THEN cut \ {<<a,b>>} ELSE cut \cup {<<a,b>>}
          /\ UNCHANGED <<nodes,host,net,now,owner,running,storedLoss>>

Next == Act /\ step' = step + 1
Spec == Init /\ [][Next]_vars

Physical == running \cup (IF host.clock < host.physicalUntil THEN {OldHost} ELSE {})
Authorised ==
    UNION {{nodes[c].log[i].target:
               i \in {j \in 1..nodes[c].commit: nodes[c].log[j].kind = "loss"}}:
           c \in Voters}
Guarantee == Cardinality(Physical) <= 1 /\ Physical \subseteq {owner} /\
             (Authorised # {} => Physical \subseteq Authorised)
NoReplaced == owner = OldHost
NoDeposedAttempt ==
    ~(nodes[1].leader /\ nodes[1].term < nodes[2].term /\ Authorised # {} /\
      \E m \in net: m.kind = "append" /\ m.from = 1 /\ m.to = 3)
NoInherited ==
    ~\E c \in Voters: nodes[c].applied >= 2 /\ nodes[c].log[1].kind = "loss"
                                     /\ nodes[c].log[2].term > nodes[c].log[1].term
Agreement ==
    \A a,b \in Voters:
        \A i \in 1..nodes[a].commit:
           i <= nodes[b].commit => nodes[a].log[i] = nodes[b].log[i]

LocalPins ==
    \A c \in Voters:
        \A i \in (nodes[c].applied + 1)..Len(nodes[c].log):
            nodes[c].log[i].kind = "loss" => i \in nodes[c].pin

CommittedPrefix ==
    LET c == CHOOSE v \in Voters: \A other \in Voters: nodes[v].commit >= nodes[other].commit
    IN SubSeq(nodes[c].log,1,nodes[c].commit)

CommittedLoss == {i \in DOMAIN CommittedPrefix: CommittedPrefix[i].kind = "loss"}
ProjectedSlot ==
    IF CommittedLoss # {} THEN CHOOSE i \in CommittedLoss: TRUE ELSE Len(CommittedPrefix) + 1

ProjectedStage ==
    CASE owner # OldHost -> "applied"
      [] CommittedLoss # {} -> "chosen"
      [] \E v \in Voters: <<ProjectedSlot,v>> \in storedLoss -> "pending"
      [] OTHER -> "open"

Projected ==
    LET stage == ProjectedStage
        unresolved == stage \in {"pending","chosen"}
        liveCert == host.certVoter # 0 /\ host.clock < host.certUntil + Stop
    IN [phase |-> "old", stage |-> stage, sealed |-> {},
        reserve |-> [old |-> {v \in Voters: nodes[v].promiseUntil > nodes[v].clock}, new |-> {}],
        pin |-> [old |-> IF unresolved THEN {v \in Voters: ProjectedSlot \in nodes[v].pin} ELSE {}, new |-> {}],
        stored |-> [old |-> IF unresolved THEN {v \in Voters: <<ProjectedSlot,v>> \in storedLoss} ELSE {},
                    new |-> {}],
        certificate |-> IF liveCert THEN [view |-> "old", voters |-> {host.certVoter}]
                        ELSE [view |-> "none", voters |-> {}],
        ordinary |-> host.clock < host.ordinaryUntil + Stop, live |-> OldHost \in Physical,
        replacement |-> running # {}]

Abstract == INSTANCE ReservationKernel WITH Old <- Voters, New <- Voters,
                                            s <- Projected, checking <- FALSE
ProjectionInvariant == Abstract!Inv
=============================================================================
