#!/usr/bin/env bash
# Runs rhinoserve's whole test suite against real PostgreSQL servers in throwaway containers (the
# containers exist only for the test; rhinoserve itself never uses Docker):
#
#   - a plain server, for every store/web/proxy test (they run on SQLite normally and on
#     PostgreSQL when RHINOSERVE_TEST_DATABASE_URL is set), and
#   - a TLS server whose certificate is signed by a private CA, the way a hosted database
#     (Supabase, Neon, RDS) presents itself, for the sslmode / sslrootcert tests.
#
#   scripts/test-postgres.sh            run everything, then remove the containers
#   PG_VERSION=15 scripts/test-postgres.sh   Supabase runs PostgreSQL 15
#   KEEP=1 scripts/test-postgres.sh     leave the containers up (ports 55432 plain, 55433 TLS)
set -euo pipefail
cd "$(dirname "$0")/.."

PG_VERSION="${PG_VERSION:-16}"
IMG="postgres:$PG_VERSION"
PLAIN=rhinoserve-pg-test
TLS=rhinoserve-pg-tls
OUT=$(mktemp -d)
cleanup() {
  [ -n "${KEEP:-}" ] || docker rm -f "$PLAIN" "$TLS" >/dev/null 2>&1 || true
  rm -rf "$OUT"
}
trap cleanup EXIT

ready() { # container
  for _ in $(seq 1 60); do
    docker exec "$1" pg_isready -U postgres -d rhinoserve >/dev/null 2>&1 && sleep 2 && return 0
    sleep 1
  done
  echo "$1 did not become ready"; docker logs "$1" | tail -20; exit 1
}

docker rm -f "$PLAIN" "$TLS" >/dev/null 2>&1 || true
echo "== starting PostgreSQL $PG_VERSION (plain)"
docker run -d --name "$PLAIN" -e POSTGRES_PASSWORD=pw -e POSTGRES_DB=rhinoserve -p 55432:5432 "$IMG" >/dev/null

echo "== starting PostgreSQL $PG_VERSION (TLS, private CA)"
docker run -d --name "$TLS" -e POSTGRES_PASSWORD=pw -e POSTGRES_DB=rhinoserve -p 55433:5432 "$IMG" sh -c '
  set -e
  cd /var/lib/postgresql
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=Test CA" -keyout ca.key -out ca.crt 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout server.key -out server.csr 2>/dev/null
  printf "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n" > ext.cnf
  openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 -out server.crt -extfile ext.cnf 2>/dev/null
  chown postgres:postgres server.key server.crt && chmod 600 server.key
  exec docker-entrypoint.sh postgres -c ssl=on -c ssl_cert_file=/var/lib/postgresql/server.crt -c ssl_key_file=/var/lib/postgresql/server.key
' >/dev/null
ready "$PLAIN"; ready "$TLS"
docker cp "$TLS":/var/lib/postgresql/ca.crt "$OUT/ca.crt"

echo "== every test on SQLite, then again on PostgreSQL $PG_VERSION"
cargo test --workspace -q
RHINOSERVE_TEST_DATABASE_URL="postgres://postgres:pw@127.0.0.1:55432/rhinoserve?sslmode=disable" \
RHINOSERVE_TEST_TLS_URL="postgres://postgres:pw@localhost:55433/rhinoserve" \
RHINOSERVE_TEST_TLS_CA="$OUT/ca.crt" \
  cargo test --workspace -q
echo "all tests passed on SQLite and PostgreSQL $PG_VERSION"
