--------------------------- MODULE TimingBound ----------------------------
EXTENDS Integers

CONSTANTS RateLo, RateHi, LeaseDuration, StopDuration, Mutation
VARIABLE elapsed

Hold == LeaseDuration + StopDuration
Minimum == (RateHi * Hold + RateLo - 1) \div RateLo
Wait == IF Mutation = "one-unit-short" THEN Minimum - 1 ELSE Minimum

(* elapsed is an integer reading in fastest-clock units. At that real
   instant, the slowest possible reading is elapsed * RateLo / RateHi.
   Cross-multiply to avoid rounding the host's reading. The upper endpoint
   covers both the proposed minimum and the instant one unit before it. *)
Init == elapsed \in 0..(Minimum + 1)
Spec == Init /\ [][UNCHANGED elapsed]_elapsed

SafeRelease == elapsed >= Wait => elapsed * RateLo >= Hold * RateHi
=============================================================================
