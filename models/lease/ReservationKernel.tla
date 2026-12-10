------------------------- MODULE ReservationKernel -------------------------
EXTENDS Integers, FiniteSets
CONSTANTS Old, New, Mutation
VARIABLES s, checking

Views == {"old", "new"}
Phases == {"old", "joint", "new"}
Stages == {"open", "pending", "chosen", "applied", "aborted"}
Members(view) == IF view = "old" THEN Old ELSE New
Scopes(phase) == IF phase = "joint" THEN Views ELSE {phase}
Permitted(phase) == IF phase = "old" THEN {"old"} ELSE Views
Majority(vs, members) == 2 * Cardinality(vs \cap members) > Cardinality(members)
Blocking(vs, members) == 2 * Cardinality(vs \cap members) >= Cardinality(members)
ScopesQuorum(phase, evidence) ==
    \A scope \in Scopes(phase): Majority(evidence[scope], Members(scope))
ScopedSet == [Views -> SUBSET (Old \cup New)]
Empty == [view \in Views |-> {}]
NoCertificate == [view |-> "none", voters |-> {}]
Certificates(phase, reserve) ==
    {NoCertificate} \cup
    UNION { { [view |-> v, voters |-> vs]:
               vs \in {q \in SUBSET reserve[v]: Blocking(q, Members(v))} }: v \in Permitted(phase) }

Unresolved(stage) == stage \in {"pending","chosen"}
WellTyped ==
    s \in [phase: Phases, stage: Stages, sealed: SUBSET Old,
           reserve: ScopedSet, pin: ScopedSet, stored: ScopedSet,
           certificate: [view: Views \cup {"none"}, voters: SUBSET (Old \cup New)],
           ordinary: BOOLEAN, live: BOOLEAN, replacement: BOOLEAN]

(* reserve includes the conservative physical stop tail. Pins belong to
   the logical log slot, not to an election term or a local proposal timer.
   stored is historical authenticated evidence, even after local overwrite. *)
Inv ==
    /\ WellTyped
    /\ s.reserve.old \subseteq Old \ s.sealed
    /\ s.reserve.new \subseteq IF s.phase = "old" THEN {} ELSE New
    /\ s.phase = "new" => Majority(s.sealed,Old)
    /\ \A view \in Views:
            /\ s.pin[view] \subseteq
               IF Unresolved(s.stage)
               THEN Members(view) \ s.reserve[view] ELSE {}
            /\ s.stored[view] \subseteq s.pin[view]
    /\ s.certificate \in Certificates(s.phase,s.reserve)
    /\ s.certificate # NoCertificate => s.live
    /\ s.live => s.ordinary \/ s.certificate # NoCertificate
    /\ s.ordinary => s.stage \in {"open","aborted"}
    /\ s.stage \in {"chosen","applied"} => ~s.live
    /\ s.replacement => s.stage = "applied"

Guarantee == ~(s.live /\ (s.stage \in {"chosen","applied"} \/ s.replacement))

ProtocolInit ==
    s = [phase |-> "old", stage |-> "open", sealed |-> {},
         reserve |-> Empty, pin |-> Empty, stored |-> Empty,
         certificate |-> NoCertificate, ordinary |-> TRUE, live |-> TRUE,
         replacement |-> FALSE]

Reserve(view,v) ==
    /\ view \in Permitted(s.phase)
    /\ v \in Members(view) \ s.reserve[view]
    /\ Mutation = "unsealed" \/ view # "old" \/ v \notin s.sealed
    /\ Mutation = "reserve-over-pin" \/ v \notin s.pin[view]
    /\ s' = [s EXCEPT !.reserve[view] = @ \cup {v}]

(* The time layer exports release only after the holder's maximum
   physical stop time for a supporting reservation. *)
Expire(view,v) ==
    /\ v \in s.reserve[view]
    /\ Mutation = "expire-support" \/ s.certificate.view # view \/ v \notin s.certificate.voters
    /\ s' = [s EXCEPT !.reserve[view] = @ \ {v}]

Carry(view,vs) ==
    /\ (Mutation = "carry-starts" \/ s.live) /\ view \in Permitted(s.phase)
    /\ vs \subseteq IF Mutation = "untagged" THEN s.reserve.old \cup s.reserve.new ELSE s.reserve[view]
    /\ Mutation = "insufficient-blockers" \/ Blocking(vs,Members(view))
    /\ s' = [s EXCEPT !.certificate = [view |-> view, voters |-> vs], !.live = TRUE]

EndCarry ==
    /\ s.certificate # NoCertificate
    /\ s' = [s EXCEPT !.certificate = NoCertificate, !.live = s.ordinary]

OrdinaryStopped ==
    /\ s.ordinary
    /\ s' = [s EXCEPT !.ordinary = FALSE, !.live = s.certificate # NoCertificate]

RenewOrdinary ==
    /\ s.stage \in {"open","aborted"}
    /\ ~s.ordinary
    /\ s' = [s EXCEPT !.ordinary = TRUE, !.live = TRUE]

EnterJoint ==
    /\ s.phase = "old"
    /\ s' = [s EXCEPT !.phase = "joint"]

Seal(v) ==
    /\ v \in (Old \ s.sealed) \ s.reserve.old
    /\ s' = [s EXCEPT !.sealed = @ \cup {v}]

EnterNew ==
    /\ s.phase # "new"
    /\ Mutation = "no-seal" \/ Majority(s.sealed,Old)
    /\ s' = [s EXCEPT !.phase = "new"]

(* The binding means an append after the ordinary physical-stop bound,
   with no later grant in the prefix before this same loss entry. *)
MayAppendLoss ==
    /\ s.stage = "open"
    /\ Mutation = "early-append" \/ ~s.ordinary

AppendLoss ==
    /\ MayAppendLoss
    /\ s' = [s EXCEPT !.stage = "pending"]

MayStoreLoss(view,v) ==
    /\ view \in Scopes(s.phase)
    /\ v \in Members(view) \ s.stored[view]
    /\ Mutation = "store-over-reserve" \/ v \notin s.reserve[view]

StoreLoss(view,v) ==
    /\ s.stage = "pending" /\ MayStoreLoss(view,v)
    /\ s' = [s EXCEPT !.stored[view] = @ \cup {v}, !.pin[view] = @ \cup {v}]

AppendAndStore(view,v) ==
    /\ MayAppendLoss /\ MayStoreLoss(view,v)
    /\ s' = [s EXCEPT !.stage = "pending",
                       !.stored[view] = @ \cup {v}, !.pin[view] = @ \cup {v}]

(* A joint replica can attest to the same entry in both lists in
   one durable write. The two scoped exclusions hold independently. *)
StoreJoint(v) ==
    LET fresh == {view \in Views: v \in Members(view) \ s.stored[view]} IN
    /\ s.phase = "joint" /\ fresh # {}
    /\ s.stage = "pending" \/ MayAppendLoss
    /\ \A view \in fresh: MayStoreLoss(view,v)
    /\ s' = [s EXCEPT !.stage = "pending",
                       !.stored = [view \in Views |-> s.stored[view] \cup (IF view \in fresh THEN {v} ELSE {})],
                       !.pin = [view \in Views |-> s.pin[view] \cup (IF view \in fresh THEN {v} ELSE {})]]

(* Losing a local copy does not revoke a historical acknowledgement.
   This action exists only for variants that incorrectly release here. *)
LosePin(view,v) ==
    /\ Mutation = "timed-pin" /\ Unresolved(s.stage) /\ v \in s.pin[view]
    /\ s' = [s EXCEPT !.pin[view] = @ \ {v}]

ChooseLoss ==
    /\ s.stage = "pending"
    /\ IF Mutation = "old-only" /\ s.phase = "joint"
          THEN Majority(s.stored.old,Old) ELSE ScopesQuorum(s.phase,s.stored)
    /\ s' = [s EXCEPT !.stage = "chosen"]

(* Application of an already chosen entry is unconditional. *)
ApplyLoss ==
    /\ s.stage = "chosen"
    /\ s' = [s EXCEPT !.stage = "applied", !.stored = Empty, !.pin = Empty]

(* Abort is a committed conflicting entry at this same index. A local
   overwrite, election or TTL cannot stand in for that proof. *)
ApplyAbort ==
    /\ s.stage = "pending"
    /\ s' = [s EXCEPT !.stage = "aborted", !.stored = Empty, !.pin = Empty]

StartReplacement ==
    /\ s.stage = "applied" /\ ~s.replacement
    /\ s' = [s EXCEPT !.replacement = TRUE]

Next ==
    \/ \E view \in Views: \E v \in Members(view):
          Reserve(view,v) \/ Expire(view,v) \/ StoreLoss(view,v) \/
          AppendAndStore(view,v) \/ LosePin(view,v)
    \/ \E view \in Views: \E vs \in SUBSET Members(view): Carry(view,vs)
    \/ \E v \in Old \cup New: StoreJoint(v)
    \/ \E v \in Old: Seal(v)
    \/ EndCarry \/ OrdinaryStopped \/ RenewOrdinary \/ EnterJoint \/ EnterNew
    \/ AppendLoss \/ ChooseLoss \/ ApplyLoss \/ ApplyAbort \/ StartReplacement

(* One wire tick can expire several reservations plus physical authority.
   This relation is a batch of expiry operations only: retire the expired
   physical certificate first, then each unsupported reservation. *)
ExpiryBatch ==
    /\ \A view \in Views: s'.reserve[view] \subseteq s.reserve[view]
    /\ s'.ordinary => s.ordinary
    /\ s'.certificate \in {s.certificate,NoCertificate}
    /\ s'.certificate \in Certificates(s.phase,s'.reserve)
    /\ s'.live = (s.live /\ (s'.ordinary \/ s'.certificate # NoCertificate))
    /\ s' = [s EXCEPT !.reserve = s'.reserve, !.ordinary = s'.ordinary,
                       !.certificate = s'.certificate, !.live = s'.live]

Init == ProtocolInit /\ checking = FALSE
Run == Init /\ [][Next /\ UNCHANGED checking]_<<s,checking>>

(* Enumerate exactly WellTyped /\ Inv, with dependent domains to avoid
   materializing the full Cartesian product before filtering it. *)
InvStates ==
    \E phase \in Phases, stage \in Stages:
    \E sealed \in {vs \in SUBSET Old: phase # "new" \/ Majority(vs,Old)}:
    \E oldReserve \in SUBSET (Old \ sealed),
       newReserve \in IF phase = "old" THEN {{}} ELSE SUBSET New:
       LET reserve == [old |-> oldReserve, new |-> newReserve]
           available(view) == IF Unresolved(stage)
                              THEN Members(view) \ reserve[view] ELSE {}
       IN \E oldPin \in SUBSET available("old"), newPin \in SUBSET available("new"):
          \E oldStored \in SUBSET oldPin, newStored \in SUBSET newPin:
           LET pin == [old |-> oldPin, new |-> newPin]
               stored == [old |-> oldStored, new |-> newStored]
           IN \E ordinary \in IF stage \in {"open","aborted"} THEN BOOLEAN ELSE {FALSE},
                    cert \in Certificates(phase,reserve):
                 \E live \in {b \in BOOLEAN:
                        (cert # NoCertificate => b) /\ (b => (ordinary \/ cert # NoCertificate))
                        /\ (stage \in {"chosen","applied"} => ~b)},
                    replacement \in IF stage = "applied" THEN BOOLEAN ELSE {FALSE}:
                  s = [phase |-> phase, stage |-> stage, sealed |-> sealed,
                       reserve |-> reserve, pin |-> pin, stored |-> stored,
                       certificate |-> cert, ordinary |-> ordinary, live |-> live,
                       replacement |-> replacement]

InductInit == InvStates /\ checking = TRUE
InductNext == checking /\ Next /\ checking' = FALSE
Induction == InductInit /\ [][InductNext]_<<s,checking>>
Base == Init /\ [][UNCHANGED <<s,checking>>]_<<s,checking>>

NoCompletedLoss == s.stage # "applied"
NoCompletedReplacement == ~s.replacement
NoPendingMembership == ~(s.phase = "joint" /\ s.stage = "pending")
=============================================================================
