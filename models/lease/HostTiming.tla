----------------------------- MODULE HostTiming ----------------------------
EXTENDS Integers, FiniteSets
CONSTANTS Hosts, D, S, A, B, StepError, L, Horizon, Mutation
VARIABLES s, checking

CeilDiv(n,d) == (n + d - 1) \div d
StopWindow == CeilDiv(D + S,A) + L
Wait == CeilDiv(B * (D + S) + A * (B * L + StepError), A)
UsedWait ==
    CASE Mutation = "short-wait" -> Wait - B
      [] Mutation = "no-step" -> Wait - StepError
      [] Mutation = "no-latency" -> Wait - B * L
      [] OTHER -> Wait
MaxClock == Horizon * B + StepError

ProtocolInit ==
    \E h \in Hosts:
       s = [now |-> 0, host |-> 0, controller |-> 0, error |-> 0,
            controllerAsleep |-> FALSE, hostAsleep |-> FALSE,
            hung |-> FALSE, mode |-> "run", due |-> -1, began |-> -1, stopOrigin |-> -1,
            pauseSince |-> -1, original |-> h, owner |-> h, replacement |-> FALSE]

Live == s.mode \in {"run","stopping"}
Physical == (IF Live THEN {s.original} ELSE {}) \cup
            (IF s.replacement THEN {s.owner} ELSE {})
Guarantee == Cardinality(Physical) <= 1 /\ Physical \subseteq {s.owner}

(* Initiation may be delayed until due+L. At that outer boundary the
   physical watchdog must have begun; power-off completes by the first
   subsequent boundary reaching its host-clock target. Tick models those
   physical limits, not watchdog priority over unrelated actions. *)
Tick ==
    /\ s.now < Horizon
    /\ \E dh,dc \in A..B:
        LET when == s.now + 1
            h == s.host + dh
            due == IF s.due < 0 /\ h >= D THEN when ELSE s.due
            begin == s.mode = "run" /\ due >= 0 /\ when >= due + L
                       /\ Mutation # "late-watch"
                       /\ ~(Mutation = "sleep-stalls-watch" /\ s.hostAsleep)
            ending == s.mode = "stopping" /\ h >= s.stopOrigin + S
            pausing == s.hostAsleep /\ s.mode = "run" /\ s.pauseSince >= 0
                       /\ Mutation # "sleep-stalls-watch"
                        /\ when >= s.pauseSince + L
        IN s' = [s EXCEPT !.now = when, !.host = h, !.controller = @ + dc, !.due = due,
              !.mode = CASE ending -> "off"
                         [] pausing -> "paused"
                         [] begin -> "stopping"
                         [] OTHER -> @,
              !.began = IF ending THEN -1 ELSE IF begin /\ ~pausing THEN when ELSE @,
              !.stopOrigin = IF ending THEN -1 ELSE IF begin /\ ~pausing THEN h ELSE @]

BeginStop ==
    /\ s.mode = "run" /\ s.due >= 0
    /\ s' = [s EXCEPT !.mode = "stopping", !.began = s.now, !.stopOrigin = s.host]

UnannouncedSleep ==
    /\ ~s.hostAsleep
    /\ s' = [s EXCEPT !.hostAsleep = TRUE, !.pauseSince = s.now]

Pause ==
    /\ s.hostAsleep /\ s.mode = "run"
    /\ s' = [s EXCEPT !.mode = "paused"]

WakeHost ==
    /\ s.hostAsleep
    /\ s' = [s EXCEPT !.hostAsleep = FALSE, !.pauseSince = -1,
         !.mode = IF Mutation = "unsafe-wake" /\ @ = "paused" THEN "run" ELSE @]

Resume ==
    /\ s.mode = "paused" /\ ~s.hostAsleep /\ ~s.hung
    /\ Mutation = "resume-expired" \/ s.host < D
    /\ s.owner = s.original
    /\ s' = [s EXCEPT !.mode = "run"]

HangOrRecover ==
    s' = [s EXCEPT !.hung = ~@]

SleepController ==
    /\ ~s.controllerAsleep
    /\ s' = [s EXCEPT !.controllerAsleep = TRUE]

WakeController ==
    /\ s.controllerAsleep
    /\ \E stepError \in 0..(StepError - s.error):
           s' = [s EXCEPT !.controllerAsleep = FALSE, !.error = @ + stepError,
                          !.controller = @ + stepError]

AuthoriseLoss(h) ==
    /\ h \in Hosts \ {s.original}
    /\ s.owner = s.original
    /\ ~s.controllerAsleep /\ s.controller >= UsedWait
    /\ s' = [s EXCEPT !.owner = h]

StartReplacement ==
    /\ s.owner # s.original /\ ~s.replacement
    /\ s' = [s EXCEPT !.replacement = TRUE]

ProtocolNext ==
    \/ Tick \/ BeginStop \/ UnannouncedSleep \/ Pause \/ WakeHost \/ Resume
    \/ HangOrRecover \/ SleepController \/ WakeController \/ StartReplacement
    \/ \E h \in Hosts: AuthoriseLoss(h)
Init == ProtocolInit /\ checking = FALSE
Next == ProtocolNext /\ UNCHANGED checking
Spec == Init /\ [][Next]_<<s,checking>>

TimingPermit == Live => s.controller < Wait
ClockEnvelope == s.host >= A * s.now /\ s.controller <= B * s.now + StepError
NoAwakeReplacement ==
    ~(s.replacement /\ s.mode = "paused" /\ ~s.hostAsleep /\ s.error = StepError)
(* For this discrete timing model the checked configurations have D and
   S divisible by A, and L positive. Other resolutions need explicit
   charging of the two polling boundaries. *)
DueChoices(t,h) ==
    IF h < D THEN {-1}
    ELSE {d \in 1..t: d <= CeilDiv(D,A) /\ h >= D + A * (t-d)}

StopHistory(t,h,due,mode) ==
    IF mode # "stopping" THEN {<<-1,-1>>}
    ELSE UNION {{<<i,o>>: o \in
            {j \in D..(B*i): j <= h /\ h >= j + A * (t-i) /\ h < j + S}}:
                      i \in {n \in 0..t: due >= 0 /\ n >= due /\ n <= due + L}}

ModeChoices(t,due,sleep,pause) ==
    {"stopping","off","paused"} \cup
       (IF (due < 0 \/ t < due + L) /\ (~sleep \/ t < pause + L)
        THEN {"run"} ELSE {})

Inv ==
    /\ s.now \in 0..Horizon /\ s.error \in 0..StepError
    /\ s.host \in (A*s.now)..(B*s.now)
    /\ s.controller \in (A*s.now+s.error)..(B*s.now+s.error)
    /\ s.due \in DueChoices(s.now,s.host)
    /\ s.hostAsleep \in BOOLEAN /\ s.controllerAsleep \in BOOLEAN /\ s.hung \in BOOLEAN
    /\ s.pauseSince \in IF s.hostAsleep THEN 0..s.now ELSE {-1}
    /\ s.mode \in ModeChoices(s.now,s.due,s.hostAsleep,s.pauseSince)
    /\ <<s.began,s.stopOrigin>> \in StopHistory(s.now,s.host,s.due,s.mode)
    /\ s.original \in Hosts /\ s.owner \in Hosts /\ s.replacement \in BOOLEAN
    /\ s.owner # s.original => s.controller >= Wait
    /\ s.replacement => s.owner # s.original

InvStates ==
    \E t \in 0..Horizon, e \in 0..StepError:
      \E h \in (A*t)..(B*t), c \in (A*t+e)..(B*t+e):
        \E d \in DueChoices(t,h), asleep, ctlSleep, hung \in BOOLEAN:
          \E p \in IF asleep THEN 0..t ELSE {-1}:
            \E mode \in ModeChoices(t,d,asleep,p), original \in Hosts:
              \E history \in StopHistory(t,h,d,mode),
                  owner \in IF c >= Wait THEN Hosts ELSE {original}:
                \E replacement \in IF owner = original THEN {FALSE} ELSE BOOLEAN:
                  s = [now |-> t, host |-> h, controller |-> c, error |-> e,
                       controllerAsleep |-> ctlSleep, hostAsleep |-> asleep,
                       hung |-> hung, mode |-> mode, due |-> d, began |-> history[1],
                       stopOrigin |-> history[2], pauseSince |-> p,
                       original |-> original, owner |-> owner, replacement |-> replacement]

InductInit == InvStates /\ checking = TRUE
InductNext == checking /\ ProtocolNext /\ checking' = FALSE
Induction == InductInit /\ [][InductNext]_<<s,checking>>
Base == Init /\ [][UNCHANGED <<s,checking>>]_<<s,checking>>
=============================================================================
