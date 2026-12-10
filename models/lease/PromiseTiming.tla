--------------------------- MODULE PromiseTiming ---------------------------
EXTENDS Integers
CONSTANTS Hosts, D, S, A, B, StepError, L, Horizon, Mutation
VARIABLES s, checking, issued

Timing == INSTANCE HostTiming WITH Mutation <- "none"
vars == <<s,checking,issued>>
NoIssue == -1

(* Normalize the challenge's send to time zero. Give the host the
   promised deadline immediately, even when signing or delivery is
   later. This overapproximates physical execution for that challenge.
   The voter separately starts its hold on its own clock when signing. *)
Init == Timing!ProtocolInit /\ issued = NoIssue /\ checking = FALSE

Issue ==
    /\ issued = NoIssue /\ ~s.controllerAsleep
    /\ issued' = s.controller /\ UNCHANGED s

Hold ==
    CASE Mutation = "unscaled-promise" -> D + S
      [] Mutation = "one-short" -> Timing!Wait - 1
      [] OTHER -> Timing!Wait

StoreAndAuthorise(h) ==
    /\ h \in Hosts \ {s.original} /\ s.owner = s.original
    /\ issued # NoIssue /\ ~s.controllerAsleep
    /\ s.controller - issued >= Hold
    /\ s' = [s EXCEPT !.owner = h]
    /\ UNCHANGED issued

ProtocolNext ==
    \/ Issue
    \/ \E h \in Hosts: StoreAndAuthorise(h)
    \/ /\ Timing!Tick \/ Timing!BeginStop \/ Timing!UnannouncedSleep \/ Timing!Pause
           \/ Timing!WakeHost \/ Timing!Resume \/ Timing!HangOrRecover
           \/ Timing!SleepController \/ Timing!WakeController \/ Timing!StartReplacement
       /\ UNCHANGED issued

Guarantee == Timing!Guarantee
Inv == Timing!Inv /\ issued \in NoIssue..s.controller
Spec == Init /\ [][ProtocolNext /\ UNCHANGED checking]_vars
Base == Init /\ [][UNCHANGED vars]_vars
InductInit == Timing!InvStates /\ issued \in NoIssue..s.controller /\ checking = TRUE
InductNext == checking /\ ProtocolNext /\ checking' = FALSE
Induction == InductInit /\ [][InductNext]_vars
NoRelease == s.owner = s.original
=============================================================================
