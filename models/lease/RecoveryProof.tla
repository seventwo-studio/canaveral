--------------------------- MODULE RecoveryProof ---------------------------
EXTENDS Integers, FiniteSets
CONSTANTS Voters, Hosts, Lost, Mutation
VARIABLES s, checking

Survivors == Voters \ Lost
Original == CHOOSE h \in Hosts: \A other \in Hosts: h <= other
No == 0
Physical ==
    (IF s.oldRuns THEN {Original} ELSE {}) \cup {s.started[c]: c \in {v \in Voters: s.started[v] # No}}
ActiveNew == {c \in Voters: s.started[c] # No}
Guarantee == Cardinality(Physical) <= 1 /\ Cardinality(ActiveNew) <= 1 /\
             (s.oldRuns => s.booted = {})

WellTyped ==
    s \in [phase: {"stable","joint"},
           up: SUBSET Voters,
           pledge: [Survivors -> Survivors \cup {No}],
           replies: [Survivors -> SUBSET Survivors],
           drained: SUBSET Survivors, booted: SUBSET Survivors,
           started: [Voters -> Hosts \cup {No}],
           oldRuns: BOOLEAN]

(* One recovery roster, frozen by authenticated out-of-band fencing.
   A drained candidate has waited beyond all old execution windows
   after collecting durable, irreversible surrender evidence. *)
Inv ==
    /\ WellTyped
    /\ \A c \in Survivors:
            /\ s.replies[c] \subseteq {v \in Survivors: s.pledge[v] = c}
            /\ s.started[c] # No => c \in s.booted /\ s.started[c] # Original
            /\ c \in s.drained => s.replies[c] = Survivors /\ s.phase = "stable"
    /\ \A c \in Lost: s.started[c] = No
    /\ s.booted \subseteq s.drained
    /\ s.drained # {} => ~s.oldRuns

ProtocolInit ==
    s = [phase |-> "stable", up |-> Voters, pledge |-> [v \in Survivors |-> No],
         replies |-> [c \in Survivors |-> {}], drained |-> {}, booted |-> {},
         started |-> [c \in Voters |-> No], oldRuns |-> TRUE]

Pledge(v,c) ==
    /\ v \in s.up /\ c \in s.up /\ s.phase = "stable"
    /\ Mutation = "repeat-surrender" \/ s.pledge[v] = No
    /\ s' = [s EXCEPT !.pledge[v] = c]

Reply(v,c) ==
    /\ s.pledge[v] = c /\ v \notin s.replies[c]
    /\ s' = [s EXCEPT !.replies[c] = @ \cup {v}]

(* Abstract timing service: this event can fire only once the maximum
   grant/promise/stop window after approval and self-surrender is over.
   It models end of physical execution even for a sleeping daemon. *)
Drain(c) ==
    /\ c \in s.up /\ c \notin s.drained /\ s.phase = "stable"
    /\ s.replies[c] = Survivors
    /\ s' = [s EXCEPT !.drained = @ \cup {c}, !.oldRuns = FALSE]

Seed(c) ==
    /\ c \in s.up /\ c \notin s.booted /\ s.phase = "stable"
    /\ IF Mutation = "skip-recovery-wait" THEN s.replies[c] = Survivors
          ELSE IF Mutation = "missing-reply" THEN s.pledge[c] = c /\ ~s.oldRuns
          ELSE c \in s.drained
    /\ s' = [s EXCEPT !.booted = @ \cup {c}]

Start(c,h) ==
    /\ c \in s.booted /\ s.started[c] = No /\ h # Original
    /\ s' = [s EXCEPT !.started[c] = h]

CrashOrRestart(v) ==
    /\ s' = [s EXCEPT !.up = IF v \in @ THEN @ \ {v} ELSE @ \cup {v},
         !.pledge = IF Mutation = "forget-surrender" /\ v \in s.up /\ v \in Survivors
                    THEN [@ EXCEPT ![v] = No] ELSE @]

EnterJoint ==
    /\ s.phase = "stable" /\ \A v \in Survivors: s.pledge[v] = No
    /\ s' = [s EXCEPT !.phase = "joint"]

Next ==
    \/ \E v,c \in Survivors: Pledge(v,c) \/ Reply(v,c)
    \/ \E c \in Survivors: Drain(c) \/ Seed(c) \/ (\E h \in Hosts: Start(c,h))
    \/ \E v \in Voters: CrashOrRestart(v)
    \/ EnterJoint
    \/ s.oldRuns /\ s' = [s EXCEPT !.oldRuns = FALSE]

Init == ProtocolInit /\ checking = FALSE
Run == Init /\ [][Next /\ UNCHANGED checking]_<<s,checking>>

InvStates ==
    \E phase \in {"stable","joint"}, up \in SUBSET Voters,
       pledge \in [Survivors -> Survivors \cup {No}]:
       \E replies \in [Survivors -> SUBSET Survivors]:
         /\ \A c \in Survivors: replies[c] \subseteq {v \in Survivors: pledge[v] = c}
         /\ LET eligible == {c \in Survivors: replies[c] = Survivors /\ phase = "stable"}
            IN \E drained \in SUBSET eligible:
                \E booted \in SUBSET drained, oldRuns \in IF drained = {} THEN BOOLEAN ELSE {FALSE}:
                    \E choice \in [booted -> (Hosts \ {Original}) \cup {No}]:
                        s = [phase |-> phase, up |-> up, pledge |-> pledge,
                             replies |-> replies, drained |-> drained, booted |-> booted,
                             started |-> [c \in Voters |-> IF c \in booted THEN choice[c] ELSE No],
                             oldRuns |-> oldRuns]

InductInit == InvStates /\ checking = TRUE
InductNext == checking /\ Next /\ checking' = FALSE
Induction == InductInit /\ [][InductNext]_<<s,checking>>
Base == Init /\ [][UNCHANGED <<s,checking>>]_<<s,checking>>
NoReplacement == ActiveNew = {}
=============================================================================
