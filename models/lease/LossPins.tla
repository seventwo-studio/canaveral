------------------------------ MODULE LossPins -----------------------------
EXTENDS Integers, Sequences, FiniteSets

Prefix(xs,ys) == Len(xs) <= Len(ys) /\ xs = SubSeq(ys,1,Len(xs))

Merge(local,previous,suffix) ==
    LET incoming == SubSeq(local,1,previous) \o suffix IN
        IF Prefix(incoming,local) THEN local ELSE incoming

LossWrites(before,after) ==
    {i \in DOMAIN after:
          after[i].kind = "loss" /\
          (IF i \notin DOMAIN before THEN TRUE ELSE after[i] # before[i])}

LossKeys(before,after) == {<<i,after[i].subject>>: i \in LossWrites(before,after)}
Targets(pins) == {p[2]: p \in pins}
MayWrite(held,before,after) == held \cap Targets(LossKeys(before,after)) = {}
StorePins(pins,before,after) == pins \cup LossKeys(before,after)
ApplyPins(pins,index) == {p \in pins: p[1] # index}

MajorityOf(voters, members) == 2 * Cardinality(voters \cap members) > Cardinality(members)
CommitQuorum(voters,old,new,joint) ==
    MajorityOf(voters,old) /\ (~joint \/ MajorityOf(voters,new))
SlotStage(attempted,outcome,applied) ==
    IF ~attempted THEN "open"
    ELSE CASE outcome = "pending" -> "pending"
           [] outcome = "conflict" -> "aborted"
           [] applied -> "applied"
           [] OTHER -> "chosen"
=============================================================================
