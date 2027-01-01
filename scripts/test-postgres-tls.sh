#!/usr/bin/env bash
# The database tests that need TLS, against a PostgreSQL server of our own: a throwaway one whose
# certificate is signed by a private CA, the way a hosted database (Supabase, Neon, RDS) presents
# itself. Uses this machine's PostgreSQL programs and leaves its own server alone.
#
#   scripts/test-postgres-tls.sh                 the sslmode / sslrootcert tests
#   scripts/test-postgres-tls.sh --all           every test, with the data in that server
#   PG_BIN=/usr/lib/postgresql/16/bin scripts/test-postgres-tls.sh     which PostgreSQL to use
#
# Needs initdb, pg_ctl (apt-get install postgresql), openssl and cargo. Not as root: PostgreSQL refuses.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ -z "${PG_BIN:-}" ]; then
  # Debian and Ubuntu keep these out of PATH.
  PG_BIN=$(dirname "$(command -v initdb || ls -d /usr/lib/postgresql/*/bin/initdb 2>/dev/null | sort -V | tail -1)")
fi
[ -x "$PG_BIN/initdb" ] || { echo "PostgreSQL's initdb was not found: install PostgreSQL or set PG_BIN"; exit 2; }
PORT="${PORT:-55433}"
DIR=$(mktemp -d /tmp/rhinoserve-pg.XXXXXX)   # short: PostgreSQL's socket path has a limit
cleanup() { "$PG_BIN/pg_ctl" -D "$DIR/data" -m immediate stop >/dev/null 2>&1 || true; rm -rf "$DIR"; }
trap cleanup EXIT

echo "== starting $("$PG_BIN/postgres" --version) with TLS on port $PORT"
(
  cd "$DIR"
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=Test CA" -keyout ca.key -out ca.crt
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout server.key -out server.csr
  printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n' >ext.cnf
  openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 -out server.crt -extfile ext.cnf
  chmod 600 server.key
  echo pw >password
  "$PG_BIN/initdb" -D data -U postgres -A scram-sha-256 --pwfile=password -E UTF8 --no-sync
  cat >>data/postgresql.conf <<CONF
listen_addresses = '127.0.0.1'
port = $PORT
unix_socket_directories = '$DIR'
fsync = off
ssl = on
ssl_cert_file = '$DIR/server.crt'
ssl_key_file = '$DIR/server.key'
CONF
  # Nothing gets in without TLS, so a test that passes really used it.
  printf 'local all all scram-sha-256\nhostssl all all 127.0.0.1/32 scram-sha-256\n' >data/pg_hba.conf
  "$PG_BIN/pg_ctl" -D data -l log -w start
) >"$DIR/setup.log" 2>&1 || { cat "$DIR/setup.log" "$DIR/log" 2>/dev/null; echo "PostgreSQL did not start"; exit 1; }

export RHINOSERVE_TEST_TLS_URL="postgres://postgres:pw@localhost:$PORT/postgres" RHINOSERVE_TEST_TLS_CA="$DIR/ca.crt"
if [ "${1:-}" = --all ]; then
  RHINOSERVE_TEST_DATABASE_URL="$RHINOSERVE_TEST_TLS_URL?sslmode=require" cargo test --workspace --locked -- --test-threads 4
else
  out=$(cargo test --locked -p rhinoserve-core tls_modes_behave_like_libpq -- --nocapture 2>&1) || { echo "$out"; exit 1; }
  echo "$out" | tail -5
  # Without the two variables the test passes by skipping itself; make sure it did not.
  case "$out" in *skipped*) echo "the TLS test was skipped"; exit 1 ;; *"1 passed"*) ;; *) echo "the TLS test did not run"; exit 1 ;; esac
fi
echo "TLS database tests passed"
