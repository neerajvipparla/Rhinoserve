#!/usr/bin/env bash
# Runs scripts/smoke.sh against the real systemd runner, inside a throwaway privileged
# container that exists only for the test (serveit itself never uses Docker).
#
#   scripts/test-systemd.sh            run, then remove the container
#   KEEP=1 scripts/test-systemd.sh     leave the container up to poke around in
#
# Cache volumes `serveit-test-target` and `serveit-test-cargo` speed up reruns; remove them with
#   docker volume rm serveit-test-target serveit-test-cargo
set -euo pipefail
cd "$(dirname "$0")/.."

NAME=serveit-systemd-test
IMG=serveit-systemd-test:img
OUT=$(mktemp -d)
cleanup() {
  [ -n "${KEEP:-}" ] || docker rm -f "$NAME" >/dev/null 2>&1 || true
  rm -rf "$OUT"
}
trap cleanup EXIT

echo "== building the Linux binary"
docker run --rm \
  -v "$PWD":/src:ro -v serveit-test-target:/target -v serveit-test-cargo:/usr/local/cargo/registry \
  -v "$OUT":/out -e CARGO_TARGET_DIR=/target -w /src \
  rust:bookworm sh -c 'cargo build --locked -q && cp /target/debug/serveit /out/serveit'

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

docker cp "$OUT/serveit" "$NAME":/usr/local/bin/serveit
docker cp scripts/smoke.sh "$NAME":/root/smoke.sh

echo "== running the smoke test under systemd"
docker exec -e SERVEIT_MODE=system -e SERVEIT_BIN=/usr/local/bin/serveit -e PORT=18080 \
  "$NAME" bash /root/smoke.sh /root/work
