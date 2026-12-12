--------------------------- MODULE AdapterAdmission -------------------------
EXTENDS Naturals, FiniteSets
CONSTANT Mutation
VARIABLES held, pending, stored, contact, replies, fenced
vars == <<held,pending,stored,contact,replies,fenced>>
Hosts == {1,2}
Requests == {"vote","covered-snapshot"}

Init ==
    /\ held = {1} /\ pending = Hosts /\ stored = {}
    /\ contact = FALSE /\ replies = {} /\ fenced = FALSE

(* Requests remain outside Raft until admitted. Only a deferred suffix's
   own write is disabled. Probes do not consume the suffix queue. *)
Admit(h) ==
    /\ h \in pending /\ ~fenced
    /\ Mutation = "write-held" \/ h \notin held
    /\ pending' = pending \ {h} /\ stored' = stored \cup {h}
    /\ UNCHANGED <<held,contact,replies,fenced>>

Probe ==
    /\ ~fenced
    /\ Mutation # "serialize-probe" \/ held \cap pending = {}
    /\ contact' = TRUE /\ UNCHANGED <<held,pending,stored,replies,fenced>>

Release(h) ==
    /\ h \in held /\ held' = held \ {h}
    /\ UNCHANGED <<pending,stored,contact,replies,fenced>>

Fence ==
    /\ ~fenced /\ fenced' = TRUE /\ replies' = {}
    /\ UNCHANGED <<held,pending,stored,contact>>

(* These represent already durable local evidence for the benign replay.
   Suppression is still required if this authority is now fenced. *)
Reply(kind) ==
    /\ ~fenced \/ Mutation = kind
    /\ replies' = replies \cup {kind}
    /\ UNCHANGED <<held,pending,stored,contact,fenced>>

Next == Probe \/ Fence \/ (\E kind \in Requests: Reply(kind)) \/
        (\E h \in Hosts: Admit(h) \/ Release(h))
Spec == Init /\ [][Next]_vars

Exclusion == stored \cap held = {}
FenceReplies == fenced => replies = {}
IndependentProgress ==
    ~fenced => (ENABLED Probe) /\ (\A h \in pending \ held: ENABLED Admit(h))
NoOtherProgress == ~(held = {1} /\ contact /\ 2 \in stored)
=============================================================================
