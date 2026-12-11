------------------------------ MODULE FreshContact ---------------------------
EXTENDS Naturals, LeaseClock
CONSTANT Mutation
VARIABLE s
vars == <<s>>
Ages == 12
RefreshAt == 6
Hold == 8
Ids == {1,2}
Both == {1,2}

(* One fixed two-voter group, with the follower obtaining contact proof.
   Direction 1 goes from follower to leader, direction 2 the reverse.
   A certificate proves a prefix through which there is no queued loss. *)
Phases == {"idle","request","probe","ack","certificate"}
Idle ==
    [links |-> Both, stable |-> FALSE, waited |-> FALSE, changed |-> FALSE,
         phase |-> "idle", roundProof |-> FALSE, left |-> 0, fresh |-> 0, justified |-> 0,
         cached |-> FALSE, expired |-> FALSE,
         hold |-> Hold, pending |-> 1, deferred |-> FALSE,
         stored |-> 0, match |-> 0, committed |-> FALSE]
Init == s = Idle

(* Cut the graph at stabilization. All possible pre-stability receive
   phases and remaining lifetimes are represented. If the suffix is
   already stored, only fair acknowledgement and commit remain. *)
StableInit ==
    \E phase \in Phases, left,fresh \in 0..Ages, hold \in 0..Hold, id \in Ids:
       s = [Idle EXCEPT !.stable = TRUE, !.phase = phase, !.left = left,
             !.fresh = fresh, !.justified = fresh, !.hold = hold, !.pending = id,
             !.roundProof = phase = "certificate", !.cached = TRUE,
             !.expired = TRUE, !.deferred = TRUE]

FreshBound == s.fresh <= s.justified
ExactMatch ==
    (s.stored = 0 \/ s.stored = s.pending) /\
    (s.match = 0 \/ (s.match = s.stored /\ s.match = s.pending))

Begin ==
    /\ s.stored = 0 /\ s.fresh <= RefreshAt
    /\ (s.phase = "idle" \/ s.left = 0)
    /\ s' = [s EXCEPT !.phase = "request", !.left = Ages,
                      !.waited = FALSE, !.roundProof = FALSE]

(* A follower request arrives before the leader opens the prefix round.
   The follower's prefix receipt and the leader's own match constitute
   the two votes. The queued lease-sensitive suffix stays separate. *)
Hop ==
    /\ s.left > 0 /\ s.phase # "idle"
    /\ (Mutation # "serialize-probe" \/ ~s.deferred \/ s.hold = 0)
    /\ (IF s.phase \in {"request","ack"} THEN 1 ELSE 2) \in s.links
    /\ LET delivered == s.phase = "certificate"
       IN s' = [s EXCEPT !.phase =
                    CASE @ = "request" -> "probe"
                      [] @ = "probe" -> "ack"
                      [] @ = "ack" -> "certificate"
                      [] OTHER -> "idle",
                !.waited = FALSE,
                !.roundProof = @ \/ s.phase = "ack",
                !.fresh = IF delivered THEN
                    IF Mutation = "receipt-clock" THEN Ages ELSE s.left
                    ELSE @,
                !.justified = IF delivered THEN IF s.roundProof THEN s.left ELSE 0 ELSE @,
                !.cached = @ \/ delivered,
                !.match = IF delivered /\ Mutation = "probe-acks-loss"
                                   THEN s.pending ELSE @]
ReuseEarlierRound ==
    /\ Mutation = "reuse-round" /\ s.cached /\ s.phase = "request"
    /\ s' = [s EXCEPT !.phase = "certificate"]
Work == Begin \/ Hop \/ ReuseEarlierRound

(* The cached message represents an authenticated proof outside the
   current nonce, term, or original expiry. It cannot grant contact. *)
ReceiveStale ==
    /\ s.cached /\ (s.changed \/ s.expired)
    /\ s' = [s EXCEPT !.fresh = IF Mutation = "replay-contact" THEN Ages ELSE @]

Tick ==
    /\ ~(s.stable /\ s.waited /\ ENABLED Work)
    /\ s' = [s EXCEPT !.left = Remaining(@,1), !.fresh = Remaining(@,1),
          !.justified = Remaining(@,1), !.hold = Remaining(@,1),
          !.waited = TRUE, !.expired = @ \/ (s.cached /\ s.fresh = 1)]
Route ==
    /\ ~s.stable
    /\ \E direction \in Both:
         s' = [s EXCEPT !.links = IF direction \in @ THEN @ \ {direction} ELSE @ \cup {direction}]
ChangeAuthority ==
    /\ ~s.stable
    /\ s' = [s EXCEPT !.changed = TRUE, !.phase = "idle", !.left = 0,
          !.fresh = 0, !.justified = 0]
Stabilize ==
    /\ ~s.stable
    /\ s' = [s EXCEPT !.stable = TRUE, !.links = Both, !.waited = FALSE]

Reserve ==
    /\ s.stored = 0 /\ (s.fresh = 0 \/ Mutation = "ignore-fresh")
    /\ s' = [s EXCEPT !.hold = Hold]
ReplacePending ==
    /\ ~s.stable /\ s.stored = 0 /\ s.deferred /\ s.pending = 1
    /\ s' = [s EXCEPT !.pending = 2]
Retry(id) ==
    /\ s.stored = 0
    /\ (id = s.pending \/ (Mutation = "stale-retry" /\ id = 1 /\ s.deferred))
    /\ s' = [s EXCEPT !.deferred = @ \/ s.hold > 0,
                      !.stored = IF s.hold = 0 THEN id ELSE @]
RetryCurrent == Retry(s.pending)
AcknowledgeStore ==
    /\ s.stored # 0 /\ 1 \in s.links
    /\ s' = [s EXCEPT !.match = s.stored]
Commit ==
    /\ s.match = s.pending /\ ~s.committed
    /\ s' = [s EXCEPT !.committed = TRUE]

Next == Tick \/ Work \/ ReceiveStale \/ Route \/ ChangeAuthority \/
        Stabilize \/ Reserve \/ ReplacePending \/
        (\E id \in Ids: Retry(id)) \/ AcknowledgeStore \/ Commit
Safety == Init /\ [][Next]_vars
Liveness == StableInit /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(Work) /\ WF_vars(RetryCurrent)
                   /\ WF_vars(AcknowledgeStore) /\ WF_vars(Commit)
Progress == s.stable ~> s.committed

NoPrefixWhileDeferred ==
    ~(s.deferred /\ s.hold > 0 /\ s.stored = 0 /\ s.phase = "idle" /\ s.fresh > 0)
NoContactExpires ==
    ~(s.expired /\ s.links # Both /\ s.fresh = 0)
NoHealedRetry ==
    ~(s.stable /\ s.deferred /\ s.committed)
=============================================================================
