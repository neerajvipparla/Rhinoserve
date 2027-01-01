#!/usr/bin/env bash
# Runs scripts/smoke.sh against the real systemd runner, inside a throwaway privileged
# container that exists only for the test (rhinoserve itself never uses Docker).
#
#   scripts/test-systemd.sh            smoke test, then remove the container
#   TESTS="smoke load" scripts/test-systemd.sh   also run scripts/loadtest.sh (release build; slower)
#   KEEP=1 scripts/test-systemd.sh     leave the container up to poke around in
#
# Cache volumes `rhinoserve-test-target` and `rhinoserve-test-cargo` speed up reruns; remove them with
#   docker volume rm rhinoserve-test-target rhinoserve-test-cargo
set -euo pipefail
cd "$(dirname "$0")/.."

NAME=rhinoserve-systemd-test
IMG=rhinoserve-systemd-test:img
OUT=$(mktemp -d)
cleanup() {
  [ -n "${KEEP:-}" ] || docker rm -f "$NAME" >/dev/null 2>&1 || true
  rm -rf "$OUT"
}
trap cleanup EXIT

TESTS="${TESTS:-smoke}"
echo "== building the Linux binary"
docker run --rm \
  -v "$PWD":/src:ro -v rhinoserve-test-target:/target -v rhinoserve-test-cargo:/usr/local/cargo/registry \
  -v "$OUT":/out -e CARGO_TARGET_DIR=/target -w /src \
  rust:bookworm sh -c 'cargo build --locked -q && cp /target/debug/rhinoserve /out/rhinoserve'
case " $TESTS " in *" load "*)
  echo "== building the Linux release binaries for the load test"
  # Thin LTO keeps this build quick; the behaviour under test is the same.
  docker run --rm \
    -v "$PWD":/src:ro -v rhinoserve-test-target:/target -v rhinoserve-test-cargo:/usr/local/cargo/registry \
    -v "$OUT":/out -e CARGO_TARGET_DIR=/target -e CARGO_PROFILE_RELEASE_LTO=thin \
    -e CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 -w /src \
    rust:bookworm sh -c 'cargo build --release --locked -q -p rhinoserve -p rhinoserve-bench \
      && cp /target/release/rhinoserve /out/rhinoserve-release && cp /target/release/rhinoserve-bench /out/rhinoserve-bench';;
esac

echo "== building the test image"
docker build -q -t "$IMG" scripts/systemd-test >/dev/null

echo "== booting systemd"
docker rm -f "$NAME" >/dev/null 2>&1 || true
docker run -d --name "$NAME" --privileged --cgroupns=host \
  -v /sys/fs/cgroup:/sys/fs/cgroup:rw --tmpfs /run --tmpfs /run/lock "$IMG" >/dev/null
state=""
for _ in $(seq 1 60); do
  state=$(docker exec "$NAME" systemctl is-system-running 2>/dev/null || true)
  case "$state" in running|degraded) break;; esac
  sleep 1
done
echo "systemd state: ${state:-unknown}"
case "$state" in running|degraded) ;; *) docker logs "$NAME" | tail -20; echo "systemd did not boot"; exit 1;; esac

docker cp "$OUT/rhinoserve" "$NAME":/usr/local/bin/rhinoserve
docker cp scripts/smoke.sh "$NAME":/root/smoke.sh

case " $TESTS " in *" smoke "*)
  echo "== running the smoke test under systemd"
  docker exec -e RHINOSERVE_MODE=system -e RHINOSERVE_BIN=/usr/local/bin/rhinoserve -e PORT=18080 \
    "$NAME" bash /root/smoke.sh /root/work;;
esac
case " $TESTS " in *" load "*)
  docker cp "$OUT/rhinoserve-release" "$NAME":/usr/local/bin/rhinoserve-release
  docker cp "$OUT/rhinoserve-bench" "$NAME":/usr/local/bin/rhinoserve-bench
  docker cp scripts/loadtest.sh "$NAME":/root/loadtest.sh
  echo "== running the load test under systemd"
  docker exec -e RHINOSERVE_MODE=system -e RHINOSERVE_BIN=/usr/local/bin/rhinoserve-release \
    -e BENCH_BIN=/usr/local/bin/rhinoserve-bench "$NAME" bash /root/loadtest.sh /root/loadwork;;
esac
