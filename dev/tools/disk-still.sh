#!/usr/bin/env bash
# Whether a disk stood still between two moments: requests in flight at both,
# and none completed between them. The kernel counts a request in flight once
# it has been handed over, so one a program lost is not among them: this is
# about the disk, never about the program. Prints the finding and succeeds
# when it stood still; prints nothing and fails when it did not, or when a
# file cannot be read.
#
# Usage: disk-still.sh <before> <after>, each a directory holding the disk's
# `inflight` and `stat` as /sys/block/<disk> had them at that moment.
set -eu
in_flight() { awk 'NF >= 2 { print $1 + $2; f = 1 } END { exit !f }' "$1/inflight"; }
# Requests, merges, sectors and time of its reads and writes, and its flushes
# where the kernel counts them (5.5).
completed() {
  awk 'NF >= 11 { print $1, $2, $3, $4, $5, $6, $7, $8, $16; f = 1 } END { exit !f }' "$1/stat"
}
was=$(in_flight "$1")
is=$(in_flight "$2")
before=$(completed "$1")
after=$(completed "$2")
if [ "$was" -eq 0 ] || [ "$is" -eq 0 ] || [ "$before" != "$after" ]; then exit 1; fi
echo "DISK STANDS STILL: $is requests in flight and none completed"
