------------------------------ MODULE AdjacentApply --------------------------
EXTENDS Naturals, Sequences, LossPins
CONSTANTS Mutation, Positions
VARIABLES s, step
vars == <<s,step>>

(* The checkpoint identifies any committed prefix before these two slots.
   Only equality of its identity is relevant. a and b are different
   immutable loss entries for the watched target. g is a conflict. *)
Entries == {"a","b","g"}
Bases == {1,2}
Logs == UNION {[1..n -> Entries]: n \in 0..Positions}
Watches == {p \in Logs: Len(p) > 0 /\ p[Len(p)] # "g"}
Inv ==
    /\ Prefix(s.committed,s.log) /\ s.applied <= Len(s.committed)
    /\ s.learnedBase = s.base
    /\ (Prefix(s.watch,s.log) => s.ever)
    /\ s.pin = (s.ever /\ s.applied < Len(s.watch))
    /\ s.recorded = (Len(s.watch) <= s.applied /\ Prefix(s.watch,s.committed))

Initial ==
    \E base \in Bases, watch \in Watches:
       s = [base |-> base, watch |-> watch, log |-> <<>>, committed |-> <<>>,
            applied |-> 0, learnedBase |-> base, ever |-> FALSE, pin |-> FALSE, recorded |-> FALSE]
Store(i,suffix,base) ==
    LET incoming == Merge(s.log,i,suffix)
        resident == Prefix(s.watch,incoming)
    IN /\ base = s.base /\ incoming \in Logs
       /\ Prefix(s.committed,incoming)
       /\ s' = [s EXCEPT !.log = incoming, !.ever = @ \/ resident,
                         !.pin = (resident /\ s.applied < Len(s.watch)) \/
                                 (@ /\ Mutation # "forget-overwrite")]

(* The message is an authenticated committed prefix supplied by Raft.
   Learning a committed index never identifies the bytes at that index. *)
Learn(prefix,base) ==
    /\ (base = s.base \/ Mutation = "unbound-learn")
    /\ Prefix(s.committed,prefix) /\ Len(prefix) > Len(s.committed)
    /\ IF Mutation = "index-commit" THEN Len(prefix) <= Len(s.log)
       ELSE Prefix(prefix,s.log)
    /\ s' = [s EXCEPT !.committed = prefix, !.learnedBase = base]

Apply ==
    LET i == s.applied + 1
        exact == i = Len(s.watch) /\ Prefix(s.watch,s.committed)
    IN /\ i <= Len(s.committed)
       /\ s' = [s EXCEPT !.applied = i,
           !.pin = @ /\ i # Len(s.watch) /\ Mutation # "release-neighbor",
           !.recorded = @ \/ exact \/
                      (Mutation = "revoke-conflict" /\ i = Len(s.watch) /\ s.ever)]
Next ==
    \/ \E i \in 0..Len(s.log), p \in Logs, base \in Bases: Store(i,p,base)
    \/ \E p \in Logs, base \in Bases: Learn(p,base)
    \/ Apply

InvStates ==
    \E base \in Bases, watch \in Watches, log \in Logs:
      \E commit \in 0..Len(log):
       \E application \in 0..commit:
        \E ever \in IF Prefix(watch,log) THEN {TRUE} ELSE BOOLEAN:
          s = [base |-> base, watch |-> watch, log |-> log,
               committed |-> SubSeq(log,1,commit), applied |-> application, learnedBase |-> base,
               ever |-> ever, pin |-> (ever /\ application < Len(watch)),
               recorded |-> (application >= Len(watch) /\ Prefix(watch,log))]

Base == (Initial /\ step = FALSE) /\ [][UNCHANGED vars]_vars
Induction == (InvStates /\ step = TRUE) /\ [][step /\ Next /\ step' = FALSE]_vars
Run == (Initial /\ step = FALSE) /\ [][Next /\ UNCHANGED step]_vars

NoRetainedOverwrite ==
    ~(s.pin /\ ~Prefix(s.watch,s.log) /\ Len(s.watch) = 2)
NoConflictApplied ==
    ~(s.ever /\ Len(s.watch) = 1 /\ s.applied = 1 /\ s.log[1] = "g" /\ ~s.recorded)
NoAdjacentRetry ==
    ~(s.ever /\ Len(s.watch) = 1 /\ s.applied = 2 /\ ~s.recorded /\
      s.log[1] = "g" /\ s.log[2] # "g")
=============================================================================
