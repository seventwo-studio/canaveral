----------------------------- MODULE Authority -----------------------------
EXTENDS Integers, FiniteSets

CONSTANTS Members, Reconfigure, Horizon, Mutation
VARIABLE s

New == Members \ {1}
Voters == Members
Quorum(votes, members) == 2 * Cardinality(votes \cap members) > Cardinality(members)
Blocks(votes, members) == 2 * Cardinality(votes \cap members) >= Cardinality(members)
CanCommit(votes) ==
    /\ IF s.phase = "new" THEN Quorum(votes, New) ELSE Quorum(votes, Members)
    /\ s.phase = "joint" => Quorum(votes, New)

(* One challenge at tick zero. The usable window ends at 2; 3 includes
   the watchdog's forced-stop tail. Per-voter locks cover that entire
   window, even while responses are in flight. *)
Usable == 2
Tail == 3
Supporting == s.held
Certified == s.t < Tail /\ Blocks(Supporting, Members)

Init ==
    s = [t |-> 0, phase |-> "old", term |-> 0, round |-> "idle",
         ack |-> {}, delivered |-> {}, roundEnd |-> 0, oldVotes |-> {}, promised |-> {}, held |-> {},
         retired |-> {}, leaderHasPing |-> FALSE, oldHasPing |-> FALSE,
         decided |-> FALSE, overlap |-> FALSE,
         staleDecided |-> FALSE, ackAt |-> -1, staggered |-> FALSE, path |-> "both",
         flapped |-> FALSE, early |-> FALSE, later |-> FALSE,
         removedReply |-> FALSE]

Tick == /\ s.t < Horizon
        /\ s' = [s EXCEPT !.t = @ + 1]

(* Each send or delivery requires only its own directed path. Delay,
   drops and one-way reachability are represented by scheduling them
   independently. Once captured, a packet may be delivered in any order. *)
Heartbeat ==
    /\ ~s.leaderHasPing
    /\ s' = [s EXCEPT !.leaderHasPing = TRUE]

DeposedHeartbeat ==
    /\ s.term = 1
    /\ ~s.oldHasPing
    /\ s' = [s EXCEPT !.oldHasPing = TRUE]

Elect ==
    /\ s.term = 0
    /\ s' = [s EXCEPT !.term = 1, !.round = "idle", !.ack = {},
                      !.oldVotes = s.delivered, !.delivered = {}, !.leaderHasPing = FALSE]

Open ==
    /\ s.round = "idle"
    /\ s.leaderHasPing
    /\ s' = [s EXCEPT !.round = "open", !.roundEnd = s.t + 4, !.ackAt = -1]

OpenRound == s.round = "open" /\ s.t < s.roundEnd

Ack(v) ==
    /\ OpenRound
    /\ v \notin s.ack
    /\ s.t >= Tail \/ v \notin s.promised
    /\ s' = [s EXCEPT !.ack = @ \cup {v}]

DeliverAck(v) ==
    /\ OpenRound
    /\ s.path = "both"
    /\ v \in s.ack \ s.delivered
    /\ s' = [s EXCEPT !.delivered = @ \cup {v},
                      !.ackAt = s.t,
                      !.staggered = @ \/ (s.ackAt >= 0 /\ s.ackAt < s.t
                                          /\ s.promised # {})]

(* A responder has no quorum in its observed view at issue time. With
   more than one voter, a directed split can always produce that local
   observation; one voter alone is a majority of its own view. *)
Promise(v) ==
    /\ Cardinality(Members) > 1
    /\ s.t < Usable
    /\ v \notin s.promised \cup s.retired
    /\ Mutation = "release-ack" \/ ~OpenRound \/ v \notin s.ack
    /\ s' = [s EXCEPT !.promised = @ \cup {v},
                      !.early = @ \/ s.t = 0, !.later = @ \/ s.t > 0,
                      !.removedReply = @ \/ (s.phase = "new" /\ v = 1)]

DeliverPromise(v) ==
    /\ s.t < Usable
    /\ v \in s.promised \ s.held
    /\ s' = [s EXCEPT !.held = @ \cup {v}]

(* Commit is the authority boundary. An already committed reply may be
   delayed, but an open round from a superseded term cannot commit. *)
Commit ==
    /\ OpenRound
    /\ CanCommit(s.delivered)
    /\ s' = [s EXCEPT !.round = "used", !.decided = TRUE,
                       !.overlap = @ \/ Certified]

TryOldCommit ==
    /\ s.term = 1 /\ s.oldHasPing /\ CanCommit(s.oldVotes)
    /\ ~s.staleDecided
    /\ s' = IF Mutation = "deposed"
             THEN [s EXCEPT !.staleDecided = TRUE] ELSE s

Configure ==
    /\ Reconfigure
    /\ s.phase # "new"
    /\ OpenRound
    /\ Quorum(s.delivered, Members)
    /\ Quorum(s.delivered, New)
    /\ s' = [s EXCEPT !.phase = IF @ = "old" THEN "joint" ELSE "new",
                      !.retired = IF s.phase = "joint" /\ Mutation # "unsealed"
                                   THEN s.delivered ELSE @,
                      !.round = "idle", !.ack = {}, !.delivered = {},
                      !.leaderHasPing = FALSE,
                      !.overlap = @ \/ Certified]

(* During the outbound-only interval new acknowledgements can be sent,
   but the leader receives none. Healing also permits older ones through. *)
OneWay ==
    /\ s.path = "both" /\ ~s.flapped
    /\ s' = [s EXCEPT !.path = "outbound"]

Heal ==
    /\ s.path = "outbound" /\ s.ack \ s.delivered # {}
    /\ s' = [s EXCEPT !.path = "both", !.flapped = TRUE]

Next ==
    \/ Tick \/ Heartbeat \/ DeposedHeartbeat \/ Elect \/ Open \/ Commit
    \/ Configure \/ TryOldCommit \/ OneWay \/ Heal
    \/ \E v \in Voters:
          Ack(v) \/ DeliverAck(v) \/ Promise(v) \/ DeliverPromise(v)

Spec == Init /\ [][Next]_s

QuorumExclusion == ~s.overlap
TermFence == ~s.staleDecided
RetiredView == s.phase = "new" => ~Certified

NoStagger == ~(s.staggered /\ s.early /\ s.later /\ s.round = "used" /\ s.ackAt >= Tail)
NoJoint == ~(s.phase = "joint" /\ Quorum(s.delivered, Members)
             /\ ~Quorum(s.delivered, New))
NoRemovedPromise == ~(s.phase = "new" /\ s.removedReply /\ 1 \in s.held /\ s.t < Usable)
NoDeposedHeartbeat == ~(s.oldHasPing /\ CanCommit(s.oldVotes))
NoTwoNodePromise == ~Certified
NoFlap == ~(s.flapped /\ s.decided)
=============================================================================
