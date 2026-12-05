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
    set --
    if [ "${LEASE_CONTINUE:-0}" = 1 ]; then set -- -continue; fi
    java -Djava.io.tmpdir="$run" -Xmx1g -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers 2 \
        -metadir "$run/states" -config "$cfg" -noGenerateSpecTE "$@" "$module" \
        > "$log" 2>&1 || status=$?
    if [ "$expected" = pass ] && [ "$status" -eq 0 ] &&
        grep -q 'Model checking completed. No error has been found.' "$log"; then
        grep -E 'states generated|Finished in' "$log" | tail -n 2
    elif { [ "$status" -eq 12 ] ||
           { [ "$status" -eq 0 ] && [ "${LEASE_CONTINUE:-0}" = 1 ]; }; } &&
        grep -Fq "Invariant $expected is violated." "$log"; then
        grep -E 'is violated|states generated|Finished in' "$log"
        printf "Trace states: %s\n" "$(grep -c '^State [0-9]' "$log")"
        if [ "${LEASE_TRACE:-0}" = 1 ]; then cat "$log"; fi
    else
        cat "$log" >&2
        printf 'Unexpected TLC result (exit %s)\n' "$status" >&2
        return 1
    fi
}

fast() {
    for name in Free Core Margins StopTail WaitAfterElection OldTerm PreOpen ReleaseAck \
        PromiseTail Volatile OnePromise JointLoss Untagged Removed Delayed OldIncarnation \
        Readmission MaintenanceHold MaintenanceCrash Planned Stagger Expired Replay Repeat \
        RepeatedCarry Reordered Placement SleepLoss Skew Expand; do
        check "$name" Lease none pass
    done

    while read -r name mutation; do
        check "$name" Lease "$mutation" Guarantee
    done <<'MUTATIONS'
ReleaseAck release-ack
PromiseTail promise-no-tail
Volatile volatile-lock
OldTerm old-term
WaitAfterElection no-wait
Margins no-drift
StopTail no-stop-tail
Delayed receipt-clock
OldIncarnation ignore-inc
PreOpen pre-open
JointLoss old-only
Untagged untagged
MaintenanceHold forget-maintenance
Readmission skip-revocations
OnePromise one-promise
MUTATIONS

    while read -r name witness; do
        check "$name" Lease none "$witness" "$witness"
    done <<'WITNESSES'
Stagger NoStagger
Skew NoSlowStop
JointLoss NoJoint
Removed NoRemoved
Replay NoRenewalReplay
OldTerm NoDeposed
MaintenanceCrash NoMaintenanceCrash
Planned NoPlannedStop
Readmission NoMissed
Expired NoExpired
Repeat NoOneWay
Repeat NoRepeated
RepeatedCarry NoCarriedAgain
Reordered NoReordered
Placement NoPlacement
SleepLoss NoSafeWake
Expand NoGrowth
WITNESSES
}

case "${1:-fast}" in
    fast) fast ;;
    full)
        fast
        check FreeThree Lease none pass
        check PromiseWindow Lease none pass
        check CoreWide12 Lease none pass
        ;;
    one)
        [ "$#" -ge 5 ] && [ "$#" -le 6 ] || exit 2
        shift
        check "$@"
        ;;
    *) printf 'Usage: %s [fast|full|one NAME MODULE MUTATION EXPECTED [INVARIANT]]\n' "$0" >&2
       exit 2 ;;
esac
