#!/usr/bin/env bash
# G13a on a fresh ext4 file system on one device; for the CI runner, the
# device's contents are lost. Fails on any verdict but PASS, and when the run
# gave none.
#
# Usage: g13a.sh <device> <report directory>
set -eu
dev=$1
out=$2
bin=${G13A_BIN:-harness/target/release/store-io-harness}
grep -qx "write back" "/sys/block/$(basename "$dev")/queue/write_cache"
lscpu | grep 'Model name' || true
uname -r
sudo mkfs.ext4 -q -m 0 -b 4096 -E lazy_itable_init=0,lazy_journal_init=0 "$dev"
sudo mkdir -p /mnt/g13a
sudo mount "$dev" /mnt/g13a
sudo chown "$(id -u):$(id -g)" /mnt/g13a
"$bin" g13a --secs 3 --tier uring --settle 0 --dir /mnt/g13a --out "$out"
sudo umount /mnt/g13a
f=$(ls "$out"/*-g13a.md)
sed -n '/^| N |/,/^$/p;/^| gate |/,/^$/p;/^## Anomalies/,/^## /p' "$f"
grep -q "every measurement completed and every integrity check passed" "$f"
grep -qE '^\| G13a \|.*\| PASS \|$' "$f"
