#!/usr/bin/env bash
set -euo pipefail

seed=${CANAVERAL_TEST_SEED:?Set CANAVERAL_TEST_SEED to a u64}
summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
runs=${CANAVERAL_REPEAT_RUNS:-3}
status=0

record() {
  local name=$1
  shift
  echo "Core soak: $name (seed $seed)"
  if "$@"; then
    echo "- $name passed (seed $seed)" >> "$summary"
  else
    status=1
    echo "- $name failed (seed $seed)" >> "$summary"
  fi
}

# Write the seed before the work, including when a job-level timeout interrupts it.
echo "Core soak seed $seed" >> "$summary"
cargo build -p canaveral-cli --locked

for ((iteration = 1; iteration <= runs; ++iteration)); do
  record "Store run $iteration" cargo test -p canaveral-store --locked
  record "Daemon run $iteration" cargo test -p canaverald -p canaveral-cli --locked
done
record "Seeded crash-window soak" cargo test -p canaveral-store --locked --lib tests::seeded_crash_soak -- --ignored --exact --nocapture
record "Seeded replication soak" cargo test -p canaveral-store --release --all-features --locked --lib replication::tests::seeded_replication_soak -- --ignored --exact --nocapture
record "Store proposal measurement" cargo test -p canaveral-store --locked --lib tests::measure_durable_proposals -- --ignored --exact --nocapture
record "Store integrity measurement" cargo test -p canaveral-store --locked --lib tests::measure_quick_check -- --ignored --exact --nocapture
exit "$status"
