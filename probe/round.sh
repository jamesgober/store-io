#!/usr/bin/env bash
# One round in a virtme-ng guest, as dev/tools/kernel-check.sh: a fresh ext4
# on the attached disk, a load, umount. Every step has a limit and explains
# itself when it does not end.
#
# Usage: round.sh <repo> <host user home> <disk bytes> <tests|plain>
set -u
repo=$1 home=$2 bytes=$3 load=$4
export RUSTUP_HOME="$home/.rustup" CARGO_HOME="$home/.cargo"
export PATH="$CARGO_HOME/bin:$PATH" RUSTFLAGS="-D warnings" CARGO_INCREMENTAL=0
disk=
modprobe nvme 2>&1; modprobe virtio_scsi 2>&1; modprobe sd_mod 2>&1
for _ in $(seq 25); do
  for b in /sys/block/*; do
    case "$(basename "$b")" in loop*|ram*|zram*) continue ;; esac
    [ "$(( $(cat "$b/size") * 512 ))" = "$bytes" ] && disk=$(basename "$b")
  done
  [ -z "$disk" ] || break
  sleep 0.2
done
echo "disk $disk"
[ -n "$disk" ] || { echo "RESULT no disk"; exit 1; }
cd "$repo"
dir=/tmp/sio
mkdir -p $dir
step() { # name, seconds, command...
  local name=$1 secs=$2; shift 2
  bash probe/run-limited.sh "$secs" "$disk" $dir "$@"
  local code=$?
  [ $code = 0 ] && return
  echo "RESULT step $name ended with $code, up $(cut -d' ' -f1 /proc/uptime) s"
  tail -60 /dev/shm/log 2>/dev/null
  exit 1
}
export STORE_IO_TEST_DIR=$dir HOME=$dir TMPDIR=$dir
step mkfs 60 mkfs.ext4 -q -F -b 4096 "/dev/$disk"
step mount 60 mount "/dev/$disk" $dir
if [ "$load" = tests ]; then
  step load 120 bash -c 'cargo test --offline --features engine --test native -- --nocapture > /dev/shm/log 2>&1'
else
  # No store-io: synced writes on two threads, and small files made, synced,
  # renamed and removed beside them.
  step load 120 bash -c '
    fio --name=w --directory=/tmp/sio --size=64m --bs=4k --rw=randwrite --direct=1 \
      --ioengine=psync --fdatasync=1 --numjobs=2 --time_based --runtime=6 > /dev/shm/log 2>&1 &
    f=$!
    while kill -0 $f 2>/dev/null; do
      dd if=/dev/zero of=/tmp/sio/a bs=64k count=4 conv=fsync 2>/dev/null
      mv /tmp/sio/a /tmp/sio/b; sync /tmp/sio; rm /tmp/sio/b
    done
    wait $f'
fi
echo "load done, up $(cut -d' ' -f1 /proc/uptime) s"
step umount 60 umount $dir
echo "RESULT round done"
