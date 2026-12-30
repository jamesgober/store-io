#!/usr/bin/env bash
# Runs a command that must end within <seconds>. If it does not, prints what
# every one of its threads waits for (kernel and user stack), the disk's
# requests in flight and whether the disk still answers, ends it and fails
# with 124: a hang explains itself instead of running into the job's limit.
# Needs root for the kernel stacks; user stacks need gdb.
#
# Usage: run-limited.sh <seconds> <block device name> <directory on it> <command...>
set -u
limit=$1 disk=$2 dir=$3
shift 3

setsid "$@" &
sid=$!
end=$((SECONDS + limit))
while kill -0 "$sid" 2>/dev/null && [ "$SECONDS" -lt "$end" ]; do sleep 0.2; done
if ! kill -0 "$sid" 2>/dev/null; then
  wait "$sid"
  exit $?
fi

# state <pid or task directory>: the process state letter
state() { sed 's/.*) //' "$1/stat" 2>/dev/null | cut -d' ' -f1; }

stacks() {
  echo "--- kernel stacks, up $(cut -d' ' -f1 /proc/uptime) s"
  echo "$disk in flight: $(cat "/sys/block/$disk/inflight") stat: $(cat "/sys/block/$disk/stat")"
  for p in $(ps -o pid= -s "$sid"); do
    echo "== process $p: $(tr '\0' ' ' < "/proc/$p/cmdline" | cut -c1-160)"
    for t in /proc/"$p"/task/*; do
      echo "-- $(basename "$t") $(cat "$t/comm") $(state "$t") syscall $(cat "$t/syscall" 2>&1)"
      cat "$t/stack" 2>&1
    done
  done
  echo "--- every other task the kernel holds"
  for p in /proc/[0-9]*; do
    [ "$(state "$p")" = D ] || continue
    echo "-- $(basename "$p") $(cat "$p/comm")"
    cat "$p/stack" 2>&1
  done
}

echo "HANG: not done after $limit s: $*"
stacks
sleep 10
stacks
echo "--- does the disk answer?"
timeout 20 dd if="/dev/$disk" of=/dev/null bs=4096 count=1 iflag=direct 2>&1 \
  || echo "NO: a direct read of $disk"
if timeout 20 sh -c "echo x > '$dir/alive' && sync '$dir/alive'"; then
  echo "yes: a new file was written and synced"
else
  echo "NO: a new file cannot be written and synced"
fi
if command -v gdb > /dev/null; then
  for p in $(ps -o pid= -s "$sid"); do
    echo "--- user stacks of $p"
    timeout 120 gdb -p "$p" -batch -ex "set pagination off" -ex "thread apply all bt 40" 2>&1 \
      | grep -vE "^\[New|^warning"
  done
fi
echo "--- kernel log"
dmesg | tail -100
echo "HANG END"
kill -9 -- "-$sid" 2>/dev/null
exit 124
