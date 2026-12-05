#!/bin/sh
set -eu
cd "$(dirname "$0")"

version=1.8.0
sha=05d7411488abe0abaa2a9f6c8cbb2a1cfa5003e25775b3b8e4c80999bb32f63e
jar=".cache/tla2tools-$version.jar"

verify() {
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s  %s\n' "$sha" "$1" | sha256sum -c -
    else
        printf '%s  %s\n' "$sha" "$1" | shasum -a 256 -c -
    fi
}

mkdir -p .cache .runs
run=$(mktemp -d .runs/check.XXXXXXXX)
trap 'rm -rf "$run"' 0
trap 'exit 1' HUP INT TERM
if [ ! -f "$jar" ]; then
    curl --fail --location --retry 2 -o "$run/tla2tools.jar" \
        "https://github.com/tlaplus/tlaplus/releases/download/v$version/tla2tools.jar"
    verify "$run/tla2tools.jar"
    mv "$run/tla2tools.jar" "$jar"
fi
verify "$jar"

check() {
    name=$1
    module=$2
    mutation=$3
    expected=$4
    extra=${5:-}
    cfg="$run/$name.cfg"
    log="$run/$name.log"
    sed "s/^Mutation = .*/Mutation = \"$mutation\"/" "$name.cfg" > "$cfg"
    if [ -n "$extra" ]; then
        printf 'INVARIANT %s\n' "$extra" >> "$cfg"
    fi

    printf '\n%s (mutation=%s, expected=%s)\n' "$name" "$mutation" "$expected"
    status=0
    java -Djava.io.tmpdir="$run" -Xmx1g -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers 2 \
        -metadir "$run/states" -config "$cfg" -noGenerateSpecTE "$module" \
        > "$log" 2>&1 || status=$?
    if [ "$expected" = pass ] && [ "$status" -eq 0 ] &&
        grep -q 'Model checking completed. No error has been found.' "$log"; then
        grep -E 'states generated|Finished in' "$log" | tail -n 2
    elif [ "$status" -eq 12 ] &&
        grep -Fq "Invariant $expected is violated." "$log"; then
        grep -E 'is violated|states generated|Finished in' "$log"
        if [ "${LEASE_TRACE:-0}" = 1 ]; then cat "$log"; fi
    else
        cat "$log" >&2
        printf 'Unexpected TLC result (exit %s)\n' "$status" >&2
        return 1
    fi
}

fast() {
    for name in One Two Three Joint; do check "$name" Authority none pass; done
    for name in Timing Maintenance Return Promise; do check "$name" Timing none pass; done
    check Three Authority release-ack QuorumExclusion
    check Joint Authority unsealed RetiredView
    check Three Authority deposed TermFence
    check Timing Timing no-leader-wait NoReplacedRunner
    check Timing Timing no-margin NoReplacedRunner
    check Timing Timing no-stop-tail NoReplacedRunner
    check Maintenance Timing forget-maintenance NoReplacedRunner
    check Return Timing receipt-clock FreshReply
    check Return Timing ignore-incarnation FreshReply
    check Return Timing skip-revocations CurrentRevocations
    check Three Authority none NoStagger NoStagger
    check Joint Authority none NoJoint NoJoint
    check Joint Authority none NoRemovedPromise NoRemovedPromise
    check Three Authority none NoDeposedHeartbeat NoDeposedHeartbeat
    check Two Authority none NoTwoNodePromise NoTwoNodePromise
    check Three Authority none NoFlap NoFlap
    check Timing Timing none NoSlowStop NoSlowStop
    check Timing Timing none NoReplacement NoReplacement
    check Timing Timing none NoWakeAfterDeadline NoWakeAfterDeadline
    check Timing Timing none NoHungStop NoHungStop
    check Timing Timing none NoHostCrash NoHostCrash
    check Return Timing none NoLateReply NoLateReply
    check Return Timing none NoDuplicate NoDuplicate
    check Promise Timing none NoPromiseCarry NoPromiseCarry
    check Return Timing none NoReincarnatedReply NoReincarnatedReply
    check Return Timing none NoMissedRevocation NoMissedRevocation
    check Maintenance Timing none NoUncommittedCrash NoUncommittedCrash
    check Maintenance Timing none NoUnseenCommit NoUnseenCommit
    check Maintenance Timing none NoMaintenanceStop NoMaintenanceStop
    check Maintenance Timing none NoPlannedDown NoPlannedDown
}

case "${1:-fast}" in
    fast) fast ;;
    full) fast; check TimingWide Timing none pass; check MaintenanceWide Timing none pass ;;
    one)
        [ "$#" -ge 5 ] && [ "$#" -le 6 ] || exit 2
        shift
        check "$@"
        ;;
    *) printf 'Usage: %s [fast|full|one NAME MODULE MUTATION EXPECTED [INVARIANT]]\n' "$0" >&2
       exit 2 ;;
esac
