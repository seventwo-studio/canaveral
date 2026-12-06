------------------------------ MODULE Lease -------------------------------
EXTENDS Integers, FiniteSets, Sequences, TLC, LeaseSchedules
CONSTANTS Controllers, Hosts, Horizon, Mutation, Schedule, MaxSteps, Drift, Grow, Passive, RateLo, RateHi, RecoveryEnabled, FreeTail, PacketLimit
VARIABLES time, control, durable, host, supervisor, log, net, cut, step,
          reached, journal
vars == <<time, control, durable, host, supervisor, log, net, cut, step, reached, journal>>

LeasePeriod == 3 * RateLo
MaintenancePeriod == 6 * RateLo
PromisePeriod == 3 * RateLo
StopPeriod == RateLo
RoundPeriod == 5 * RateLo
Nodes == Controllers \cup Hosts
FollowerSymmetry == Permutations(Controllers \ {1})
PacketBudget == Cardinality(net) <= PacketLimit
SafetyView == <<time,control,durable,host,supervisor,log,net,cut,step,journal>>
Old == IF Grow THEN Controllers \ {3} ELSE Controllers
New == IF Grow THEN Controllers
       ELSE IF Cardinality(Controllers) = 3 THEN Controllers \ {1} ELSE Controllers
Views == {"old", "new"}
Members(view) == IF view = "old" THEN Old ELSE New
Majority(votes, members) == 2 * Cardinality(votes \cap members) > Cardinality(members)
Quorum(votes) ==
    CASE log.phase = "new" -> Majority(votes, New)
      [] log.phase = "joint" -> Majority(votes, Old) /\
                             (Mutation = "old-only" \/ Majority(votes, New))
      [] OTHER -> Majority(votes, Old)
Other(h) == IF h = Cardinality(Controllers) + 1 THEN Cardinality(Controllers) + 2
            ELSE Cardinality(Controllers) + 1
First == Cardinality(Controllers) + 1
CeilRatio(n,d) == (n + d - 1) \div d
RateWait(period) == CeilRatio(RateHi * period, RateLo)
Wait(period) ==
    LET stop == IF Mutation = "no-stop-tail" THEN 0 ELSE StopPeriod IN
    CASE Mutation = "no-drift" -> period + stop
      [] Mutation = "short-wait" -> RateWait(period + stop) - RateHi
      [] OTHER -> RateWait(period + stop)
Max(a,b) == IF a >= b THEN a ELSE b

Payload == [kind |-> "", op |-> "", term |-> 0, id |-> 0, inc |-> 0,
            stamp |-> 0, seq |-> 0, h |-> 0, view |-> "", rev |-> 0, owner |-> 0,
            until |-> 0, opened |-> 0, phase |-> "", scopes |-> {},
            epoch |-> 1, listed |-> {}, position |-> 0, snapshot |-> 0, ready |-> TRUE]
Message(p,a,b) == [from |-> a, to |-> b, body |-> p, copy |-> 0]
EmptyRound == [kind |-> "", id |-> 0, term |-> 0, epoch |-> 1, group |-> 1, opened |-> 0,
               until |-> 0, h |-> 0, rev |-> 0, phase |-> "", request |-> Payload, acks |-> {}, committed |-> FALSE]
InitialLog == [owner |-> First, rev |-> 0, phase |-> "old", maintenance |-> {},
               epoch |-> 1, group |-> 1]
InitialSnapshot == [position |-> 0, entry |-> InitialLog]
NoSurrender == [candidate |-> 0, listed |-> {}]
EmptyRecovery == [listed |-> {}, replies |-> {}, heardAt |-> 0]
FreshControl == [known |-> InitialLog, up |-> TRUE, lead |-> 0, round |-> EmptyRound, inbox |-> Payload,
                 anchor |-> 0, seen |-> [h \in Hosts |-> 0],
                 campaigning |-> 0, ballots |-> {}, minority |-> FALSE, recovery |-> EmptyRecovery]
Init ==
    /\ time = 0 /\ step = 0
    /\ control = [c \in Controllers |-> [FreshControl EXCEPT !.lead = IF c = 1 THEN 1 ELSE 0]]
    /\ durable = [c \in Controllers |-> [clock |-> 0, term |-> 1, elected |-> 0,
         serial |-> 0, promised |-> [view \in Views |-> 0], holds |-> [l \in Controllers |-> 0], sealed |-> FALSE,
         accepted |-> [l \in Controllers |-> Payload], epoch |-> 1, group |-> 1,
         fenced |-> FALSE, surrender |-> NoSurrender, applied |-> InitialSnapshot]]
    /\ host = [h \in Hosts |-> [clock |-> 0, inc |-> 1, next |-> 0, consumed |-> 0,
         deadline |-> IF h = First THEN LeasePeriod ELSE 0,
         slept |-> FALSE, paused |-> FALSE, hung |-> FALSE, view |-> "old", have |-> 0, need |-> 0,
         assigned |-> h = First, promises |-> {}, epoch |-> 1, cleaned |-> TRUE, ticket |-> FALSE, ticketIdentity |-> <<0,0>>]]
    /\ supervisor = [h \in Hosts |-> [mode |-> IF h = First THEN "run" ELSE "idle",
                                      offAt |-> 0]]
    /\ log = InitialLog /\ journal = InitialSnapshot
    /\ net = {} /\ cut = {}
    /\ reached = [expired |-> FALSE, late |-> FALSE, replay |-> FALSE, stale |-> FALSE,
         oldAttempt |-> FALSE, uncommitted |-> FALSE, unseen |-> FALSE, missed |-> FALSE,
         oldPromise |-> FALSE, oldOnly |-> FALSE,
         stagger |-> FALSE, renewals |-> 0, elections |-> 0, flips |-> 0,
         restart |-> FALSE, planned |-> FALSE, recovered |-> 0, recoveredPosition |-> 0, staleCommand |-> FALSE,
         returned |-> FALSE, refused |-> FALSE, surrenderedRestart |-> FALSE, oldVoteAfterSurrender |-> FALSE]

Slot(op,a,b) == <<op,a,b>>
(* Schedule is an environment bound. The empty schedule permits every
   action up to MaxSteps. A nonempty one bounds enabled environment
   choices by position; protocol guards still determine what can happen. *)
Allow(op,a,b) ==
    /\ step < MaxSteps
    /\ IF Schedule = <<>> THEN TRUE
       ELSE IF step >= Len(Schedule) THEN FreeTail
            ELSE \E p \in Schedule[step+1]:
              p[1] = op /\ (p[2] = 0 \/ p[2] = a) /\ (p[3] = 0 \/ p[3] = b)
Link(a,b) == <<a,b>> \notin cut
In(m) == m \in net /\ Link(m.from,m.to)
Local(c) == durable[c].clock
Live(c) == control[c].up
VoterIn(c,epoch) ==
    /\ durable[c].epoch = epoch
    /\ ~durable[c].fenced
    /\ epoch # 1 \/ durable[c].surrender = NoSurrender \/ Mutation = "forget-surrender"

Leader(c) == Live(c) /\ control[c].lead > 0 /\ VoterIn(c,control[c].known.epoch)
RoundLive(c) ==
    LET r == control[c].round IN
    r.id > 0 /\ ~r.committed /\ (Mutation = "no-expiry" \/ Local(c) < r.until)

SendRequest(h,c,kind,view) ==
    /\ Allow(kind,h,c)
    /\ ~host[h].hung /\ ~host[h].slept
    /\ host[h].next < 4
    /\ view = host[h].view
    /\ LET p == [Payload EXCEPT !.kind = kind, !.h = h, !.inc = host[h].inc,
                              !.seq = host[h].next + 1, !.stamp = host[h].clock, !.view = view,
                              !.epoch = host[h].epoch, !.ready = host[h].cleaned]
       IN net' = net \cup {Message(p,h,c)}
    /\ host' = [host EXCEPT ![h].next = @ + 1]
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached,journal>>

Request(m) ==
    LET c == m.to p == m.body IN
    /\ Allow("receive",m.from,c)
    /\ Live(c) /\ In(m)
    /\ p.kind \in {"heartbeat","maintenance"}
    /\ control' = IF VoterIn(c,p.epoch) /\ p.ready
                   THEN [control EXCEPT ![c].inbox = p] ELSE control
    /\ reached' = [reached EXCEPT !.oldAttempt = @ \/
                      (control[c].lead > 0 /\ control[c].lead < durable[c].term),
                      !.refused = @ \/ p.epoch # durable[c].epoch \/ ~p.ready]
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,journal>>

Open(c,op,h) ==
    /\ Allow(op,c,h)
    /\ Leader(c) /\ ~RoundLive(c)
    /\ op \in {"renew","loss","joint","final","direct"}
    /\ op # "renew" \/ Mutation = "pre-open" \/
       (control[c].inbox.h = h /\ control[c].inbox.kind \in {"heartbeat","maintenance"})
    /\ op # "loss" \/ h \in Hosts
    /\ durable[c].serial < 6
    /\ LET r == [EmptyRound EXCEPT !.kind = op, !.id = durable[c].serial + 1,
                 !.term = control[c].lead, !.opened = Local(c), !.epoch = control[c].known.epoch,
                 !.group = control[c].known.group,
                 !.until = Local(c) + RoundPeriod, !.h = h, !.rev = control[c].known.rev,
                 !.phase = control[c].known.phase,
                 !.request = control[c].inbox]
       IN control' = [control EXCEPT ![c].round = r]
    /\ durable' = [durable EXCEPT ![c].serial = @ + 1]
    /\ UNCHANGED <<time,host,supervisor,log,net,cut,reached,journal>>

Propose(c,v) ==
    /\ Allow("propose",c,v) /\ Leader(c) /\ RoundLive(c)
    /\ LET r == control[c].round
           p == [Payload EXCEPT !.kind = "proposal", !.op = r.kind,
                         !.term = r.term, !.id = r.id, !.h = r.h, !.phase = r.phase, !.epoch = r.epoch]
       IN /\ Message(p,c,v) \notin net
          /\ net' = net \cup {Message(p,c,v)}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached,journal>>

Vote(m) ==
    LET v == m.to l == m.from p == m.body
        eligible == IF p.epoch > 1 THEN {"new"}
                    ELSE IF p.op = "joint" \/ p.phase = "joint" THEN Views ELSE {p.phase}
        scopes == {view \in eligible: (IF p.epoch > 1 THEN v = durable[v].group
                                      ELSE v \in Members(view)) /\
                                (Mutation = "vote-over-promise" \/ Local(v) >= durable[v].promised[view])}
    IN
    /\ Allow("vote",l,v) /\ In(m) /\ Live(v)
    /\ p.kind = "proposal" /\ VoterIn(v,p.epoch)
    /\ Mutation = "old-term" \/ p.term = durable[v].term
    /\ scopes # {}
    /\ durable[v].accepted[l].id < p.id
    /\ durable' = [durable EXCEPT ![v].accepted[l] = [p EXCEPT !.scopes = scopes],
                                      ![v].holds[l] = Local(v) + RateWait(RoundPeriod),
                                      ![v].sealed = @ \/ (p.op \in {"final","direct"} /\ "old" \in scopes)]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "ack", !.scopes = scopes],v,l)}
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,reached,journal>>

Ack(m) ==
    LET c == m.to p == m.body r == control[c].round IN
    /\ Allow("ack",m.from,c) /\ In(m) /\ Leader(c)
    /\ p.kind = "ack" /\ p.term = r.term
    /\ Mutation = "no-ack-id" \/ p.id = r.id
    /\ Mutation = "no-ack-epoch" \/ p.epoch = r.epoch
    /\ net' = net \ {m}
    /\ reached' = [reached EXCEPT !.stagger = @ \/
                        (r.acks # {} /\ \E v \in Controllers, view \in Views:
                             Local(v) < durable[v].promised[view]),
                                  !.expired = @ \/ ~RoundLive(c)]
    /\ control' = [control EXCEPT ![c].round.acks = @ \cup {[v |-> m.from, p |-> p]}]
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,journal>>

(* The leader constructs its proposal from received evidence. A cached
   certificate does not confer authority to update the replicated log. *)
Accepted(c,view) ==
    {a.v : a \in {ack \in control[c].round.acks: view \in ack.p.scopes}}

(* Consensus-service boundary. Only this atomic service reads the
   durable votes. No leader learns another process's term from it. *)
ServiceVotes(c,view) ==
    LET r == control[c].round IN
    {v \in Accepted(c,view):
        /\ VoterIn(v,r.epoch) /\ durable[v].accepted[c].id = r.id
        /\ durable[v].accepted[c].epoch = r.epoch
        /\ view \in durable[v].accepted[c].scopes
        /\ (Mutation \in {"old-term","no-service-term"} \/ durable[v].term = r.term)}

DecisionQuorum(r,ov,nv) ==
    CASE r.epoch > 1 -> r.group \in nv
      [] r.phase = "new" -> Majority(nv,New)
      [] r.phase = "joint" \/ r.kind = "joint" ->
            Majority(ov,Old) /\ (Mutation = "old-only" \/ Majority(nv,New))
      [] OTHER -> Majority(ov,Old)

Release(m) ==
    LET v == m.to l == m.from IN
    /\ Allow("release",l,v) /\ In(m) /\ Live(v)
    /\ m.body.kind = "release"
    /\ durable' = IF Mutation = "no-release-key" \/
                     (durable[v].accepted[l].id = m.body.id /\ durable[v].epoch = m.body.epoch)
                   THEN [durable EXCEPT ![v].holds[l] = 0] ELSE durable
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,reached,journal>>

ReadyToLose(c,h) ==
    LET p == IF h \in control[c].known.maintenance /\ Mutation # "forget-maintenance"
                        THEN MaintenancePeriod ELSE LeasePeriod
        floor == IF Mutation = "no-wait" THEN 0 ELSE control[c].anchor
    IN Local(c) - Max(floor,control[c].seen[h]) >= Wait(p)

Commit(c) ==
    LET r == control[c].round p == control[c].inbox h == r.h
        ov == Accepted(c,"old") nv == Accepted(c,"new")
        sov == ServiceVotes(c,"old") snv == ServiceVotes(c,"new")
        votes == sov \cup snv
        entry == CASE r.kind = "loss" -> [log EXCEPT !.owner = Other(h), !.rev = @ + 1]
                 [] r.kind = "renew" /\ p.kind = "maintenance" ->
                        [log EXCEPT !.maintenance = @ \cup {h}]
                 [] r.kind = "joint" -> [log EXCEPT !.phase = "joint"]
                 [] r.kind \in {"final","direct"} -> [log EXCEPT !.phase = "new"]
                 [] OTHER -> log
    IN
    /\ Allow("commit",c,0) /\ Leader(c) /\ RoundLive(c)
    /\ r.epoch = log.epoch /\ r.phase = log.phase
    /\ Mutation = "no-quorum" \/ (DecisionQuorum(r,ov,nv) /\ DecisionQuorum(r,sov,snv))
    /\ CASE r.kind = "renew" -> p.h = h /\ p.kind \in {"heartbeat","maintenance"}
                                /\ (Mutation = "pre-open" \/ p = r.request)
          [] r.kind = "loss" -> h = log.owner /\ r.rev = log.rev /\ Other(h) \in Hosts
                                 /\ ReadyToLose(c,h)
          [] r.kind = "joint" -> log.phase = "old" /\ Old # New
          [] r.kind = "final" -> log.phase = "joint"
          [] r.kind = "direct" -> log.phase = "old" /\ Old # New
          [] OTHER -> FALSE
    /\ control' = [control EXCEPT ![c].round.committed = TRUE, ![c].known = entry,
                       ![c].seen = IF r.kind = "renew" THEN [@ EXCEPT ![h] = r.opened] ELSE @]
    /\ log' = entry
    /\ journal' = [position |-> journal.position + 1, entry |-> entry]
    /\ durable' = [v \in Controllers |-> IF v \in votes THEN
          [durable[v] EXCEPT !.applied = journal'] ELSE durable[v]]
    /\ LET releases == {Message([Payload EXCEPT !.kind = "release", !.id = r.id, !.epoch = r.epoch],c,v):
                              v \in votes}
           grant == Message([p EXCEPT !.op = p.kind, !.kind = "grant",
                             !.rev = log.rev, !.owner = log.owner, !.id = r.id,
                             !.term = r.term],c,h)
       IN net' = net \cup releases \cup (IF r.kind = "renew" THEN {grant} ELSE {})
    /\ reached' = [reached EXCEPT !.renewals = IF r.kind = "renew" THEN @ + 1 ELSE @]
    /\ UNCHANGED <<time,host,supervisor,cut>>

Grant(m) ==
    LET h == m.to p == m.body
        period == IF p.op = "maintenance" THEN MaintenancePeriod ELSE LeasePeriod
        end == (IF Mutation = "receipt-clock" THEN host[h].clock ELSE p.stamp) + period
        fresh == p.epoch = host[h].epoch /\
                 (p.inc = host[h].inc \/ Mutation = "ignore-inc") /\
                 host[h].clock < end
    IN /\ Allow("grant",m.from,h) /\ In(m) /\ p.kind = "grant"
       /\ ~host[h].hung /\ ~host[h].slept
       /\ net' = (net \ {m}) \cup (IF fresh /\ p.seq > host[h].consumed /\ p.op = "maintenance"
                      THEN {Message([p EXCEPT !.kind = "installed"],h,m.from)} ELSE {})
       /\ host' = IF fresh THEN [host EXCEPT ![h].consumed = Max(@,p.seq),
                              ![h].deadline = Max(@,end), ![h].need = Max(@,p.rev)]
                   ELSE host
       /\ reached' = [reached EXCEPT !.late = @ \/ host[h].clock >= p.stamp + period,
                         !.stale = @ \/ p.inc # host[h].inc,
                         !.replay = @ \/ p.seq <= host[h].consumed]
       /\ UNCHANGED <<time,control,durable,supervisor,log,cut,journal>>

ShutDown(m) ==
    LET c == m.to IN
    /\ Allow("planned",m.from,c) /\ In(m) /\ Live(c)
    /\ m.body.kind = "installed" /\ m.body.epoch = durable[c].epoch
    /\ net' = net \ {m}
    /\ control' = [control EXCEPT ![c] = [FreshControl EXCEPT !.up = FALSE]]
    /\ reached' = [reached EXCEPT !.planned = TRUE]
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,journal>>

Minority(c) ==
    /\ Allow("minority",c,0) /\ Live(c) /\ ~control[c].minority
    /\ control' = [control EXCEPT ![c].minority = TRUE]
    /\ UNCHANGED <<time,durable,host,supervisor,log,net,cut,reached,journal>>

Promise(m) ==
    LET v == m.to p == m.body IN
    /\ Allow("promise-vote",m.from,v)
    /\ In(m) /\ Live(v) /\ control[v].minority /\ p.kind = "promise"
    /\ VoterIn(v,p.epoch) /\ p.epoch = 1
    /\ v \in Members(p.view) /\ Cardinality(Members(p.view)) > 1
    /\ p.view # "old" \/ ~durable[v].sealed \/ Mutation = "unsealed"
    /\ Mutation = "release-ack" \/
        (\A l \in Controllers: Local(v) >= durable[v].holds[l])
    /\ durable' = [durable EXCEPT ![v].promised[p.view] = Max(@, Local(v) +
          RateWait(PromisePeriod + IF Mutation = "promise-no-tail" THEN 0 ELSE StopPeriod))]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "promise-reply"],v,p.h)}
    /\ reached' = [reached EXCEPT !.oldPromise = @ \/ (p.view = "old" /\ log.phase = "new")]
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,journal>>

ReceivePromise(m) ==
    LET h == m.to p == m.body IN
    /\ Allow("promise-reply",m.from,h)
    /\ In(m) /\ p.kind = "promise-reply" /\ ~host[h].hung /\ ~host[h].slept
    /\ net' = net \ {m}
    /\ host' = [host EXCEPT ![h].promises = @ \cup {[v |-> m.from, p |-> p]}]
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached,journal>>

(* Retransmitting one challenge preserves the original stamp and sequence. *)
Retry(h,c) ==
    /\ Allow("retry",h,c)
    /\ ~host[h].hung /\ ~host[h].slept
    /\ \E q \in host[h].promises:
        /\ q.p.seq = host[h].next /\ q.p.inc = host[h].inc
        /\ host[h].clock < q.p.stamp + PromisePeriod
        /\ LET m == Message([q.p EXCEPT !.kind = "promise"],h,c)
           IN /\ m \notin net /\ net' = net \cup {m}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached,journal>>

Carry(h) ==
    LET x == host[h] m == Members(x.view) IN
    \E q \in x.promises:
        LET votes == {r.v: r \in {k \in x.promises:
                    k.p.seq = q.p.seq /\ (Mutation = "promise-inc" \/ k.p.inc = x.inc)
                    /\ k.p.epoch = x.epoch /\ k.p.stamp = q.p.stamp /\
                    (Mutation = "untagged" \/ k.p.view = x.view)}}
        IN (Mutation = "expired-promise" \/ x.clock < q.p.stamp + PromisePeriod) /\
           (IF Mutation = "one-promise" THEN votes \cap m # {}
            ELSE 2 * Cardinality(votes \cap m) >= Cardinality(m))

Campaign(c,t) ==
    /\ Allow("campaign",c,t) /\ Live(c)
    /\ t \in 2..3 /\ t > durable[c].term /\ durable[c].epoch = 1 /\ VoterIn(c,1)
    /\ control[c].campaigning # t
    /\ control' = [control EXCEPT ![c].campaigning = t, ![c].ballots = {}]
    /\ net' = net \cup {Message([Payload EXCEPT !.kind = "election", !.term = t],c,v):
                                    v \in Controllers}
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,reached,journal>>

Ballot(m) ==
    LET v == m.to p == m.body IN
    /\ Allow("ballot",m.from,v) /\ In(m) /\ Live(v)
    /\ p.kind = "election" /\ p.term > durable[v].term /\ VoterIn(v,p.epoch)
    /\ durable' = [durable EXCEPT ![v].term = p.term, ![v].elected = m.from]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "ballot"],v,m.from)}
    /\ reached' = [reached EXCEPT !.oldVoteAfterSurrender = @ \/
                        durable[v].surrender # NoSurrender]
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,journal>>

HearBallot(m) ==
    LET c == m.to p == m.body IN
    /\ Allow("hear",m.from,c) /\ In(m) /\ Live(c)
    /\ p.kind = "ballot" /\ p.term = control[c].campaigning
    /\ control' = [control EXCEPT ![c].ballots = @ \cup {m.from}]
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,reached,journal>>

Install(c) ==
    LET t == control[c].campaigning IN
    /\ Allow("install",c,0) /\ Live(c) /\ t > control[c].lead /\ t = durable[c].term
    /\ Quorum(control[c].ballots)
    /\ log.epoch = 1 /\ VoterIn(c,1)
    /\ Quorum({v \in control[c].ballots: VoterIn(v,1) /\ durable[v].term = t /\ durable[v].elected = c})
    /\ control' = [control EXCEPT ![c].lead = t, ![c].anchor = Local(c),
                      ![c].round = EmptyRound, ![c].known = log, ![c].seen = [h \in Hosts |-> 0]]
    /\ reached' = [reached EXCEPT !.elections = @ + 1]
    /\ UNCHANGED <<time,durable,host,supervisor,log,net,cut,journal>>

Supply(c,h,kind) ==
    /\ Allow(kind,c,h) /\ Leader(c)
    /\ kind \in {"feed","view"}
    /\ kind # "view" \/ control[c].known.phase # "old"
    /\ LET p == [Payload EXCEPT !.kind = kind, !.rev = control[c].known.rev,
                               !.owner = control[c].known.owner,
                               !.view = "new", !.epoch = control[c].known.epoch]
       IN /\ Message(p,c,h) \notin net
          /\ net' = net \cup {Message(p,c,h)}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached,journal>>

CatchUp(m) ==
    LET h == m.to p == m.body IN
    /\ Allow("sync",m.from,h) /\ In(m)
    /\ p.kind \in {"feed","view"} /\ ~host[h].hung /\ ~host[h].slept
    /\ p.epoch = host[h].epoch
    /\ host' = CASE p.kind = "view" -> [host EXCEPT ![h].view = p.view]
                  [] p.rev >= host[h].have -> [host EXCEPT ![h].have = p.rev,
                                                          ![h].assigned = p.owner = h]
                  [] OTHER -> host
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached,journal>>

Start(h) ==
    /\ Allow("start",h,0)
    /\ supervisor[h].mode = "idle"
    /\ ~host[h].hung /\ ~host[h].slept
    /\ Mutation = "no-assignment" \/ host[h].assigned
    /\ Mutation = "late-start" \/ host[h].clock < host[h].deadline
    /\ Mutation = "skip-revocations" \/ host[h].have >= host[h].need
    /\ host[h].epoch = 1 \/ (host[h].cleaned /\ host[h].ticket)
    /\ supervisor' = [supervisor EXCEPT ![h].mode = "run"]
    /\ UNCHANGED <<time,control,durable,host,log,net,cut,reached,journal>>

HostEvent(h,op) ==
    /\ Allow(op,h,0)
    /\ CASE op = "sleep" -> ~host[h].slept /\ supervisor[h].mode # "stopping"
          [] op = "wake" -> host[h].slept
          [] op = "hang" -> ~host[h].hung
          [] op = "recover-daemon" -> host[h].hung
          [] op = "reboot" -> host[h].inc < (IF RecoveryEnabled THEN 3 ELSE 2)
          [] OTHER -> FALSE
    /\ host' = CASE op = "sleep" -> [host EXCEPT ![h].slept = TRUE,
                                                    ![h].paused = supervisor[h].mode = "run"]
                  [] op = "wake" -> [host EXCEPT ![h].slept = FALSE, ![h].paused = FALSE]
                  [] op = "hang" -> [host EXCEPT ![h].hung = TRUE]
                  [] op = "recover-daemon" -> [host EXCEPT ![h].hung = FALSE]
                  [] OTHER -> [host EXCEPT ![h].inc = @ + 1, ![h].clock = 0,
                        ![h].deadline = 0, ![h].next = 0, ![h].consumed = 0,
                        ![h].slept = FALSE, ![h].paused = FALSE, ![h].hung = FALSE, ![h].promises = {},
                        ![h].ticket = FALSE]
    /\ supervisor' = CASE op \in {"sleep","reboot"} ->
                            [supervisor EXCEPT ![h].mode = "idle"]
                      [] op = "wake" /\ host[h].paused /\
                          (Mutation = "unsafe-wake" \/ (~host[h].hung /\ host[h].assigned
                            /\ host[h].clock < host[h].deadline /\ host[h].have >= host[h].need
                            /\ (host[h].epoch = 1 \/ (host[h].cleaned /\ host[h].ticket)))) ->
                            [supervisor EXCEPT ![h].mode = "run"]
                      [] OTHER -> supervisor
    /\ UNCHANGED <<time,control,durable,log,net,cut,reached,journal>>

Crash(c) ==
    /\ Allow("crash",c,0) /\ Live(c)
    /\ control' = [control EXCEPT ![c] = [FreshControl EXCEPT !.up = FALSE]]
    /\ durable' = IF Mutation = "volatile-lock"
           THEN [durable EXCEPT ![c].promised = [view \in Views |-> 0], ![c].holds = [l \in Controllers |-> 0]]
           ELSE durable
    /\ reached' = [reached EXCEPT !.uncommitted = @ \/
                        (control[c].inbox.kind = "maintenance" /\
                         ~control[c].round.committed),
                      !.unseen = @ \/ (\E m \in net: m.from = c /\
                                    m.body.kind = "grant" /\ m.body.op = "maintenance")]
    /\ UNCHANGED <<time,host,supervisor,log,net,cut,journal>>

Restart(c) ==
    /\ Allow("restart",c,0) /\ ~Live(c)
    /\ control' = [control EXCEPT ![c].up = TRUE]
    /\ reached' = [reached EXCEPT !.restart = TRUE,
          !.surrenderedRestart = @ \/ durable[c].surrender # NoSurrender]
    /\ UNCHANGED <<time,durable,host,supervisor,log,net,cut,journal>>

Network(m,op) ==
    /\ Allow(op,m.from,m.to) /\ m \in net
    /\ op = "drop" \/ (op = "duplicate" /\ m.copy = 0 /\
                             [m EXCEPT !.copy = 1] \notin net)
    /\ net' = IF op = "drop" THEN net \ {m} ELSE net \cup {[m EXCEPT !.copy = 1]}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached,journal>>

Flip(a,b) ==
    /\ Allow("flip",a,b) /\ a # b
    /\ cut' = IF <<a,b>> \in cut THEN cut \ {<<a,b>>} ELSE cut \cup {<<a,b>>}
    /\ reached' = [reached EXCEPT !.flips = @ + 1]
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,net,journal>>

Due(h) ==
    LET x == host[h] s == supervisor[h] IN
    (s.mode = "run" /\ x.clock >= x.deadline /\ ~Carry(h)) \/
    (s.mode = "stopping" /\ x.clock >= s.offAt)

Watch(h) ==
    /\ Due(h)
    /\ LET s == supervisor[h] IN
        supervisor' = [supervisor EXCEPT ![h] =
            IF s.mode = "run" THEN [mode |-> "stopping", offAt |-> host[h].clock + StopPeriod]
            ELSE [s EXCEPT !.mode = "idle"]]
    /\ UNCHANGED <<time,control,durable,host,log,net,cut,reached,step,journal>>

Rate(n) == IF n \in Controllers THEN RateHi ELSE RateLo
Tick ==
    /\ Allow("tick",0,0) /\ time < Horizon
    /\ \E rates \in IF Drift /\ (~FreeTail \/ step >= Len(Schedule))
                    THEN [Nodes \ Passive -> RateLo..RateHi]
                     ELSE {[n \in Nodes |-> Rate(n)]}:
        /\ time' = time + 1
        /\ durable' = [c \in Controllers |-> [durable[c] EXCEPT !.clock = @ + rates[c]]]
        /\ host' = [h \in Hosts |-> [host[h] EXCEPT !.clock = @ +
                 IF h \in Passive THEN Rate(h) ELSE rates[h]]]
    /\ UNCHANGED <<control,supervisor,log,net,cut,reached,journal>>

(* An operator fence is stable across a restart. Crash alone is never
   evidence that a voter belongs on the lost list. *)
FenceLost(c) ==
    /\ RecoveryEnabled /\ Allow("fence-off",c,0)
    /\ ~Live(c) /\ durable[c].epoch = 1 /\ ~durable[c].fenced
    /\ durable' = [durable EXCEPT ![c].fenced = TRUE]
    /\ UNCHANGED <<time,control,host,supervisor,log,net,cut,reached,journal>>

Listed == {c \in Old: durable[c].fenced}
SelfReply(c) == [v |-> c, snapshot |-> durable[c].applied]
Approve(c,listed) ==
    /\ RecoveryEnabled /\ Allow("approve",c,0)
    (* The trusted approval service supplies the stable old roster. It
       does not attest a roster while membership is being changed. *)
    /\ log.epoch = 1 /\ log.phase = "old"
    /\ Live(c) /\ c \in Old /\ durable[c].epoch = 1
    /\ durable[c].surrender \in {NoSurrender, [candidate |-> c, listed |-> listed]}
    /\ control[c].recovery.replies = {}
    /\ c \notin listed /\ listed = Listed /\ 2 * Cardinality(listed) >= Cardinality(Old)
    /\ durable' = [durable EXCEPT ![c].surrender = [candidate |-> c, listed |-> listed]]
    /\ control' = [control EXCEPT ![c].recovery =
           [listed |-> listed, replies |-> {SelfReply(c)}, heardAt |-> Local(c)]]
    /\ net' = net \cup {Message([Payload EXCEPT !.kind = "surrender-request",
                                   !.listed = listed],c,v): v \in Old \ (listed \cup {c})}
    /\ UNCHANGED <<time,host,supervisor,log,cut,reached,journal>>

Surrender(m) ==
    LET v == m.to c == m.from p == m.body IN
    /\ Allow("surrender",c,v) /\ In(m) /\ Live(v)
    /\ p.kind = "surrender-request" /\ durable[v].epoch = 1
    /\ v \in Old \ p.listed /\ ~durable[v].fenced
    /\ Mutation = "repeat-surrender" \/
       durable[v].surrender \in {NoSurrender, [candidate |-> c, listed |-> p.listed]}
    /\ durable' = [durable EXCEPT ![v].surrender = [candidate |-> c, listed |-> p.listed]]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "surrender-reply",
                         !.position = durable[v].applied.position,
                         !.snapshot = durable[v].applied.entry],v,c)}
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,reached,journal>>

ReceiveSurrender(m) ==
    LET c == m.to p == m.body q == control[c].recovery
        reply == [v |-> m.from, snapshot |-> [position |-> p.position, entry |-> p.snapshot]]
    IN /\ Allow("hear-surrender",m.from,c) /\ In(m) /\ Live(c)
       /\ p.kind = "surrender-reply" /\ durable[c].epoch = 1
       /\ p.listed = q.listed /\ q.replies # {}
       /\ net' = net \ {m}
       /\ control' = IF reply \in q.replies THEN control ELSE
            [control EXCEPT ![c].recovery.replies = @ \cup {reply},
                            ![c].recovery.heardAt = Local(c)]
       /\ UNCHANGED <<time,durable,host,supervisor,log,cut,reached,journal>>

Recover(c) ==
    LET q == control[c].recovery IN
    /\ Allow("recover",c,0) /\ Live(c) /\ durable[c].epoch = 1
    /\ ~durable[c].fenced
    /\ durable[c].surrender = [candidate |-> c, listed |-> q.listed] \/
       Mutation = "repeat-surrender"
    /\ q.replies # {} /\ {r.v: r \in q.replies} = Old \ q.listed
    /\ Mutation = "no-recovery-wait" \/
       Local(c) - q.heardAt >= RateWait(Max(MaintenancePeriod,PromisePeriod) + StopPeriod)
    /\ LET best == CHOOSE r \in q.replies:
              \A s \in q.replies: r.snapshot.position >= s.snapshot.position
           previous == best.snapshot.entry
           entry == [previous EXCEPT !.epoch = 2, !.group = c, !.phase = "recovered",
                         !.rev = @ + 1, !.owner = Other(previous.owner)]
       IN /\ entry.owner \in Hosts
          /\ log' = entry
          /\ journal' = [position |-> 0, entry |-> entry]
          /\ control' = [control EXCEPT ![c] = [FreshControl EXCEPT !.lead = 1,
                                    !.known = entry, !.anchor = Local(c)]]
          /\ durable' = [durable EXCEPT ![c].epoch = 2, ![c].group = c, ![c].term = 1,
                 ![c].elected = c, ![c].serial = 0, ![c].applied = journal',
                 ![c].accepted = [l \in Controllers |-> Payload],
                 ![c].holds = [l \in Controllers |-> 0],
                 ![c].promised = [v \in Views |-> 0]]
          /\ reached' = [reached EXCEPT !.recovered = @ + 1,
                         !.recoveredPosition = best.snapshot.position]
    /\ UNCHANGED <<time,host,supervisor,net,cut>>

OfferJoin(c,h) ==
    /\ Allow("offer-join",c,h) /\ Leader(c) /\ control[c].known.epoch = 2
    /\ LET p == [Payload EXCEPT !.kind = "join", !.epoch = 2, !.rev = control[c].known.rev]
       IN /\ Message(p,c,h) \notin net
          /\ net' = net \cup {Message(p,c,h)}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached,journal>>

Join(m) ==
    LET h == m.to p == m.body IN
    /\ Allow("join",m.from,h) /\ In(m) /\ p.kind = "join" /\ p.epoch > host[h].epoch
    /\ ~host[h].hung /\ ~host[h].slept /\ supervisor[h].mode = "idle"
    /\ net' = net \ {m}
    /\ host' = [host EXCEPT ![h].epoch = p.epoch, ![h].inc = @ + 1, ![h].next = 0,
          ![h].consumed = 0, ![h].deadline = 0, ![h].promises = {},
          ![h].have = 0, ![h].need = p.rev, ![h].assigned = FALSE,
          ![h].cleaned = FALSE, ![h].ticket = FALSE]
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached,journal>>

ConfirmCleanup(h) ==
    /\ Allow("cleanup",h,0) /\ host[h].epoch = 2 /\ ~host[h].cleaned
    /\ ~host[h].hung /\ ~host[h].slept /\ supervisor[h].mode = "idle"
    /\ host[h].have >= host[h].need
    /\ host' = [host EXCEPT ![h].cleaned = TRUE]
    /\ reached' = [reached EXCEPT !.returned = TRUE]
    /\ UNCHANGED <<time,control,durable,supervisor,log,net,cut,journal>>

SendCommand(c,h) ==
    LET req == control[c].inbox IN
    /\ RecoveryEnabled /\ Allow("send-command",c,h) /\ Leader(c)
    /\ req.h = h /\ req.epoch = control[c].known.epoch
    /\ LET m == Message([req EXCEPT !.kind = "command"],c,h) IN
          /\ m \notin net /\ net' = net \cup {m}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached,journal>>

ReceiveCommand(m) ==
    LET h == m.to p == m.body
        valid == p.epoch = host[h].epoch /\ p.inc = host[h].inc /\ host[h].cleaned
    IN /\ Allow("command",m.from,h) /\ In(m) /\ p.kind = "command"
       /\ ~host[h].hung /\ ~host[h].slept
       /\ host' = IF valid \/ Mutation = "stale-command"
                    THEN [host EXCEPT ![h].ticket = TRUE, ![h].ticketIdentity = <<p.epoch,p.inc>>] ELSE host
       /\ net' = net \ {m}
       /\ reached' = [reached EXCEPT !.staleCommand = @ \/ ~valid]
       /\ UNCHANGED <<time,control,durable,supervisor,log,cut,journal>>

(* The PromiseWindow loss suffix cannot deliver promise packets or use
   the voter-to-host link. Collapse those inert differences before it. *)
Drain ==
    /\ step < Len(Schedule) /\ Allow("drain",0,0)
    /\ net' = {m \in net: m.body.kind \notin {"promise","promise-reply"}}
    /\ cut' = cut \ {<<2,First>>}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,reached,journal>>

Act ==
    \/ Tick \/ Drain
    \/ /\ step < Len(Schedule) /\ Allow("skip",0,0)
       /\ UNCHANGED <<time,control,durable,host,supervisor,log,net,cut,reached,journal>>
    \/ \E m \in net:
          (CASE m.body.kind \in {"heartbeat","maintenance"} -> Request(m)
            [] m.body.kind = "proposal" -> Vote(m)
            [] m.body.kind = "ack" -> Ack(m)
            [] m.body.kind = "grant" -> Grant(m)
            [] m.body.kind = "release" -> Release(m)
            [] m.body.kind = "installed" -> ShutDown(m)
            [] m.body.kind = "promise" -> Promise(m)
            [] m.body.kind = "promise-reply" -> ReceivePromise(m)
            [] m.body.kind = "election" -> Ballot(m)
            [] m.body.kind = "ballot" -> HearBallot(m)
            [] m.body.kind = "surrender-request" -> Surrender(m)
            [] m.body.kind = "surrender-reply" -> ReceiveSurrender(m)
            [] m.body.kind = "join" -> Join(m)
            [] m.body.kind = "command" -> ReceiveCommand(m)
            [] OTHER -> CatchUp(m))
          \/ Network(m,"duplicate") \/ Network(m,"drop")
    \/ \E c \in Controllers:
          Commit(c) \/ Minority(c) \/ Crash(c) \/ Restart(c) \/ Install(c)
          \/ (\E t \in 2..3: Campaign(c,t))
          \/ (\E h \in Hosts:
              (\E op \in {"renew","loss","joint","final","direct"}: Open(c,op,h))
              \/ (\E kind \in {"heartbeat","maintenance","promise"}:
                              SendRequest(h,c,kind,host[h].view))
              \/ Retry(h,c) \/ Supply(c,h,"feed") \/ Supply(c,h,"view"))
          \/ (\E v \in Controllers: Propose(c,v))
    \/ \E h \in Hosts:
          Start(h) \/ (\E op \in {"sleep","wake","hang","recover-daemon","reboot"}: HostEvent(h,op))
    \/ \E a,b \in Nodes: Flip(a,b)
    \/ /\ RecoveryEnabled
       /\ \E c \in Controllers:
            FenceLost(c) \/ Approve(c,Listed) \/ Recover(c)
            \/ (\E h \in Hosts: OfferJoin(c,h) \/ SendCommand(c,h))
    \/ /\ RecoveryEnabled /\ \E h \in Hosts: ConfirmCleanup(h)

Next ==
    IF Mutation # "no-watch" /\ (\E h \in Hosts: Due(h))
    THEN \E h \in Hosts: Watch(h)
    ELSE /\ step < MaxSteps
         /\ Schedule = <<>> \/ step < Len(Schedule) \/ FreeTail
         /\ Act /\ step' = step + 1

Spec == Init /\ [][Next]_vars
Physical == {h \in Hosts: supervisor[h].mode \in {"run","stopping"}}
Guarantee == Cardinality(Physical) <= 1 /\ Physical \subseteq {log.owner}

NoStagger == ~reached.stagger
NoSlowStop == ~(supervisor[First].mode = "stopping" /\ Local(1) >= LeasePeriod
                 /\ host[First].clock < Local(1))
NoJoint == ~(log.phase = "joint" /\
            \E c \in Controllers: Majority(Accepted(c,"old"),Old) /\ ~Majority(Accepted(c,"new"),New)
                                 /\ Carry(First))
NoRemoved == ~reached.oldPromise
NoRenewalReplay == ~(reached.late /\ reached.replay /\ reached.stale)
NoDeposed == ~reached.oldAttempt
NoMaintenanceCrash == ~(reached.uncommitted /\ reached.unseen)
NoPlannedStop == ~(reached.planned /\ supervisor[First].mode = "stopping")
NoMissed == ~(host[First].need > host[First].have /\
              host[First].clock < host[First].deadline /\ supervisor[First].mode = "idle")
NoExpired == ~reached.expired
NoOneWay == ~(<<2,First>> \in cut /\ control[2].inbox.h = First)
NoRepeated == ~(reached.renewals >= 3 /\ reached.elections >= 2 /\ reached.flips >= 4
                /\ reached.restart /\ host[First].next >= 2)
NoReordered == ~(host[First].consumed = 2 /\ reached.replay)
NoCarriedAgain == ~(reached.elections = 1 /\ reached.restart /\ host[First].next = 2
                       /\ host[First].clock >= host[First].deadline /\ Carry(First)
                       /\ supervisor[First].mode = "run")
NoGrowth == ~(log.phase = "new" /\ log.rev >= 1)
NoPlacement == ~(log.rev >= 2 /\ Physical = {First})
NoFreeLoss == log.rev = 0
NoFreeSecond == Other(First) \notin Physical
NoFreeElection == reached.elections = 0
NoFreeRenewLoss == ~(log.rev > 0 /\ reached.renewals > 0)
NoSafeWake == ~(log.rev = 1 /\ Physical = {Other(First)} /\ ~host[First].slept
                  /\ host[First].clock >= host[First].deadline)
NoSurrenderedBallot == ~reached.oldVoteAfterSurrender
AtMostOneRecovery == reached.recovered <= 1
CommandIdentity == \A h \in Hosts:
    host[h].ticket => host[h].ticketIdentity = <<host[h].epoch,host[h].inc>>
NoRecoveredPlacement == ~(reached.recovered = 1 /\ Physical = {Other(First)}
                           /\ reached.returned /\ reached.staleCommand /\ reached.refused)
NoAdvancedSnapshot == ~(reached.recovered = 1 /\ reached.recoveredPosition >= 1
                         /\ reached.surrenderedRestart)
(* Refinement map for the assumed serialized commit/seed service.
   Non-log protocol steps project to stuttering. *)
ServiceAdvance ==
    /\ journal'.entry = log'
    /\ IF log'.epoch = log.epoch THEN
          /\ journal'.position = journal.position + 1
          /\ log'.group = log.group
          /\ IF log'.owner = log.owner THEN log'.rev = log.rev
                ELSE log'.rev = log.rev + 1 /\ log'.phase = log.phase
        ELSE /\ log.epoch = 1 /\ log'.epoch = 2
             /\ journal'.position = 0 /\ log'.group \in Controllers
             /\ log'.phase = "recovered"
ServiceRefinement == [][ServiceAdvance]_<<log,journal>>
ReceivedEvidence == \A c \in Controllers:
    LET r == control[c].round IN
    \A a \in r.acks: a.p.id = r.id /\ a.p.term = r.term /\ a.p.epoch = r.epoch
=============================================================================
