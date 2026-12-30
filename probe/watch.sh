#!/usr/bin/env bash
# On the host: when the guest has not ended after <seconds>, says what QEMU
# and its helpers do, twice, then ends it.
#
# Usage: watch.sh <seconds> <log>
set -u
sleep "$1"
q=$(pgrep -f '^[^ ]*qemu-system' | head -1)
[ -n "$q" ] || exit 0
{
  echo "HOST: guest not ended after $1 s, qemu $q"
  for turn in 1 2; do
    echo "--- turn $turn, $(date -u +%T)"
    for p in $q $(pgrep virtiofsd); do
      for t in /proc/"$p"/task/*; do
        echo "-- $p/$(basename "$t") $(sudo cat "$t/comm") state $(sudo sed 's/.*) //' "$t/stat" | cut -d' ' -f1) ticks $(sudo sed 's/.*) //' "$t/stat" | cut -d' ' -f12,13) syscall $(sudo cat "$t/syscall")"
        sudo cat "$t/stack" | head -12
      done
    done
    [ $turn = 1 ] && sleep 10
  done
  echo "--- user stacks of qemu"
  sudo timeout 120 gdb -p "$q" -batch -ex "set pagination off" -ex "thread apply all bt 25" 2>&1 | grep -vE '^\[New|^warning'
  echo "--- host kernel log"
  sudo dmesg | tail -30
  echo "HOST END"
} 2>&1 | tee "$2"
sudo kill -9 "$q"
