#!/usr/bin/env bash
# CI: the phases of tests/stacks.rs on devices built for them, all on loop
# devices over files in a folder of its own. Never run this on a machine
# that is not thrown away afterwards: it makes and removes md arrays and
# device-mapper targets by name.
#
# Usage: bash dev/tools/stacks.sh <full-ext4|full-xfs|thin|md|unreadable|flakey>...
#        (as a user who may use sudo; the tests are built before)
set -euo pipefail
[ "${GITHUB_ACTIONS:-}" = true ] || { echo "for a CI runner only"; exit 2; }
work=${RUNNER_TEMP:?}/stacks
mnt=/mnt/sio-stacks
mkdir -p "$work"
sudo mkdir -p "$mnt"
export STORE_IO_STACK_DIR=$mnt
export STORE_IO_STACK_ACKS=$work/acks STORE_IO_STACK_STOP=$work/stop
loops=()

say() { echo "== $*"; }
# One phase, which has to be there: a name that no test has runs nothing,
# and that is no pass.
phase() {
  cargo test --test stacks -- --ignored --exact "$1" --nocapture | tee "$work/$1.out" || return 1
  grep -q '^test result: ok\. 1 passed' "$work/$1.out" || { echo "$1 did not run"; return 1; }
}

# A loop device over a new file: `loop <name> <size>`, its node in $dev.
loop() {
  rm -f "$work/$1"
  truncate -s "$2" "$work/$1"
  dev=$(sudo losetup --show -f "$work/$1")
  loops+=("$dev")
}
mounted() { # <fs> <device> [mkfs options]
  local fs=$1 on=$2
  shift 2
  sudo mkfs."$fs" -q "$@" "$on"
  sudo mount "$on" "$mnt"
  sudo chown "$(id -u):$(id -g)" "$mnt"
}
gone() {
  mountpoint -q "$mnt" && { sudo umount "$mnt" || sudo umount -l "$mnt"; }
  for t in sio-user sio-hog sio-snap sio-thin sio-pool sio-meta sio-data sio-flakey; do
    if sudo dmsetup info "$t" > /dev/null 2>&1; then sudo dmsetup remove --retry "$t"; fi
  done
  for d in "${loops[@]}"; do sudo losetup -d "$d"; done
  loops=()
  rm -f "$STORE_IO_STACK_ACKS" "$STORE_IO_STACK_STOP"
}
# Until the writer has <n> writes acknowledged (60 s at most).
acked() {
  for _ in $(seq 1 120); do
    if [ -f "$STORE_IO_STACK_ACKS" ] && [ "$(wc -l < "$STORE_IO_STACK_ACKS")" -ge "$1" ]; then return 0; fi
    kill -0 "$writer" 2> /dev/null || { echo "the writer ended early"; return 1; }
    sleep 0.5
  done
  echo "no $1 acknowledged writes in a minute"
  return 1
}
swap_table() { # <name> <table>: in the place of the one in use
  echo "$2" | sudo dmsetup load "$1"
  sudo dmsetup suspend --nolockfs --noflush "$1"
  sudo dmsetup resume "$1"
}

full() {
  say "$1 without a free block"
  loop disk 1G
  if [ "$1" = ext4 ]; then mounted ext4 "$dev" -m 0; else mounted xfs "$dev"; fi
  phase stack_full
  gone
}

# A thin pool with less room than its volumes say. A snapshot makes every
# overwrite take a new block; a second volume uses up what is left.
thin() {
  say "an exhausted thin pool"
  loop meta 64M
  local meta=$dev
  loop data 512M
  local data=$dev sectors pool
  sectors=$(sudo blockdev --getsz "$data")
  sudo dd if=/dev/zero of="$meta" bs=4096 count=1 status=none
  pool() { echo "0 $1 thin-pool $meta $data 128 0 2 skip_block_zeroing error_if_no_space"; }
  # The last 64 MiB of the data device are kept for the repair.
  local little=$((sectors - 131072))
  pool "$little" | sudo dmsetup create sio-pool
  sudo dmsetup message /dev/mapper/sio-pool 0 "create_thin 0"
  sudo dmsetup message /dev/mapper/sio-pool 0 "create_thin 1"
  echo "0 2097152 thin /dev/mapper/sio-pool 0" | sudo dmsetup create sio-user
  echo "0 2097152 thin /dev/mapper/sio-pool 1" | sudo dmsetup create sio-hog
  mounted ext4 /dev/mapper/sio-user -E lazy_itable_init=0,lazy_journal_init=0
  STORE_IO_STACK_REASON="AllocatingLayer" phase stack_probe
  STORE_IO_STACK_ENDS=failure phase stack_write &
  writer=$!
  acked 200
  sudo dmsetup suspend sio-user
  sudo dmsetup message /dev/mapper/sio-pool 0 "create_snap 2 0"
  sudo dmsetup resume sio-user
  sudo dd if=/dev/zero of=/dev/mapper/sio-hog bs=64K oflag=direct status=none || true
  sudo dmsetup status sio-pool
  # The writer may have been round its whole region meanwhile, each block
  # its own again: a second snapshot, with nothing left, stops its next
  # write wherever it is.
  sudo dmsetup suspend --nolockfs sio-user
  sudo dmsetup message /dev/mapper/sio-pool 0 "create_snap 3 0"
  sudo dmsetup resume sio-user
  wait "$writer"
  sudo umount "$mnt" || sudo umount -l "$mnt"
  # Room again, and the volume that held the snapshot's blocks gone.
  sudo dmsetup remove --retry sio-hog
  swap_table sio-pool "$(pool "$sectors")"
  sudo dmsetup message /dev/mapper/sio-pool 0 "delete 1"
  sudo dmsetup status sio-pool
  sudo e2fsck -fy /dev/mapper/sio-user || [ $? -le 1 ]
  sudo mount /dev/mapper/sio-user "$mnt"
  phase stack_verify
  gone
}

array() { # <what> <expected reasons> <mdadm options...>
  local what=$1 want=$2 all=()
  shift 2
  say "md: $what"
  for n in 0 1 2; do
    loop "md$n" 256M
    all+=("$dev")
  done
  sudo mdadm --create /dev/md/sio --run --force --assume-clean --homehost=any \
    "$@" --raid-devices=3 "${all[@]}"
  local md
  md=$(readlink -f /dev/md/sio)
  cat "/sys/block/$(basename "$md")/md/level" "/sys/block/$(basename "$md")/md/consistency_policy"
  mounted ext4 "$md"
  STORE_IO_STACK_REASON=$want phase stack_probe
  if [ "$what" != raid0 ]; then
    # A disk lost while a store writes: nothing fails, nothing is lost.
    STORE_IO_STACK_ENDS=stop phase stack_write &
    writer=$!
    acked 200
    sudo mdadm "$md" --fail "${all[1]}"
    acked "$(($(wc -l < "$STORE_IO_STACK_ACKS") + 200))"
    touch "$STORE_IO_STACK_STOP"
    wait "$writer"
    sudo umount "$mnt"
    sudo mount "$md" "$mnt"
    phase stack_verify
  fi
  sudo umount "$mnt"
  sudo mdadm --stop "$md"
  sudo mdadm --zero-superblock "${all[@]}"
  gone
}
md() {
  array raid0 "-ParityWriteHole" --level=0
  array raid1 "-ParityWriteHole" --level=1
  array "raid5, no journal" "ParityWriteHole" --level=5 --consistency-policy=resync
  array "raid5, partial parity log" "-ParityWriteHole" --level=5 --consistency-policy=ppl
}

# Two blocks that cannot be read, though writes over them succeed
# (dm-flakey's error_reads on those blocks alone), then read again.
unreadable() {
  say "unreadable sectors"
  loop disk 512M
  local sectors at bad table next mark
  sectors=$(sudo blockdev --getsz "$dev")
  echo "0 $sectors linear $dev 0" | sudo dmsetup create sio-flakey
  mounted ext4 /dev/mapper/sio-flakey
  phase stack_marks
  sudo umount "$mnt"
  bad=()
  for mark in SIO-UNREADABLE-PAGE-HERE SIO-UNREADABLE-SLOT-HERE; do
    at=$(sudo python3 - "$dev" "$mark" << 'EOF'
import sys
found, at = [], 0
with open(sys.argv[1], "rb") as disk:
    while block := disk.read(4096):
        if sys.argv[2].encode() in block:
            found.append(at * 8)
        at += 1
if len(found) != 1:
    sys.exit(f"{sys.argv[2]} is in the blocks at {found}")
print(found[0])
EOF
    )
    bad+=("$at")
  done
  table= next=0
  for at in $(printf '%s\n' "${bad[@]}" | sort -n); do
    [ "$at" = "$next" ] || table+="$next $((at - next)) linear $dev $next"$'\n'
    table+="$at 8 flakey $dev $at 0 3600 1 error_reads"$'\n'
    next=$((at + 8))
  done
  table+="$next $((sectors - next)) linear $dev $next"
  swap_table sio-flakey "$table"
  sudo dmsetup table sio-flakey
  sudo mount /dev/mapper/sio-flakey "$mnt"
  phase stack_unreadable
  sudo umount "$mnt"
  swap_table sio-flakey "0 $sectors linear $dev 0"
  sudo mount /dev/mapper/sio-flakey "$mnt"
  phase stack_rewritten
  gone
}

# Writes fail, reads go on (dm-flakey): unlike dm-error, the store could
# read back whatever it asked for, and must not take that for a success.
flakey() {
  say "writes that fail while reads work"
  loop disk 512M
  local sectors
  sectors=$(sudo blockdev --getsz "$dev")
  echo "0 $sectors linear $dev 0" | sudo dmsetup create sio-flakey
  mounted ext4 /dev/mapper/sio-flakey
  STORE_IO_STACK_ENDS=failure phase stack_write &
  writer=$!
  acked 200
  swap_table sio-flakey "0 $sectors flakey $dev 0 0 3600 1 error_writes"
  wait "$writer"
  swap_table sio-flakey "0 $sectors linear $dev 0"
  sudo umount "$mnt" || sudo umount -l "$mnt"
  sudo e2fsck -fy /dev/mapper/sio-flakey || [ $? -le 1 ]
  sudo mount /dev/mapper/sio-flakey "$mnt"
  phase stack_verify
  gone
}

for what in "$@"; do
  case $what in
    full-ext4) full ext4 ;;
    full-xfs) full xfs ;;
    thin | md | unreadable | flakey) "$what" ;;
    *) echo "no such stack: $what"; exit 2 ;;
  esac
  echo "stack $what: passed"
done
