#!/usr/bin/env bash
# End-to-end test of "Turn on HTTPS" in the dashboard, with a real Caddy and real certificates
# (from Caddy's private CA, so no internet, domain or Let's Encrypt is needed).
#
#   CADDY_BIN=/path/to/caddy scripts/test-https-ui.sh      # or have `caddy` on PATH
#
# rhinoserve runs in --dev mode, where Caddy is a child process on high ports instead of a systemd
# service; everything else (moving rhinoserve's proxy, the Caddyfile, the permission check, trusting
# the forwarding headers, remembering the choice across restarts, rolling back on failure) is the
# same code a real server runs. Needs: caddy, git, curl, node, python3.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

cd "$(dirname "$0")/.."
CADDY="${CADDY_BIN:-$(command -v caddy || true)}"
[ -x "${CADDY:-/nonexistent}" ] || { echo "caddy not found: put it on PATH or set CADDY_BIN"; exit 2; }
cargo build -q
BIN="${RHINOSERVE_BIN:-$PWD/target/debug/rhinoserve}"
WORK="${1:-$(mktemp -d)}"
B="${B:-19300}"; P0=$((B + 1)); H=$((B + 2)); S=$((B + 3)); INTERNAL=$((B + 4))
BASE="http://127.0.0.1:$B"; JAR="$WORK/cookies.txt"
SERVER_PID=""
pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- rhinoserve ---"; tail -25 "$WORK/rhinoserve.log" 2>/dev/null || true; echo "--- caddy ---"; tail -15 "$WORK/data/caddy/caddy.log" 2>/dev/null || true; exit 1; }
cleanup() { [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true; [ -n "${HOLD:-}" ] && kill "$HOLD" 2>/dev/null || true; }
trap cleanup EXIT
has() { grep -c -- "$1" >/dev/null; }
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
port_open() { python3 -c "import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(('127.0.0.1', $1)) == 0 else 1)"; }
tls() { local name="$1" path="$2"; shift 2; curl -sk --max-time 10 --resolve "$name:$S:127.0.0.1" "$@" "https://$name:$S$path"; }
plain() { curl -s --max-time 10 -H "Host: $1" "http://127.0.0.1:$P0$2"; }
wait_job() { # waits for the HTTPS job to finish; prints ok or error text
  for _ in $(seq 1 120); do
    st=$(api /api/v1/https)
    [ "$(echo "$st" | json "d['job']['running']")" = False ] && { echo "$st" | json "d['job']['ok'] or ('ERROR: ' + str(d['job']['error']))"; return; }
    sleep 0.5
  done
  echo "TIMEOUT"
}
start_server() {
  RHINOSERVE_CADDY_BIN="$CADDY" RHINOSERVE_DEV_CADDY_PORTS="$H:$S" RHINOSERVE_HTTPS_INTERNAL_PORT="$INTERNAL" \
    "$BIN" --dev --data-dir "$WORK/data" serve --bind "127.0.0.1:$B" --proxy-bind "127.0.0.1:$P0" \
    --dashboard-host dash.localhost --secure-cookies >>"$WORK/rhinoserve.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 50); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "rhinoserve did not start"
}
login() { curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"; }

echo "workdir: $WORK   caddy: $("$CADDY" version | cut -d' ' -f1)"
mkdir -p "$WORK/app"
git -C "$WORK/app" init -q -b main
printf '{"name":"echo","version":"1.0.0","scripts":{"start":"node server.js"}}' >"$WORK/app/package.json"
cat >"$WORK/app/server.js" <<'EOF'
require('http').createServer((req, res) => {
  const h = req.headers;
  res.end(JSON.stringify({ path: req.url, xff: h['x-forwarded-for'], xfp: h['x-forwarded-proto'] }) + '\n');
}).listen(process.env.PORT, '127.0.0.1');
EOF
git -C "$WORK/app" add -A && git -C "$WORK/app" -c user.name=t -c user.email=t@t commit -q -m v1
printf 'password123' | "$BIN" --dev --data-dir "$WORK/data" init --username admin --password-stdin >/dev/null
for p in $B $P0 $H $S $INTERNAL; do port_open "$p" && { echo "port $p is already in use; set B to a free range"; exit 2; }; done

start_server
login
curl -s -b "$JAR" -o /dev/null -d "name=echo&repo_url=$WORK/app&branch=main" "$BASE/projects"
ID=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='echo'][0]")
curl -s -b "$JAR" -o /dev/null -d 'domains=app.localhost' "$BASE/projects/$ID/domains"
D=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$ID/deploy" | json "d['deploy_id']")
for _ in $(seq 1 120); do s=$(api "/api/v1/deploys/$D" | json "d['status']"); case $s in live|failed) break;; esac; sleep 0.5; done
[ "$s" = live ] && pass "a project is deployed and reachable through rhinoserve's proxy" || fail "deploy ended $s"

echo "before"
st=$(api /api/v1/https)
[ "$(echo "$st" | json "d['active']")" = False ] && [ "$(echo "$st" | json "d['caddy']['can_manage']")" = True ] && pass "HTTPS is off and rhinoserve can manage Caddy here" || fail "unexpected status: $st"
plain app.localhost /hdrs | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['xfp']=='http', d" && pass "visitors reach the proxy directly on its own port (scheme http)" || fail "proxy not answering"
api /https | has 'Turn on HTTPS' && pass "the HTTPS page offers to turn it on" || fail "page missing"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/https")" = 303 ] && pass "(the page needs a login)" || fail "page open without login"

echo "turn on HTTPS from the form"
code=$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -d 'mode=internal' -d 'email=' "$BASE/https/enable")
[ "$code" = 303 ] && pass "the form is accepted" || fail "enable gave $code"
res=$(wait_job)
case "$res" in "HTTPS is on"*) pass "the job finished: $res";; *) fail "enable failed: $res";; esac
[ "$(api /api/v1/https | json "d['active']")" = True ] && pass "status says HTTPS is on" || fail "not active"
port_open "$P0" && fail "rhinoserve's old proxy port is still open" || pass "rhinoserve's proxy left its public port (it is free for Caddy)"
port_open "$INTERNAL" && pass "rhinoserve's proxy now listens on loopback port $INTERNAL" || fail "internal proxy port not open"
port_open "$S" && port_open "$H" && pass "Caddy listens on its HTTP and HTTPS ports" || fail "Caddy is not listening"
api /api/v1/https | json "d['log']" | has 'Caddy accepts the configuration' && pass "the setup log records the steps" || fail "no log"

echo "https works end to end"
out=$(tls app.localhost /hdrs) || fail "no HTTPS answer"
echo "$out" | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['xfp']=='https' and d['xff']=='127.0.0.1', d" && pass "the app is told https and sees the visitor's address" || fail "wrong headers: $out"
curl -skv --max-time 10 --resolve "app.localhost:$S:127.0.0.1" "https://app.localhost:$S/" 2>&1 | awk '/issuer:/ {print}' | has 'Caddy Local Authority' && pass "a certificate was issued on demand" || fail "no certificate"
if curl -sk --max-time 10 -o /dev/null --resolve "evil.localhost:$S:127.0.0.1" "https://evil.localhost:$S/"; then fail "a certificate was issued for a name nothing serves"; else pass "no certificate for a name rhinoserve does not serve"; fi
tls dash.localhost /login -o /dev/null -w '%{http_code}' | has 200 && pass "the dashboard itself is served over HTTPS on its own host name" || fail "dashboard not over https"
api "/projects/$ID" | has "https://app.localhost:$S" && pass "project pages now link to the https address" || fail "project page still shows http links"
audit=$(api "/api/v1/audit?limit=100"); echo "$audit" | json "any(e['action']=='https.enable' and e['detail']=='mode internal' for e in d)" | has True && pass "the audit log recorded it" || fail "no audit entry"

echo "an address for the dashboard"
name() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -d "name=$1" "$BASE/https/dashboard"; }
[ "$(name panel.localhost)" = 303 ] && res=$(wait_job) && case "$res" in *"https://panel.localhost"*) pass "can be added while HTTPS is on: $res";; *) fail "adding it failed: $res";; esac
tls panel.localhost /login -o /dev/null -w '%{http_code}' | has 200 && api /https | has 'Remove panel.localhost' && pass "it works and the page shows it" || fail "the new address does not work"
[ "$(name app.localhost)" = 400 ] && pass "a project's domain is refused" || fail "the dashboard took a project's domain"
[ "$(name '')" = 303 ] && res=$(wait_job) && case "$res" in *"address was removed"*) pass "it can be removed";; *) fail "removing it failed: $res";; esac
[ "$(tls panel.localhost /login -o /dev/null -w '%{http_code}')" = 200 ] && fail "the removed address still shows the dashboard" || pass "and then no longer shows the dashboard"

echo "domain check"
out=$(curl -s -b "$JAR" -d 'domain=app.localhost' "$BASE/https/check")
echo "$out" | has 'Check: app.localhost' && pass "checking a domain explains what it found" || fail "no check result"
[ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -d 'domain=evil.example.net' "$BASE/https/check")" = 400 ] && pass "a name rhinoserve does not serve cannot be checked (no scanning from here)" || fail "arbitrary name accepted"

echo "survives a restart"
kill -TERM "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""
for _ in $(seq 1 30); do port_open "$S" || break; sleep 0.3; done
port_open "$S" && fail "Caddy outlived rhinoserve" || pass "Caddy stopped with rhinoserve (dev mode)"
start_server
login
for _ in $(seq 1 60); do tls app.localhost /hdrs 2>/dev/null | has '"xfp":"https"' && break; sleep 0.5; done
tls app.localhost /hdrs | has '"xfp":"https"' && pass "after a restart HTTPS is back by itself" || fail "HTTPS not restored: $(api /api/v1/https | json "d['log']")"
port_open "$P0" && fail "after a restart the old public port was reopened" || pass "and rhinoserve's proxy stayed on loopback"

echo "turn it off"
code=$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$BASE/https/disable")
[ "$code" = 303 ] && res=$(wait_job) && case "$res" in "HTTPS is off"*) pass "turned off: $res";; *) fail "disable failed: $res";; esac
port_open "$S" && fail "Caddy is still running" || pass "Caddy is stopped"
port_open "$P0" && pass "rhinoserve's proxy is back on its original port" || fail "proxy not restored"
plain app.localhost /hdrs | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['xfp']=='http', d" && pass "visitors reach the app directly again (scheme http)" || fail "app unreachable after disable"
[ "$(api /api/v1/https | json "d['active']")" = False ] && pass "status says HTTPS is off" || fail "still active"

echo "a failure rolls everything back"
python3 -c "import socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(('0.0.0.0', $S)); s.listen(); time.sleep(60)" &
HOLD=$!; sleep 0.5
curl -s -b "$JAR" -o /dev/null -d 'mode=internal' -d 'email=' "$BASE/https/enable"
res=$(wait_job)
case "$res" in *"already in use"*) pass "enabling refuses when the port is taken, and says so: $res";; *) fail "expected a port-in-use error, got: $res";; esac
port_open "$P0" && plain app.localhost /hdrs | has '"xfp":"http"' && pass "rhinoserve's proxy is exactly where it was and still serving" || fail "proxy not restored after the failure"
[ "$(api /api/v1/https | json "d['active']")" = False ] && pass "nothing was remembered" || fail "state changed despite the failure"
kill "$HOLD" 2>/dev/null || true; wait "$HOLD" 2>/dev/null || true; HOLD=""
sleep 1
curl -s -b "$JAR" -o /dev/null -d 'mode=internal' -d 'email=' "$BASE/https/enable"
res=$(wait_job)
case "$res" in "HTTPS is on"*) pass "once the port is free it works";; *) fail "retry failed: $res";; esac
tls app.localhost /hdrs | has '"xfp":"https"' && pass "and HTTPS answers again" || fail "https not answering after retry"

echo
echo "all HTTPS UI checks passed"
