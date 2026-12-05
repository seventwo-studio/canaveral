------------------------------ MODULE Lease -------------------------------
EXTENDS Integers, FiniteSets, Sequences, TLC, LeaseSchedules
CONSTANTS Controllers, Hosts, Horizon, Mutation, Schedule, MaxSteps, Drift, Grow, Passive
VARIABLES time, control, durable, host, supervisor, log, net, cut, step,
          reached
vars == <<time, control, durable, host, supervisor, log, net, cut, step, reached>>

LeasePeriod == 3
MaintenancePeriod == 6
PromisePeriod == 3
StopPeriod == 1
RoundPeriod == 5
Nodes == Controllers \cup Hosts
FollowerSymmetry == Permutations(Controllers \ {1})
PacketBudget == Cardinality(net) <= 6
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
Wait(period) == IF Mutation = "no-drift" THEN period + StopPeriod
                ELSE 2 * (period + IF Mutation = "no-stop-tail" THEN 0 ELSE StopPeriod)
Max(a,b) == IF a >= b THEN a ELSE b

Payload == [kind |-> "", op |-> "", term |-> 0, id |-> 0, inc |-> 0,
            stamp |-> 0, seq |-> 0, h |-> 0, view |-> "", rev |-> 0, owner |-> 0,
            until |-> 0, opened |-> 0, phase |-> "", scopes |-> {}]
Message(p,a,b) == [from |-> a, to |-> b, body |-> p, copy |-> 0]
EmptyRound == [kind |-> "", id |-> 0, term |-> 0, opened |-> 0,
               until |-> 0, h |-> 0, rev |-> 0, phase |-> "", request |-> Payload, acks |-> {}, committed |-> FALSE]
InitialLog == [owner |-> First, rev |-> 0, phase |-> "old", maintenance |-> {}]
FreshControl == [known |-> InitialLog, up |-> TRUE, lead |-> 0, round |-> EmptyRound, inbox |-> Payload,
                 anchor |-> 0, seen |-> [h \in Hosts |-> 0],
                 campaigning |-> 0, ballots |-> {}, minority |-> FALSE]
Init ==
    /\ time = 0 /\ step = 0
    /\ control = [c \in Controllers |-> [FreshControl EXCEPT !.lead = IF c = 1 THEN 1 ELSE 0]]
    /\ durable = [c \in Controllers |-> [clock |-> 0, term |-> 1, elected |-> 0,
         serial |-> 0, promised |-> [view \in Views |-> 0], holds |-> [l \in Controllers |-> 0], sealed |-> FALSE,
         accepted |-> [l \in Controllers |-> Payload]]]
    /\ host = [h \in Hosts |-> [clock |-> 0, inc |-> 1, next |-> 0, consumed |-> 0,
         deadline |-> IF h = First THEN LeasePeriod ELSE 0,
         slept |-> FALSE, hung |-> FALSE, view |-> "old", have |-> 0, need |-> 0,
         assigned |-> h = First, promises |-> {}]]
    /\ supervisor = [h \in Hosts |-> [mode |-> IF h = First THEN "run" ELSE "idle",
                                      offAt |-> 0]]
    /\ log = InitialLog
    /\ net = {} /\ cut = {}
    /\ reached = [expired |-> FALSE, late |-> FALSE, replay |-> FALSE, stale |-> FALSE,
         oldAttempt |-> FALSE, uncommitted |-> FALSE, unseen |-> FALSE, missed |-> FALSE,
         oldPromise |-> FALSE, oldOnly |-> FALSE,
         stagger |-> FALSE, renewals |-> 0, elections |-> 0, flips |-> 0,
         restart |-> FALSE, planned |-> FALSE]

Slot(op,a,b) == <<op,a,b>>
(* Schedule is an environment bound. The empty schedule permits every
   action up to MaxSteps. A nonempty one bounds enabled environment
   choices by position; protocol guards still determine what can happen. *)
Allow(op,a,b) ==
    /\ step < MaxSteps
    /\ IF Schedule = <<>> THEN TRUE
       ELSE step < Len(Schedule) /\
            \E p \in Schedule[step+1]:
              p[1] = op /\ (p[2] = 0 \/ p[2] = a) /\ (p[3] = 0 \/ p[3] = b)
Link(a,b) == <<a,b>> \notin cut
In(m) == m \in net /\ Link(m.from,m.to)
Local(c) == durable[c].clock
Live(c) == control[c].up
Leader(c) == Live(c) /\ control[c].lead > 0
RoundLive(c) ==
    LET r == control[c].round IN
    r.id > 0 /\ ~r.committed /\ Local(c) < r.until

SendRequest(h,c,kind,view) ==
    /\ Allow(kind,h,c)
    /\ ~host[h].hung /\ ~host[h].slept
    /\ host[h].next < 4
    /\ view = host[h].view
    /\ (kind # "promise" \/ h = First)
    /\ LET p == [Payload EXCEPT !.kind = kind, !.h = h, !.inc = host[h].inc,
                              !.seq = host[h].next + 1, !.stamp = host[h].clock, !.view = view]
       IN net' = net \cup {Message(p,h,c)}
    /\ host' = [host EXCEPT ![h].next = @ + 1]
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached>>

Request(m) ==
    LET c == m.to p == m.body IN
    /\ Allow("receive",m.from,c)
    /\ Live(c) /\ In(m)
    /\ p.kind \in {"heartbeat","maintenance"}
    /\ control' = [control EXCEPT ![c].inbox = p]
    /\ reached' = [reached EXCEPT !.oldAttempt = @ \/
                      (control[c].lead > 0 /\ control[c].lead < durable[c].term)]
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut>>

Open(c,op,h) ==
    /\ Allow(op,c,h)
    /\ Leader(c) /\ ~RoundLive(c)
    /\ op \in {"renew","loss","joint","final"}
    /\ op # "renew" \/ Mutation = "pre-open" \/
       (control[c].inbox.h = h /\ control[c].inbox.kind \in {"heartbeat","maintenance"})
    /\ op # "loss" \/ h \in Hosts
    /\ durable[c].serial < 6
    /\ LET r == [EmptyRound EXCEPT !.kind = op, !.id = durable[c].serial + 1,
                 !.term = control[c].lead, !.opened = Local(c),
                 !.until = Local(c) + RoundPeriod, !.h = h, !.rev = control[c].known.rev,
                 !.phase = control[c].known.phase,
                 !.request = control[c].inbox]
       IN control' = [control EXCEPT ![c].round = r]
    /\ durable' = [durable EXCEPT ![c].serial = @ + 1]
    /\ UNCHANGED <<time,host,supervisor,log,net,cut,reached>>

Propose(c,v) ==
    /\ Allow("propose",c,v) /\ Leader(c) /\ RoundLive(c)
    /\ LET r == control[c].round
           p == [Payload EXCEPT !.kind = "proposal", !.op = r.kind,
                         !.term = r.term, !.id = r.id, !.h = r.h, !.phase = r.phase]
       IN /\ Message(p,c,v) \notin net
          /\ net' = net \cup {Message(p,c,v)}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached>>

Vote(m) ==
    LET v == m.to l == m.from p == m.body
        eligible == IF p.op = "joint" \/ p.phase = "joint" THEN Views ELSE {p.phase}
        scopes == {view \in eligible: v \in Members(view) /\
                                Local(v) >= durable[v].promised[view]}
    IN
    /\ Allow("vote",l,v) /\ In(m) /\ Live(v)
    /\ p.kind = "proposal"
    /\ Mutation = "old-term" \/ p.term = durable[v].term
    /\ scopes # {}
    /\ durable[v].accepted[l].id < p.id
    /\ durable' = [durable EXCEPT ![v].accepted[l] = [p EXCEPT !.scopes = scopes],
                                      ![v].holds[l] = Local(v) + 2 * RoundPeriod,
                                      ![v].sealed = @ \/ (p.op = "final" /\ "old" \in scopes)]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "ack"],v,l)}
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,reached>>

Ack(m) ==
    LET c == m.to p == m.body r == control[c].round IN
    /\ Allow("ack",m.from,c) /\ In(m) /\ Leader(c)
    /\ p.kind = "ack" /\ p.id = r.id /\ p.term = r.term
    /\ net' = net \ {m}
    /\ reached' = [reached EXCEPT !.stagger = @ \/
                        (r.acks # {} /\ \E v \in Controllers, view \in Views:
                             Local(v) < durable[v].promised[view]),
                                  !.expired = @ \/ ~RoundLive(c)]
    /\ control' = [control EXCEPT ![c].round.acks = @ \cup {m.from}]
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut>>

Accepted(c,view) ==
    LET r == control[c].round IN
    {v \in r.acks: durable[v].accepted[c].id = r.id /\
                   view \in durable[v].accepted[c].scopes /\
                   (Mutation = "old-term" \/ durable[v].term = r.term)}
Release(m) ==
    LET v == m.to l == m.from IN
    /\ Allow("release",l,v) /\ In(m) /\ Live(v)
    /\ m.body.kind = "release"
    /\ durable' = IF durable[v].accepted[l].id = m.body.id
                   THEN [durable EXCEPT ![v].holds[l] = 0] ELSE durable
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,reached>>

ReadyToLose(c,h) ==
    LET p == IF h \in control[c].known.maintenance /\ Mutation # "forget-maintenance"
                        THEN MaintenancePeriod ELSE LeasePeriod
        floor == IF Mutation = "no-wait" THEN 0 ELSE control[c].anchor
    IN Local(c) - Max(floor,control[c].seen[h]) >= Wait(p)

Commit(c) ==
    LET r == control[c].round p == control[c].inbox h == r.h
        ov == Accepted(c,"old") nv == Accepted(c,"new")
        votes == ov \cup nv
        entry == CASE r.kind = "loss" -> [log EXCEPT !.owner = Other(h), !.rev = @ + 1]
                 [] r.kind = "renew" /\ p.kind = "maintenance" ->
                        [log EXCEPT !.maintenance = @ \cup {h}]
                 [] r.kind = "joint" -> [log EXCEPT !.phase = "joint"]
                 [] r.kind = "final" -> [log EXCEPT !.phase = "new"]
                 [] OTHER -> log
    IN
    /\ Allow("commit",c,0) /\ Leader(c) /\ RoundLive(c)
    /\ control[c].known = log /\ r.phase = log.phase
    /\ CASE r.phase = "new" -> Majority(nv,New)
          [] r.phase = "joint" \/ r.kind = "joint" ->
                 Majority(ov,Old) /\ (Mutation = "old-only" \/ Majority(nv,New))
          [] OTHER -> Majority(ov,Old)
    /\ CASE r.kind = "renew" -> p.h = h /\ p.kind \in {"heartbeat","maintenance"}
                                /\ (Mutation = "pre-open" \/ p = r.request)
          [] r.kind = "loss" -> h = log.owner /\ r.rev = log.rev /\ Other(h) \in Hosts
                                 /\ ReadyToLose(c,h)
          [] r.kind = "joint" -> log.phase = "old" /\ Old # New
          [] r.kind = "final" -> log.phase = "joint"
          [] OTHER -> FALSE
    /\ control' = [control EXCEPT ![c].round.committed = TRUE, ![c].known = entry,
                       ![c].seen = IF r.kind = "renew" THEN [@ EXCEPT ![h] = r.opened] ELSE @]
    /\ log' = entry
    /\ LET releases == {Message([Payload EXCEPT !.kind = "release", !.id = r.id],c,v):
                              v \in votes}
           grant == Message([p EXCEPT !.op = p.kind, !.kind = "grant",
                             !.rev = log.rev, !.owner = log.owner, !.id = r.id,
                             !.term = r.term],c,h)
       IN net' = net \cup releases \cup (IF r.kind = "renew" THEN {grant} ELSE {})
    /\ reached' = [reached EXCEPT !.renewals = IF r.kind = "renew" THEN @ + 1 ELSE @]
    /\ UNCHANGED <<time,durable,host,supervisor,cut>>

Grant(m) ==
    LET h == m.to p == m.body
        period == IF p.op = "maintenance" THEN MaintenancePeriod ELSE LeasePeriod
        end == (IF Mutation = "receipt-clock" THEN host[h].clock ELSE p.stamp) + period
        fresh == (p.inc = host[h].inc \/ Mutation = "ignore-inc") /\
                 p.seq > host[h].consumed /\ host[h].clock < end
    IN /\ Allow("grant",m.from,h) /\ In(m) /\ p.kind = "grant"
       /\ ~host[h].hung /\ ~host[h].slept
       /\ net' = (net \ {m}) \cup (IF fresh /\ p.op = "maintenance"
                      THEN {Message([p EXCEPT !.kind = "installed"],h,m.from)} ELSE {})
       /\ host' = IF fresh THEN [host EXCEPT ![h].consumed = p.seq,
                              ![h].deadline = Max(@,end), ![h].need = Max(@,p.rev)]
                   ELSE host
       /\ reached' = [reached EXCEPT !.late = @ \/ host[h].clock >= p.stamp + period,
                         !.stale = @ \/ p.inc # host[h].inc,
                         !.replay = @ \/ p.seq <= host[h].consumed]
       /\ UNCHANGED <<time,control,durable,supervisor,log,cut>>

ShutDown(m) ==
    LET c == m.to IN
    /\ Allow("planned",m.from,c) /\ In(m) /\ Live(c)
    /\ m.body.kind = "installed"
    /\ net' = net \ {m}
    /\ control' = [control EXCEPT ![c] = [FreshControl EXCEPT !.up = FALSE]]
    /\ reached' = [reached EXCEPT !.planned = TRUE]
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut>>

Minority(c) ==
    /\ Allow("minority",c,0) /\ Live(c) /\ ~control[c].minority
    /\ control' = [control EXCEPT ![c].minority = TRUE]
    /\ UNCHANGED <<time,durable,host,supervisor,log,net,cut,reached>>

Promise(m) ==
    LET v == m.to p == m.body IN
    /\ Allow("promise-vote",m.from,v)
    /\ In(m) /\ Live(v) /\ control[v].minority /\ p.kind = "promise"
    /\ v \in Members(p.view) /\ Cardinality(Members(p.view)) > 1
    /\ p.view # "old" \/ ~durable[v].sealed
    /\ Mutation = "release-ack" \/
        (\A l \in Controllers: Local(v) >= durable[v].holds[l])
    /\ durable' = [durable EXCEPT ![v].promised[p.view] = Max(@, Local(v) +
          2 * (PromisePeriod + IF Mutation = "promise-no-tail" THEN 0 ELSE StopPeriod))]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "promise-reply"],v,p.h)}
    /\ reached' = [reached EXCEPT !.oldPromise = @ \/ (p.view = "old" /\ log.phase = "new")]
    /\ UNCHANGED <<time,control,host,supervisor,log,cut>>

ReceivePromise(m) ==
    LET h == m.to p == m.body IN
    /\ Allow("promise-reply",m.from,h)
    /\ In(m) /\ p.kind = "promise-reply" /\ ~host[h].hung /\ ~host[h].slept
    /\ net' = net \ {m}
    /\ host' = IF p.inc = host[h].inc /\ host[h].clock < p.stamp + PromisePeriod
                 THEN [host EXCEPT ![h].promises = @ \cup {[v |-> m.from, p |-> p]}]
                 ELSE host
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached>>

(* Retransmitting one challenge preserves the original stamp and sequence. *)
Retry(h,c) ==
    /\ Allow("retry",h,c)
    /\ ~host[h].hung /\ ~host[h].slept
    /\ \E q \in host[h].promises:
        /\ q.p.seq = host[h].next /\ q.p.inc = host[h].inc
        /\ host[h].clock < q.p.stamp + PromisePeriod
        /\ LET m == Message([q.p EXCEPT !.kind = "promise"],h,c)
           IN /\ m \notin net /\ net' = net \cup {m}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached>>

Carry(h) ==
    LET x == host[h] m == Members(x.view) IN
    \E q \in x.promises:
        LET votes == {r.v: r \in {k \in x.promises:
                    k.p.seq = q.p.seq /\ k.p.inc = x.inc /\ k.p.stamp = q.p.stamp /\
                    (Mutation = "untagged" \/ k.p.view = x.view)}}
        IN x.clock < q.p.stamp + PromisePeriod /\
           (IF Mutation = "one-promise" THEN votes \cap m # {}
            ELSE 2 * Cardinality(votes \cap m) >= Cardinality(m))

Campaign(c,t) ==
    /\ Allow("campaign",c,t) /\ Live(c)
    /\ t \in 2..3 /\ t > durable[c].term
    /\ control[c].campaigning # t
    /\ control' = [control EXCEPT ![c].campaigning = t, ![c].ballots = {}]
    /\ net' = net \cup {Message([Payload EXCEPT !.kind = "election", !.term = t],c,v):
                                    v \in Controllers}
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,reached>>

Ballot(m) ==
    LET v == m.to p == m.body IN
    /\ Allow("ballot",m.from,v) /\ In(m) /\ Live(v)
    /\ p.kind = "election" /\ p.term > durable[v].term
    /\ durable' = [durable EXCEPT ![v].term = p.term, ![v].elected = m.from]
    /\ net' = (net \ {m}) \cup {Message([p EXCEPT !.kind = "ballot"],v,m.from)}
    /\ UNCHANGED <<time,control,host,supervisor,log,cut,reached>>

HearBallot(m) ==
    LET c == m.to p == m.body IN
    /\ Allow("hear",m.from,c) /\ In(m) /\ Live(c)
    /\ p.kind = "ballot" /\ p.term = control[c].campaigning
    /\ control' = [control EXCEPT ![c].ballots = @ \cup {m.from}]
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,durable,host,supervisor,log,cut,reached>>

Install(c) ==
    LET t == control[c].campaigning IN
    /\ Allow("install",c,0) /\ Live(c) /\ t > control[c].lead /\ t = durable[c].term
    /\ Quorum({v \in control[c].ballots: durable[v].term = t /\ durable[v].elected = c})
    /\ control' = [control EXCEPT ![c].lead = t, ![c].anchor = Local(c),
                      ![c].round = EmptyRound, ![c].known = log, ![c].seen = [h \in Hosts |-> 0]]
    /\ reached' = [reached EXCEPT !.elections = @ + 1]
    /\ UNCHANGED <<time,durable,host,supervisor,log,net,cut>>

Supply(c,h,kind) ==
    /\ Allow(kind,c,h) /\ Leader(c)
    /\ kind \in {"feed","view"}
    /\ kind # "view" \/ control[c].known.phase # "old"
    /\ LET p == [Payload EXCEPT !.kind = kind, !.rev = control[c].known.rev,
                               !.owner = control[c].known.owner,
                               !.view = "new"]
       IN /\ Message(p,c,h) \notin net
          /\ net' = net \cup {Message(p,c,h)}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached>>

CatchUp(m) ==
    LET h == m.to p == m.body IN
    /\ Allow("sync",m.from,h) /\ In(m)
    /\ p.kind \in {"feed","view"} /\ ~host[h].hung /\ ~host[h].slept
    /\ host' = CASE p.kind = "view" -> [host EXCEPT ![h].view = p.view]
                  [] p.rev >= host[h].have -> [host EXCEPT ![h].have = p.rev,
                                                          ![h].assigned = p.owner = h]
                  [] OTHER -> host
    /\ net' = net \ {m}
    /\ UNCHANGED <<time,control,durable,supervisor,log,cut,reached>>

Start(h) ==
    /\ Allow("start",h,0)
    /\ supervisor[h].mode = "idle"
    /\ ~host[h].hung /\ ~host[h].slept /\ host[h].assigned
    /\ host[h].clock < host[h].deadline
    /\ Mutation = "skip-revocations" \/ host[h].have >= host[h].need
    /\ supervisor' = [supervisor EXCEPT ![h].mode = "run"]
    /\ UNCHANGED <<time,control,durable,host,log,net,cut,reached>>

HostEvent(h,op) ==
    /\ Allow(op,h,0)
    /\ CASE op = "sleep" -> ~host[h].slept /\ supervisor[h].mode # "stopping"
          [] op = "wake" -> host[h].slept
          [] op = "hang" -> ~host[h].hung
          [] op = "reboot" -> host[h].inc < 2
          [] OTHER -> FALSE
    /\ host' = CASE op = "sleep" -> [host EXCEPT ![h].slept = TRUE]
                  [] op = "wake" -> [host EXCEPT ![h].slept = FALSE]
                  [] op = "hang" -> [host EXCEPT ![h].hung = TRUE]
                  [] OTHER -> [host EXCEPT ![h].inc = @ + 1, ![h].clock = 0,
                        ![h].deadline = 0, ![h].next = 0, ![h].consumed = 0,
                        ![h].slept = FALSE, ![h].hung = FALSE, ![h].promises = {}]
    /\ supervisor' = IF op \in {"sleep","reboot"}
                           THEN [supervisor EXCEPT ![h].mode = "idle"] ELSE supervisor
    /\ UNCHANGED <<time,control,durable,log,net,cut,reached>>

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
    /\ UNCHANGED <<time,host,supervisor,log,net,cut>>

Restart(c) ==
    /\ Allow("restart",c,0) /\ ~Live(c)
    /\ control' = [control EXCEPT ![c].up = TRUE]
    /\ reached' = [reached EXCEPT !.restart = TRUE]
    /\ UNCHANGED <<time,durable,host,supervisor,log,net,cut>>

Network(m,op) ==
    /\ Allow(op,m.from,m.to) /\ m \in net
    /\ op = "drop" \/ (op = "duplicate" /\ m.copy = 0 /\
                             [m EXCEPT !.copy = 1] \notin net)
    /\ net' = IF op = "drop" THEN net \ {m} ELSE net \cup {[m EXCEPT !.copy = 1]}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,cut,reached>>

Flip(a,b) ==
    /\ Allow("flip",a,b) /\ a # b
    /\ cut' = IF <<a,b>> \in cut THEN cut \ {<<a,b>>} ELSE cut \cup {<<a,b>>}
    /\ reached' = [reached EXCEPT !.flips = @ + 1]
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,net>>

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
    /\ UNCHANGED <<time,control,durable,host,log,net,cut,reached,step>>

Rate(n) == IF n \in Controllers THEN 2 ELSE 1
Tick ==
    /\ Allow("tick",0,0) /\ time < Horizon
    /\ \E rates \in IF Drift THEN [Nodes \ Passive -> 1..2]
                     ELSE {[n \in Nodes |-> Rate(n)]}:
        /\ time' = time + 1
        /\ durable' = [c \in Controllers |-> [durable[c] EXCEPT !.clock = @ + rates[c]]]
        /\ host' = [h \in Hosts |-> [host[h] EXCEPT !.clock = @ +
                 IF h \in Passive THEN Rate(h) ELSE rates[h]]]
    /\ UNCHANGED <<control,supervisor,log,net,cut,reached>>

(* The PromiseWindow loss suffix cannot deliver promise packets or use
   the voter-to-host link. Collapse those inert differences before it. *)
Drain ==
    /\ Schedule # <<>> /\ Allow("drain",0,0)
    /\ net' = {m \in net: m.body.kind \notin {"promise","promise-reply"}}
    /\ cut' = cut \ {<<2,First>>}
    /\ UNCHANGED <<time,control,durable,host,supervisor,log,reached>>

Act ==
    \/ Tick \/ Drain
    \/ /\ Schedule # <<>> /\ Allow("skip",0,0) /\ UNCHANGED <<time,control,durable,host,supervisor,log,net,cut,reached>>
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
            [] OTHER -> CatchUp(m))
          \/ Network(m,"duplicate") \/ Network(m,"drop")
    \/ \E c \in Controllers:
          Commit(c) \/ Minority(c) \/ Crash(c) \/ Restart(c) \/ Install(c)
          \/ (\E t \in 2..3: Campaign(c,t))
          \/ (\E h \in Hosts:
              (\E op \in {"renew","loss","joint","final"}: Open(c,op,h))
              \/ (\E kind \in {"heartbeat","maintenance","promise"}:
                              SendRequest(h,c,kind,host[h].view))
              \/ Retry(h,c) \/ Supply(c,h,"feed") \/ Supply(c,h,"view"))
          \/ (\E v \in Controllers: Propose(c,v))
    \/ \E h \in Hosts:
          Start(h) \/ (\E op \in {"sleep","wake","hang","reboot"}: HostEvent(h,op))
    \/ \E a,b \in Nodes: Flip(a,b)

Next ==
    IF \E h \in Hosts: Due(h)
    THEN \E h \in Hosts: Watch(h)
    ELSE /\ step < MaxSteps
         /\ Schedule = <<>> \/ step < Len(Schedule)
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
NoSafeWake == ~(log.rev = 1 /\ Physical = {Other(First)} /\ ~host[First].slept
                  /\ host[First].clock >= host[First].deadline)
=============================================================================
