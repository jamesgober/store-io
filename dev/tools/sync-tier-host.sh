#!/usr/bin/env bash
# CI: the tests on a host that refuses io_uring, where the synchronous tier
# carries everything: `sysctl`, the whole machine's switch (as RHEL 9 ships
# it), or `docker`, a container under Docker's own system-call filter. The
# tests are built outside; STORE_IO_EXPECT_NO_URING makes the run fail if
# io_uring works after all.
#
# Usage: bash dev/tools/sync-tier-host.sh <sysctl|docker>...
set -euo pipefail
[ "${GITHUB_ACTIONS:-}" = true ] || { echo "for a CI runner only"; exit 2; }
work=$(mktemp -d "$HOME/sync-tier.XXXXXX")
findmnt -no FSTYPE,OPTIONS --target "$work"
{
  cargo test --features engine --test conformance --test native --no-run --message-format=json
  cargo test -p store-io-posix --lib --tests --no-run --message-format=json
} | jq -r 'select(.executable != null and .profile.test) | .executable' | sort -u > "$work/bins"
[ "$(wc -l < "$work/bins")" -ge 5 ] || { cat "$work/bins"; echo "too few test binaries"; exit 1; }
cat > "$work/run.sh" << 'EOF'
set -eu
while read -r bin; do
  echo "== $(basename "$bin")"
  "$bin"
done < "$1/bins"
echo "all of them passed"
EOF
for host in "$@"; do
  echo "== no io_uring: $host"
  case $host in
    sysctl)
      sudo sysctl -w kernel.io_uring_disabled=2
      STORE_IO_EXPECT_NO_URING=1 STORE_IO_TEST_DIR="$work" bash "$work/run.sh" "$work"
      ;;
    docker)
      # The runner's own release, for its C library.
      image=ubuntu:$(. /etc/os-release && echo "$VERSION_ID")
      docker version --format '{{.Server.Version}}'
      docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:$PWD" -v "$work:$work" -w "$PWD" \
        -e STORE_IO_EXPECT_NO_URING=1 -e STORE_IO_TEST_DIR="$work" -e HOME="$work" \
        "$image" bash "$work/run.sh" "$work"
      ;;
    *) echo "no such host: $host"; exit 2 ;;
  esac
done
