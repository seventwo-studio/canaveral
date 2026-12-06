------------------------------ MODULE LossPins -----------------------------
EXTENDS Integers, Sequences

Prefix(xs,ys) == Len(xs) <= Len(ys) /\ xs = SubSeq(ys,1,Len(xs))

Merge(local,previous,suffix) ==
    LET incoming == SubSeq(local,1,previous) \o suffix IN
        IF Prefix(incoming,local) THEN local ELSE incoming

LossWrites(before,after) ==
    {i \in DOMAIN after:
          after[i].kind = "loss" /\
          (IF i \notin DOMAIN before THEN TRUE ELSE after[i] # before[i])}

StorePins(pins,before,after) == pins \cup LossWrites(before,after)
ApplyPins(pins,index) == pins \ {index}
=============================================================================
