--------------------------- MODULE RaftScenarios ---------------------------
EXTENDS Sequences
A(op,a,b) == <<{<<op,a,b>>}>>
O(op,a,b) == <<{<<op,a,b>>,<<"skip",0,0>>}>>
T == A("tick",0,0)
Ticks2 == T \o T
Ticks3 == Ticks2 \o T
PromiseFor(c,h) == A("challenge",c,h) \o A("promise",c,h) \o A("use",c,h)
PromiseFrom(c) == PromiseFor(c,3)
VoteFor(c,v) == A("campaign",c,0) \o A("ballot",c,v) \o A("hear",v,c) \o A("install",c,0)
Replicate(c,v) == A("propose",c,v) \o A("store",c,v) \o A("ack",v,c)
InheritedMinority ==
    T \o PromiseFrom(2) \o Ticks2 \o A("loss",1,0) \o T \o
    A("challenge",1,3) \o O("promise",1,3) \o O("use",1,3) \o
    VoteFor(1,2) \o Ticks2 \o A("barrier",1,0) \o
    Replicate(1,2) \o A("commit",1,0) \o A("apply",1,0) \o A("apply",1,0) \o A("start",0,0)

EarlyMajority ==
    A("loss",1,0) \o A("propose",1,2) \o A("store",1,2) \o T \o PromiseFrom(2) \o
    VoteFor(2,1) \o A("barrier",2,0) \o Replicate(2,1) \o
    A("commit",2,0) \o A("apply",2,0) \o A("apply",2,0) \o A("start",0,0)
RebootedMinority ==
    T \o PromiseFrom(2) \o Ticks2 \o A("loss",1,0) \o T \o
    A("crash",1,0) \o A("restart",1,0) \o
    A("challenge",1,3) \o O("promise",1,3) \o O("use",1,3) \o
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

(* The leader's acknowledgements arrive, then it loses both directions to
   the other voter before it commits and applies. FreshMajority then
   withholds the grant; stale-sign sends it. *)
StaleGrant ==
    T \o A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    Replicate(1,2) \o A("flip",1,2) \o A("flip",2,1) \o Ticks2 \o
    A("commit",1,0) \o A("apply",1,0) \o A("grant",1,0)

(* The successor inherits a stored grant under its barrier. Applying it
   records the cutoff but sends nothing, because the entry is not in the
   successor's term; sign-inherited sends it. The later loss waits from
   that cutoff and replaces the host. *)
InheritedGrant ==
    T \o A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    A("propose",1,2) \o A("store",1,2) \o VoteFor(2,1) \o A("barrier",2,0) \o
    Replicate(2,1) \o A("commit",2,0) \o A("apply",2,0) \o A("apply",2,0) \o
    Ticks3 \o A("loss",2,0) \o Replicate(2,1) \o
    A("commit",2,0) \o A("apply",2,0) \o A("start",0,0)

(* Zero-tick variant of StaleGrant with three voters. The leader is cut
   off from both other voters in the same clock reading as the
   acknowledgement, so FreshMajority passes and the isolated leader signs.
   The host uses that grant; the other two voters elect a successor, which
   inherits the grant, waits from its cutoff and replaces the host. *)
SameTickGrant ==
    T \o A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    Replicate(1,2) \o A("flip",1,2) \o A("flip",2,1) \o A("flip",1,3) \o
    A("flip",3,1) \o A("commit",1,0) \o A("apply",1,0) \o A("grant",1,0) \o
    VoteFor(2,3) \o A("barrier",2,0) \o Replicate(2,3) \o A("commit",2,0) \o
    A("apply",2,0) \o A("apply",2,0) \o Ticks3 \o A("loss",2,0) \o
    Replicate(2,3) \o A("commit",2,0) \o A("apply",2,0) \o A("start",0,0)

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

TargetPin ==
    T \o PromiseFor(2,3) \o PromiseFor(1,4) \o Ticks2 \o A("loss",1,0) \o T \o
    A("challenge",1,3) \o O("promise",1,3) \o O("use",1,3) \o
    A("challenge",1,4) \o O("promise",1,4) \o O("use",1,4) \o Ticks2

ThreeBlocking ==
    T \o PromiseFor(3,4) \o Ticks2 \o A("loss",1,0) \o Replicate(1,2) \o
    A("commit",1,0) \o A("apply",1,0) \o A("start",0,0)

MajoritySilence ==
    T \o Replicate(1,2) \o A("majority",1,2) \o A("hear-majority",1,2) \o
    A("challenge",2,3) \o O("promise",2,3) \o O("use",2,3)

FreshRoundTrip ==
    A("probe",1,2) \o A("store",1,2) \o A("ack",2,1) \o
    A("majority",1,2) \o A("hear-majority",1,2)

MajorityDrain ==
    T \o PromiseFor(2,3) \o Ticks2 \o A("loss",1,0) \o
    A("propose",1,2) \o O("store",1,2) \o FreshRoundTrip \o T \o
    A("challenge",2,3) \o O("promise",2,3) \o O("use",2,3) \o
    FreshRoundTrip \o T \o FreshRoundTrip \o T \o A("propose",1,2) \o
    O("store",1,2) \o O("ack",2,1) \o O("commit",1,0) \o O("apply",1,0)

OverwrittenMinority ==
    Ticks3 \o A("loss",1,0) \o VoteFor(2,3) \o A("barrier",2,0) \o
    Replicate(2,3) \o A("commit",2,0)

HigherTermOnly ==
    A("barrier",1,0) \o A("campaign",2,0) \o A("higher-term",2,1)

JointAbort ==
    Ticks3 \o A("loss",1,0) \o VoteFor(2,3) \o A("joint",2,0) \o
    Replicate(2,3) \o A("commit",2,0) \o A("apply",2,0) \o
    Replicate(2,1) \o A("apply",1,0)

JointBlocking ==
    A("joint",1,0) \o Replicate(1,2) \o Replicate(1,3) \o A("commit",1,0) \o
    A("apply",1,0) \o Replicate(1,3) \o A("apply",3,0) \o
    A("view",1,4) \o A("hear-view",1,4) \o T \o PromiseFor(3,4) \o
    Ticks2 \o A("loss",1,0) \o Replicate(1,2) \o O("commit",1,0) \o
    O("apply",1,0) \o O("start",0,0)

RetryLaterIndex ==
    A("barrier",1,0) \o Replicate(1,2) \o A("commit",1,0) \o
    A("apply",1,0) \o Replicate(1,2) \o A("apply",2,0) \o Replicate(1,3) \o
    VoteFor(2,1) \o T \o PromiseFor(1,4) \o PromiseFor(3,4) \o Ticks2 \o
    A("loss",2,0) \o VoteFor(1,3) \o A("barrier",1,0) \o Replicate(1,3) \o
    A("commit",1,0) \o A("apply",1,0) \o
    A("heartbeat",1,0) \o A("request",1,0) \o A("grant-entry",1,0) \o
    Replicate(1,3) \o A("commit",1,0) \o A("apply",1,0) \o A("grant",1,0) \o
    Ticks3 \o A("loss",1,0) \o Replicate(1,3) \o
    A("commit",1,0) \o A("apply",1,0) \o A("start",0,0)

UnsealedFinal ==
    T \o PromiseFor(2,5) \o PromiseFor(3,5) \o Ticks2 \o A("loss",1,0) \o
    VoteFor(3,2) \o A("joint",3,0) \o Replicate(3,2) \o Replicate(3,4) \o
    A("commit",3,0) \o A("apply",3,0) \o Replicate(3,1) \o A("apply",1,0) \o
    A("final-refused",3,5) \o T \o PromiseFor(1,5) \o PromiseFor(2,5) \o
    Ticks2 \o A("loss",3,0) \o Replicate(3,4) \o O("commit",3,0)

JointLeaderLoss ==
    A("joint",1,0) \o Replicate(1,2) \o Replicate(1,3) \o A("commit",1,0) \o
    A("apply",1,0) \o Replicate(1,2) \o A("apply",2,0) \o
    VoteFor(2,3) \o Ticks3 \o A("loss",2,0) \o Replicate(2,3) \o
    A("commit",2,0) \o A("apply",2,0) \o A("start",0,0)
=============================================================================
