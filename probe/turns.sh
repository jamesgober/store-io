#!/usr/bin/env bash
# The same writes made by fio alone, no store-io code: does handing pages to
# the kernel one by one cost what we think? usage: turns.sh <mount> <device>
# The io_uring shapes send no flush (fio would not wait for its writes first);
# the buffered one syncs every 256 pages, which is when its pages are written.
set -eu
one() { # name, options...
  n="$1"; shift
  fio --name=x --filename="$1/fio.dat" --size=256m --rw=randwrite --bs=4k --overwrite=1 \
    --time_based --runtime=2 --ramp_time=0.3 --norandommap --gtod_reduce=1 --output-format=json "${@:2}" 2>/dev/null \
    | python3 -c 'import json,sys; t=sys.stdin.read(); j=json.loads(t[t.index("{"):])["jobs"][0]; print("FIO",sys.argv[1],sys.argv[2],round(j["write"]["iops"]),"usr",round(j["usr_cpu"]),"sys",round(j["sys_cpu"]))' "$D" "$n"
}
M="$1"; D="$2"; U="--ioengine=io_uring --direct=1"
fio --name=lay --filename="$M/fio.dat" --size=256m --rw=write --bs=1m --end_fsync=1 >/dev/null
for r in 1 2 3 4 5 6 7 8; do
  set -- each-64 half-64 each-256 whole-256 buffered; [ $((r % 2)) = 0 ] && set -- buffered whole-256 each-256 half-64 each-64
  for v; do case $v in
    each-64)   one $v "$M" $U --iodepth=64 --iodepth_batch_submit=1 --iodepth_batch_complete_min=1 --iodepth_batch_complete_max=1;;
    half-64)   one $v "$M" $U --iodepth=64 --iodepth_low=32 --iodepth_batch_submit=32 --iodepth_batch_complete_min=32 --iodepth_batch_complete_max=64;;
    each-256)  one $v "$M" $U --iodepth=256 --iodepth_batch_submit=1 --iodepth_batch_complete_min=1 --iodepth_batch_complete_max=1;;
    whole-256) one $v "$M" $U --iodepth=256 --iodepth_low=1 --iodepth_batch_submit=256 --iodepth_batch_complete_min=256 --iodepth_batch_complete_max=256;;
    buffered)  one $v "$M" --ioengine=psync --direct=0 --fdatasync=256;;
  esac; done
done
rm -f "$M/fio.dat"
