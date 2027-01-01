#!/usr/bin/env bash
# End-to-end smoke test. Needs: git, curl, node, npm, python3, lsof.
# Usage: scripts/smoke.sh [workdir]     (builds target/debug/rhinoserve first)
#
# RHINOSERVE_MODE=dev (default)  plain child processes; runs anywhere.
# RHINOSERVE_MODE=system         the real systemd runner; needs root + systemd + a prebuilt
#                             RHINOSERVE_BIN. CI runs it this way.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

MODE="${RHINOSERVE_MODE:-dev}"
if [ -n "${RHINOSERVE_BIN:-}" ]; then
  BIN="$RHINOSERVE_BIN"
else
  cd "$(dirname "$0")/.."
  cargo build -q
  BIN="$PWD/target/debug/rhinoserve"
fi
DEVARG=()
[ "$MODE" = dev ] && DEVARG=(--dev)
WORK="${1:-$(mktemp -d)}"
PORT="${PORT:-18080}"
PPORT="${PPORT:-$((PORT + 1000))}"
BASE="http://127.0.0.1:$PORT"
PROXY="http://127.0.0.1:$PPORT"
DPORT="${DPORT:-$((PORT + 500))}"   # the stand-in for api.doppler.com
# Not under /tmp in system mode: units get a private /tmp and would not see the releases.
if [ "$MODE" = system ]; then DATA=/srv/rhinoserve-smoke; else DATA="$WORK/data"; fi
JAR="$WORK/cookies.txt"
# python3 can be a wrapper that starts the real one: killing it would leave the helper servers running.
PY=$(python3 -c 'import sys; print(sys.executable)')
SERVER_PID=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- server log ---"; tail -40 "$WORK/server.log" 2>/dev/null || true
  for l in $(ls -t "$DATA"/projects/*/logs/app-*.log "$DATA"/logs/*/app-*.log 2>/dev/null | head -2); do echo "--- $l ---"; tail -25 "$l"; done
  [ "$MODE" = system ] && journalctl -n 40 --no-pager -u 'rhinoserve-*' 2>/dev/null | tail -40
  exit 1; }
RECV_PID=""
DOP_PID=""
cleanup() {
  touch "$WORK/stop-loop" 2>/dev/null || true
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  [ -n "$RECV_PID" ] && kill "$RECV_PID" 2>/dev/null || true
  [ -n "$DOP_PID" ] && kill "$DOP_PID" 2>/dev/null || true
}
trap cleanup EXIT

# `grep -q` exits at the first match, which kills the producer with SIGPIPE; under `set -o
# pipefail` a match then looks like a failure, and a "must not appear" check would pass when it
# should fail. These read all of their input instead. Use them for every `producer | check`.
has()  { grep -c -- "$1" >/dev/null; }
hasE() { grep -c -E -- "$1" >/dev/null; }
hasI() { grep -c -i -- "$1" >/dev/null; }
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
via() { curl -s -H "Host: $1" "$PROXY$2"; }            # via host path: request through the proxy
via_code() { curl -s -o /dev/null -w '%{http_code}' -H "Host: $1" "$PROXY$2"; }

start_server() {
  RHINOSERVE_DOPPLER_API="http://127.0.0.1:$DPORT" RHINOSERVE_SECRET_TEST=hunter2 "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" \
    --proxy-bind "127.0.0.1:$PPORT" --dashboard-host dash.localhost --poll-interval 2 --monitor-interval 2 --log-max-mb 1 --check-interval 2 >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 50); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "server did not start"
}

wait_deploy() { # id -> prints final status
  for _ in $(seq 1 240); do
    s=$(api "/api/v1/deploys/$1" | json "d['status']")
    case "$s" in live|failed|stopped) echo "$s"; return;; esac
    sleep 0.5
  done
  echo timeout
}

port_open() { lsof -nP -iTCP:"$1" -sTCP:LISTEN >/dev/null 2>&1; }
deploy_port() { api "/api/v1/deploys/$1" | json "d['port']"; }
deploy_status() { api "/api/v1/deploys/$1" | json "d['status']"; }
post() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$@"; }

commit() { # repo message
  git -C "$1" add -A && git -C "$1" -c user.name=t -c user.email=t@t commit -q -m "$2"
}

echo "mode: $MODE   workdir: $WORK"
mkdir -p "$WORK/node-app" "$WORK/static-app"

# ---- fixtures: local git repos, no network ----
git -C "$WORK/static-app" init -q -b main
echo "<h1>static v1</h1>" >"$WORK/static-app/index.html"
printf '[app.rate_limit]\nrequests_per_second = 1\nburst = 3\n' >"$WORK/static-app/rhinoserve.toml"
# A repo can contain symlinks; the static server must never serve what they point at.
if [ "$MODE" = system ]; then ln -s /etc/shadow "$WORK/static-app/shadow-link"; fi
commit "$WORK/static-app" v1

git -C "$WORK/node-app" init -q -b main
cat >"$WORK/node-app/package.json" <<'EOF'
{"name":"fixture","version":"1.0.0","scripts":{"build":"id -u > .built-by && id -G > .built-groups && env > .build-env","start":"node server.js"}}
EOF
cat >"$WORK/node-app/server.js" <<'EOF'
const http = require('http');
const fs = require('fs');
const q = (req) => decodeURIComponent(req.url.split('?')[1] || '');
const server = http.createServer((req, res) => {
  if (req.url === '/slow') {
    setTimeout(() => res.end('slow node v1\n'), 4000);
  } else if (req.url.startsWith('/peek?')) {
    try { fs.readFileSync(q(req)); res.end('READ-OK\n'); } catch (e) { res.end('ERR ' + e.code + '\n'); }
  } else if (req.url.startsWith('/poke?')) {
    try { fs.writeFileSync(q(req), 'x'); res.end('WRITE-OK\n'); } catch (e) { res.end('ERR ' + e.code + '\n'); }
  } else if (req.url.startsWith('/say?')) {
    console.log('SAY ' + q(req)); res.end('said\n');
  } else if (req.url.startsWith('/spam?')) {
    const line = 'S'.repeat(1023);
    for (let i = 0; i < Number(q(req)) * 1024; i++) console.log(line);
    res.end('spammed\n');
  } else if (req.url.startsWith('/burn?')) {
    const end = Date.now() + Number(q(req)) * 1000;
    while (Date.now() < end) {}
    res.end('burned\n');
  } else if (req.url === '/whoami') {
    res.end(JSON.stringify([process.getuid(), process.getgid(), process.getgroups()]) + '\n');
  } else if (req.url === '/env') {
    res.end(JSON.stringify(process.env) + '\n');
  } else if (req.url === '/built') {
    res.end(fs.readFileSync('.built-by', 'utf8') + fs.readFileSync('.built-groups', 'utf8'));
  } else if (req.url === '/buildenv') {
    res.end(fs.readFileSync('.build-env', 'utf8'));
  } else {
    res.end('node v1 ' + (process.env.GREETING || '') + '\n');
  }
});
server.on('upgrade', (req, socket) => {
  socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n');
  socket.on('data', (d) => socket.write(d));
  socket.on('error', () => {});
});
server.listen(process.env.PORT, '127.0.0.1');
EOF
commit "$WORK/node-app" v1

# ---- milestone 1: init, login ----
# Otherwise the checks below would talk to somebody else's server, such as another smoke run.
for p in "$PORT" "$PPORT" "$DPORT"; do
  if port_open "$p"; then echo "port $p is already in use; set PORT to a free range" >&2; exit 1; fi
done
echo "auth"
printf 'password123' | "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" init --username admin --password-stdin >/dev/null
printf 'x' | "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" init --username admin --password-stdin 2>/dev/null && fail "short/duplicate password accepted"
pass "init creates the admin and rejects bad input"
start_server

code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/projects")
[ "$code" = 401 ] && pass "API requires login" || fail "the API without a login gave $code"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/")" = 303 ] && pass "dashboard redirects to /login" || fail "dashboard open"
code=$(curl -s -o /dev/null -w '%{http_code}' -d 'username=admin&password=wrong-pass' "$BASE/login")
[ "$code" = 401 ] && pass "wrong password rejected" || fail "wrong password gave $code"
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'Origin: http://evil.example' -d 'username=admin&password=password123' "$BASE/login")
[ "$code" = 403 ] && pass "cross-origin POST refused" || fail "cross-origin POST gave $code"
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
[ "$(api /api/v1/projects)" = "[]" ] && pass "login works, no projects yet" || fail "login failed"

# ---- projects ----
create() { # name repo -> id
  curl -s -b "$JAR" -o /dev/null -d "name=$1&repo_url=$2&branch=main" "$BASE/projects"
  api /api/v1/projects | json "[p['id'] for p in d if p['name']=='$1'][0]"
}
set_domains() { post -d "domains=$2" "$BASE/projects/$1/domains"; }

echo "static project"
code=$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -d "name=Bad_Name&repo_url=$WORK/static-app&branch=main" "$BASE/projects")
[ "$code" = 400 ] && pass "invalid project name rejected" || fail "invalid name gave $code"

SID=$(create static-app "$WORK/static-app")
[ "$(set_domains "$SID" static.localhost)" = 303 ] && pass "domain saved" || fail "saving a domain failed"
D=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$SID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$D")" = live ] && pass "static deploy went live" || { api "/projects/$SID/deploys/$D/log"; fail "static deploy did not go live"; }
SP=$(deploy_port "$D")
curl -sf "http://127.0.0.1:$SP/" | has "static v1" && pass "static site served on port $SP" || fail "static content wrong"
via static.localhost / | has "static v1" && pass "static site served through the proxy by hostname" || fail "proxy did not serve static site"
api "/projects/$SID/deploys/$D/log" | has "healthy: new release is live" && pass "build log captured" || fail "build log missing"

# ---- node project: redeploy swaps releases with zero downtime ----
echo "node project"
NID=$(create node-app "$WORK/node-app")
set_domains "$NID" "node.localhost" >/dev/null
curl -s -b "$JAR" -o /dev/null -d "branch=main&env=GREETING%3Dhello+world" "$BASE/projects/$NID/settings"
D1=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$NID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$D1")" = live ] && pass "node deploy #1 live" || { api "/projects/$NID/deploys/$D1/log"; fail "node deploy #1 failed"; }
P1=$(deploy_port "$D1")
curl -sf "http://127.0.0.1:$P1/" | has "node v1 hello world" && pass "app answers with its env var applied" || fail "node content wrong"
via node.localhost / | has "node v1 hello world" && pass "node app served through the proxy" || fail "proxy did not serve node app"

echo "zero-downtime redeploy"
sed -i.bak 's/v1/v2/g' "$WORK/node-app/server.js" && rm "$WORK/node-app/server.js.bak"
commit "$WORK/node-app" v2
rm -f "$WORK/stop-loop"; : >"$WORK/codes.txt"
( while [ ! -f "$WORK/stop-loop" ]; do
    curl -s -o /dev/null -w '%{http_code}\n' -H 'Host: node.localhost' "$PROXY/" >>"$WORK/codes.txt" || echo 000 >>"$WORK/codes.txt"
    sleep 0.03
  done ) &
LOOP=$!
D2=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$NID/deploy" | json "d['deploy_id']")
# Once the new release is up (but not yet swapped in), start a 4s request on the *old* release.
for _ in $(seq 1 600); do
  api "/projects/$NID/deploys/$D2/log" | has "started on port" && break; sleep 0.05
done
curl -s -w ' [%{http_code}]' -H 'Host: node.localhost' "$PROXY/slow" >"$WORK/slow.txt" &
SLOW=$!
[ "$(wait_deploy "$D2")" = live ] && pass "node deploy #2 live" || fail "node deploy #2 failed"
wait "$SLOW" || true
touch "$WORK/stop-loop"; wait "$LOOP" || true
total=$(wc -l <"$WORK/codes.txt" | tr -d ' ')
bad=$(grep -vc '^200$' "$WORK/codes.txt" || true)
[ "$total" -ge 20 ] && [ "$bad" = 0 ] && pass "zero failed requests during the redeploy ($total requests, 0 non-200)" || fail "$bad of $total requests failed during redeploy"
{ grep -q '^slow node v1$' "$WORK/slow.txt" && grep -q '\[200\]' "$WORK/slow.txt"; } && pass "request in flight during the swap finished on the old release" || fail "in-flight request lost: $(cat "$WORK/slow.txt")"
P2=$(deploy_port "$D2")
[ "$P1" != "$P2" ] && pass "new release used a different port ($P1 -> $P2)" || fail "port reused"
via node.localhost / | has "node v2" && pass "proxy now serves v2" || fail "v2 not served"
port_open "$P1" && fail "old release still listening on $P1" || pass "old release stopped, port $P1 free"
[ "$(deploy_status "$D1")" = superseded ] && pass "old deploy marked superseded" || fail "old deploy status wrong"
api "/projects/$NID/deploys/$D2/log" | has "draining" && pass "log records the drain" || fail "drain not logged"

# ---- failed deploy keeps the live release ----
echo "failed deploy"
echo "process.exit(1)" >"$WORK/node-app/server.js"
commit "$WORK/node-app" broken
D3=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$NID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$D3")" = failed ] && pass "broken release failed its health gate" || fail "broken release was not rejected"
via node.localhost / | has "node v2" && pass "proxy still serves the previous release" || fail "previous release was lost"
[ "$(api /api/v1/projects/$NID | json "d['project']['current_deploy_id']")" = "$D2" ] && pass "current deploy unchanged" || fail "current deploy changed"

# ---- an untrusted repo cannot make rhinoserve read files outside it ----
echo "untrusted repo"
mkdir -p "$WORK/evil-app" && git -C "$WORK/evil-app" init -q -b main
ln -s /etc/passwd "$WORK/evil-app/Cargo.toml"
commit "$WORK/evil-app" evil
EVID=$(create evil-app "$WORK/evil-app")
ED=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$EVID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$ED")" = failed ] && pass "a symlinked Cargo.toml fails the deploy" || fail "symlinked manifest was accepted"
api "/api/v1/deploys/$ED" | json "d['error']" | has "regular file" && pass "the error says why" || fail "error does not mention symlink"
if api "/projects/$EVID/deploys/$ED/log" | has 'root:'; then fail "target file content leaked into the log"; else pass "the target's content is not leaked into the log"; fi

# ---- rollback and roll-forward ----
echo "rollback"
[ "$(post "$BASE/projects/$NID/rollback/$D2")" = 400 ] && pass "rolling back to the live release is refused" || fail "rollback to live accepted"
[ "$(post "$BASE/projects/$NID/rollback/$D3")" = 400 ] && pass "rolling back to a failed release is refused" || fail "rollback to failed accepted"
[ "$(post "$BASE/projects/$NID/rollback/$D1")" = 303 ] && pass "rollback to release #$D1 accepted" || fail "rollback failed"
via node.localhost / | has "node v1 hello world" && pass "proxy serves v1 again" || fail "v1 not served after rollback"
port_open "$P2" && fail "v2 still listening on $P2" || pass "v2 stopped after rollback"
[ "$(deploy_status "$D1")" = live ] && [ "$(deploy_status "$D2")" = superseded ] && pass "statuses flipped" || fail "statuses wrong after rollback"
[ "$(post "$BASE/projects/$NID/rollback/$D2")" = 303 ] && pass "roll forward to release #$D2" || fail "roll forward failed"
via node.localhost / | has "node v2" && pass "proxy serves v2 after rolling forward" || fail "v2 not served after roll-forward"
P2=$(deploy_port "$D2")

# ---- proxy behaviour: routing errors, upgrades, rate limit, dashboard host ----
echo "proxy"
[ "$(via_code nobody.localhost /)" = 404 ] && pass "unknown host is a 404" || fail "unknown host did not 404"
EID=$(create empty-app "$WORK/static-app"); set_domains "$EID" empty.localhost >/dev/null
[ "$(via_code empty.localhost /)" = 503 ] && pass "project with no live release is a 503" || fail "no-release project did not 503"
[ "$(set_domains "$SID" "static.localhost%0Anode.localhost")" = 400 ] && pass "a domain owned by another project is refused" || fail "domain conflict accepted"
[ "$(set_domains "$SID" "Not_A_Domain")" = 400 ] && pass "an invalid domain is refused" || fail "invalid domain accepted"
via dash.localhost /healthz | has '^ok$' && pass "dashboard reachable on its own hostname" || fail "dashboard host not routed"
python3 - "$PPORT" <<'EOF' && pass "upgrade (WebSocket-style) connection tunnels through the proxy" || fail "upgrade passthrough failed"
import socket, sys
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), 5)
s.sendall(b"GET /ws HTTP/1.1\r\nHost: node.localhost\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
buf = b""
while b"\r\n\r\n" not in buf:
    buf += s.recv(1024)
assert buf.startswith(b"HTTP/1.1 101"), buf
s.sendall(b"ping-through-proxy")
got = b""
while len(got) < 18:
    got += s.recv(64)
assert got == b"ping-through-proxy", got
EOF
sleep 4  # let the static project's bucket (1 req/s, burst 3) refill after the earlier request
codes=$(for _ in 1 2 3 4 5 6; do via_code static.localhost /; echo -n " "; done)
case "$codes" in "200 200 200 429"*) pass "rate limit: burst of 3 allowed, then 429 ($codes)";; *) fail "rate limit pattern wrong: $codes";; esac
curl -si -H 'Host: static.localhost' "$PROXY/" | hasI '^retry-after: ' && pass "429 carries Retry-After" || fail "no Retry-After header"
[ "$(via_code node.localhost /)" = 200 ] && pass "other projects are not rate limited" || fail "node project affected by static's limit"

# ---- real systemd: users, sandbox, secrets, self-healing ----
if [ "$MODE" = system ]; then
  echo "systemd sandbox"
  UNIT="rhinoserve-$D2.service"
  NPID=$(systemctl show "$UNIT" -p MainPID --value)
  [ "$(ps -o user= -p "$NPID" | tr -d ' ')" = "sv-$NID" ] && pass "app process runs as sv-$NID, not root" || fail "app owner: $(ps -o user= -p "$NPID")"
  [ "$(systemctl show "$UNIT" -p User --value)" = "sv-$NID" ] && pass "unit is configured with User=sv-$NID" || fail "unit user wrong"
  peek() { curl -s "http://127.0.0.1:$P2/peek?$1"; }
  poke() { curl -s "http://127.0.0.1:$P2/poke?$1"; }
  [ "$(peek "$DATA/rhinoserve.db")" = "ERR EACCES" ] && pass "app cannot read rhinoserve's database" || fail "database readable: $(peek "$DATA/rhinoserve.db")"
  [ "$(peek /etc/shadow)" = "ERR EACCES" ] && pass "app cannot read /etc/shadow" || fail "/etc/shadow readable"
  [ "$(peek "$DATA/projects/$SID/releases/$D/index.html")" = "ERR EACCES" ] && pass "app cannot read another project's release" || fail "other project's release readable"
  if poke /etc/rhinoserve-pwned | has '^ERR' && [ ! -e /etc/rhinoserve-pwned ]; then pass "app cannot write outside its directories"; else fail "app wrote to /etc"; fi
  [ "$(poke "$DATA/projects/$NID/releases/$D2/scratch")" = "WRITE-OK" ] && pass "app can write inside its own release" || fail "own release not writable"
  curl -s "http://127.0.0.1:$P2/whoami" | python3 -c "import sys,json; u,g,gs=json.load(sys.stdin); assert u!=0 and gs==[g], (u,g,gs)" \
    && pass "app has no supplementary groups and is not uid 0" || fail "whoami: $(curl -s "http://127.0.0.1:$P2/whoami")"
  built=$(curl -s "http://127.0.0.1:$P2/built")
  [ "$(echo "$built" | sed -n 1p)" = "$(id -u "sv-$NID")" ] && [ "$(echo "$built" | sed -n 2p)" = "$(id -g "sv-$NID")" ] \
    && pass "the build ran as the project user with supplementary groups dropped" || fail "build identity: $built"
  if curl -s "http://127.0.0.1:$P2/buildenv" | hasE 'hunter2|RHINOSERVE'; then fail "rhinoserve's environment leaked into the build"; else pass "the build did not inherit rhinoserve's environment"; fi
  if curl -s "http://127.0.0.1:$P2/env" | has 'hunter2'; then fail "rhinoserve's environment leaked into the app"; else pass "the app did not inherit rhinoserve's environment"; fi
  curl -s "http://127.0.0.1:$P2/env" | python3 -c "import sys,json; e=json.load(sys.stdin); assert e['GREETING']=='hello world' and int(e['PORT'])==$P2" \
    && pass "project variables and PORT reach the app via the env file" || fail "app env wrong"
  [ "$(stat -c %a "$DATA/env/$D2.env")" = 600 ] && pass "env file is mode 600" || fail "env file mode $(stat -c %a "$DATA/env/$D2.env")"
  # `hello worl[d]` so the grep process does not match its own command line.
  if [ "$(ps -eo args | grep -c 'hello worl[d]' || true)" != 0 ]; then fail "a variable value appears in a process command line"; else pass "variable values are not in any command line"; fi
  if systemctl show "$UNIT" -p Environment --value | has 'hello world'; then fail "value visible in systemctl show"; else pass "variable values are not visible in systemctl show"; fi
  [ "$(stat -c %a "$DATA/rhinoserve.db")" = 600 ] && pass "database file is mode 600" || fail "database mode $(stat -c %a "$DATA/rhinoserve.db")"
  [ "$(stat -c %a "$DATA")" = 711 ] && pass "data directory is traverse-only (711)" || fail "data dir mode $(stat -c %a "$DATA")"
  SU=$(lsof -nP -iTCP:"$SP" -sTCP:LISTEN -Fu | sed -n 's/^u//p' | head -1)
  [ -n "$SU" ] && [ "$SU" != 0 ] && pass "static site is served by a non-root process (uid $SU)" || fail "static site served by uid '$SU'"
  [ "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$SP/shadow-link")" != 200 ] && pass "a symlink to /etc/shadow in a repo is not served" || fail "static server served /etc/shadow"
  if curl -s "http://127.0.0.1:$SP/shadow-link" | has 'root:'; then fail "shadow content served"; fi

  echo "self-healing"
  OLDPID=$NPID
  kill -9 "$OLDPID"
  for _ in $(seq 1 60); do [ "$(via_code node.localhost /)" = 200 ] && break; sleep 0.5; done
  NEWPID=$(systemctl show "$UNIT" -p MainPID --value)
  [ "$NEWPID" != "$OLDPID" ] && [ "$NEWPID" != 0 ] && [ "$(via_code node.localhost /)" = 200 ] \
    && pass "systemd restarted the app after a crash (pid $OLDPID -> $NEWPID) and the proxy serves it again" || fail "app not restarted"
  systemd-run --quiet --collect --unit=rhinoserve-99999 sleep 1000 && pass "planted an orphan unit for the sweep" || fail "could not plant orphan"
fi

# ---- webhooks, polling, auto-deploy and branch previews ----
# Own fixture and project, so nothing above is disturbed. The server polls every 2s.
echo "auto-deploy"
mkdir -p "$WORK/auto-app" && git -C "$WORK/auto-app" init -q -b main
cat >"$WORK/auto-app/package.json" <<'EOF'
{"name":"auto","version":"1.0.0","scripts":{"start":"node server.js"}}
EOF
write_app() { # label: a server that prints the label and the preview-only variable
  cat >"$WORK/auto-app/server.js" <<EOF
require('http').createServer((req, res) => {
  if (req.url === '/env') res.end(JSON.stringify(process.env));
  else res.end('auto $1 ' + (process.env.PREVIEW_ONLY || '-') + '\n');
}).listen(process.env.PORT, '127.0.0.1');
EOF
}
head_of() { git -C "$WORK/auto-app" rev-parse "$1"; }
page() { curl -s -b "$JAR" -w '\n%{http_code}' "$BASE$1"; }
proj_json() { api "/api/v1/projects/$1"; }
deploy_count() { proj_json "$1" | json "len(d['deploys'])"; }
latest() { proj_json "$1" | json "' '.join(str(x) for x in (d['deploys'][0]['id'], d['deploys'][0]['status'], d['deploys'][0]['source']))"; }
project_id() { api /api/v1/projects | json "([p['id'] for p in d if p['name']=='$1'] or [''])[0]"; }
wait_latest() { # project id, source, status: wait for the newest deploy to have this source and status
  for _ in $(seq 1 240); do
    set -- "$1" "$2" "$3" $(latest "$1")
    [ "$6" = "$2" ] && [ "$5" = "$3" ] && return 0
    sleep 0.5
  done
  return 1
}
wait_project() { # name -> id of the project once its newest deploy is live
  for _ in $(seq 1 240); do
    pid=$(project_id "$1")
    if [ -n "$pid" ]; then
      st=$(proj_json "$pid" | json "d['deploys'][0]['status'] if d['deploys'] else ''")
      [ "$st" = live ] && { echo "$pid"; return 0; }
      [ "$st" = failed ] && { echo "FAILED"; return 1; }
    fi
    sleep 0.5
  done
  echo TIMEOUT; return 1
}
sign() { python3 -c "import hmac,hashlib,sys; print('sha256='+hmac.new(sys.argv[1].encode(), sys.stdin.buffer.read(), hashlib.sha256).hexdigest())" "$1"; }
hook() { # project event body [secret] -> "<response body> [<status>]"
  local sig; sig=$(printf '%s' "$3" | sign "${4:-$SECRET}")
  curl -s -w ' [%{http_code}]' -H "X-GitHub-Event: $2" -H "X-Hub-Signature-256: $sig" -H 'Content-Type: application/json' --data-binary "$3" "$BASE/hooks/github/$1"
}
push_body() { printf '{"ref":"refs/heads/%s","after":"%s"}' "$1" "$2"; }
expect() { # description, actual, pattern
  case "$2" in *$3*) pass "$1";; *) fail "$1 (got: $2)";; esac
}

write_app v1; commit "$WORK/auto-app" v1
AID=$(create auto-app "$WORK/auto-app")
set_domains "$AID" auto.localhost >/dev/null
curl -s -b "$JAR" -o /dev/null --data-urlencode "env=PROD_SECRET=prod-only-value" -d "branch=main" "$BASE/projects/$AID/settings"
AD1=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$AID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$AD1")" = live ] && via auto.localhost / | has 'auto v1 -' && pass "first deploy by hand is live" || fail "auto-app first deploy failed"

[ "$(post -d 'auto_deploy=on' "$BASE/projects/$AID/auto-deploy")" = 303 ] && pass "auto-deploy switched on" || fail "could not enable auto-deploy"
SECRET=$(api "/projects/$AID" | python3 -c "import sys,re; print(re.search(r'id=\"webhook-secret\">([0-9a-f]+)<', sys.stdin.read()).group(1))")
[ "${#SECRET}" = 64 ] && pass "a 64-character webhook secret was generated and shown on the project page" || fail "no webhook secret on the page"
if { api /api/v1/projects; proj_json "$AID"; } | hasE "$SECRET|webhook_secret|prod-only-value"; then fail "a secret leaked through the JSON API"; else pass "neither the webhook secret nor the variables appear in the JSON API"; fi

echo "webhook authentication"
body=$(push_body main "$(head_of main)")
expect "a wrong secret is rejected with 401" "$(hook "$AID" push "$body" wrong-secret)" '*\[401\]'
expect "a missing signature header is rejected with 401" "$(curl -s -w ' [%{http_code}]' -H 'X-GitHub-Event: push' -H 'Content-Type: application/json' --data-binary "$body" "$BASE/hooks/github/$AID")" '*\[401\]'
sig=$(printf '%s' "$body" | sign "$SECRET")
expect "a valid signature over a different body is rejected" "$(curl -s -w ' [%{http_code}]' -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: $sig" -H 'Content-Type: application/json' --data-binary "${body}x" "$BASE/hooks/github/$AID")" '*\[401\]'
expect "a project without a webhook secret is refused just like a wrong signature" "$(hook "$SID" push "$body")" '*\[401\]'
expect "and so is an unknown project" "$(hook 99999 push "$body")" '*\[401\]'
expect "a form-encoded delivery gets a 415 telling you what to change" "$(curl -s -w ' [%{http_code}]' -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: $sig" -H 'Content-Type: application/x-www-form-urlencoded' --data-binary "$body" "$BASE/hooks/github/$AID")" '*application/json*\[415\]'
expect "ping answers pong" "$(hook "$AID" ping '{"zen":"hi"}')" '*pong*\[200\]'
expect "other events are ignored" "$(hook "$AID" issues '{"action":"opened"}')" '*ignored*\[200\]'
expect "a tag push is ignored" "$(hook "$AID" push "$(printf '{"ref":"refs/tags/v1","after":"%s"}' "$(head_of main)")")" '*not a branch push*'
expect "a malformed commit id is ignored" "$(hook "$AID" push "$(push_body main not-a-sha)")" '*no valid commit id*'

echo "push to main deploys"
write_app v2; commit "$WORK/auto-app" v2
V2=$(head_of main)
out=$(hook "$AID" push "$(push_body main "$V2")")
# The 2s poller may get to the new commit first; either is correct.
case "$out" in
  *'"deploying"'*'[202]'*) SRC=webhook; pass "a signed push to the deployed branch is accepted (202)";;
  *"already has a deploy"*|*"already queued"*) SRC=poll; pass "a signed push is accepted (the poller had already taken the commit)";;
  *) fail "a signed push to the deployed branch: $out";;
esac
wait_latest "$AID" "$SRC" live && pass "the $SRC deploy went live" || fail "webhook deploy did not go live: $(latest "$AID")"
via auto.localhost / | has 'auto v2 -' && pass "the new commit is being served" || fail "v2 not served"
proj_json "$AID" | json "d['deploys'][0]['commit_sha']" | has "$V2" && pass "the deploy records the pushed commit" || fail "commit not recorded"
n1=$(deploy_count "$AID")
expect "redelivering the same push creates nothing" "$(hook "$AID" push "$(push_body main "$V2")")" '*already has a deploy*\[200\]'
sleep 2; [ "$(deploy_count "$AID")" = "$n1" ] && pass "still $n1 deploys after the replay" || fail "replay created a deploy"

echo "auto-deploy off"
post -d '' "$BASE/projects/$AID/auto-deploy" >/dev/null
write_app v3; commit "$WORK/auto-app" v3
expect "a push is ignored while auto-deploy is off" "$(hook "$AID" push "$(push_body main "$(head_of main)")")" '*auto-deploy is off*\[200\]'
sleep 6
[ "$(deploy_count "$AID")" = "$n1" ] && via auto.localhost / | has 'auto v2 -' && pass "neither the webhook nor the poller deployed it (still v2)" || fail "deployed while off"

echo "polling"
post -d 'auto_deploy=on' "$BASE/projects/$AID/auto-deploy" >/dev/null
# The deploy before this one can be the poller's too, so wait for a new one first.
for _ in $(seq 1 80); do [ "$(deploy_count "$AID")" -gt "$n1" ] && break; sleep 0.5; done
wait_latest "$AID" poll live && pass "the poller deployed a commit no webhook ever announced" || fail "poller did not deploy: $(latest "$AID")"
via auto.localhost / | has 'auto v3 -' && pass "and it is being served" || fail "v3 not served"

echo "a failing commit is not retried forever"
echo "process.exit(1)" >"$WORK/auto-app/server.js"; commit "$WORK/auto-app" broken
wait_latest "$AID" poll failed && pass "the poller tried the broken commit once and it failed its health gate" || fail "broken commit not attempted: $(latest "$AID")"
nb=$(deploy_count "$AID"); sleep 9
[ "$(deploy_count "$AID")" = "$nb" ] && pass "no further deploys over 4+ poll intervals ($nb in total)" || fail "the failing commit was redeployed: $nb -> $(deploy_count "$AID")"
via auto.localhost / | has 'auto v3 -' && pass "production kept serving the last good release" || fail "production lost its release"
write_app v4; commit "$WORK/auto-app" v4
wait_latest "$AID" poll live && via auto.localhost / | has 'auto v4 -' && pass "pushing a fix deploys it" || fail "fix not deployed"

echo "branch previews"
for b in feature/x feature/y feature/z; do
  git -C "$WORK/auto-app" checkout -q -b "$b"
  write_app "PREVIEW-${b#feature/}"; commit "$WORK/auto-app" "branch $b"
  git -C "$WORK/auto-app" checkout -q main
done
expect "a push to another branch is ignored while previews are off" "$(hook "$AID" push "$(push_body feature/x "$(head_of feature/x)")")" '*previews are off*'
curl -s -b "$JAR" -o /dev/null --data-urlencode 'preview_env=PREVIEW_ONLY=from-preview-env' \
  -d 'previews_enabled=on&preview_domain=pv.localhost&max_previews=2' "$BASE/projects/$AID/previews/settings"
[ "$(post -d 'previews_enabled=on&preview_domain=not%20a%20domain&max_previews=2&preview_env=' "$BASE/projects/$AID/previews/settings")" = 400 ] && pass "an invalid preview domain is rejected" || fail "bad preview domain accepted"
[ "$(post -d 'previews_enabled=on&preview_domain=pv.localhost&max_previews=99&preview_env=' "$BASE/projects/$AID/previews/settings")" = 400 ] && pass "an out-of-range preview limit is rejected" || fail "bad limit accepted"
out=$(hook "$AID" push "$(push_body feature/x "$(head_of feature/x)")")
expect "a push to a new branch creates a preview" "$out" '*auto-app-feature-x*"deploying"*\[202\]'
XID=$(wait_project auto-app-feature-x) && pass "preview auto-app-feature-x is live" || fail "preview did not go live: $XID"
expect "a preview has no webhook endpoint of its own" "$(hook "$XID" push "$(push_body feature/x "$(head_of feature/x)")")" '*\[401\]'
PX=feature-x-auto-app.pv.localhost
via "$PX" / | has 'auto PREVIEW-x from-preview-env' && pass "the preview serves its own branch at $PX, with the preview variables" || fail "preview content wrong: $(via "$PX" /)"
via auto.localhost / | has 'auto v4 -' && pass "production is unaffected by the preview" || fail "production changed"
via "$PX" /env | python3 -c "import sys,json; e=json.load(sys.stdin); assert 'PROD_SECRET' not in e and e['PREVIEW_ONLY']=='from-preview-env'" \
  && pass "the preview does NOT see production's variables" || fail "preview can see PROD_SECRET"
via auto.localhost /env | python3 -c "import sys,json; e=json.load(sys.stdin); assert e['PROD_SECRET']=='prod-only-value' and 'PREVIEW_ONLY' not in e" \
  && pass "(control) production still has its own variable and not the preview's" || fail "production env wrong"
out=$(page /); echo "$out" | has 'auto-app' && ! echo "$out" | has 'auto-app-feature-x' && echo "$out" | has '+1 preview' \
  && pass "the dashboard lists the project with '+1 preview', not the preview itself" || fail "dashboard shows previews wrongly"

echo "opt in to production variables"
nx=$(deploy_count "$XID")
# Settings first: the poller may deploy the commit as soon as it exists.
curl -s -b "$JAR" -o /dev/null --data-urlencode 'preview_env=PREVIEW_ONLY=from-preview-env' \
  -d 'previews_enabled=on&preview_domain=pv.localhost&max_previews=2&preview_inherit_env=on' "$BASE/projects/$AID/previews/settings"
git -C "$WORK/auto-app" checkout -q feature/x; echo "// touch" >>"$WORK/auto-app/server.js"; commit "$WORK/auto-app" "x again"; git -C "$WORK/auto-app" checkout -q main
# The 2s poller may get to the new commit before our webhook call does; either is correct.
out=$(hook "$AID" push "$(push_body feature/x "$(head_of feature/x)")")
case "$out" in
  *auto-app-feature-x*deploying*|*"already has a deploy"*|*"already queued"*) pass "a push to an existing preview is accepted (by the webhook, or already taken by the poller)";;
  *) fail "push to an existing preview: $out";;
esac
for _ in $(seq 1 240); do
  [ "$(deploy_count "$XID")" -gt "$nx" ] && [ "$(latest "$XID" | cut -d' ' -f2)" = live ] && break; sleep 0.5
done
[ "$(deploy_count "$XID")" -gt "$nx" ] && [ "$(latest "$XID" | cut -d' ' -f2)" = live ] && pass "and the preview redeployed that commit" || fail "preview did not redeploy: $(latest "$XID")"
via "$PX" /env | python3 -c "import sys,json; e=json.load(sys.stdin); assert e['PROD_SECRET']=='prod-only-value' and e['PREVIEW_ONLY']=='from-preview-env'" \
  && pass "with the opt-in on, the preview gets production's variables too (its own values still win)" || fail "inherit opt-in did not apply"

echo "preview limit and cleanup"
sleep 1
[ "$(post -d 'branch=feature/y' "$BASE/projects/$AID/previews")" = 303 ] && pass "a branch can be deployed as a preview by hand" || fail "manual preview failed"
YID=$(wait_project auto-app-feature-y) && pass "preview auto-app-feature-y is live" || fail "y preview: $YID"
[ "$(post -d 'branch=--evil' "$BASE/projects/$AID/previews")" = 400 ] && pass "an invalid branch name is rejected" || fail "bad branch accepted"
post -d 'branch=feature/z' "$BASE/projects/$AID/previews" >/dev/null
ZID=$(wait_project auto-app-feature-z) && pass "preview auto-app-feature-z is live (3 created, limit 2)" || fail "z preview: $ZID"
for _ in $(seq 1 60); do [ "$(via_code "$PX" /)" = 404 ] && break; sleep 0.5; done
[ "$(via_code "$PX" /)" = 404 ] && [ -z "$(project_id auto-app-feature-x)" ] && pass "the least recently active preview (feature/x) was evicted and its route is gone" || fail "oldest preview not evicted"
[ -n "$(project_id auto-app-feature-y)" ] && [ -n "$ZID" ] && pass "the newer previews are kept" || fail "wrong previews evicted"
expect "deleting a branch removes its preview" "$(hook "$AID" push "$(printf '{"ref":"refs/heads/feature/y","after":"%040d","deleted":true}' 0)")" '*removing-preview*\[202\]'
for _ in $(seq 1 60); do [ -z "$(project_id auto-app-feature-y)" ] && break; sleep 0.5; done
[ -z "$(project_id auto-app-feature-y)" ] && [ "$(via_code feature-y-auto-app.pv.localhost /)" = 404 ] && pass "preview y is gone after its branch was deleted" || fail "preview y survived branch deletion"

echo "deleting a project removes its previews"
ZPORT=$(deploy_port "$(proj_json "$ZID" | json "d['project']['current_deploy_id']")")
post "$BASE/projects/$AID/delete" >/dev/null
[ -z "$(project_id auto-app)" ] && [ -z "$(project_id auto-app-feature-z)" ] && pass "parent and preview rows are gone" || fail "rows left behind"
port_open "$ZPORT" && fail "the preview's app is still running" || pass "the preview's process was stopped"
[ "$(via_code feature-z-auto-app.pv.localhost /)" = 404 ] && [ "$(via_code auto.localhost /)" = 404 ] && pass "all their routes are gone" || fail "routes survived"
[ ! -d "$DATA/projects/$ZID" ] && [ ! -d "$DATA/projects/$AID" ] && pass "their files were removed" || fail "files left behind"
if [ "$MODE" = system ]; then
  if id "sv-$ZID" >/dev/null 2>&1 || id "sv-$AID" >/dev/null 2>&1; then fail "project users left behind"; else pass "their system users were removed"; fi
fi

# ---- Doppler: variables fetched from Doppler at deploy time ----
# A stand-in Doppler (it only accepts one token, and its mode is read from a file, so the test can
# take it "down"). It answers slowly so the deploy's curl is visible in `ps` for a while.
echo "doppler"
DTOKEN="dp.st.prd.SMOKETOKEN$$x7890"   # this run's own, so the process checks ignore other runs
echo ok >"$WORK/doppler-mode"; : >"$WORK/doppler-seen"
cat >"$WORK/fake-doppler.py" <<'PYEOF'
import http.server, os, sys, time
PORT, WORK, TOKEN = int(sys.argv[1]), sys.argv[2], os.environ['DTOKEN']
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        auth = self.headers.get('Authorization', '')
        open(WORK + '/doppler-seen', 'a').write(self.path + ' ' + auth + '\n')
        time.sleep(0.8)
        mode = open(WORK + '/doppler-mode').read().strip()
        if mode == 'down':
            code, body = 503, b'{"messages":["maintenance"]}'
        elif auth != 'Bearer ' + TOKEN:
            code, body = 401, b'{"messages":["Invalid Auth token"],"success":false}'
        else:
            code, body = 200, b'{"DOPPLER_SECRET":"from-doppler","GREETING":"doppler wins","API_KEY":"sk_live_smoke","DOPPLER_CONFIG":"prd"}'
        self.send_response(code); self.send_header('Content-Length', str(len(body))); self.end_headers(); self.wfile.write(body)
http.server.ThreadingHTTPServer(('127.0.0.1', PORT), H).serve_forever()
PYEOF
DTOKEN="$DTOKEN" "$PY" "$WORK/fake-doppler.py" "$DPORT" "$WORK" &
DOP_PID=$!
sleep 0.5
mkdir -p "$WORK/doppler-app" && git -C "$WORK/doppler-app" init -q -b main
cat >"$WORK/doppler-app/package.json" <<'JSEOF'
{"name":"dop","version":"1.0.0","scripts":{"build":"env > .build-env","start":"node server.js"}}
JSEOF
cat >"$WORK/doppler-app/server.js" <<'JSEOF'
const fs = require('fs');
require('http').createServer((req, res) => {
  let build = ''; try { build = fs.readFileSync('.build-env', 'utf8'); } catch (e) {}
  res.end(JSON.stringify({ run: process.env, build }));
}).listen(process.env.PORT, '127.0.0.1');
JSEOF
commit "$WORK/doppler-app" v1
DID=$(create doppler-app "$WORK/doppler-app")
set_domains "$DID" dop.localhost >/dev/null
curl -s -b "$JAR" -o /dev/null --data-urlencode $'env=GREETING=manual\nDOPPLER_SECRET=manual-value\nKEEP=kept' -d 'branch=main' "$BASE/projects/$DID/settings"
dop_post() { curl -s -b "$JAR" -w '\n%{http_code}' "$@" "$BASE/projects/$DID/doppler"; }

out=$(dop_post -d 'action=save' -d 'token=not-a-token')
echo "$out" | has 'service token' && [ "$(echo "$out" | tail -1)" = 400 ] && pass "a token that is not a service token is refused" || fail "bad token accepted"
out=$(dop_post -d 'action=save' -d 'token=dp.st.prd.WRONGTOKEN1234567890')
echo "$out" | has 'rejected the token' && [ "$(echo "$out" | tail -1)" = 400 ] && pass "a token Doppler rejects is refused (it is checked before saving)" || fail "rejected token was saved"
if echo "$out" | has 'WRONGTOKEN'; then fail "an error page echoed the token"; else pass "and the error does not echo the token"; fi
out=$(dop_post -d 'action=save' -d "token=$DTOKEN")
echo "$out" | has 'Connected to Doppler' && [ "$(echo "$out" | tail -1)" = 200 ] && pass "the right token is verified and saved" || fail "token not saved: $out"
if echo "$out" | has 'SMOKETOKEN'; then fail "the page shows the saved token"; else pass "the saved token is shown only masked"; fi
if api "/api/v1/projects/$DID" | has 'SMOKETOKEN'; then fail "the JSON API leaks the Doppler token"; else pass "the JSON API never includes it"; fi

# The deploy runs curl while the stand-in is slow: sample the process list across that window.
: >"$WORK/doppler-ps"; : >"$WORK/doppler-leak"
( for _ in $(seq 1 80); do ps -eo args | grep -E '[c]url .*--max-redirs' >>"$WORK/doppler-ps" || true; ps -eo args | grep "SMOKETOKE[N]$$" >>"$WORK/doppler-leak" || true; sleep 0.05; done ) &
SAMPLER=$!
DD=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$DID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$DD")" = live ] && pass "a deploy with Doppler secrets goes live" || { api "/projects/$DID/deploys/$DD/log"; fail "doppler deploy failed"; }
wait "$SAMPLER" 2>/dev/null || true
[ -s "$WORK/doppler-ps" ] && pass "(precondition) curl was running while the secrets were fetched" || fail "never saw curl, so the check below proves nothing"
if [ -s "$WORK/doppler-leak" ]; then fail "the Doppler token appears in a command line: $(cat "$WORK/doppler-leak")"; else pass "the token appears in no process's command line"; fi
[ -z "$(ls "$DATA/tmp" 2>/dev/null)" ] && pass "the temporary credential files were deleted" || fail "left behind: $(ls "$DATA/tmp")"
has 'Bearer dp.st.prd' <"$WORK/doppler-seen" && pass "Doppler received the token as a bearer credential" || fail "Doppler never saw the token"
via dop.localhost / | python3 -c "
import sys, json
d = json.load(sys.stdin); e = d['run']
assert e['DOPPLER_SECRET'] == 'from-doppler', 'doppler must win over the manual value'
assert e['GREETING'] == 'doppler wins' and e['API_KEY'] == 'sk_live_smoke'
assert e['KEEP'] == 'kept', 'variables only set by hand survive'
assert 'DOPPLER_SECRET=from-doppler' in d['build'] and 'API_KEY=sk_live_smoke' in d['build'], 'the build sees the secrets too'
" && pass "the app and its build get Doppler's values over the manual ones; manual-only values survive" || fail "environment wrong"
logtext=$(api "/projects/$DID/deploys/$DD/log")
echo "$logtext" | has 'doppler: fetched 4 variable' && pass "the deploy log says how many variables were fetched" || fail "no fetch note in the log"
if echo "$logtext" | hasE 'sk_live_smoke|from-doppler'; then fail "the deploy log contains a secret value"; else pass "and never a value"; fi
[ "$(stat -c %a "$DATA/doppler/$DID.json" 2>/dev/null || stat -f %Lp "$DATA/doppler/$DID.json")" = 600 ] && pass "the fallback copy of the secrets is mode 600" || fail "fallback copy has the wrong mode"
api "/api/v1/audit?limit=500" | python3 -c "import sys,json; d=json.load(sys.stdin); assert any(e['action']=='doppler.connect' and e['detail']=='production token set' for e in d); assert 'SMOKETOKEN' not in json.dumps(d)" \
  && pass "the audit log records the connection, not the token" || fail "audit log wrong"

echo "doppler outage"
echo down >"$WORK/doppler-mode"
DD2=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$DID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$DD2")" = failed ] && pass "with Doppler down a new deploy fails instead of shipping without its secrets" || fail "deploy did not fail"
api "/projects/$DID/deploys/$DD2/log" | has 'rather than ship stale secrets' && pass "and says why" || fail "no explanation in the log"
via dop.localhost / | has '"DOPPLER_SECRET":"from-doppler"' && pass "the live release keeps serving untouched" || fail "live release disturbed by the failed deploy"
# Left down on purpose: the restart below must bring the app back from the last good copy.

# ---- custom build and start commands set on the project page ----
echo "custom commands"
mkdir -p "$WORK/custom-app" && git -C "$WORK/custom-app" init -q -b main
echo "just a readme: nothing rhinoserve can detect" >"$WORK/custom-app/README.md"
cat >"$WORK/custom-app/hello.sh" <<'EOF'
#!/bin/sh
echo "hello from a custom build" > greeting.txt
EOF
commit "$WORK/custom-app" v1
CID=$(create custom-app "$WORK/custom-app")
set_domains "$CID" custom.localhost >/dev/null
cmd_post() { curl -s -b "$JAR" -w '\n%{http_code}' "$@" "$BASE/projects/$CID/commands"; }

CD0=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$CID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$CD0")" = failed ] && pass "a repo with no recognised stack fails to deploy by default" || fail "unexpected: $(deploy_status "$CD0")"
api "/projects/$CID/deploys/$CD0/log" | hasI 'rhinoserve.toml' && pass "and the log suggests setting a start command" || fail "no hint in the log"

out=$(cmd_post --data-urlencode "start=python3 -m http.server \$PORT --bind 127.0.0.1" --data-urlencode "build=sh hello.sh" -d 'install=' -d 'health=/greeting.txt')
[ "$(echo "$out" | tail -1)" = 200 ] && echo "$out" | has 'Your commands apply' && pass "custom build and start commands are saved from the project page" || fail "save failed: $out"
out=$(cmd_post --data-urlencode $'start=python3 -m http.server\nrm -rf /' -d 'build=' -d 'install=' -d 'health=')
[ "$(echo "$out" | tail -1)" = 400 ] && echo "$out" | has 'single line' && pass "a multi-line start command is refused" || fail "bad command accepted"

CD1=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$CID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$CD1")" = live ] && pass "the repo deploys with only the commands from the page" || { api "/projects/$CID/deploys/$CD1/log"; fail "custom deploy failed"; }
log1=$(api "/projects/$CID/deploys/$CD1/log")
echo "$log1" | has "using the project's own build, start, health" && pass "the build log says custom commands are in use" || fail "log does not mention them"
echo "$log1" | has 'sh hello.sh' && pass "and shows the build command that ran" || fail "build command not run"
via custom.localhost /greeting.txt | has 'hello from a custom build' && pass "the app started by the custom command serves what the custom build produced" || fail "custom app not serving"
api "/api/v1/audit?limit=500" | python3 -c "import sys,json; d=json.load(sys.stdin); sys.exit(0 if any(e['action']=='project.commands' and e['target']=='custom-app' and e['detail']=='custom: build, start, health' for e in d) else 1)" \
  && pass "the audit log names the fields changed" || fail "audit entry wrong"
api "/api/v1/audit?limit=500" | has 'http.server' && fail "the audit log recorded the command text" || pass "and not the commands themselves"

# A failing custom build stops the deploy and leaves the live release serving.
cmd_post --data-urlencode "start=python3 -m http.server \$PORT --bind 127.0.0.1" --data-urlencode "build=sh -c 'exit 7'" -d 'install=' -d 'health=/greeting.txt' >/dev/null
CD2=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$CID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$CD2")" = failed ] && pass "a failing custom build command fails the deploy" || fail "failing build did not fail the deploy"
via custom.localhost /greeting.txt | has 'hello from a custom build' && pass "and the live release keeps serving" || fail "live release disturbed"

# Clearing the fields returns to detection.
cmd_post -d 'install=' -d 'build=' -d 'start=' -d 'health=' >/dev/null
CD3=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$CID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$CD3")" = failed ] && pass "with the fields cleared the project is auto-detected again (and fails as before)" || fail "clearing did not restore detection"

# ---- a fixed public port: reachable by IP and port, no hostname, stable across deploys ----
echo "public port"
mkdir -p "$WORK/port-app" && git -C "$WORK/port-app" init -q -b main
printf '{"name":"portapp","version":"1.0.0","scripts":{"start":"node server.js"}}' >"$WORK/port-app/package.json"
echo "require('http').createServer((q, r) => r.end('port v1\\n')).listen(process.env.PORT, '127.0.0.1');" >"$WORK/port-app/server.js"
commit "$WORK/port-app" v1
PRJ=$(create port-app "$WORK/port-app")
set_domains "$PRJ" port.localhost >/dev/null
PD0=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$PRJ/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$PD0")" = live ] && pass "a project for the public-port checks is live" || fail "port-app did not deploy"
XPORT="${XPORT:-$((PORT + 3000))}"; XPORT2="$((XPORT + 1))"
pp_post() { curl -s -b "$JAR" -w '\n%{http_code}' "$@" "$BASE/projects/$PRJ/public-port"; }
direct() { curl -s --max-time 5 "http://127.0.0.1:$1$2"; }   # no Host header of a project: just IP and port

if port_open "$XPORT"; then fail "port $XPORT is already in use on this machine; set XPORT to a free one"; fi
out=$(pp_post -d 'port=abc'); [ "$(echo "$out" | tail -1)" = 400 ] && echo "$out" | has '1 to 65535' && pass "a non-numeric port is refused" || fail "bad port accepted"
out=$(pp_post -d 'port=0'); [ "$(echo "$out" | tail -1)" = 400 ] && pass "port 0 is refused" || fail "port 0 accepted"
out=$(pp_post -d "port=$XPORT")
[ "$(echo "$out" | tail -1)" = 200 ] && echo "$out" | has "Listening on port $XPORT" && pass "a public port is opened from the project page" || fail "public port not opened: $out"
port_open "$XPORT" && pass "the port is really listening on the machine" || fail "nothing listens on $XPORT"
direct "$XPORT" / | has 'port v1' && pass "requests by IP and port (any host) reach the project's live release" || fail "public port does not serve the project"
[ "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: some.unrelated.name' "http://127.0.0.1:$XPORT/")" = 200 ] && pass "whatever Host a client sends, it goes to this project" || fail "host header changed the routing"
api "/projects/$PRJ" | has "Live at" && api "/projects/$PRJ" | has ":$XPORT" && pass "the project page links to it" || fail "project page does not show the public port"
api "/api/v1/projects" | has "public_port" && pass "(the API lists it)" || true

# Another project cannot take the same port; a port something else holds is refused and the old one kept.
out=$(curl -s -b "$JAR" -w '\n%{http_code}' -d "port=$XPORT" "$BASE/projects/$SID/public-port")
[ "$(echo "$out" | tail -1)" = 400 ] && echo "$out" | has 'already the public port of project' && pass "another project cannot take the same port" || fail "port shared between projects"
"$PY" -c "import socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(('127.0.0.1', $XPORT2)); s.listen(); time.sleep(8)" &
HOLD=$!; sleep 0.5
out=$(pp_post -d "port=$XPORT2")
[ "$(echo "$out" | tail -1)" = 400 ] && echo "$out" | has 'already in use' && pass "a port another program holds is refused with a clear reason" || fail "busy port not reported: $out"
direct "$XPORT" / | has 'port v1' && pass "and the previous public port keeps working" || fail "old port lost after a failed change"
kill "$HOLD" 2>/dev/null || true; wait "$HOLD" 2>/dev/null || true

# The port outlives a redeploy: same port, new release, no gap.
sed -i.bak "s/port v1/port v2/" "$WORK/port-app/server.js" && rm -f "$WORK/port-app/server.js.bak"; commit "$WORK/port-app" v2
(for _ in $(seq 1 120); do direct "$XPORT" / >>"$WORK/xport-seen.txt" || echo FAIL >>"$WORK/xport-seen.txt"; sleep 0.1; done) &
LOOP=$!
PD=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$PRJ/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$PD")" = live ] && pass "a redeploy goes live" || fail "redeploy failed"
wait "$LOOP" 2>/dev/null || true
direct "$XPORT" / | has 'port v2' && pass "the same public port now serves the new release" || fail "public port still on the old release"
if has FAIL <"$WORK/xport-seen.txt"; then fail "requests failed on the public port during the redeploy"; else pass "no request on the public port failed during the redeploy"; fi
has 'port v1' <"$WORK/xport-seen.txt" && has 'port v2' <"$WORK/xport-seen.txt" && pass "(it saw both releases, so the swap happened under load)" || fail "swap was not observed"

# It is still there after rhinoserve restarts (re-checked by the restart section below), and the
# audit log has it.
api "/api/v1/audit?limit=500" | python3 -c "import sys,json; d=json.load(sys.stdin); sys.exit(0 if any(e['action']=='project.public_port' and e['detail']=='port $XPORT' for e in d) else 1)" \
  && pass "the audit log records the port" || fail "audit entry missing"

# ---- audit log ----
echo "audit log"
audit_json() { api "/api/v1/audit?limit=500"; }
audit_has() { # python expression over one entry `e`; true if any entry matches
  audit_json | python3 -c "import sys,json; d=json.load(sys.stdin); sys.exit(0 if any($1 for e in d) else 1)"
}
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/audit")" = 401 ] && pass "the audit API requires login" || fail "audit API is open"
audit_has "e['action']=='login' and e['actor']=='admin' and e['ip']=='127.0.0.1'" && pass "a successful login is recorded with who and from where" || fail "login not audited"
audit_has "e['action']=='login.failed' and e['target']=='admin'" && pass "a failed login is recorded (without the password)" || fail "failed login not audited"
audit_has "e['action']=='project.create' and e['target']=='node-app' and '$WORK/node-app' in e['detail']" && pass "project creation is recorded" || fail "project.create not audited"
audit_has "e['action']=='project.settings' and e['target']=='node-app' and 'GREETING' in e['detail']" && pass "a variable change is recorded by name" || fail "settings change not audited"
audit_has "e['action']=='deploy.trigger' and e['actor']=='webhook'" && audit_has "e['action']=='deploy.trigger' and e['actor']=='poller'" \
  && pass "deploys started by the webhook and the poller are attributed to them" || fail "automatic deploys not attributed"
audit_has "e['action']=='deploy.rollback' and e['target']=='node-app'" && pass "a rollback is recorded" || fail "rollback not audited"
audit_has "e['action']=='preview.evict' and e['actor']=='system'" && audit_has "e['action']=='preview.delete' and e['actor']=='webhook'" \
  && pass "preview eviction (system) and branch-deletion cleanup (webhook) are recorded" || fail "preview lifecycle not audited"
audit_has "e['action']=='project.delete' and e['target']=='auto-app'" && pass "project deletion is recorded" || fail "project.delete not audited"
if audit_json | hasE "hello world|prod-only-value|$SECRET|demo-password|password123"; then fail "a secret or variable value leaked into the audit log"; else pass "no variable value, webhook secret or password appears anywhere in the audit log"; fi
# Before the flood below, which would (correctly) hit the throttle.
curl -s -o /dev/null -H 'X-Forwarded-For: 203.0.113.9' -d 'username=spoof&password=x' "$BASE/login"
audit_has "e['target']=='spoof' and e['ip']=='203.0.113.9'" && pass "X-Forwarded-For is honored when the peer is loopback (our own proxy)" || fail "forwarded address not recorded"
before=$(audit_json | python3 -c "import sys,json; print(sum(1 for e in json.load(sys.stdin) if e['action']=='login.failed'))")
for i in $(seq 1 45); do curl -s -o /dev/null -d "username=nobody$i&password=wrong" "$BASE/login"; done
after=$(audit_json | python3 -c "import sys,json; print(sum(1 for e in json.load(sys.stdin) if e['action']=='login.failed'))")
[ $((after - before)) -ge 1 ] && [ $((after - before)) -le 30 ] && pass "45 failed logins from strangers added only $((after - before)) audit rows (capped at 30/minute)" || fail "audit flood protection: +$((after - before))"
out=$(page /audit); [ "${out##*$'\n'}" = 200 ] && echo "$out" | has 'Audit log' && echo "$out" | has 'project.create' && pass "the audit page renders" || fail "audit page wrong"

# ---- app logs ----
echo "app logs"
LOGF="$DATA/projects/$NID/logs/app-$D2.log"
curl -s -N --max-time 14 -b "$JAR" "$BASE/projects/$NID/logs/stream" >"$WORK/sse-live.txt" &
SSE=$!
sleep 1
via node.localhost "/say?x=hello-from-test" >/dev/null
sleep 2; wait "$SSE" 2>/dev/null || true
grep -q 'starting.* on port' "$WORK/sse-live.txt" && pass "a viewer first sees the app's recent output" || fail "no initial tail: $(head -c 300 "$WORK/sse-live.txt")"
grep -q 'SAY x=hello-from-test' "$WORK/sse-live.txt" && pass "a line logged after the viewer connected arrives live" || fail "live line missing"
api "/projects/$NID/deploys/$D2/app-log" | has 'SAY x=hello-from-test' && pass "the raw log has it too" || fail "raw log missing the line"
out=$(page "/projects/$NID/logs"); [ "${out##*$'\n'}" = 200 ] && echo "$out" | has 'EventSource' && echo "$out" | has 'deploy #' && pass "the logs page renders" || fail "logs page wrong"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/projects/$NID/logs/stream")" = 303 ] && pass "log streams require login" || fail "log stream is open"

echo "log rotation (limit 1 MB, checked every 2s)"
curl -s -N --max-time 40 -b "$JAR" "$BASE/projects/$NID/logs/stream" >"$WORK/sse-rot.txt" &
SSE2=$!
sleep 1
via node.localhost "/spam?3" >/dev/null
# A check can come while the app is still writing; what is written after it is for the next one.
for _ in $(seq 1 40); do [ -f "$LOGF.1" ] && [ "$(wc -c <"$LOGF")" -lt 1048576 ] && break; sleep 0.5; done
[ -f "$LOGF.1" ] && pass "a 3 MB log was rotated aside" || fail "log was not rotated"
sz=$(wc -c <"$LOGF" | tr -d ' ')
[ "$sz" -lt 1048576 ] && pass "the live log is back under the limit ($sz bytes); the last quarter was kept in .1 ($(wc -c <"$LOGF.1" | tr -d ' ') bytes)" || fail "live log still $sz bytes"
via node.localhost "/say?x=after-rotation" >/dev/null
sleep 2
grep -q 'after-rotation' "$LOGF" && pass "the app keeps logging into the same file after rotation (append mode)" || fail "app output lost after rotation"
grep -q 'log rotated' "$WORK/sse-rot.txt" && grep -q 'after-rotation' "$WORK/sse-rot.txt" && pass "a viewer following the log is told about the rotation and keeps following" || fail "stream did not survive rotation: $(tail -c 300 "$WORK/sse-rot.txt")"
kill "$SSE2" 2>/dev/null; wait "$SSE2" 2>/dev/null || true

# ---- alerts: a signed webhook, deploy events, and an outage ----
echo "alert delivery"
RPORT=$((PORT + 2000))
cat >"$WORK/receiver.py" <<'EOF'
import hashlib, hmac, http.server, json, sys, time
OUT, SECRET_FILE, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
        if self.path.startswith('/slow'):
            time.sleep(4)
        try:
            secret = open(SECRET_FILE).read().strip().encode()
        except OSError:
            secret = b''
        want = 'sha256=' + hmac.new(secret, body, hashlib.sha256).hexdigest()
        got = self.headers.get('X-Rhinoserve-Signature-256', '')
        record = {'path': self.path, 'event': self.headers.get('X-Rhinoserve-Event'),
                  'sig_ok': hmac.compare_digest(want, got), 'ctype': self.headers.get('Content-Type'),
                  'body': json.loads(body or b'{}')}
        with open(OUT, 'a') as f:
            f.write(json.dumps(record) + '\n')
        self.send_response(500 if self.path.startswith('/fail') else 200)
        self.end_headers()
        self.wfile.write(b'ok')

    def log_message(self, *args):
        pass

http.server.ThreadingHTTPServer(('127.0.0.1', PORT), Handler).serve_forever()
EOF
: >"$WORK/received.jsonl"; : >"$WORK/receiver.secret"
"$PY" -I "$WORK/receiver.py" "$WORK/received.jsonl" "$WORK/receiver.secret" "$RPORT" &
RECV_PID=$!
sleep 1

events() { # event [substring of the body] -> how many deliveries match
  python3 - "$WORK/received.jsonl" "$@" <<'EOF'
import sys, json
path, event = sys.argv[1], sys.argv[2]
needle = sys.argv[3] if len(sys.argv) > 3 else None
print(sum(1 for line in open(path) if (r := json.loads(line))['event'] == event and (needle is None or needle in json.dumps(r['body']))))
EOF
}
wait_event() { # event [substring] [seconds=40]
  for _ in $(seq 1 $(( ${3:-40} * 2 ))); do [ "$(events "$1" "${2:-}")" -ge 1 ] 2>/dev/null && return 0; sleep 0.5; done
  return 1
}
set_alerts() { # webhook url, extra form fields
  curl -s -b "$JAR" -o /dev/null -w '%{http_code}' --data-urlencode "webhook_url=$1" \
    -d "cpu_pct=90&mem_pct=90&disk_pct=99&down_checks=3${2:-}" "$BASE/alerts/settings"
}
[ "$(set_alerts "ftp://nope/x")" = 400 ] && pass "a non-http webhook URL is rejected" || fail "bad URL accepted"
[ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' --data-urlencode "webhook_url=http://127.0.0.1:$RPORT/hook" -d 'cpu_pct=90&mem_pct=90&disk_pct=90&down_checks=0' "$BASE/alerts/settings")" = 400 ] && pass "an out-of-range 'down after' is rejected" || fail "bad threshold accepted"
[ "$(set_alerts "http://127.0.0.1:$RPORT/hook")" = 303 ] && pass "the webhook is configured" || fail "could not configure the webhook"
page /alerts | sed -n 's/.*id="alert-secret">\([0-9a-f]*\)<.*/\1/p' | head -1 >"$WORK/receiver.secret"
[ "$(wc -c <"$WORK/receiver.secret" | tr -d ' ')" -ge 64 ] && pass "a signing secret was generated" || fail "no signing secret on the alerts page"
out=$(page /alerts); echo "$out" | has "127.0.0.1:$RPORT/…" && ! echo "$out" | has "/hook" && pass "the page shows only the webhook's host, never its full URL" || fail "full webhook URL is visible"
if api /api/v1/alerts | has "$RPORT"; then fail "the alerts API exposes the webhook URL"; else pass "the alerts API does not expose the webhook URL"; fi

out=$(curl -s -b "$JAR" -w ' [%{http_code}]' -X POST "$BASE/alerts/test")
expect "a test notification is delivered" "$out" '*Test notification delivered*\[200\]'
[ "$(events alert.test)" = 1 ] && pass "the receiver got the test event" || fail "receiver did not get the test event"
python3 - "$WORK/received.jsonl" <<'EOF' && pass "its HMAC-SHA256 signature verifies against the shared secret, and the body carries Slack and Discord keys" || fail "signature or payload wrong"
import sys, json
r = json.loads(open(sys.argv[1]).readline())
assert r['sig_ok'] and r['ctype'] == 'application/json'
assert r['body']['text'] == r['body']['content'] and r['body']['event'] == 'alert.test'
EOF

set_alerts "http://127.0.0.1:$RPORT/fail" >/dev/null
out=$(curl -s -b "$JAR" -w ' [%{http_code}]' -X POST "$BASE/alerts/test")
expect "a receiver that answers 500 is reported as a failed delivery" "$out" '*Delivery failed*\[502\]'
echo "$out" | has '/fail' && fail "the failure message leaks the webhook URL" || pass "and the message does not leak the URL"

echo "the webhook URL stays out of the process list"
set_alerts "http://127.0.0.1:$RPORT/slow-TOKEN$$" >/dev/null
curl -s -b "$JAR" -o /dev/null -X POST "$BASE/alerts/test" &
TESTPID=$!
sleep 1.5
# `grep -c` reads all of ps's output. `grep -q` would exit at the first match and kill ps with
# SIGPIPE, which under pipefail makes a *match* look like "no match": a leak would pass.
[ "$(ps -eo args | grep -c '[c]url .*--max-redirs' || true)" -ge 1 ] && pass "(precondition) curl is running mid-delivery" || fail "curl was not running, so the check below would prove nothing"
# `TOKE[N]` is the usual trick: the grep process's own command line must not match its pattern.
leak=$(ps -eo pid,args | grep "slow-TOKE[N]$$" || true)
if [ -n "$leak" ]; then fail "the webhook URL appears in a process command line: $leak"; else pass "while curl delivers, the URL appears in no process's command line"; fi
leak=$(ps -eo pid,args | grep 'X-Rhinoserve-Signatur[e]' || true)
if [ -n "$leak" ]; then fail "the signature header appears in a command line: $leak"; else pass "nor does the signature header"; fi
wait "$TESTPID" 2>/dev/null || true
set_alerts "http://127.0.0.1:$RPORT/hook" >/dev/null
# An alert of the test machine's own may still be on its way out.
for _ in $(seq 1 40); do [ -z "$(ls "$DATA/tmp" 2>/dev/null)" ] && break; sleep 0.5; done
[ -z "$(ls "$DATA/tmp" 2>/dev/null)" ] && pass "the temporary curl config files were deleted" || fail "curl config files left behind: $(ls "$DATA/tmp")"

echo "deploy notifications"
ED2=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$EVID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$ED2")" = failed ] && pass "a deploy that fails" || fail "evil deploy did not fail"
wait_event deploy.failed evil-app 20 && pass "is announced as deploy.failed, naming the project" || fail "no deploy.failed notification"
python3 - "$WORK/received.jsonl" <<'EOF' && pass "with the reason" || fail "failure reason missing"
import sys, json
rows = [json.loads(l) for l in open(sys.argv[1])]
r = [x for x in rows if x['event'] == 'deploy.failed' and x['body']['deploy']['project'] == 'evil-app'][-1]
assert r['sig_ok'] and 'regular file' in r['body']['deploy']['error']
EOF
LD=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$SID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$LD")" = live ] && sleep 2
[ "$(events deploy.live)" = 0 ] && pass "a successful deploy is silent by default" || fail "deploy.live sent although it is off"
set_alerts "http://127.0.0.1:$RPORT/hook" "&notify_live=on" >/dev/null
LD=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$SID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$LD")" = live ] && wait_event deploy.live static-app 20 && pass "and announced once 'notify when live' is on" || fail "no deploy.live notification"
set_alerts "http://127.0.0.1:$RPORT/hook" >/dev/null

echo "an outage"
FIRING0=$(events alert.firing '"kind": "down"')
freeze() {
  if [ "$MODE" = system ]; then systemctl kill --signal=SIGSTOP "rhinoserve-$D2.service"
  else kill -STOP -- "-$(api "/api/v1/deploys/$D2" | json "d['pid']")"; fi
}
thaw() {
  if [ "$MODE" = system ]; then systemctl kill --signal=SIGCONT "rhinoserve-$D2.service"
  else kill -CONT -- "-$(api "/api/v1/deploys/$D2" | json "d['pid']")"; fi
}
[ "$(api /api/v1/projects/$NID/uptime | json "d['last']['ok']")" = True ] && pass "the app is being checked and is up" || fail "no passing check for node-app"
sleep 5
[ "$(events alert.firing '"kind": "down"')" = "$FIRING0" ] && pass "no alert while it is healthy" || fail "an alert fired for a healthy app"
freeze
wait_event alert.firing node-app 45 && pass "freezing the app's whole process group raises exactly the down alert" || { thaw; fail "no down alert after the app froze"; }
[ "$(api /api/v1/alerts | json "len([a for a in d['firing'] if a['kind']=='down' and a['project_id']==$NID])")" = 1 ] && pass "it is listed as firing through the API" || { thaw; fail "firing alert missing from the API"; }
out=$(page "/projects/$NID"); echo "$out" | has 'data-health="down"' && pass "the project page shows it as down" || { thaw; fail "project page does not show down"; }
out=$(page /); echo "$out" | has 'dot down' && pass "and so does the dashboard" || { thaw; fail "dashboard does not show down"; }
sleep 8
[ "$(events alert.firing node-app)" = 1 ] && pass "several more failed checks do not fire it again" || { thaw; fail "the down alert fired more than once"; }
thaw
wait_event alert.resolved node-app 45 && pass "thawing it resolves the alert" || fail "no alert.resolved after recovery"
sleep 8
[ "$(events alert.firing node-app)" = 1 ] && [ "$(events alert.resolved node-app)" = 1 ] && pass "across the whole outage: exactly one firing and one resolved notification" || fail "firing=$(events alert.firing node-app) resolved=$(events alert.resolved node-app)"
[ "$(api /api/v1/alerts | json "len([a for a in d['firing'] if a['kind'] == 'down'])")" = 0 ] && pass "nothing is left firing" || fail "an alert is still firing"
api /api/v1/projects/$NID/uptime | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['up_pct']<100 and d['last']['ok'] and not d['down_alert'], d" && pass "24-hour uptime recorded the outage (below 100%) and the app is up again" || fail "uptime numbers wrong"
python3 - "$WORK/received.jsonl" <<'EOF' && pass "every delivery so far carried a valid signature (except the deliberate failure test)" || fail "a delivery had a bad signature"
import sys, json
bad = [r for r in map(json.loads, open(sys.argv[1])) if not r['sig_ok']]
assert not bad, bad
EOF
via node.localhost / | has 'node v2' && pass "and the app serves normally" || fail "app not serving after thaw"
echo "metrics"
mjson() { api "/api/v1/projects/$NID/metrics"; }
n=$(mjson | json "len(d['points'])")
[ "$n" -ge 3 ] && pass "the sampler recorded $n points for node-app" || fail "only $n metric samples"
mjson | python3 -c "import sys,json; d=json.load(sys.stdin)['points']; assert any((p['mem_bytes'] or 0) > 1_000_000 for p in d), d" \
  && pass "memory is measured (more than 1 MB resident)" || fail "no memory figure"
mjson | python3 -c "import sys,json; d=json.load(sys.stdin)['points']; assert any(p['cpu'] is None for p in d) and any(p['cpu'] is not None for p in d), d" \
  && pass "the first sample of an instance has no CPU figure and later ones do (never a fake 0)" || fail "CPU samples wrong: $(mjson | head -c 400)"
via node.localhost "/burn?3" >/dev/null
sleep 3
mjson | python3 -c "import sys,json,time; d=json.load(sys.stdin)['points']; r=[p['cpu'] for p in d if p['ts']>=time.time()-15 and p['cpu'] is not None]; assert r and max(r)>30, r" \
  && pass "a 3-second CPU burn shows up as high CPU" || fail "burn not visible: $(mjson | head -c 600)"
api /api/v1/system/metrics | python3 -c "import sys,json; d=json.load(sys.stdin)['points']; assert len(d)>=3 and all(p['disk_pct']>0 and p['load_pct']>=0 for p in d), d[:2]" \
  && pass "the host is sampled too (load and disk)" || fail "host metrics missing"
out=$(page "/projects/$NID"); echo "$out" | has '<svg' && echo "$out" | has 'Resources' && pass "the project page charts CPU and memory" || fail "no charts on the project page"
out=$(page /system); [ "${out##*$'\n'}" = 200 ] && echo "$out" | has 'Disk used' && echo "$out" | has '<svg' && pass "the system page renders" || fail "system page wrong"
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/system/metrics")" = 401 ] && pass "metrics require login" || fail "metrics are open"

echo "resource alerts"
set_thresholds() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' --data-urlencode "webhook_url=" -d "cpu_pct=$1&mem_pct=$2&disk_pct=$3&down_checks=3" "$BASE/alerts/settings"; }
set_thresholds 90 90 1 >/dev/null
wait_event alert.firing disk_high 40 && pass "disk usage over a 1% threshold, sustained for 3 samples, fires disk_high" || fail "no disk alert"
[ "$(events alert.firing disk_high)" = 1 ] && sleep 6 && [ "$(events alert.firing disk_high)" = 1 ] && pass "and it does not fire again while it stays over" || fail "disk alert repeated"
out=$(page /system); echo "$out" | has 'disk_high' && pass "the system page lists it" || fail "system page does not show the disk alert"
set_thresholds 90 90 99 >/dev/null
wait_event alert.resolved disk_high 40 && pass "restoring the threshold resolves it" || fail "disk alert did not resolve"
mem0=$(events alert.firing memory_high)
set_thresholds 90 1 99 >/dev/null
sleep 12
if [ "$(uname)" = Linux ]; then
  [ "$(events alert.firing memory_high)" -gt "$mem0" ] && pass "memory over a 1% threshold fires memory_high (measurable on Linux)" || fail "no memory alert on Linux"
else
  [ "$(events alert.firing memory_high)" = "$mem0" ] && pass "memory cannot be measured on this platform, so it never raises a memory alert" || fail "memory alert fired from an unknown value"
fi
set_thresholds 90 90 99 >/dev/null
sleep 8
[ "$(api /api/v1/alerts | json "len([a for a in d['firing'] if a['kind'] != 'cpu_high'])")" = 0 ] && pass "nothing is left firing" || fail "an alert is still firing: $(api /api/v1/alerts | head -c 300)"
FIRING_BEFORE_RESTART=$(events alert.firing '"kind": "down"')

# ---- the server-rendered UI and the live log stream ----
echo "ui"
page() { curl -s -b "$JAR" -w '\n%{http_code}' "$BASE$1"; }
out=$(page /); [ "${out##*$'\n'}" = 200 ] && echo "$out" | has 'node-app' && echo "$out" | has 'static-app' \
  && echo "$out" | has "http://node.localhost:$PPORT" && echo "$out" | has 'rel="icon"' \
  && pass "dashboard lists the projects, links their domains, and declares a favicon" || fail "dashboard page wrong"
out=$(page "/projects/$NID"); [ "${out##*$'\n'}" = 200 ] && echo "$out" | has 'Deploy main' && echo "$out" | has 'GREETING=hello world' \
  && echo "$out" | has 'node.localhost' && echo "$out" | has "Live at" && echo "$out" | has "Roll back" \
  && pass "project page shows deploys, variables, domains and a rollback button" || fail "project page wrong"
out=$(page "/projects/$NID/deploys/$D3"); [ "${out##*$'\n'}" = 200 ] && echo "$out" | has 'EventSource' \
  && pass "deploy page renders" || fail "deploy page wrong"
stream=$(curl -s -N --max-time 8 -b "$JAR" "$BASE/projects/$NID/deploys/$D3/stream" || true)
echo "$stream" | has 'event: done' && echo "$stream" | has 'health check' && echo "$stream" | has 'event: status' \
  && pass "SSE streams the log, status, and a done event" || fail "SSE stream wrong: $stream"
code=$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -d 'branch=main&env=NOT+VALID' "$BASE/projects/$NID/settings")
[ "$code" = 400 ] && pass "invalid variables rejected" || fail "invalid variables gave $code"
code=$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' "$BASE/projects/$NID/deploys/999999")
[ "$code" = 404 ] && pass "unknown deploy is a 404" || fail "unknown deploy gave $code"
curl -s -b "$JAR" -c "$JAR" -o /dev/null -X POST "$BASE/logout"
[ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' "$BASE/api/v1/projects")" = 401 ] && pass "logout invalidates the session" || fail "session survived logout"
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"

# ---- restart: apps survive (system) or are relaunched (dev); routes come back ----
echo "restart"
if [ "$MODE" = system ]; then KEEP_PID=$(systemctl show "rhinoserve-$D2.service" -p MainPID --value); fi
kill -TERM "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""
if [ "$MODE" = system ]; then
  curl -sf "http://127.0.0.1:$P2/" | has "node v2" && pass "apps keep serving while rhinoserve is down" || fail "app died with rhinoserve"
else
  port_open "$P2" && fail "app outlived rhinoserve" || pass "apps stopped with rhinoserve"
fi
start_server
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
for _ in $(seq 1 60); do [ "$(via_code node.localhost /)" = 200 ] && break; sleep 0.5; done
via node.localhost / | has "node v2" && pass "live release is routed again through the proxy" || fail "release not relaunched"
via static.localhost / | has "static v1" && pass "static site is routed again" || fail "static site not relaunched"
for _ in $(seq 1 60); do direct "$XPORT" / | has 'port v' && break; sleep 0.5; done
direct "$XPORT" / | has 'port v2' && pass "the public port came back after rhinoserve restarted" || fail "public port not restored after restart"
for _ in $(seq 1 60); do [ "$(via_code dop.localhost /)" = 200 ] && break; sleep 0.5; done
via dop.localhost / | has '"DOPPLER_SECRET":"from-doppler"' && pass "with Doppler still down, a restart brings the app back with its last good secrets" || fail "app relaunched without its Doppler secrets"
[ "$(via_code empty.localhost /)" = 503 ] && pass "domains reloaded from the database" || fail "domains not reloaded"
sleep 10
[ "$(events alert.firing '"kind": "down"')" = "$FIRING_BEFORE_RESTART" ] && pass "restarting rhinoserve raised no false 'down' alert while apps were being brought back" || fail "a false alert fired across the restart"
if [ "$MODE" = system ]; then
  [ "$(systemctl show "rhinoserve-$D2.service" -p MainPID --value)" = "$KEEP_PID" ] && [ "$(deploy_port "$D2")" = "$P2" ] \
    && pass "the running app was adopted: same pid ($KEEP_PID) and port ($P2), not restarted" || fail "app was restarted instead of adopted"
  for _ in $(seq 1 20); do systemctl is-active --quiet rhinoserve-99999.service || break; sleep 0.5; done
  if systemctl is-active --quiet rhinoserve-99999.service; then fail "orphaned unit was not swept"; else pass "an orphaned unit left by a crash was stopped on startup"; fi
fi

# ---- delete ----
echo "delete"
NP=$(deploy_port "$D2")
curl -s -b "$JAR" -o /dev/null -X POST "$BASE/projects/$NID/delete"
port_open "$NP" && fail "deleted project still running" || pass "delete stops the app"
[ "$(via_code node.localhost /)" = 404 ] && pass "delete removes its domain route" || fail "route survived delete"
curl -s -b "$JAR" -o /dev/null -X POST "$BASE/projects/$PRJ/delete"
for _ in $(seq 1 20); do port_open "$XPORT" || break; sleep 0.25; done
port_open "$XPORT" && fail "deleting the project left its public port open" || pass "delete closes its public port"
[ ! -d "$DATA/projects/$NID" ] && pass "delete removes its files" || fail "files left behind"
if [ "$MODE" = system ]; then
  if systemctl is-active --quiet "rhinoserve-$D2.service"; then fail "unit still active after delete"; else pass "delete stops the unit"; fi
  [ ! -e "$DATA/env/$D2.env" ] && pass "delete removes the env file" || fail "env file left behind"
  if id "sv-$NID" >/dev/null 2>&1; then fail "project user left behind"; else pass "delete removes the project user"; fi
fi

echo
echo "all smoke checks passed"
