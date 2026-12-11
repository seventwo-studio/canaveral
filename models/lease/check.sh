#!/bin/sh
set -eu
cd "$(dirname "$0")"

revision=6926ea7990abf2fbc3f549680b6d9e42c4b1426d
source_sha=e4dfb8e3fdb7b1a967d71081b9cb5478eb15835bcc4dc1a95be25afd82ffa9b1
cache=${LEASE_CACHE_DIR:-.cache}
jar="$cache/tlc-$revision.jar"
workers=${LEASE_WORKERS:-2}
heap=${LEASE_HEAP_GB:-1}
case "$workers" in 1|2|3|4|5|6) ;; *) exit 2 ;; esac
case "$heap" in 1|2|3|4|5|6|7|8) ;; *) exit 2 ;; esac

verify_source() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s  %s\n' "$source_sha" "$1" | sha256sum -c -
    else
        printf '%s  %s\n' "$source_sha" "$1" | shasum -a 256 -c -
    fi
}

build_tlc() (
    if ! command -v ant >/dev/null 2>&1; then
        printf 'Apache Ant is required to build TLC on a cache miss.\n' >&2
        return 1
    fi
    # Stage in the cache directory so the final rename is atomic.
    build=$(mktemp -d "$cache/.build.XXXXXXXX")
    trap 'rm -rf "$build"' 0
    trap 'exit 1' HUP INT TERM
    archive="$build/tlaplus.tar.gz"
    curl -q --fail --silent --show-error --location --retry 2 -o "$archive" \
        "https://codeload.github.com/tlaplus/tlaplus/tar.gz/$revision"
    verify_source "$archive"
    tar -xf "$archive" -C "$build"
    tools="$build/tlaplus-$revision/tlatools/org.lamport.tlatools"
    started=$(date +%s)
    printf 'Building TLC from upstream commit %s\n' "$revision"
    # Upstream's dist target packages some test support classes.
    ant -noinput -nouserlib -noclasspath -f "$tools/customBuild.xml" \
        -Dgit.revision="$revision" -Dgit.shortRevision="$(printf '%.7s' "$revision")" \
        compile compile-test dist
    mv "$tools/dist/tla2tools.jar" "$jar"
    printf 'Built TLC in %s s\n' "$(( $(date +%s) - started ))"
)

prepare() {
    mkdir -p "$cache" .runs
    run=$(mktemp -d .runs/check.XXXXXXXX)
    trap 'rm -rf "$run"' 0
    trap 'exit 1' HUP INT TERM
    if [ -f "$jar" ]; then
        printf 'Using cached TLC for %s\n' "$revision"
    else
        build_tlc
    fi
}

# Each configuration's specification and checked properties are pinned, so
# dropping one from a .cfg fails here even when TLC still completes.
declared() {
    awk '$1 == "SPECIFICATION" { print "spec:" $2 }
         $1 ~ /^INVARIANTS?$/ { for (i = 2; i <= NF; i++) print "inv:" $i }
         $1 ~ /^PROPERT(Y|IES)$/ { for (i = 2; i <= NF; i++) print "prop:" $i }' "$1.cfg" |
        LC_ALL=C sort | tr '\n' ' ' | sed 's/ $//'
}

pinned() {
    while read -r cfg properties; do
        if [ "$cfg" = "$1" ]; then printf '%s\n' "$properties"; return 0; fi
    done <<'DECLARATIONS'
AdapterAdmission inv:Exclusion inv:FenceReplies inv:IndependentProgress spec:Spec
AdjacentApplyBase inv:Inv spec:Base
AdjacentApplyInduction inv:Inv spec:Induction
AdjacentApplyRun inv:Inv spec:Run
AdjacentApplyThreeBase inv:Inv spec:Base
AdjacentApplyThreeInduction inv:Inv spec:Induction
AdjacentApplyThreeRun inv:Inv spec:Run
BoundRealistic inv:SafeRelease spec:Spec
BoundWide inv:SafeRelease spec:Spec
CommittedClockCapFive inv:AtMostOnce inv:NeverAhead inv:PerInterval prop:Monotonic spec:CapFiveSpec
CommittedClockFractional inv:AtMostOnce inv:NeverAhead prop:Monotonic spec:Spec
CommittedClockInterval inv:AtMostOnce inv:NeverAhead inv:PerInterval prop:Monotonic spec:Spec
CommittedClockThree inv:AtMostOnce inv:NeverAhead prop:Monotonic spec:Spec
CommittedClockTwo inv:AtMostOnce inv:NeverAhead prop:Monotonic spec:Spec
DecisionRefinement inv:Guarantee inv:Inv prop:Persistence prop:Simulation spec:Spec
DelayedGrant inv:Guarantee inv:OwnTermGrant spec:Spec
DelayedSurrender inv:Guarantee inv:SingleRecovery spec:Spec
DeposedHeartbeat inv:Guarantee inv:OwnTermGrant spec:Spec
EarlyMajority inv:Guarantee spec:Spec
EpochAdmission inv:Guarantee spec:Spec
ExceptionTwo inv:NoDuplicatePhysical spec:Spec
FalseList inv:Guarantee spec:Spec
FollowerStorage inv:Guarantee spec:Spec
FreshContactProgress prop:Progress spec:Liveness
FreshContactSafety inv:ExactMatch inv:FreshBound spec:Safety
GrantRace inv:Agreement inv:Guarantee inv:LocalPins inv:OwnTermGrant inv:ProjectionInvariant spec:Spec
GrantRaceSafety inv:Guarantee spec:Spec
HigherTermOnly inv:Guarantee spec:Spec
InheritedGrant inv:Agreement inv:Guarantee inv:LocalPins inv:OwnTermGrant inv:ProjectionInvariant spec:Spec
InheritedMinority inv:Guarantee spec:Spec
JointAbort inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
JointBlocking inv:Guarantee spec:Spec
JointBlockingProjection inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
JointLeaderLoss inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
JointRecovery inv:Guarantee inv:SingleRecovery spec:Spec
JointTiming inv:Guarantee spec:Spec
KernelBase inv:Guarantee inv:Inv spec:Base
KernelInduction inv:Guarantee inv:Inv spec:Induction
KernelPairBase inv:Guarantee inv:Inv spec:Base
KernelPairInduction inv:Guarantee inv:Inv spec:Induction
KernelRun inv:Guarantee inv:Inv spec:Run
KernelSafety inv:Guarantee spec:Run
LeaderStorage inv:Guarantee spec:Spec
LossDrain inv:Guarantee spec:Spec
LossDrainTurnover inv:Guarantee spec:Spec
LossDrainTurnoverWake inv:Guarantee spec:Spec
LossDrainWake inv:Guarantee spec:Spec
MaintenanceInstall inv:Guarantee inv:LeaseUnchanged inv:SafePlannedShutdown spec:Spec
MaintenanceRaftTiming inv:ExactInstallation inv:Guarantee inv:SafePlannedShutdown spec:Spec
MajorityDrain inv:Guarantee spec:Spec
MajoritySilence inv:Guarantee spec:Spec
MinorityCommit inv:Guarantee spec:Spec
MixedAuthority inv:Guarantee spec:Spec
OrdinaryRenewal inv:Certified inv:Deadline spec:Spec
OverwrittenMinority inv:Guarantee prop:ProjectionStep spec:Spec
PinBase inv:Inv prop:Retention spec:Base
PinInduction inv:Inv prop:Retention spec:Induction
PrefixMatchBase inv:Inv spec:Base
PrefixMatchInduction inv:Inv spec:Induction
PrefixMatchRun inv:Inv spec:Run
PromiseTimingBase inv:Guarantee inv:Inv spec:Base
PromiseTimingInduction inv:Guarantee inv:Inv spec:Induction
PromiseTimingRun inv:Guarantee inv:Inv spec:Spec
PromiseTimingSafety inv:Guarantee spec:Spec
RaftProjection inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant spec:Spec
RaftProjectionFree inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
RaftProjectionPair inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
RaftProjectionPairSix inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
RaftSmallFree inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
RebootedMinority inv:Guarantee spec:Spec
RecoveryCrash inv:Guarantee inv:SingleRecovery spec:Spec
RecoveryCrashSafety inv:Guarantee spec:Spec
RecoveryJointBase inv:Guarantee inv:Inv inv:SingleRecovery spec:Base
RecoveryJointInduction inv:Guarantee inv:Inv inv:SingleRecovery spec:Induction
RecoveryJointRun inv:Guarantee inv:Inv inv:SingleRecovery spec:Run
RecoveryPairBase inv:Guarantee inv:Inv inv:SingleRecovery spec:Base
RecoveryPairInduction inv:Guarantee inv:Inv inv:SingleRecovery spec:Induction
RecoveryProofBase inv:Guarantee inv:Inv inv:SingleRecovery spec:Base
RecoveryProofInduction inv:Guarantee inv:Inv inv:SingleRecovery spec:Induction
RecoveryProofRun inv:Guarantee inv:Inv inv:SingleRecovery spec:Run
RecoveryProofSafety inv:Guarantee spec:Run
RecoverySingle inv:SingleRecovery spec:Run
RecoverySingleFence inv:Guarantee inv:NoCutCandidate inv:SingleRecovery spec:Base
RecoveryWeakCut inv:Guarantee inv:SingleRecovery spec:Run
RepeatedCarry inv:Guarantee spec:Spec
RepeatedCarrySoak inv:Guarantee spec:Spec
RetryLaterIndex inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
ReturnVoter inv:Guarantee inv:SingleRecovery spec:Spec
SameTickGrant inv:Agreement inv:Guarantee inv:LocalPins inv:OwnTermGrant inv:ProjectionInvariant spec:Spec
StaleGrant inv:Agreement inv:Guarantee inv:LocalPins inv:OwnTermGrant inv:ProjectionInvariant spec:Spec
StoreRefinement inv:Inv prop:Simulation spec:Spec
TargetPin inv:Guarantee spec:Spec
ThreeBlocking inv:Guarantee spec:Spec
TimingReal4 inv:ClockEnvelope inv:Guarantee spec:Spec
TimingReal4Base inv:Guarantee inv:Inv inv:TimingPermit spec:Base
TimingReal4Induction inv:Guarantee inv:Inv inv:TimingPermit spec:Induction
TimingWide4 inv:ClockEnvelope inv:Guarantee spec:Spec
TimingWide4Base inv:Guarantee inv:Inv inv:TimingPermit spec:Base
TimingWide4Induction inv:Guarantee inv:Inv inv:TimingPermit spec:Induction
TwoSplit inv:Guarantee inv:SingleRecovery spec:Spec
UnsealedFinal inv:Agreement inv:Guarantee inv:LocalPins inv:ProjectionInvariant prop:ProjectionStep spec:Spec
DECLARATIONS
    return 1
}

check() (
    name=$1
    module=$2
    mutation=$3
    expected=$4
    extra=${5:-}
    case "${suite:-one}" in
        positive) [ "$mutation" = none ] && [ "$expected" = pass ] || return 0 ;;
        mutations) [ "$mutation" != none ] || return 0 ;;
        witnesses) [ "$mutation" = none ] && [ "$expected" != pass ] || return 0 ;;
    esac
    if [ ! -f "$name.cfg" ] || [ ! -f "$module.tla" ]; then
        printf 'Missing TLC configuration or module: %s.cfg / %s.tla\n' "$name" "$module" >&2
        return 1
    fi
    actual=$(declared "$name")
    if ! expected_properties=$(pinned "$name") || [ "$actual" != "$expected_properties" ]; then
        printf 'Configuration %s.cfg declares "%s", pinned "%s"\n' "$name" "$actual" \
            "${expected_properties:-}" >&2
        return 1
    fi
    if [ "${inventory:-false}" = true ]; then
        printf 'lease-model::%s/%s/%s/%s%s\n' "$mode" "$name" "$mutation" "$expected" "${extra:+/$extra}"
        return 0
    fi
    cfg="$run/$name.cfg"
    log="$run/$name.log"
    rm -rf "$run/states"
    sed "s/^Mutation = .*/Mutation = \"$mutation\"/" "$name.cfg" > "$cfg"
    if [ -n "$extra" ]; then
        printf 'INVARIANT %s\n' "$extra" >> "$cfg"
    fi

    printf '\n%s (mutation=%s, expected=%s)\n' "$name" "$mutation" "$expected"
    status=0
    set --
    if [ "${LEASE_CONTINUE:-0}" = 1 ]; then set -- -continue; fi
    java -Djava.io.tmpdir="$run" "-Xmx${heap}g" -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers "$workers" \
        -metadir "$run/states" -config "$cfg" -noGenerateSpecTE "$@" "$module" \
        > "$log" 2>&1 || status=$?
    if [ "$expected" = pass ] && [ "$status" -eq 0 ] &&
        grep -q 'Model checking completed. No error has been found.' "$log"; then
        grep -E 'states generated|Finished in' "$log" | tail -n 2
    elif { [ "$status" -eq 12 ] || [ "$status" -eq 13 ] ||
           { [ "$status" -eq 0 ] && [ "${LEASE_CONTINUE:-0}" = 1 ]; }; } &&
        grep -Eq "((Invariant|Action property) $expected is violated(\.| by the initial state:)|Temporal property $expected was violated\.)" "$log" &&
        ! grep -q "TLC threw an unexpected exception" "$log"; then
        grep -E 'is violated|was violated|states generated|Finished in' "$log"
        if grep -q 'violated by the initial state:' "$log"; then
            printf 'Trace states: 1\n'
        else
            printf 'Trace states: %s\n' "$(grep -c '^State [0-9]' "$log")"
        fi
        if [ "${LEASE_TRACE:-0}" = 1 ]; then cat "$log"; fi
    else
        cat "$log" >&2
        printf 'Unexpected TLC result (exit %s)\n' "$status" >&2
        return 1
    fi
)

proofs() {
    check CommittedClockTwo CommittedClock none pass
    check CommittedClockThree CommittedClock none pass
    check CommittedClockInterval CommittedClock none pass
    check CommittedClockFractional CommittedClock none pass
    for mutation in reuse-baseline early-baseline undiscounted bare-applies charge-wake; do
        check CommittedClockTwo CommittedClock "$mutation" NeverAhead
    done
    check CommittedClockTwo CommittedClock skip-expected AtMostOnce
    check CommittedClockInterval CommittedClock one-cap-margin PerInterval
    check CommittedClockFractional CommittedClock round-up NeverAhead
    for mutation in no-barrier barrier-before-inherited straddle; do
        check CommittedClockThree CommittedClock "$mutation" pass
    done
    check CommittedClockThree CommittedClock none NoInheritedThenFresh NoInheritedThenFresh
    check CommittedClockTwo CommittedClock none NoLostThenFresh NoLostThenFresh
    check CommittedClockThree CommittedClock none NoCap NoCap
    check CommittedClockCapFive CommittedClock none NoTightMargin NoTightMargin
    for mutation in send-undurable stale-store; do
        check PrefixMatchRun PrefixMatch "$mutation" Inv
    done
    check AdjacentApplyRun AdjacentApply unbound-learn Inv
    for mode_name in Base Induction Run; do
        check "AdjacentApplyThree${mode_name}" AdjacentApply none pass
    done
    check LossDrainWake LossDrain none pass
    check LossDrainTurnoverWake LossDrain none pass
    for mutation in host-stamp follower-sign; do
        check LossDrain LossDrain "$mutation" Guarantee
    done
    for mutation in late-predecessor propose-before-apply no-barrier; do
        check LossDrain LossDrain "$mutation" pass
    done
    check LossDrainTurnover LossDrain none NoImmediateInheritedLoss NoImmediateInheritedLoss
    check LossDrainTurnover LossDrain rewait-inherited pass NoImmediateInheritedLoss
    for name in MaintenanceInstall MaintenanceRaftTiming; do
        for mutation in missing-shutdown-ack expired-shutdown-ack; do
            check "$name" "$name" "$mutation" SafePlannedShutdown
        done
    done
    check MaintenanceRaftTiming MaintenanceRaftTiming none NoPlannedShutdown NoPlannedShutdown
    check MixedAuthority RepeatedCarry none pass
    for mutation in renew-clears-maintenance omit-maintenance-check activation-crosses-loss; do
        check MixedAuthority RepeatedCarry "$mutation" Guarantee
    done
    for target in NoMixedAuthority NoMixedLoss; do
        check MixedAuthority RepeatedCarry none "$target" "$target"
    done
    check FreshContactSafety FreshContact none pass
    check FreshContactProgress FreshContact none pass
    for mutation in receipt-clock replay-contact reuse-round; do
        check FreshContactSafety FreshContact "$mutation" FreshBound
    done
    for mutation in probe-acks-loss stale-retry; do
        check FreshContactSafety FreshContact "$mutation" ExactMatch
    done
    for mutation in serialize-probe ignore-fresh; do
        check FreshContactProgress FreshContact "$mutation" Progress
    done
    for target in NoPrefixWhileDeferred NoContactExpires NoHealedRetry; do
        check FreshContactSafety FreshContact none "$target" "$target"
    done
    for mode_name in Base Induction Run; do
        check "AdjacentApply${mode_name}" AdjacentApply none pass
        check "PrefixMatch${mode_name}" PrefixMatch none pass
    done
    for mutation in forget-overwrite index-commit release-neighbor revoke-conflict; do
        check AdjacentApplyRun AdjacentApply "$mutation" Inv
    done
    for mutation in stale-match unbound-checkpoint index-match; do
        check PrefixMatchRun PrefixMatch "$mutation" Inv
    done
    for target in NoRetainedOverwrite NoConflictApplied NoAdjacentRetry; do
        check AdjacentApplyRun AdjacentApply none "$target" "$target"
    done
    check PrefixMatchRun PrefixMatch none NoDelayedMatch NoDelayedMatch
    check RepeatedCarry RepeatedCarry none pass
    for mutation in unscaled pin-on-commit commit-unmatched volatile-reservation; do
        check RepeatedCarry RepeatedCarry "$mutation" Guarantee
    done
    check RepeatedCarry RepeatedCarry none NoRepeatedCarryLoss NoRepeatedCarryLoss
    check MaintenanceRaftTiming MaintenanceRaftTiming none pass
    for mutation in forget-inherited-hold unscaled-maintenance; do
        check MaintenanceRaftTiming MaintenanceRaftTiming "$mutation" Guarantee
    done
    check MaintenanceRaftTiming MaintenanceRaftTiming replay-ack ExactInstallation
    for target in NoInheritedActivation NoReplayedOffer; do
        check MaintenanceRaftTiming MaintenanceRaftTiming none "$target" "$target"
    done
    check LossDrain LossDrain none pass
    check LossDrainTurnover LossDrain none pass
    for mutation in ignore-grant-cutoff skip-install-wait equal-rates omit-stop-tail \
        omit-wake-error reuse-clock-origin stale-sign; do
        check LossDrain LossDrain "$mutation" Guarantee
    done
    for target in NoTurnoverRace NoInheritedLoss; do
        check LossDrainTurnover LossDrain none "$target" "$target"
    done
    for target in NoRenewalTail NoGrantAfterCutoff; do
        check LossDrain LossDrain none "$target" "$target"
    done
    check MaintenanceInstall MaintenanceInstall none pass
    check MaintenanceInstall MaintenanceInstall commit-arms LeaseUnchanged
    check MaintenanceInstall MaintenanceInstall partial-ack LeaseUnchanged
    check MaintenanceInstall MaintenanceInstall ignore-tail Guarantee
    for target in NoCrashBeforeCommit NoCrashBeforeAck NoMaintenanceOutage NoMaintenanceTail; do
        check MaintenanceInstall MaintenanceInstall none "$target" "$target"
    done
    check OrdinaryRenewal OrdinaryRenewal none pass
    check OrdinaryRenewal OrdinaryRenewal receipt-clock Deadline
    check OrdinaryRenewal OrdinaryRenewal ignore-effective Certified
    check OrdinaryRenewal OrdinaryRenewal sign-inherited Certified
    for target in NoDelayed NoReorder NoInherited NoTermRetry NoCommittedBeforeReplyCrash \
        NoJointInFlight NoLearnerAfterRestart NoOverwrittenAfterRestart; do
        check OrdinaryRenewal OrdinaryRenewal none "$target" "$target"
    done
    for name in KernelBase KernelInduction KernelRun KernelPairBase KernelPairInduction; do
        check "$name" ReservationKernel none pass
    done
    check KernelRun ReservationKernel none NoPendingMembership NoPendingMembership
    check StoreRefinement StoreRefinement none pass
    check DecisionRefinement DecisionRefinement none pass
    check DecisionRefinement DecisionRefinement wrong-key-apply Persistence
    check AdapterAdmission AdapterAdmission none pass
    check AdapterAdmission AdapterAdmission serialize-probe IndependentProgress
    check AdapterAdmission AdapterAdmission write-held Exclusion
    check AdapterAdmission AdapterAdmission vote FenceReplies
    check AdapterAdmission AdapterAdmission covered-snapshot FenceReplies
    check AdapterAdmission AdapterAdmission none NoOtherProgress NoOtherProgress
    check EpochAdmission EpochAdmission none pass
    check EpochAdmission EpochAdmission none NoPromoted NoPromoted
    for mutation in ignore-epoch ignore-incarnation ignore-generation skip-revocations; do
        check EpochAdmission EpochAdmission "$mutation" Guarantee
    done
    check JointTiming JointTiming none pass
    check JointTiming JointTiming unscaled Guarantee
    check JointTiming JointTiming only-old Guarantee
    check JointTiming JointTiming one-short pass
    for mutation in reserve-over-pin timed-pin store-over-reserve unsealed insufficient-blockers \
        no-seal early-append expire-support old-only untagged carry-starts; do
        check KernelInduction ReservationKernel "$mutation" Inv
        check KernelSafety ReservationKernel "$mutation" Guarantee
    done

    for name in PinBase PinInduction; do
        check "$name" PinProof none pass
    done
    for mutation in volatile-pin forget-on-overwrite; do
        check PinInduction PinProof "$mutation" Retention
    done
    for mutation in reserve-over-pin store-over-reserve; do
        check PinInduction PinProof "$mutation" Inv
    done

    for name in RecoveryProofBase RecoveryProofInduction RecoveryProofRun RecoveryPairBase RecoveryPairInduction \
        RecoveryJointBase RecoveryJointInduction RecoveryJointRun; do
        check "$name" RecoveryProof none pass
    done
    check RecoveryJointRun RecoveryProof none NoJointStart NoJointStart
    check RecoveryWeakCut RecoveryProof none pass
    check RecoverySingleFence RecoveryProof none pass
    check RecoveryWeakCut RecoveryProof ignore-cut Guarantee
    for mutation in repeat-surrender forget-surrender missing-reply skip-recovery-wait joint-recovery false-list; do
        check RecoveryProofSafety RecoveryProof "$mutation" Guarantee
    done
    for mutation in missing-reply repeat-surrender forget-surrender; do
        check RecoverySingle RecoveryProof "$mutation" SingleRecovery
    done
    for name in PromiseTimingBase PromiseTimingInduction PromiseTimingRun; do
        check "$name" PromiseTiming none pass
    done
    check PromiseTimingSafety PromiseTiming unscaled-promise Guarantee
    check PromiseTimingSafety PromiseTiming one-short pass
    check PromiseTimingRun PromiseTiming none NoRelease NoRelease

    for name in TimingWide4 TimingReal4; do
        check "$name" HostTiming none pass TimingPermit
        check "${name}Base" HostTiming none pass
        check "${name}Induction" HostTiming none pass
        for mutation in short-wait no-latency late-watch unsafe-wake; do
            check "$name" HostTiming "$mutation" Guarantee
        done
    done
    for mutation in no-step sleep-stalls-watch resume-expired; do
        check TimingWide4 HostTiming "$mutation" Guarantee
    done
    for mutation in short-wait no-latency late-watch unsafe-wake no-step sleep-stalls-watch resume-expired; do
        check TimingWide4Induction HostTiming "$mutation" Inv
    done
    for name in BoundWide BoundRealistic; do
        check "$name" TimingBound none pass
        check "$name" TimingBound one-unit-short SafeRelease
    done
}

regressions() {
    for name in RaftProjection GrantRace InheritedGrant RebootedMinority LeaderStorage FollowerStorage \
        MinorityCommit DeposedHeartbeat DelayedGrant SameTickGrant; do
        check "$name" RaftLease none pass
    done
    check InheritedMinority RaftLease none NoInherited NoInherited
    check InheritedGrant RaftLease none NoReplaced NoReplaced
    check InheritedGrant RaftLease sign-inherited OwnTermGrant
    check DeposedHeartbeat RaftLease none NoDeposedAttempt NoDeposedAttempt
    check GrantRace RaftLease none NoRenewal NoRenewal
    check StaleGrant RaftLease none pass NoIsolatedGrant
    check StaleGrant RaftLease stale-sign NoIsolatedGrant NoIsolatedGrant
    check StaleGrant RaftLease stale-sign pass
    check SameTickGrant RaftLease none NoIsolatedGrant NoIsolatedGrant
    check SameTickGrant RaftLease none NoRenewal NoRenewal
    check SameTickGrant RaftLease none NoReplaced NoReplaced
    check RaftSmallFree RaftLease none pass
    check HigherTermOnly RaftLease none NoTermRiseWithoutVote NoTermRiseWithoutVote
    check RaftProjectionPair RaftLease none NoSecondLeader NoSecondLeader
    check RaftProjectionPairSix RaftLease none NoFollowerLossStore NoFollowerLossStore
    check OverwrittenMinority RaftLease none pass
    check JointAbort RaftLease none pass
    check JointAbort RaftLease none NoJointAbort NoJointAbort
    check JointBlocking RaftLease none pass
    check JointBlocking RaftLease joint-old-only Guarantee
    for name in JointBlockingProjection RetryLaterIndex UnsealedFinal JointLeaderLoss; do
        check "$name" RaftLease none pass
    done
    check RetryLaterIndex RaftLease none NoRetryAfterAbort NoRetryAfterAbort
    check UnsealedFinal RaftLease none NoUnsealedFinalAttempt NoUnsealedFinalAttempt
    check JointLeaderLoss RaftLease none NoReplaced NoReplaced
    check TargetPin RaftLease none NoUnrelatedCarry NoUnrelatedCarry
    check TargetPin RaftLease global-pin pass NoUnrelatedCarry
    check TargetPin RaftLease none NoTargetStopped NoTargetStopped
    check ThreeBlocking RaftLease none pass
    check ThreeBlocking RaftLease single-promise Guarantee
    check MajoritySilence RaftLease none pass NoMajorityPromise
    check MajoritySilence RaftLease promise-with-majority NoMajorityPromise NoMajorityPromise
    check MajorityDrain RaftLease none NoReplaced NoReplaced
    check MajorityDrain RaftLease none pass NoRefreshedStall
    check MajorityDrain RaftLease promise-with-majority NoRefreshedStall NoRefreshedStall
    while read -r name mutation; do
        check "$name" RaftLease "$mutation" Guarantee
    done <<'MUTATIONS'
InheritedMinority timed-pin
EarlyMajority legacy-gates
RebootedMinority volatile-pin
LeaderStorage leader-over-promise
FollowerStorage follower-over-promise
MinorityCommit commit-minority
GrantRaceSafety ignore-grant-cutoff
DeposedHeartbeat stale-append
DelayedGrant receipt-clock
MUTATIONS
    for name in ReturnVoter RecoveryCrash DelayedSurrender TwoSplit JointRecovery; do
        check "$name" RecoveryEpoch none pass
    done
    check ReturnVoter RecoveryEpoch none NoReturnedVoter NoReturnedVoter
    check RecoveryCrash RecoveryEpoch none NoRecoveredSnapshot NoRecoveredSnapshot
    check DelayedSurrender RecoveryEpoch none NoRecoveredSnapshot NoRecoveredSnapshot
    check TwoSplit RecoveryEpoch none NoContinuedSplit NoContinuedSplit
    check RecoveryCrashSafety RecoveryEpoch missing-reply Guarantee
    check RecoveryCrash RecoveryEpoch missing-reply SingleRecovery
    check FalseList RecoveryEpoch false-list Guarantee
    check ExceptionTwo RecoveryEpoch false-list NoDuplicatePhysical
    check JointRecovery RecoveryEpoch joint-recovery Guarantee
    check TimingWide4 HostTiming none NoAwakeReplacement NoAwakeReplacement
}

run_suite() (
    suite=$1
    proofs
    regressions
)

dispatch() {
    mode=$1
    case "$mode" in
        fast) run_suite positive; run_suite mutations; run_suite witnesses ;;
        full) dispatch proofs; dispatch projection ;;
        proofs) run_suite positive ;;
        projection)
            check RaftProjectionFree RaftLease none pass
            check RaftProjectionPair RaftLease none pass
            check RaftProjectionPairSix RaftLease none pass
            ;;
        mutations|witnesses) run_suite "$mode" ;;
        soak) check RepeatedCarrySoak RepeatedCarry none pass ;;
        one) shift; check "$@" ;;
    esac
}

inventory=false
case "${1:-fast}" in
    tlc-revision) printf '%s\n' "$revision" ;;
    inventory)
        inventory=true
        dispatch proofs
        dispatch projection
        dispatch mutations
        dispatch witnesses
        ;;
    fast|full|proofs|projection|mutations|witnesses|soak)
        prepare
        dispatch "${1:-fast}"
        ;;
    one)
        [ "$#" -ge 5 ] && [ "$#" -le 6 ] || exit 2
        prepare
        dispatch "$@"
        ;;
    *) printf 'Usage: %s [fast|full|proofs|projection|mutations|witnesses|soak|inventory|tlc-revision|one NAME MODULE MUTATION EXPECTED [INVARIANT]]\n' "$0" >&2
       exit 2 ;;
esac
