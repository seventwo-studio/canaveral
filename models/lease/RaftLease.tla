----------------------------- MODULE RaftLease -----------------------------
EXTENDS Integers, FiniteSets, Sequences, RaftScenarios, LossPins
CONSTANTS Voters, Hosts, Horizon, Mutation, Schedule, MaxSteps
VARIABLES nodes, host, net, cut, now, step, owner, running, storedLoss
vars == <<nodes, host, net, cut, now, step, owner, running, storedLoss>>

OldHost == CHOOSE h \in Hosts: \A other \in Hosts: h <= other
MaxIndex == 3
RetryIndexLimit == 4
Unrestricted == <<>>
Lease == 2
Stop == 1
PromiseWindow == 4
NewVoters == Voters
OldVoters == Voters
JointVoters == Voters \ {1}
UnionOld == {1,2,3}
UnionNew == {3,4}
JointIn(prefix) == \E i \in DOMAIN prefix: prefix[i].kind = "joint"
JointBefore(prefix,i) == \E j \in DOMAIN prefix: j < i /\ prefix[j].kind = "joint"
Quorum(vs,joint) == CommitQuorum(vs,OldVoters,NewVoters,joint)
ViewVoters(view) == IF view = "new" THEN NewVoters ELSE OldVoters
EntryViews(prefix,i,v) ==
    {view \in (IF JointBefore(prefix,i) THEN {"old","new"} ELSE {"old"}):
        v \in ViewVoters(view)}
EmptyMatch == [v \in Voters |-> 0]
Replica == [term |-> 1, voted |-> 0, leader |-> FALSE, candidate |-> FALSE,
            ballots |-> {}, match |-> EmptyMatch, log |-> <<>>, commit |-> 0,
            applied |-> 0, clock |-> 0, pin |-> {}, pinClock |-> EmptyMatch,
            promiseUntil |-> [h \in Hosts |-> 0],
            scopeUntil |-> [h \in Hosts |-> [scope \in {"old","new"} |-> 0]],
            sealProof |-> {},
            recent |-> [t \in 0..Horizon |-> {}], majorityUntil |-> 0, up |-> TRUE, anchor |-> 0, grantCutoff |-> 0,
            assignment |-> OldHost, request |-> -1]
Host == [clock |-> 0, validUntil |-> Lease, physicalUntil |-> Lease + Stop, certVoters |-> {}, certUntil |-> 0, endorsements |-> {},
         ordinaryUntil |-> Lease, view |-> "old", certView |-> "old"]
Packet == [kind |-> "", from |-> 0, to |-> 0, term |-> 0, previous |-> 0,
           prevTerm |-> 0, entries |-> <<>>, index |-> 0, stamp |-> 0, view |-> "old"]

Init ==
    /\ nodes = [v \in Voters |-> [Replica EXCEPT !.leader = v = 1, !.voted = 1,
                                             !.pinClock = [i \in 1..MaxIndex |-> 0]]]
    /\ host = [h \in Hosts |-> Host] /\ now = 0 /\ step = 0 /\ net = {} /\ cut = {}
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
Pinned(c,h) ==
    \E p \in nodes[c].pin:
        /\ p[2] = h \/ Mutation = "global-pin"
        /\ IF Mutation \in {"timed-pin","legacy-gates"}
            THEN nodes[c].clock < nodes[c].pinClock[p[1]] ELSE TRUE

(* Each normal grant and loss consumes the next slot after the local
   applied prefix. A no-op barrier is the only append allowed here
   across an inherited unresolved lease-sensitive slot. *)
Heartbeat(c) ==
    LET m == [Packet EXCEPT !.kind = "heartbeat", !.from = OldHost, !.to = c,
                            !.stamp = host[OldHost].clock] IN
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
          Append(@,[term |-> x.term, kind |-> "grant", stamp |-> x.request, target |-> OldHost, subject |-> OldHost]),
          ![c].request = -1]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

AppendLoss(c,h) ==
    LET x == nodes[c] i == Len(x.log) + 1
        cutoff == IF Mutation = "ignore-grant-cutoff" THEN x.anchor
                  ELSE Max(x.anchor,x.grantCutoff)
    IN /\ Allow("loss",c,0) /\ Leader(c) /\ h # OldHost
       /\ i <= MaxIndex /\ x.applied = Len(x.log) /\ x.assignment = OldHost
       /\ Mutation \in {"early-append","legacy-gates"} \/ x.clock - cutoff >= Lease + Stop
       /\ Mutation = "leader-over-promise" \/ x.clock >= x.promiseUntil[OldHost]
       /\ nodes' = [nodes EXCEPT ![c].log =
              Append(@,[term |-> x.term, kind |-> "loss", stamp |-> 0, target |-> h, subject |-> OldHost]),
              ![c].pin = @ \cup {<<i,OldHost>>}, ![c].pinClock[i] = x.clock + 1]
       /\ storedLoss' = storedLoss \cup {<<i,c,view>>: view \in EntryViews(x.log,i,c)}
       /\ UNCHANGED <<host,net,cut,now,owner,running>>

AppendBarrier(c) ==
    LET x == nodes[c] IN
    /\ Allow("barrier",c,0) /\ Leader(c) /\ Len(x.log) < MaxIndex
    /\ nodes' = [nodes EXCEPT ![c].log = Append(@,[term |-> x.term, kind |-> "barrier", stamp |-> 0, target |-> 0, subject |-> 0])]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

AppendJoint(c) ==
    LET x == nodes[c] IN
    /\ Allow("joint",c,0) /\ Leader(c) /\ NewVoters # Voters
    /\ Len(x.log) < MaxIndex /\ x.applied = Len(x.log) /\ ~JointIn(x.log)
    /\ nodes' = [nodes EXCEPT ![c].log =
        Append(@,[term |-> x.term, kind |-> "joint", stamp |-> 0, target |-> 0, subject |-> 0])]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

(* Final activation is outside this wire subset. Report a refusal at the
   admission point when the old-majority seal certificate is absent. *)
RejectUnsealedFinal(c,h) ==
    LET x == nodes[c]
        m == [Packet EXCEPT !.kind = "final-refused", !.from = c, !.to = h,
                            !.term = x.term, !.index = x.applied]
    IN /\ Allow("final-refused",c,h) /\ Leader(c)
       /\ JointIn(SubSeq(x.log,1,x.applied)) /\ ~MajorityOf(x.sealProof,OldVoters)
       /\ m \notin net /\ net' = net \cup {m}
       /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

SendRequest(c,v,i,entries,op) ==
    LET x == nodes[c]
        m == [Packet EXCEPT !.kind = "append", !.from = c, !.to = v, !.term = x.term,
                     !.previous = i, !.prevTerm = TermAt(x.log,i),
                     !.entries = entries, !.index = x.commit, !.stamp = x.clock]
    IN /\ Allow(op,c,v) /\ Leader(c) /\ v # c /\ m \notin net
       /\ net' = net \cup {m}
       /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

SendAppend(c,v,i) == SendRequest(c,v,i,SubSeq(nodes[c].log,i+1,Len(nodes[c].log)),"propose")

(* A quorum-contact probe can match an earlier prefix while a newer
   suffix is deferred by the promise gate. Its ack cannot advance the
   replication match past the prefix it actually checked. *)
SendProbe(c,v,i) == SendRequest(c,v,i,<<>>,"probe")

StoreAppend(m) ==
    LET v == m.to x == nodes[v]
        sent == SubSeq(x.log,1,m.previous) \o m.entries
        next == Merge(x.log,m.previous,m.entries)
        added == LossWrites(x.log,next)
        reply == [Packet EXCEPT !.kind = "ack", !.from = v, !.to = m.from,
                                !.term = m.term, !.index = Len(sent), !.entries = sent, !.stamp = m.stamp]
    IN /\ Allow("store",m.from,v) /\ Delivered(m) /\ x.up
       /\ Mutation = "stale-append" \/ m.term >= x.term
       /\ m.previous <= Len(x.log) /\ TermAt(x.log,m.previous) = m.prevTerm
       /\ Prefix(SubSeq(x.log,1,x.commit), next)
       /\ Mutation = "follower-over-promise" \/
          MayWrite({h \in Hosts: x.clock < x.promiseUntil[h]},x.log,next)
       /\ nodes' = [nodes EXCEPT ![v].term = Max(x.term,m.term),
                        ![v].voted = IF m.term > x.term THEN 0 ELSE @,
                        ![v].leader = FALSE, ![v].candidate = FALSE, ![v].log = next,
                        ![v].commit = Max(x.commit, IF m.index <= Len(sent) THEN m.index ELSE Len(sent)),
                        ![v].pin = StorePins(@,x.log,next),
                        ![v].majorityUntil = IF m.term > x.term THEN 0 ELSE @,
                        ![v].pinClock = [i \in 1..MaxIndex |->
                              IF i \in added THEN x.clock + 1 ELSE x.pinClock[i]]]
       /\ net' = (net \ {m}) \cup {reply}
       /\ storedLoss' = storedLoss \cup
            UNION {{<<i,v,view>>: view \in EntryViews(next,i,v)}: i \in added}
       /\ UNCHANGED <<host,cut,now,owner,running>>

HearAppend(m) ==
    LET c == m.to x == nodes[c] IN
    /\ Allow("ack",m.from,c) /\ Delivered(m) /\ Leader(c)
    /\ m.term = x.term /\ Prefix(m.entries,x.log)
    /\ nodes' = [nodes EXCEPT ![c].match[m.from] = Max(@,m.index),
                   ![c].recent[m.stamp] = @ \cup {m.from}]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

(* Raft commits a current-term index from its local replication matches.
   The prefix, including inherited entries, commits with that index.
   Neither this action nor application performs a new lease check. *)
CommitPrefix(c,i) ==
    LET x == nodes[c] IN
    /\ Allow("commit",c,0) /\ Leader(c) /\ i > x.commit
    /\ x.log[i].term = x.term
    /\ Mutation = "commit-minority" \/
       Quorum({c} \cup {v \in Voters: x.match[v] >= i},
              Mutation # "joint-old-only" /\ JointIn(SubSeq(x.log,1,i)))
    /\ nodes' = [nodes EXCEPT ![c].commit = i]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

(* Signing freshness, defined at the granularity of the leader's clock
   reading: the leader signs an applied grant only while a majority,
   counting itself, has acknowledged a round it sent at its current clock
   reading. That round was sent after the heartbeat arrived, and
   acknowledgements of rounds sent at an earlier reading never count.
   The leader observes no link state, so a cut made after the
   acknowledgements within the same reading is not distinguished
   (SameTickGrant witnesses this). Without that contact the entry still
   applies and records its cutoff, but no grant is sent; the host must
   retry with a new heartbeat. *)
FreshMajority(c) ==
    LET x == nodes[c] IN
    Mutation = "stale-sign" \/ Quorum(x.recent[x.clock] \cup {c},JointIn(x.log))

(* Own-term signing: a leader signs only a grant entry carrying its
   current term, which in Raft only that leader appended, after it heard
   the heartbeat. An inherited grant still applies with the committed
   prefix and records its cutoff, but it is never signed. *)
OwnTerm(c,entry) == Mutation = "sign-inherited" \/ entry.term = nodes[c].term

Apply(c) ==
    LET x == nodes[c] i == x.applied + 1 IN
    /\ Allow("apply",c,0) /\ x.up /\ i <= x.commit
    /\ LET entry == x.log[i]
           grant == [Packet EXCEPT !.kind = "grant", !.from = c, !.term = x.term,
                                   !.index = i, !.to = entry.target, !.stamp = entry.stamp]
           placement == [Packet EXCEPT !.kind = "placement", !.from = c,
                                       !.to = entry.target, !.index = i]
       IN /\ nodes' = [nodes EXCEPT ![c].applied = i, ![c].pin = ApplyPins(@,i),
               ![c].grantCutoff = IF entry.kind = "grant" THEN x.clock ELSE @,
               ![c].assignment = IF entry.kind = "loss" THEN entry.target ELSE @]
          /\ owner' = IF entry.kind = "loss" THEN entry.target ELSE owner
          /\ net' = CASE x.leader /\ entry.kind = "grant" /\ OwnTerm(c,entry) /\ FreshMajority(c) -> net \cup {grant}
                      [] entry.kind = "loss" -> net \cup {placement}
                      [] OTHER -> net
    /\ UNCHANGED <<host,cut,now,running,storedLoss>>

UseGrant(m) ==
    LET expiry == (IF Mutation = "receipt-clock" THEN host[OldHost].clock ELSE m.stamp) + Lease IN
    /\ Allow("grant",m.from,0) /\ Delivered(m) /\ m.to = OldHost
    /\ host' = IF host[OldHost].clock < expiry
          THEN [host EXCEPT ![OldHost].validUntil = Max(@,expiry),
                            ![OldHost].ordinaryUntil = Max(@,expiry),
                            ![OldHost].physicalUntil = Max(@,expiry+Stop)]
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
                        ![c].candidate = TRUE, ![c].ballots = {c}, ![c].match = EmptyMatch,
                        ![c].recent = Replica.recent, ![c].majorityUntil = 0]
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
                             ![v].leader = FALSE, ![v].candidate = FALSE,
                             ![v].majorityUntil = IF m.term > x.term THEN 0 ELSE @]
    /\ net' = (net \ {m}) \cup {[Packet EXCEPT !.kind = "ballot",
                                     !.from = v, !.to = m.from, !.term = m.term]}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

HearBallot(m) ==
    LET c == m.to x == nodes[c] IN
    /\ Allow("hear",m.from,c) /\ Delivered(m) /\ x.up /\ x.candidate /\ x.term = m.term
    /\ nodes' = [nodes EXCEPT ![c].ballots = @ \cup {m.from}]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

(* A higher term can be learned without storing the suffix or voting for
   the sender. Success replies remain exclusive to StoreAppend/Ballot. *)
LearnHigherTerm(m) ==
    LET v == m.to x == nodes[v] IN
    /\ Allow("higher-term",m.from,v) /\ Delivered(m) /\ x.up
    /\ m.term > x.term
    /\ nodes' = [nodes EXCEPT ![v].term = m.term, ![v].voted = 0,
                 ![v].leader = FALSE, ![v].candidate = FALSE, ![v].ballots = {},
                 ![v].match = EmptyMatch, ![v].recent = Replica.recent, ![v].majorityUntil = 0]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

Install(c) ==
    LET x == nodes[c] IN
    /\ Allow("install",c,0) /\ x.up /\ x.candidate /\ Quorum(x.ballots,JointIn(x.log))
    /\ nodes' = [nodes EXCEPT ![c].leader = TRUE, ![c].candidate = FALSE, ![c].anchor = nodes[c].clock]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

(* A current leader may forward recent round-trip evidence. The stamp is
   its original probe send time; this layer has exact clocks. *)
NotifyMajority(c,v,t) ==
    LET x == nodes[c]
        m == [Packet EXCEPT !.kind = "majority", !.from = c, !.to = v,
                    !.term = x.term, !.stamp = t]
    IN /\ Allow("majority",c,v) /\ Leader(c)
       /\ Quorum(x.recent[t] \cup {c},JointIn(x.log)) /\ x.clock < t + Lease /\ m \notin net
       /\ net' = net \cup {m}
       /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

HearMajority(m) ==
    LET x == nodes[m.to] IN
    /\ Allow("hear-majority",m.from,m.to) /\ Delivered(m) /\ x.up
    /\ m.term = x.term /\ x.clock < m.stamp + Lease
    /\ nodes' = [nodes EXCEPT ![m.to].majorityUntil = Max(@,m.stamp + Lease)]
    /\ net' = net \ {m}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

Challenge(v,h) ==
    LET m == [Packet EXCEPT !.kind = "challenge", !.from = h, !.to = v,
                              !.stamp = host[h].clock, !.view = host[h].view] IN
    /\ Allow("challenge",v,h) /\ host[h].clock < host[h].validUntil /\ m \notin net
    /\ net' = net \cup {m}
    /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

Promise(m) ==
    LET v == m.to h == m.from x == nodes[v] IN
    /\ Allow("promise",v,h) /\ Delivered(m) /\ x.up /\ ~Pinned(v,h)
    /\ v \in ViewVoters(m.view)
    /\ m.view = "old" \/ JointIn(SubSeq(x.log,1,x.applied))
    /\ Mutation = "promise-with-majority" \/ x.clock >= x.majorityUntil
    /\ nodes' = [nodes EXCEPT ![v].promiseUntil[h] = Max(@,x.clock + PromiseWindow + Stop),
                              ![v].scopeUntil[h][m.view] = Max(@,x.clock + PromiseWindow + Stop)]
    /\ net' = (net \ {m}) \cup {[m EXCEPT !.kind = "promise", !.from = v, !.to = h]}
    /\ UNCHANGED <<host,cut,now,owner,running,storedLoss>>

UsePromise(m) ==
    LET h == m.to x == host[h] expiry == m.stamp + PromiseWindow
        replies == x.endorsements \cup {<<m.from,m.stamp,m.view>>}
        votes == {v \in ViewVoters(m.view): <<v,m.stamp,m.view>> \in replies}
        carry == Mutation = "single-promise" \/
                 2 * Cardinality(votes) >= Cardinality(ViewVoters(m.view))
    IN /\ Allow("use",m.from,h) /\ Delivered(m) /\ x.clock < x.validUntil
       /\ x.clock < expiry /\ m.view = x.view
       /\ host' = [host EXCEPT ![h] =
            IF carry THEN [x EXCEPT !.validUntil = Max(@,expiry),
                           !.physicalUntil = Max(@,expiry + Stop),
                           !.certVoters = IF expiry >= x.certUntil THEN votes ELSE @,
                           !.certUntil = Max(@,expiry), !.endorsements = replies,
                           !.certView = IF expiry >= x.certUntil THEN m.view ELSE @]
            ELSE [x EXCEPT !.endorsements = replies]]
       /\ net' = net \ {m}
       /\ UNCHANGED <<nodes,cut,now,owner,running,storedLoss>>

SendView(c,h) ==
    LET x == nodes[c]
        m == [Packet EXCEPT !.kind = "view", !.from = c, !.to = h, !.view = "new"]
    IN /\ Allow("view",c,h) /\ x.up /\ JointIn(SubSeq(x.log,1,x.applied)) /\ m \notin net
       /\ net' = net \cup {m}
       /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>

HearView(m) ==
    /\ Allow("hear-view",m.from,m.to) /\ Delivered(m)
    /\ host' = [host EXCEPT ![m.to].view = m.view]
    /\ net' = net \ {m}
    /\ UNCHANGED <<nodes,cut,now,owner,running,storedLoss>>

Fault(c,up) ==
    /\ Allow(IF up THEN "restart" ELSE "crash",c,0) /\ nodes[c].up # up
    /\ nodes' = [nodes EXCEPT ![c].up = up, ![c].leader = FALSE,
               ![c].candidate = FALSE, ![c].ballots = {}, ![c].match = EmptyMatch, ![c].recent = Replica.recent,
               ![c].majorityUntil = 0, ![c].pin = IF Mutation = "volatile-pin" THEN {} ELSE @]
    /\ UNCHANGED <<host,net,cut,now,owner,running,storedLoss>>

Tick ==
    /\ Allow("tick",0,0) /\ now < Horizon
    /\ now' = now + 1
    /\ nodes' = [c \in Voters |-> [nodes[c] EXCEPT !.clock = @ + 1]]
    /\ host' = [h \in Hosts |-> [host[h] EXCEPT !.clock = @ + 1]]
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
             [] m.kind = "majority" -> HearMajority(m)
             [] m.kind = "view" -> HearView(m)
             [] m.kind = "promise" -> UsePromise(m)
             [] OTHER -> FALSE)
          \/ (m.kind \in {"append","election","ack","ballot"} /\ LearnHigherTerm(m))
          \/ (Allow("drop",m.from,m.to) /\ net' = net \ {m}
                      /\ UNCHANGED <<nodes,host,cut,now,owner,running,storedLoss>>)
    \/ \E c \in Voters:
          AppendGrant(c) \/ Heartbeat(c) \/ AppendBarrier(c) \/ AppendJoint(c) \/ Install(c) \/ Campaign(c,nodes[c].term+1)
          \/ (\E h \in Hosts: Challenge(c,h)) \/ Fault(c,TRUE) \/ Fault(c,FALSE)
          \/ (\E i \in DOMAIN nodes[c].log: CommitPrefix(c,i))
          \/ Apply(c) \/ (\E h \in Hosts: AppendLoss(c,h))
          \/ (\E v \in Voters, t \in 0..Horizon: NotifyMajority(c,v,t))
          \/ (\E h \in Hosts: SendView(c,h))
          \/ (\E h \in Hosts: RejectUnsealedFinal(c,h))
          \/ (\E v \in Voters, i \in 0..Len(nodes[c].log): SendAppend(c,v,i) \/ SendProbe(c,v,i))
    \/ \E a,b \in (Voters \cup Hosts):
          /\ a # b /\ Allow("flip",a,b)
          /\ cut' = IF <<a,b>> \in cut THEN cut \ {<<a,b>>} ELSE cut \cup {<<a,b>>}
          /\ UNCHANGED <<nodes,host,net,now,owner,running,storedLoss>>

Next == Act /\ step' = step + 1
Spec == Init /\ [][Next]_vars

Physical == running \cup (IF host[OldHost].clock < host[OldHost].physicalUntil THEN {OldHost} ELSE {})
Authorised ==
    UNION {{nodes[c].log[i].target:
               i \in {j \in 1..nodes[c].commit: nodes[c].log[j].kind = "loss"}}:
           c \in Voters}
Guarantee == Cardinality(Physical) <= 1 /\ Physical \subseteq {owner} /\
             (Authorised # {} => Physical \subseteq Authorised)
NoReplaced == owner = OldHost
NoTermRiseWithoutVote ==
    ~(nodes[1].term = 2 /\ nodes[1].voted = 0 /\ ~nodes[1].leader)
NoSecondLeader == ~Leader(2)
NoFollowerLossStore ==
    ~\E i \in 1..MaxIndex:
         <<i,1,"old">> \in storedLoss /\ <<i,2,"old">> \in storedLoss
NoUnrelatedCarry ==
    ~\E h \in Hosts \ {OldHost}: Pinned(1,OldHost) /\ host[h].certUntil >= 8
NoTargetStopped == ~(now = 6 /\ host[OldHost].clock >= host[OldHost].physicalUntil)
NoMajorityPromise ==
    ~\E v \in Voters: nodes[v].clock = 1 /\ nodes[v].promiseUntil[OldHost] > 0
NoRefreshedStall ==
    ~(now = 6 /\ nodes[2].promiseUntil[OldHost] > now /\ Authorised = {})
NoDeposedAttempt ==
    ~(nodes[1].leader /\ nodes[1].term < nodes[2].term /\ Authorised # {} /\
      \E m \in net: m.kind = "append" /\ m.from = 1 /\ m.to = 3)
(* Scheduled check of FreshMajority: on StaleGrant the leader loses both
   directions to the other voter and its clock advances before it applies,
   so it must not emit a grant. Removing the guard (stale-sign) emits one.
   On SameTickGrant the cut falls within the clock reading of the
   acknowledgements, so the guard passes and this witness is violated.
   A cut made after signing can likewise isolate a grant in flight. *)
NoIsolatedGrant ==
    ~\E m \in net:
        /\ m.kind = "grant"
        /\ \A v \in Voters \ {m.from}: <<m.from,v>> \in cut /\ <<v,m.from>> \in cut
(* Every grant in flight was signed in the term of the entry it signs.
   Committed entries are never overwritten, so the signer's log still
   holds that entry. *)
OwnTermGrant ==
    \A m \in net: m.kind = "grant" =>
        /\ m.index \in DOMAIN nodes[m.from].log
        /\ nodes[m.from].log[m.index].term = m.term
(* Witness: a grant signed with fresh contact still extends the host. *)
NoRenewal == host[OldHost].validUntil <= Lease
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
            nodes[c].log[i].kind = "loss" => <<i,nodes[c].log[i].subject>> \in nodes[c].pin

CommittedPrefix ==
    LET c == CHOOSE v \in Voters: \A other \in Voters: nodes[v].commit >= nodes[other].commit
    IN SubSeq(nodes[c].log,1,nodes[c].commit)

(* Each index observes its preceding committed configuration and keeps
   the same identity across conflict, abort and later re-proposal. The
   wire subset has a single epoch. *)
AttemptedSlots == {p[1]: p \in storedLoss}
StageAt(i) ==
    LET outcome == IF i \notin DOMAIN CommittedPrefix THEN "pending"
                   ELSE IF CommittedPrefix[i].kind = "loss" THEN "loss" ELSE "conflict"
    IN SlotStage(i \in AttemptedSlots,outcome,\E v \in Voters: nodes[v].applied >= i)
PhaseAt(i) == IF JointBefore(CommittedPrefix,i) THEN "joint" ELSE "old"

Projected(i) ==
    LET stage == StageAt(i) phase == PhaseAt(i)
        views == IF phase = "joint" THEN {"old","new"} ELSE {"old"}
        unresolved == stage \in {"pending","chosen"}
        h == host[OldHost]
        liveCert == h.certVoters # {} /\ h.clock < h.certUntil + Stop /\ h.certView \in views
        ordinary == h.clock < h.ordinaryUntil + Stop
        history(view) == {v \in Voters: <<i,v,view>> \in storedLoss}
    IN [phase |-> phase, stage |-> stage, sealed |-> {},
        reserve |-> [view \in {"old","new"} |->
            IF view \in views THEN {v \in ViewVoters(view): nodes[v].scopeUntil[OldHost][view] > nodes[v].clock}
            ELSE {}],
        pin |-> [view \in {"old","new"} |-> IF unresolved THEN
            {v \in history(view): <<i,OldHost>> \in nodes[v].pin} ELSE {}],
        stored |-> [view \in {"old","new"} |-> IF unresolved THEN history(view) ELSE {}],
        certificate |-> IF liveCert THEN [view |-> h.certView, voters |-> h.certVoters]
                        ELSE [view |-> "none", voters |-> {}],
        ordinary |-> ordinary, live |-> OldHost \in Physical /\ (ordinary \/ liveCert),
        replacement |-> stage = "applied" /\ running # {}]

Abstract(i) == INSTANCE ReservationKernel WITH Old <- OldVoters, New <- NewVoters,
                                               s <- Projected(i), checking <- FALSE
ProjectionInvariant == \A i \in 1..MaxIndex: Abstract(i)!Inv
ProjectionStep ==
    [][\A i \in 1..MaxIndex:
          \/ UNCHANGED Projected(i)
          \/ Abstract(i)!ExpiryBatch
          \/ Abstract(i)!Next]_vars
NoJointAbort ==
    ~(StageAt(1) = "aborted" /\ JointIn(CommittedPrefix) /\ nodes[1].applied >= 1)
NoRetryAfterAbort ==
    ~(StageAt(2) = "aborted" /\ StageAt(4) = "applied" /\ running # {} /\
      <<2,OldHost>> \in nodes[2].pin)
NoUnsealedFinalAttempt ==
    ~(OldHost \in Physical /\ StageAt(2) = "pending" /\
      {3,4} \subseteq Projected(2).stored.new /\
      \E m \in net: m.kind = "final-refused")
=============================================================================
