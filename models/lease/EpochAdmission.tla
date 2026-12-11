----------------------------- MODULE EpochAdmission -------------------------
EXTENDS Naturals, FiniteSets
CONSTANT Mutation
VARIABLE s
Old == 1
Owner == 2

(* Each authentic cached grant differs from the installed admission in
   one dimension. This isolates receiver gates. Grant production and the
   proof of uniqueness of issued generations are external inputs. *)
Current == [epoch |-> 2, incarnation |-> 2, generation |-> 2]
Cached ==
    {[Current EXCEPT !.epoch = 1],
     [Current EXCEPT !.incarnation = 1],
     [Current EXCEPT !.generation = 1]}
Init ==
    s = [phase |-> "fenced", revocations |-> FALSE, running |-> {Owner},
         inbox |-> Cached \cup {Current}]

Enroll ==
    /\ s.phase = "fenced"
    /\ s' = [s EXCEPT !.phase = "quarantined"]
CatchUp ==
    /\ s.phase = "quarantined" /\ ~s.revocations
    /\ s' = [s EXCEPT !.revocations = TRUE]
Promote ==
    /\ s.phase = "quarantined" /\ s.revocations
    /\ s' = [s EXCEPT !.phase = "admitted"]

(* The last item represents a cached local envelope whose placement
   privilege was revoked at this same identity. Catch-up makes that
   revocation effective before the placement may run. *)
Receive(p) ==
    /\ p \in s.inbox /\ s.phase # "fenced"
    /\ LET queue == s.inbox \ {p}
           admitted == s.phase = "admitted" \/ Mutation = "skip-revocations"
           identity == /\ p.epoch = Current.epoch \/ Mutation = "ignore-epoch"
                       /\ p.incarnation = Current.incarnation \/ Mutation = "ignore-incarnation"
                       /\ p.generation = Current.generation \/ Mutation = "ignore-generation"
           revoked == p = Current /\ s.revocations
        IN s' = [s EXCEPT !.inbox = queue,
                 !.running = IF admitted /\ identity /\ ~revoked THEN @ \cup {Old} ELSE @]
Next == Enroll \/ CatchUp \/ Promote \/ (\E p \in s.inbox: Receive(p))
Spec == Init /\ [][Next]_s
Guarantee == Cardinality(s.running) <= 1 /\ s.running \subseteq {Owner}
NoPromoted == s.phase # "admitted"
=============================================================================
