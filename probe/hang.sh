#!/usr/bin/env bash
# In a virtme-ng guest, as dev/tools/kernel-check.sh: the end-to-end tests on
# a fresh ext4, again and again until <seconds> are over. When a round does
# not end, says what each thread waits for and whether the disk still
# answers, then gives up.
#
# Usage: hang.sh <repo> <host user home> <disk bytes> <seconds> [test filter...]
set -eu
repo=$1 home=$2 bytes=$3 secs=$4
shift 4
export RUSTUP_HOME="$home/.rustup" CARGO_HOME="$home/.cargo"
export PATH="$CARGO_HOME/bin:$PATH" RUSTFLAGS="-D warnings" CARGO_INCREMENTAL=0
disk=
for b in /sys/block/*; do
  case "$(basename "$b")" in loop*|ram*|zram*) continue ;; esac
  if [ "$(( $(cat "$b/size") * 512 ))" = "$bytes" ]; then
    [ -z "$disk" ] || { echo "two disks"; exit 1; }
    disk=$(basename "$b")
  fi
done
[ -n "$disk" ] || { echo "no disk"; exit 1; }
cd "$repo"
mkdir -p /tmp/sio
export STORE_IO_TEST_DIR=/tmp/sio HOME=/tmp/sio TMPDIR=/tmp/sio

dump() { # pid
  echo "--- dump of $1, uptime $(cat /proc/uptime)"
  echo "disk $disk inflight: $(cat "/sys/block/$disk/inflight") stat: $(cat "/sys/block/$disk/stat")"
  for t in /proc/"$1"/task/*; do
    echo "== $(basename "$t") $(cat "$t/comm") state $(sed 's/.*) //' "$t/stat" | cut -d' ' -f1) syscall $(cat "$t/syscall")"
    cat "$t/stack" || true
  done
  echo "--- blocked kernel tasks"
  for p in /proc/[0-9]*; do
    s=$(sed 's/.*) //' "$p/stat" 2>/dev/null | cut -d' ' -f1) || continue
    [ "$s" = D ] && { echo "== D $(basename "$p") $(cat "$p/comm")"; cat "$p/stack"; } || true
  done
}

start=$SECONDS round=0
while [ $((SECONDS - start)) -lt "$secs" ]; do
  round=$((round + 1))
  mkfs.ext4 -q -F -b 4096 "/dev/$disk"
  mount "/dev/$disk" /tmp/sio
  t0=$SECONDS
  setsid cargo test --offline --features engine --test native -- --nocapture "$@" > /dev/shm/log 2>&1 &
  job=$!
  while kill -0 $job 2>/dev/null && [ $((SECONDS - t0)) -lt 300 ]; do sleep 1; done
  if kill -0 $job 2>/dev/null; then
    set +e
    echo "HANG round $round after $((SECONDS - t0)) s"
    grep -vE "homepage|repository|^ *\|" /dev/shm/log | tail -40
    pid=$(pgrep -f 'out/native-|deps/native-' | head -1)
    dump "$pid"
    sleep 10
    dump "$pid"
    echo "--- does the disk answer?"
    timeout 20 dd if="/dev/$disk" of=/dev/null bs=4096 count=1 iflag=direct 2>&1 || echo "NO: the device itself"
    timeout 20 sh -c 'echo x > /tmp/sio/alive && sync /tmp/sio/alive' && echo "a new file is synced: the file system works" || echo "NO: a new file cannot be synced"
    echo "--- user stacks"
    timeout 120 gdb -p "$pid" -batch -ex "set pagination off" -ex "thread apply all bt 40" 2>&1 | grep -vE "^\[New|^warning" || true
    echo "--- kernel log"
    echo w > /proc/sysrq-trigger || true
    dmesg | tail -150
    echo "HANG END"
    exit 9
  fi
  if ! wait $job; then echo "RED round $round"; tail -60 /dev/shm/log; exit 1; fi
  echo "round $round ok in $((SECONDS - t0)) s"
  umount /tmp/sio
done
echo "RESULT no hang in $round rounds"
