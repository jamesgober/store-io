#!/usr/bin/env bash
# Tests of disk-still.sh and guest.sh, on made-up pictures of a disk and
# made-up guests.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
bad=0
picture() { # name, reads and writes in flight, writes completed
  mkdir -p "$t/$1"
  echo "       $2        $3" > "$t/$1/inflight"
  echo "  120  0  960  14  $4  7  48000  310  $2  400  330  0  0  0  0  9  5" > "$t/$1/stat"
}
still() { # what, expected, before, after
  got=moves
  if bash "$here/disk-still.sh" "$t/$3" "$t/$4" > "$t/said" 2>&1; then got=still; fi
  if [ "$got" = "$2" ]; then echo "ok   $1"; else echo "FAIL $1: $got"; cat "$t/said"; bad=1; fi
}
picture held 1 2 5000
picture held-later 1 2 5000
picture idle 0 0 5000
picture moving 1 2 5040
still "requests in flight, none completed" still held held-later
still "nothing in flight, none completed" moves idle idle
still "requests in flight, some completed" moves held moving
still "requests only just handed over" moves idle held
still "a picture missing" moves held none

cat > "$t/fake" <<'EOF'
#!/usr/bin/env bash
# fake <dir>: prints what the guest of this start says
n=$(($(cat "$1/n") + 1))
echo "$n" > "$1/n"
[ -s "$1/image" ] || echo "no image"
cat "$1/say$n"
EOF
pass="kernel 6.1: all passed"
stall="HANG: not done
DISK STANDS STILL: 3 requests in flight and none completed"
guest() { # what, expected exit, expected starts, what each start says
  d="$t/g"
  rm -rf "$d"
  mkdir "$d"
  echo 0 > "$d/n"
  echo "$4" > "$d/say1"
  echo "${5:-}" > "$d/say2"
  got=0
  GITHUB_STEP_SUMMARY="$d/summary" bash "$here/guest.sh" guest "$d/image" 4096 "$d/log" \
    bash "$t/fake" "$d" > "$d/out" 2>&1 || got=$?
  if [ "$got/$(cat "$d/n")" = "$2/$3" ] && [ -s "$d/summary" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: exit $got after $(cat "$d/n") starts"
    cat "$d/out"
    bad=1
  fi
}
guest "a guest that passes is started once" 0 1 "$pass"
guest "a disk that stood still: once more, and it passes" 0 2 "$stall" "$pass"
guest "a disk that stood still twice" 1 2 "$stall" "$stall"
guest "a hang with a disk that moves" 1 1 "HANG: not done"
guest "a failed test" 1 1 "test a ... FAILED"
guest "a failed test, then a disk that stood still" 1 1 "test a ... FAILED
$stall"
guest "a disk that stood still, then a failed test" 1 2 "$stall" "test a ... FAILED"
exit $bad
