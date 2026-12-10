#!/bin/sh
set -eu
cd "$(dirname "$0")"

asset=839645666
sha=28db9aefb82351b746c3d87cfab58a9c82ae704ebcc9ee7544b79e68462d6f1b
cache=${LEASE_CACHE_DIR:-.cache}
jar="$cache/tlc-asset-$asset.jar"
workers=${LEASE_WORKERS:-2}
heap=${LEASE_HEAP_GB:-1}
case "$workers" in 1|2|3|4|5|6) ;; *) exit 2 ;; esac
case "$heap" in 1|2|3|4|5|6|7|8) ;; *) exit 2 ;; esac

verify() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s  %s\n' "$sha" "$1" | sha256sum -c -
    else
        printf '%s  %s\n' "$sha" "$1" | shasum -a 256 -c -
    fi
}

prepare() {
    mkdir -p "$cache" .runs
    run=$(mktemp -d .runs/check.XXXXXXXX)
    trap 'rm -rf "$run"' 0
    trap 'exit 1' HUP INT TERM
    if [ ! -f "$jar" ]; then
        curl -q --fail --location --retry 2 -H 'Accept: application/octet-stream' \
            -o "$run/tla2tools.jar" \
            "https://api.github.com/repos/tlaplus/tlaplus/releases/assets/$asset"
        verify "$run/tla2tools.jar"
        mv "$run/tla2tools.jar" "$jar"
    fi
    verify "$jar"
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
BoundRealistic inv:SafeRelease spec:Spec
BoundWide inv:SafeRelease spec:Spec
DecisionRefinement inv:Guarantee inv:Inv prop:Persistence prop:Simulation spec:Spec
DelayedGrant inv:Guarantee inv:OwnTermGrant spec:Spec
DelayedSurrender inv:Guarantee inv:SingleRecovery spec:Spec
DeposedHeartbeat inv:Guarantee inv:OwnTermGrant spec:Spec
EarlyMajority inv:Guarantee spec:Spec
EpochAdmission inv:Guarantee spec:Spec
ExceptionTwo inv:NoDuplicatePhysical spec:Spec
FalseList inv:Guarantee spec:Spec
FollowerStorage inv:Guarantee spec:Spec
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
MajorityDrain inv:Guarantee spec:Spec
MajoritySilence inv:Guarantee spec:Spec
MinorityCommit inv:Guarantee spec:Spec
OrdinaryRenewal inv:Certified inv:Deadline spec:Spec
OverwrittenMinority inv:Guarantee prop:ProjectionStep spec:Spec
PinBase inv:Inv prop:Retention spec:Base
PinInduction inv:Inv prop:Retention spec:Induction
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
        grep -Eq "(Invariant|Action property) $expected is violated(\.| by the initial state:)" "$log" &&
        ! grep -q "TLC threw an unexpected exception" "$log"; then
        grep -E 'is violated|states generated|Finished in' "$log"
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
        full)
            run_suite positive
            check RaftProjectionFree RaftLease none pass
            check RaftProjectionPair RaftLease none pass
            check RaftProjectionPairSix RaftLease none pass
            ;;
        mutations|witnesses) run_suite "$mode" ;;
        one) shift; check "$@" ;;
    esac
}

inventory=false
case "${1:-fast}" in
    inventory)
        inventory=true
        dispatch full
        dispatch mutations
        dispatch witnesses
        ;;
    fast|full|mutations|witnesses)
        prepare
        dispatch "${1:-fast}"
        ;;
    one)
        [ "$#" -ge 5 ] && [ "$#" -le 6 ] || exit 2
        prepare
        dispatch "$@"
        ;;
    *) printf 'Usage: %s [fast|full|mutations|witnesses|inventory|one NAME MODULE MUTATION EXPECTED [INVARIANT]]\n' "$0" >&2
       exit 2 ;;
esac
