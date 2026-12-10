------------------------------ MODULE LeaseClock -----------------------------
EXTENDS Naturals

DrainBound(duration, stop, latency, slow, fast, wakeError) ==
    ((fast * (duration + stop) + slow - 1) \div slow) + fast * latency + wakeError
Remaining(value, elapsed) == IF elapsed < value THEN value - elapsed ELSE 0
StopTail(deadline, tail, elapsed, maximumTail) ==
    IF deadline > 0 /\ elapsed >= deadline THEN maximumTail ELSE Remaining(tail,1)
=============================================================================
