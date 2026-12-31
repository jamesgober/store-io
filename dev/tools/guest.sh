#!/usr/bin/env bash
# Runs a guest's checks on a fresh disk image, and once more, on another fresh
# one, when the guest's disk stood still: a request the guest's kernel had
# handed over and the disk never completed (disk-still.sh), with no test
# failed before. Nothing else is run again, and a second time is a failure.
# The job's summary says how often the guest was started, and why.
#
# Usage: guest.sh <name> <disk image> <bytes> <log> <command...>
set -uo pipefail
name=$1 image=$2 bytes=$3 log=$4
shift 4
summary=${GITHUB_STEP_SUMMARY:-/dev/null}
for start in 1 2; do
  rm -f "$image"
  truncate -s "$bytes" "$image" || exit 1
  "$@" 2>&1 | tee "$log"
  if grep -q ": all passed" "$log"; then
    echo "$name: guest started $start time(s), all passed" | tee -a "$summary"
    exit 0
  fi
  still=$(grep -m 1 -o "^DISK STANDS STILL: .*" "$log") || still=
  if [ -z "$still" ]; then
    echo "$name: guest started $start time(s), failed" | tee -a "$summary"
    exit 1
  fi
  echo "$name: guest start $start: ${still%$'\r'}" | tee -a "$summary"
  if grep -qE "^test .*FAILED|^test result: FAILED" "$log"; then
    echo "$name: and a test had failed: not started again" | tee -a "$summary"
    exit 1
  fi
done
echo "$name: the disk stood still twice, failed" | tee -a "$summary"
exit 1
