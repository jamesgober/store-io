#!/usr/bin/env bash
# Runs a command that must end within <seconds>. If it does not, prints what
# every one of its threads waits for (kernel and user stack), the disk's
# requests in flight, whether it completes any and still answers, ends it
# and fails with 124: a hang explains itself instead of running into the
# job's limit.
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

# The disk's requests in flight and completed, kept for disk-still.sh (in
# memory: not on the disk that may stand still).
pictures=$(mktemp -d /dev/shm/disk.XXXXXX || mktemp -d /run/disk.XXXXXX)
picture() {
  mkdir -p "$pictures/$1"
  cp "/sys/block/$disk/inflight" "/sys/block/$disk/stat" "$pictures/$1/"
}

echo "HANG: not done after $limit s: $*"
stacks
picture before
sleep 10
picture after
stacks
bash "$(dirname "$0")/disk-still.sh" "$pictures/before" "$pictures/after"
echo "--- does the disk answer?"
# Asked by a process nobody waits for: one held in the kernel cannot be
# killed, and whoever waited for it would hang as well.
(echo x > "$dir/alive" && sync "$dir/alive" && : > "$pictures/answered") &
for _ in $(seq 100); do
  [ -e "$pictures/answered" ] && break
  sleep 0.2
done
if [ -e "$pictures/answered" ]; then
  echo "yes: a new file was written and synced"
else
  echo "NO: a new file was not written and synced in 20 s"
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
rm -rf "$pictures"
exit 124
