------------------------------ MODULE PrefixMatch ----------------------------
EXTENDS Naturals, Sequences, LossPins
CONSTANT Mutation
VARIABLES s, step
vars == <<s,step>>
Terms == {1,2}
Bases == {1,2}
Entries == {"a","b","g"}
Logs == UNION {[1..n -> Entries]: n \in 0..2}
Prefixes == Logs \ {<<>>}
Match == [base: Bases, term: Terms, through: Prefixes]
NoVote == [base |-> 0, term |-> 0, through |-> <<>>]
Matches(packet,base,term,prefix) ==
    /\ packet.term = term /\ packet.base = base /\ Prefix(prefix,packet.through)
Inv ==
    s.credit = NoVote \/ Matches(s.packet,s.credit.base,s.credit.term,s.credit.through)

Initial ==
    \E base \in Bases:
       s = [base |-> base, term |-> 1, durable |-> <<>>, packet |-> NoVote,
            credit |-> NoVote]
Store(term,base,prefix) ==
    /\ term >= s.term /\ base = s.base
    /\ s' = [s EXCEPT !.term = term, !.durable = prefix]
Send(i) ==
    /\ s.packet = NoVote /\ s.credit = NoVote
    /\ i \in 1..Len(s.durable)
    /\ s' = [s EXCEPT !.packet =
              [base |-> s.base, term |-> s.term, through |-> SubSeq(s.durable,1,i)]]
Credit(base,term,prefix) ==
    /\ s.packet # NoVote /\ s.credit = NoVote
    /\ (Mutation = "stale-match" \/ s.packet.term = term)
    /\ (Mutation = "unbound-checkpoint" \/ s.packet.base = base)
    /\ (IF Mutation = "index-match" THEN Len(prefix) <= Len(s.packet.through)
         ELSE Prefix(prefix,s.packet.through))
    /\ s' = [s EXCEPT !.credit = [base |-> base, term |-> term, through |-> prefix]]
Forget == s' = [s EXCEPT !.packet = NoVote, !.credit = NoVote]
Next ==
    \/ \E term \in Terms, base \in Bases: (\E p \in Logs: Store(term,base,p))
                                         \/ (\E p \in Prefixes: Credit(base,term,p))
    \/ (\E i \in 1..2: Send(i)) \/ Forget

InvStates ==
    \E base \in Bases, term \in Terms, durable \in Logs, packet \in Match \cup {NoVote}:
      \E credit \in {NoVote} \cup {c \in Match: Matches(packet,c.base,c.term,c.through)}:
         s = [base |-> base, term |-> term, durable |-> durable, packet |-> packet, credit |-> credit]
Base == (Initial /\ step = FALSE) /\ [][UNCHANGED vars]_vars
Induction == (InvStates /\ step = TRUE) /\ [][step /\ Next /\ step' = FALSE]_vars
Run == (Initial /\ step = FALSE) /\ [][Next /\ UNCHANGED step]_vars
NoDelayedMatch ==
    ~(s.packet # NoVote /\ s.packet.term < s.term /\ ~Prefix(s.packet.through,s.durable))
=============================================================================
