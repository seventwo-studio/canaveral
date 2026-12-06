--------------------------- MODULE RaftScenarios ---------------------------
EXTENDS Sequences
A(op,a,b) == <<{<<op,a,b>>}>>
O(op,a,b) == <<{<<op,a,b>>,<<"skip",0,0>>}>>
T == A("tick",0,0)
Ticks2 == T \o T
Ticks3 == Ticks2 \o T
PromiseFrom(c) == A("challenge",c,0) \o A("promise",c,0) \o A("use",c,0)
VoteFor(c,v) == A("campaign",c,0) \o A("ballot",c,v) \o A("hear",v,c) \o A("install",c,0)
Replicate(c,v) == A("propose",c,v) \o A("store",c,v) \o A("ack",v,c)
InheritedMinority ==
    T \o PromiseFrom(2) \o Ticks2 \o A("loss",1,0) \o T \o
    A("challenge",1,0) \o O("promise",1,0) \o O("use",1,0) \o
    VoteFor(1,2) \o Ticks2 \o A("barrier",1,0) \o
    Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0) \o A("apply",1,0) \o A("start",0,0)

EarlyMajority ==
    A("loss",1,0) \o A("propose",1,2) \o A("store",1,2) \o T \o PromiseFrom(2) \o
    VoteFor(2,1) \o A("barrier",2,0) \o Replicate(2,1) \o
    A("commit",2,0) \o A("apply",2,0) \o A("apply",2,0) \o A("start",0,0)
RebootedMinority ==
    T \o PromiseFrom(2) \o Ticks2 \o A("loss",1,0) \o T \o
    A("crash",1,0) \o A("restart",1,0) \o
    A("challenge",1,0) \o O("promise",1,0) \o O("use",1,0) \o
    VoteFor(1,2) \o Ticks2 \o A("barrier",1,0) \o
    Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0) \o A("apply",1,0)

LeaderStorage ==
    T \o PromiseFrom(1) \o Ticks2 \o O("loss",1,0) \o O("propose",1,2) \o
    O("store",1,2) \o O("ack",2,1) \o O("commit",1,0) \o O("apply",1,0)

FollowerStorage ==
    T \o PromiseFrom(2) \o Ticks2 \o A("loss",1,0) \o A("propose",1,2) \o
    O("store",1,2) \o O("ack",2,1) \o O("commit",1,0) \o O("apply",1,0)

MinorityCommit ==
    T \o PromiseFrom(2) \o Ticks2 \o A("loss",1,0) \o
    O("commit",1,0) \o O("apply",1,0)
GrantRace ==
    T \o A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0) \o A("grant",1,0) \o
    Ticks2 \o O("loss",1,0) \o O("propose",1,2) \o O("store",1,2) \o
    O("ack",2,1) \o O("commit",1,0) \o O("apply",1,0) \o
    T \o A("loss",1,0) \o Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0)

InheritedGrant ==
    T \o A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    A("propose",1,2) \o A("store",1,2) \o VoteFor(2,1) \o A("barrier",2,0) \o
    Replicate(2,1) \o A("commit",2,0) \o A("apply",2,0) \o A("apply",2,0) \o
    A("grant",2,0) \o Ticks3 \o A("loss",2,0) \o Replicate(2,1) \o
    A("commit",2,0) \o A("apply",2,0) \o A("start",0,0)

DeposedHeartbeat ==
    A("flip",2,1) \o VoteFor(2,3) \o Ticks2 \o
    A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o T \o
    A("loss",2,0) \o Replicate(2,3) \o A("commit",2,0) \o A("apply",2,0) \o
    A("start",0,0) \o A("propose",1,3) \o O("store",1,3) \o O("ack",3,1) \o
    O("commit",1,0) \o O("apply",1,0) \o O("grant",1,0)

DelayedGrant ==
    T \o A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0) \o Ticks3 \o
    A("loss",1,0) \o Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0) \o
    A("start",0,0) \o A("grant",1,0)
=============================================================================
