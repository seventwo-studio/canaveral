--------------------------- MODULE TimingBound ----------------------------
EXTENDS Integers

CONSTANTS RateLo, RateHi, LeaseDuration, StopDuration, LatencyAtSlowRate, StepError, Mutation
VARIABLE elapsed

(* Arithmetic supplement to HostTiming's executable deadline check.
   LatencyAtSlowRate is a real latency expressed in slow-clock units.
   StepError is already in fast-clock units. *)
Numerator == RateHi * (LeaseDuration + StopDuration + LatencyAtSlowRate) + RateLo * StepError
Minimum == (Numerator + RateLo - 1) \div RateLo
Wait == IF Mutation = "one-unit-short" THEN Minimum - 1 ELSE Minimum

Init == elapsed \in 0..(Minimum + 1)
Spec == Init /\ [][UNCHANGED elapsed]_elapsed

SafeRelease == elapsed >= Wait => elapsed * RateLo >= Numerator
=============================================================================
