------------------------- MODULE RecoveryScenarios --------------------------
EXTENDS Sequences
A(op,a,b) == <<{<<op,a,b>>}>>
O(op,a,b) == <<{<<op,a,b>>,<<"skip",0,0>>}>>
T == A("tick",0,0)
FourTicks == T \o T \o T \o T
ReturnVoter ==
    A("fence",2,0) \o A("approve",1,0) \o FourTicks \o A("seed",1,0) \o
    A("start",1,2) \o A("restart",2,0) \o A("join",1,2) \o
    A("old-command",2,0) \o A("clean",2,0) \o A("promote",1,2)

RecoveryCrash ==
    A("fence",3,0) \o A("fence",4,0) \o A("approve",1,0) \o
    O("approve",2,0) \o O("surrender",2,1) \o A("crash",2,0) \o
    A("restart",2,0) \o O("receive",1,2) \o FourTicks \o
    O("seed",1,0) \o O("seed",2,0) \o O("start",1,2) \o O("start",2,3)

DelayedSurrender ==
    A("fence",3,0) \o A("fence",4,0) \o A("approve",1,0) \o FourTicks \o
    A("surrender",2,1) \o A("receive",1,2) \o A("seed",1,0) \o A("start",1,2)

FalseList ==
    A("promise",2,0) \o A("approve",1,0) \o T \o T \o A("promise",2,0) \o
    T \o T \o A("seed",1,0) \o A("start",1,2)

JointRecovery ==
    T \o A("fence",2,0) \o A("promise",3,0) \o O("approve",1,0) \o
    T \o T \o A("promise",3,0) \o T \o T \o O("seed",1,0) \o O("start",1,2)

TwoSplit ==
    T \o A("promise",1,0) \o A("promise",2,0) \o O("approve",1,0) \o T \o T \o
    A("promise",2,0) \o T \o T \o A("promise",1,0) \o T
=============================================================================
