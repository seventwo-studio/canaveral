--------------------------- MODULE LeaseSchedules --------------------------
EXTENDS Sequences, Integers

EmptySchedule == <<>>
S(op,a,b) == {<<op,a,b>>}
A(op,a,b) == <<S(op,a,b)>>
T == A("tick",0,0)
Skip == S("skip",0,0)
Choose(op,a,b) == <<S(op,a,b) \cup Skip>>
Times2 == T \o T
Times3 == Times2 \o T
Times4 == Times2 \o Times2
Send(h,c,kind) == A(kind,h,c) \o A("receive",h,c)
VoteFor(c,v) == A("propose",c,v) \o A("vote",c,v) \o A("ack",v,c)
OptionalVote(c,v) ==
    A("propose",c,v) \o Choose("vote",c,v) \o Choose("ack",v,c)
CommitAt(c) == A("commit",c,0)
RECURSIVE Votes(_,_), Releases(_,_), Ballots(_,_)
Votes(c,vs) == IF vs = <<>> THEN <<>> ELSE VoteFor(c,Head(vs)) \o Votes(c,Tail(vs))
Releases(c,vs) == IF vs = <<>> THEN <<>> ELSE A("release",c,Head(vs)) \o Releases(c,Tail(vs))
Ballots(c,vs) == IF vs = <<>> THEN <<>> ELSE
    A("ballot",c,Head(vs)) \o A("hear",Head(vs),c) \o Ballots(c,Tail(vs))
Election(c,t,vs) == A("campaign",c,t) \o Ballots(c,vs) \o A("install",c,0)
Round(c,op,h,vs) == A(op,c,h) \o Votes(c,vs) \o CommitAt(c)
Renew(c,h,vs,kind) == Send(h,c,kind) \o Round(c,"renew",h,vs)
InstallGrant(c,h) == A("grant",c,h)
Loss(c,h,vs) == Round(c,"loss",h,vs)
Feed(c,h) == A("feed",c,h) \o A("sync",c,h)
Cut(a,b) == A("flip",a,b)
PromiseFrom(h,v) ==
    A("minority",v,0) \o A("promise",h,v) \o
    A("promise-vote",h,v) \o A("promise-reply",v,h)
CrashRestart(v) == A("crash",v,0) \o A("restart",v,0)

Margins == Times2 \o Loss(1,2,<<1>>)
StopTail == Times3 \o Loss(1,2,<<1>>)

WaitAfterElection ==
    T \o T \o Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3) \o
    Times2 \o Election(2,2,<<2,1>>) \o Loss(2,3,<<2,1>>)

OldTerm ==
    Election(2,2,<<2,1>>) \o Times2 \o
    Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3) \o
    Times2 \o Loss(2,3,<<2,1>>)

PreOpen ==
    Choose("renew",1,2) \o Choose("propose",1,1) \o Choose("vote",1,1) \o Choose("ack",1,1) \o
    T \o Send(2,1,"heartbeat") \o Choose("commit",1,0) \o Choose("grant",1,2) \o
    Times3 \o Loss(1,2,<<1>>)

ReleaseAck ==
    Times2 \o A("loss",1,3) \o Votes(1,<<1,2>>) \o
    A("minority",2,0) \o A("promise",3,2) \o Choose("promise-vote",3,2) \o
    Choose("promise-reply",2,3) \o Times2 \o CommitAt(1)

PromiseTail ==
    Times2 \o PromiseFrom(3,2) \o Times3 \o A("loss",1,3) \o
    VoteFor(1,1) \o OptionalVote(1,2) \o Choose("commit",1,0) \o
    T \o A("vote",1,2) \o A("ack",2,1) \o A("commit",1,0)

Volatile ==
    Times2 \o PromiseFrom(3,2) \o T \o CrashRestart(2) \o T \o
    A("loss",1,3) \o VoteFor(1,1) \o OptionalVote(1,2) \o Choose("commit",1,0)

OnePromise ==
    Times2 \o PromiseFrom(4,3) \o Times2 \o Loss(1,4,<<1,2>>)

JointPrefix == Round(1,"joint",4,<<2,3>>) \o Releases(1,<<2,3>>)
JointLoss ==
    JointPrefix \o A("view",1,4) \o A("sync",1,4) \o
    Times2 \o PromiseFrom(4,2) \o Times2 \o
    A("loss",1,4) \o Votes(1,<<1,3>>) \o Choose("commit",1,0) \o
    Feed(1,5) \o Renew(1,5,<<1,3>>,"heartbeat") \o InstallGrant(1,5) \o A("start",5,0)

Untagged ==
    JointPrefix \o Times2 \o PromiseFrom(4,2) \o
    A("view",1,4) \o A("sync",1,4) \o Times2 \o
    Loss(1,4,<<1,2,3>>)

Expand ==
    Round(1,"joint",4,<<1,2,3>>) \o Releases(1,<<1,2,3>>) \o
    A("view",1,4) \o A("sync",1,4) \o
    Round(1,"final",4,<<1,2,3>>) \o Times4 \o Loss(1,4,<<1,3>>)

Removed ==
    JointPrefix \o Round(1,"final",4,<<2,3>>) \o Releases(1,<<2,3>>) \o
    PromiseFrom(4,1)

Delayed ==
    Times2 \o Renew(1,2,<<1>>,"heartbeat") \o Times4 \o Loss(1,2,<<1>>) \o
    InstallGrant(1,2) \o Choose("start",2,0)

OldIncarnation ==
    Times2 \o Renew(1,2,<<1>>,"heartbeat") \o Times4 \o Loss(1,2,<<1>>) \o
    A("reboot",2,0) \o InstallGrant(1,2) \o Choose("start",2,0)

Readmission ==
    Times4 \o Loss(1,2,<<1>>) \o Renew(1,2,<<1>>,"heartbeat") \o
    InstallGrant(1,2) \o Choose("start",2,0) \o Feed(1,2)

MaintenanceHold ==
    T \o Renew(1,3,<<1,2>>,"maintenance") \o InstallGrant(1,3) \o
    T \o Election(2,2,<<2,1>>) \o Times4 \o Loss(2,3,<<2,1>>)

MaintenanceCrash ==
    Send(2,1,"maintenance") \o A("renew",1,2) \o CrashRestart(1) \o
    Election(1,2,<<1>>) \o Renew(1,2,<<1>>,"maintenance") \o
    CrashRestart(1) \o InstallGrant(1,2)

Planned ==
    T \o Renew(1,2,<<1>>,"maintenance") \o InstallGrant(1,2) \o A("planned",2,1) \o
    Times4 \o Times2

Stagger ==
    PromiseFrom(4,2) \o T \o A("minority",3,0) \o A("retry",4,3) \o
    A("promise-vote",4,3) \o A("promise-reply",3,4) \o T \o
    A("loss",1,4) \o VoteFor(1,1) \o Times2 \o VoteFor(1,2) \o CommitAt(1)

Expired ==
    A("loss",1,2) \o A("propose",1,1) \o A("vote",1,1) \o
    Times3 \o A("ack",1,1) \o Choose("commit",1,0)

Replay ==
    Renew(1,2,<<1>>,"heartbeat") \o A("duplicate",1,2) \o InstallGrant(1,2) \o
    T \o A("reboot",2,0) \o Times3 \o InstallGrant(1,2) \o
    Renew(1,2,<<1>>,"heartbeat") \o A("duplicate",1,2) \o InstallGrant(1,2) \o
    InstallGrant(1,2)

Repeat ==
    Cut(2,3) \o A("heartbeat",3,2) \o A("receive",3,2) \o Cut(2,3) \o
    Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3) \o
    T \o Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3) \o
    Cut(2,3) \o CrashRestart(2) \o Election(2,2,<<2,1>>) \o Cut(2,3) \o
    Election(1,3,<<1,2>>) \o Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3)

RepeatedCarry ==
    Times2 \o PromiseFrom(3,2) \o Times2 \o
    A("promise",3,2) \o A("promise-vote",3,2) \o A("promise-reply",2,3) \o
    CrashRestart(2) \o Election(2,2,<<2,1>>) \o Times4

Reordered ==
    Renew(1,2,<<1>>,"heartbeat") \o A("duplicate",1,2) \o InstallGrant(1,2) \o T \o
    Renew(1,2,<<1>>,"heartbeat") \o InstallGrant(1,2) \o InstallGrant(1,2)

Placement ==
    Times4 \o Loss(1,2,<<1>>) \o Feed(1,3) \o
    Renew(1,3,<<1>>,"heartbeat") \o InstallGrant(1,3) \o A("start",3,0) \o
    Times4 \o Loss(1,3,<<1>>) \o Feed(1,2) \o
    Renew(1,2,<<1>>,"heartbeat") \o InstallGrant(1,2) \o A("start",2,0)

SleepLoss ==
    T \o A("sleep",2,0) \o Times3 \o Loss(1,2,<<1>>) \o Feed(1,3) \o
    Renew(1,3,<<1>>,"heartbeat") \o InstallGrant(1,3) \o A("start",3,0) \o
    A("wake",2,0) \o Choose("start",2,0)

Skew ==
    Renew(1,2,<<1>>,"heartbeat") \o InstallGrant(1,2) \o
    A("hang",2,0) \o Times4 \o
    A("loss",1,2) \o Votes(1,<<1>>) \o Choose("commit",1,0) \o T
(* Each of these windows permits every interleaving of its alphabet. The
   protocol remains responsible for enablement. The finite window limits
   steps, and Horizon limits elapsed ticks independently. *)
Window(n,ops) == [i \in 1..n |-> ops]
LocalWire == S("propose",1,1) \cup S("vote",1,1) \cup S("ack",1,1)
CoreOps ==
    S("tick",0,0) \cup S("heartbeat",2,1) \cup S("receive",2,1) \cup
    S("renew",1,2) \cup LocalWire \cup S("commit",1,0) \cup S("grant",1,2) \cup
    S("loss",1,2) \cup S("sleep",2,0) \cup S("wake",2,0) \cup S("start",2,0)
Core == Window(12,CoreOps)
(* With one host, a loss round cannot change ownership. Leaving an
   operation unscheduled represents the stalls those rounds could cause. *)
CoreTimingOps == (CoreOps \ S("loss",1,2)) \cup S("hang",2,0)
CoreWide12 == Window(12,CoreTimingOps)
PromiseWire ==
    S("minority",2,0) \cup S("promise",3,2) \cup S("promise-vote",3,2) \cup
    S("promise-reply",2,3) \cup S("flip",2,3) \cup S("duplicate",2,3) \cup S("drop",2,3)
PromiseWindow ==
    Times2 \o Window(7,PromiseWire \cup S("tick",0,0) \cup S("crash",2,0) \cup S("restart",2,0)) \o
    A("drain",0,0) \o A("loss",1,3) \o VoteFor(1,1) \o OptionalVote(1,2) \o Choose("commit",1,0)
ExpiryGuard ==
    Renew(1,3,<<1,2>>,"maintenance") \o InstallGrant(1,3) \o
    A("loss",1,3) \o Votes(1,<<1,2>>) \o Times4 \o T \o
    PromiseFrom(3,2) \o Times2 \o Choose("commit",1,0)

OldBlockingSet ==
    Times2 \o PromiseFrom(4,1) \o A("minority",2,0) \o A("retry",4,2) \o
    Choose("promise-vote",4,2) \o Choose("promise-reply",2,4) \o
    Times2 \o Loss(1,4,<<2,3>>)

SealGuard ==
    JointPrefix \o Round(1,"final",4,<<2,3>>) \o Releases(1,<<2,3>>) \o OldBlockingSet

DirectGuard ==
    Round(1,"direct",4,<<1,2>>) \o Releases(1,<<1,2>>) \o OldBlockingSet

VoteUnderPromise ==
    Times2 \o PromiseFrom(3,2) \o Times2 \o
    A("loss",1,3) \o VoteFor(1,1) \o OptionalVote(1,2) \o Choose("commit",1,0)

ReleaseKey ==
    Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3) \o Times2 \o
    A("loss",1,3) \o Votes(1,<<1,2>>) \o A("release",1,2) \o
    A("minority",2,0) \o A("promise",3,2) \o Choose("promise-vote",3,2) \o
    Choose("promise-reply",2,3) \o Times2 \o Choose("commit",1,0)

MinorityLoss ==
    Times2 \o PromiseFrom(3,2) \o Times2 \o
    A("loss",1,3) \o VoteFor(1,1) \o Choose("commit",1,0)

NoAssignment ==
    Renew(1,3,<<1>>,"heartbeat") \o InstallGrant(1,3) \o Choose("start",3,0)

ReleaseBoundary ==
    Times3 \o A("loss",1,2) \o Votes(1,<<1>>) \o Choose("commit",1,0) \o
    T \o Choose("commit",1,0)
DeposedCommit ==
    Times4 \o A("loss",1,4) \o Votes(1,<<1,2>>) \o
    Election(2,2,<<2,3>>) \o Renew(2,4,<<2,3>>,"heartbeat") \o InstallGrant(2,4) \o
    A("start",4,0) \o Choose("commit",1,0)

OldPromiseInc ==
    T \o A("minority",2,0) \o A("promise",3,2) \o T \o A("reboot",3,0) \o
    Renew(1,3,<<1,2>>,"heartbeat") \o InstallGrant(1,3) \o A("start",3,0) \o
    Releases(1,<<1,2>>) \o A("promise-vote",3,2) \o A("promise-reply",2,3) \o
    Times4 \o Loss(1,3,<<1,2>>)

OldPromiseExpiry ==
    Times2 \o PromiseFrom(3,2) \o Times4 \o Loss(1,3,<<1,2>>)

PowerFence(c) == A("crash",c,0) \o A("fence-off",c,0)
ReturnFeed(c,h) == A("offer-join",c,h) \o A("join",c,h) \o
                  Feed(c,h) \o A("cleanup",h,0)
RecoveryTwo ==
    Send(3,1,"heartbeat") \o A("send-command",1,3) \o
    T \o PromiseFrom(3,1) \o PowerFence(2) \o A("approve",1,0) \o
    Times2 \o Choose("recover",1,0) \o Times4 \o T \o A("recover",1,0) \o
    A("restart",2,0) \o Send(3,1,"heartbeat") \o
    ReturnFeed(1,3) \o A("command",1,3) \o
    ReturnFeed(1,4) \o Renew(1,4,<<1>>,"heartbeat") \o InstallGrant(1,4) \o
    A("send-command",1,4) \o A("command",1,4) \o A("start",4,0)

RecoveryCommandReuse ==
    T \o PowerFence(2) \o A("approve",1,0) \o Times4 \o Times3 \o A("recover",1,0) \o
    ReturnFeed(1,4) \o Renew(1,4,<<1>>,"heartbeat") \o InstallGrant(1,4) \o
    A("send-command",1,4) \o A("duplicate",1,4) \o A("command",1,4) \o
    A("start",4,0) \o A("reboot",4,0) \o A("command",1,4)

RecoveryHighest ==
    Renew(1,5,<<1,2,3>>,"maintenance") \o InstallGrant(1,5) \o
    A("campaign",4,2) \o PowerFence(1) \o PowerFence(3) \o A("approve",4,0) \o
    A("surrender",4,2) \o A("hear-surrender",2,4) \o CrashRestart(2) \o
    Choose("ballot",4,2) \o
    Times4 \o Times3 \o A("recover",4,0)

RecoveryCompete ==
    PowerFence(3) \o PowerFence(4) \o A("approve",1,0) \o A("approve",2,0) \o
    Choose("surrender",1,2) \o Choose("hear-surrender",2,1) \o
    Choose("surrender",2,1) \o Choose("hear-surrender",1,2) \o
    Times4 \o Times3 \o Choose("recover",1,0) \o Choose("recover",2,0)

HangReturn ==
    A("hang",2,0) \o Times4 \o A("recover-daemon",2,0) \o
    Renew(1,2,<<1>>,"heartbeat") \o InstallGrant(1,2) \o A("start",2,0)
FreeSeed ==
    Renew(1,4,<<1,2>>,"heartbeat") \o InstallGrant(1,4) \o Releases(1,<<1,2>>) \o
    Times4 \o Renew(1,5,<<1,3>>,"heartbeat") \o InstallGrant(1,5) \o Releases(1,<<1,3>>) \o
    A("loss",1,4) \o Votes(1,<<1,3>>) \o
    A("campaign",2,2) \o A("ballot",2,2) \o A("hear",2,2)

FreePlacement == FreeSeed \o CommitAt(1) \o Feed(1,5)
AckId ==
    Send(2,1,"heartbeat") \o A("renew",1,2) \o A("propose",1,1) \o A("vote",1,1) \o
    A("duplicate",1,1) \o A("ack",1,1) \o CommitAt(1) \o Send(2,1,"heartbeat") \o
    A("renew",1,2) \o Choose("ack",1,1)

AckEpoch ==
    Send(3,1,"heartbeat") \o A("renew",1,3) \o A("propose",1,1) \o A("vote",1,1) \o
    A("duplicate",1,1) \o A("ack",1,1) \o VoteFor(1,2) \o CommitAt(1) \o
    PowerFence(2) \o A("approve",1,0) \o Times4 \o Times3 \o A("recover",1,0) \o
    ReturnFeed(1,4) \o Send(4,1,"heartbeat") \o A("renew",1,4) \o Choose("ack",1,1)
=============================================================================
