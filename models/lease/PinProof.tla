----------------------------- MODULE PinProof ------------------------------
EXTENDS Integers, FiniteSets, Sequences, LossPins
CONSTANTS MaxIndex, Mutation
VARIABLES s, checking

Items == [kind: {"loss","grant","barrier"}, term: 1..3]
Logs == UNION {[1..n -> Items]: n \in 0..MaxIndex}
Outstanding(log,applied) == {i \in DOMAIN log: i > applied /\ log[i].kind = "loss"}
Indices(applied) == (applied + 1)..MaxIndex

Inv ==
    /\ s.log \in Logs /\ s.commit \in 0..Len(s.log) /\ s.applied \in 0..s.commit
    /\ s.pin \subseteq Indices(s.applied)
    /\ Outstanding(s.log,s.applied) \subseteq s.pin
    /\ s.held \in BOOLEAN /\ (s.held => s.pin = {})

ProtocolInit == s = [log |-> <<>>, commit |-> 0, applied |-> 0, pin |-> {}, held |-> FALSE]

Store(previous,suffix) ==
    LET next == Merge(s.log,previous,suffix) IN
    /\ Len(next) <= MaxIndex /\ Prefix(SubSeq(s.log,1,s.commit),next)
    /\ Mutation = "store-over-reserve" \/ ~s.held \/ LossWrites(s.log,next) = {}
    /\ s' = [s EXCEPT !.log = next,
         !.pin = IF Mutation = "forget-on-overwrite" THEN
                      StorePins(@ \ {i \in @:
                          IF i \notin DOMAIN next \/ i \notin DOMAIN s.log
                          THEN TRUE ELSE next[i] # s.log[i]},s.log,next)
                  ELSE StorePins(@,s.log,next)]

(* This transition consumes authenticated Raft commitment evidence for
   this replica's matching prefix. It makes no lease checks. *)
LearnCommit(i) ==
    /\ i > s.commit /\ i <= Len(s.log)
    /\ s' = [s EXCEPT !.commit = i]

Apply ==
    /\ s.applied < s.commit
    /\ s' = [s EXCEPT !.applied = @ + 1, !.pin = ApplyPins(@,s.applied+1)]

Promise ==
    /\ ~s.held
    /\ Mutation = "reserve-over-pin" \/ s.pin = {}
    /\ s' = [s EXCEPT !.held = TRUE]

EndPromise ==
    /\ s.held
    /\ s' = [s EXCEPT !.held = FALSE]

Restart ==
    s' = [s EXCEPT !.pin = IF Mutation = "volatile-pin" THEN {} ELSE @]

Next ==
    \/ \E i \in 0..Len(s.log): \E suffix \in Logs: Store(i,suffix)
    \/ \E i \in 1..Len(s.log): LearnCommit(i)
    \/ Apply \/ Promise \/ EndPromise \/ Restart

InvStates ==
    \E log \in Logs:
        \E commit \in 0..Len(log):
            \E applied \in 0..commit:
                \E pin \in {vs \in SUBSET Indices(applied): Outstanding(log,applied) \subseteq vs}:
                    \E held \in IF pin = {} THEN BOOLEAN ELSE {FALSE}:
                        s = [log |-> log, commit |-> commit, applied |-> applied,
                             pin |-> pin, held |-> held]

(* Until local application covers an index, every existing pin survives
   even an overwrite that entirely removes the entry from the replica. *)
RetentionStep == \A i \in s.pin \ s'.pin: i <= s'.applied
Retention == [][RetentionStep]_s

Init == ProtocolInit /\ checking = FALSE
Base == Init /\ [][UNCHANGED <<s,checking>>]_<<s,checking>>
InductInit == InvStates /\ checking = TRUE
InductNext == checking /\ Next /\ checking' = FALSE
Induction == InductInit /\ [][InductNext]_<<s,checking>>
Run == Init /\ [][Next /\ UNCHANGED checking]_<<s,checking>>
=============================================================================
