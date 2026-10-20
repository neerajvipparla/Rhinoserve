#!/usr/bin/env bash
# End-to-end smoke test. Needs: git, curl, node, npm, python3, lsof.
# Usage: scripts/smoke.sh [workdir]     (builds target/debug/serveit first)
#
# SERVEIT_MODE=dev (default)  plain child processes; runs anywhere.
# SERVEIT_MODE=system         the real systemd runner; needs root + systemd + a prebuilt
#                             SERVEIT_BIN. Run it through scripts/test-systemd.sh.
set -euo pipefail

MODE="${SERVEIT_MODE:-dev}"
if [ -n "${SERVEIT_BIN:-}" ]; then
  BIN="$SERVEIT_BIN"
else
  cd "$(dirname "$0")/.."
  cargo build -q
  BIN="$PWD/target/debug/serveit"
fi
DEVARG=()
[ "$MODE" = dev ] && DEVARG=(--dev)
WORK="${1:-$(mktemp -d)}"
PORT="${PORT:-18080}"
PPORT="${PPORT:-$((PORT + 1000))}"
BASE="http://127.0.0.1:$PORT"
PROXY="http://127.0.0.1:$PPORT"
# Not under /tmp in system mode: units get a private /tmp and would not see the releases.
if [ "$MODE" = system ]; then DATA=/srv/serveit-smoke; else DATA="$WORK/data"; fi
JAR="$WORK/cookies.txt"
SERVER_PID=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- server log ---"; tail -40 "$WORK/server.log" 2>/dev/null || true; exit 1; }
cleanup() { touch "$WORK/stop-loop" 2>/dev/null || true; [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true; }
trap cleanup EXIT

json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
via() { curl -s -H "Host: $1" "$PROXY$2"; }            # via host path: request through the proxy
via_code() { curl -s -o /dev/null -w '%{http_code}' -H "Host: $1" "$PROXY$2"; }

start_server() {
  SERVEIT_SECRET_TEST=hunter2 "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" \
    --proxy-bind "127.0.0.1:$PPORT" --dashboard-host dash.localhost --poll-interval 2 >>"$WORK/server.log" 2>&1 &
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
printf '[app.rate_limit]\nrequests_per_second = 1\nburst = 3\n' >"$WORK/static-app/serveit.toml"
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
echo "auth"
printf 'password123' | "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" init --username admin --password-stdin >/dev/null
printf 'x' | "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" init --username admin --password-stdin 2>/dev/null && fail "short/duplicate password accepted"
pass "init creates the admin and rejects bad input"
start_server

[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/projects")" = 401 ] && pass "API requires login" || fail "API open without login"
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
curl -sf "http://127.0.0.1:$SP/" | grep -q "static v1" && pass "static site served on port $SP" || fail "static content wrong"
via static.localhost / | grep -q "static v1" && pass "static site served through the proxy by hostname" || fail "proxy did not serve static site"
api "/projects/$SID/deploys/$D/log" | grep -q "healthy: new release is live" && pass "build log captured" || fail "build log missing"

# ---- node project: redeploy swaps releases with zero downtime ----
echo "node project"
NID=$(create node-app "$WORK/node-app")
set_domains "$NID" "node.localhost" >/dev/null
curl -s -b "$JAR" -o /dev/null -d "branch=main&env=GREETING%3Dhello+world" "$BASE/projects/$NID/settings"
D1=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$NID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$D1")" = live ] && pass "node deploy #1 live" || { api "/projects/$NID/deploys/$D1/log"; fail "node deploy #1 failed"; }
P1=$(deploy_port "$D1")
curl -sf "http://127.0.0.1:$P1/" | grep -q "node v1 hello world" && pass "app answers with its env var applied" || fail "node content wrong"
via node.localhost / | grep -q "node v1 hello world" && pass "node app served through the proxy" || fail "proxy did not serve node app"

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
  api "/projects/$NID/deploys/$D2/log" | grep -q "started on port" && break; sleep 0.05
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
via node.localhost / | grep -q "node v2" && pass "proxy now serves v2" || fail "v2 not served"
port_open "$P1" && fail "old release still listening on $P1" || pass "old release stopped, port $P1 free"
[ "$(deploy_status "$D1")" = superseded ] && pass "old deploy marked superseded" || fail "old deploy status wrong"
api "/projects/$NID/deploys/$D2/log" | grep -q "draining" && pass "log records the drain" || fail "drain not logged"

# ---- failed deploy keeps the live release ----
echo "failed deploy"
echo "process.exit(1)" >"$WORK/node-app/server.js"
commit "$WORK/node-app" broken
D3=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$NID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$D3")" = failed ] && pass "broken release failed its health gate" || fail "broken release was not rejected"
via node.localhost / | grep -q "node v2" && pass "proxy still serves the previous release" || fail "previous release was lost"
[ "$(api /api/v1/projects/$NID | json "d['project']['current_deploy_id']")" = "$D2" ] && pass "current deploy unchanged" || fail "current deploy changed"

# ---- an untrusted repo cannot make serveit read files outside it ----
echo "untrusted repo"
mkdir -p "$WORK/evil-app" && git -C "$WORK/evil-app" init -q -b main
ln -s /etc/passwd "$WORK/evil-app/Cargo.toml"
commit "$WORK/evil-app" evil
EVID=$(create evil-app "$WORK/evil-app")
ED=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$EVID/deploy" | json "d['deploy_id']")
[ "$(wait_deploy "$ED")" = failed ] && pass "a symlinked Cargo.toml fails the deploy" || fail "symlinked manifest was accepted"
api "/api/v1/deploys/$ED" | json "d['error']" | grep -q "regular file" && pass "the error says why" || fail "error does not mention symlink"
if api "/projects/$EVID/deploys/$ED/log" | grep -q 'root:'; then fail "target file content leaked into the log"; else pass "the target's content is not leaked into the log"; fi

# ---- rollback and roll-forward ----
echo "rollback"
[ "$(post "$BASE/projects/$NID/rollback/$D2")" = 400 ] && pass "rolling back to the live release is refused" || fail "rollback to live accepted"
[ "$(post "$BASE/projects/$NID/rollback/$D3")" = 400 ] && pass "rolling back to a failed release is refused" || fail "rollback to failed accepted"
[ "$(post "$BASE/projects/$NID/rollback/$D1")" = 303 ] && pass "rollback to release #$D1 accepted" || fail "rollback failed"
via node.localhost / | grep -q "node v1 hello world" && pass "proxy serves v1 again" || fail "v1 not served after rollback"
port_open "$P2" && fail "v2 still listening on $P2" || pass "v2 stopped after rollback"
[ "$(deploy_status "$D1")" = live ] && [ "$(deploy_status "$D2")" = superseded ] && pass "statuses flipped" || fail "statuses wrong after rollback"
[ "$(post "$BASE/projects/$NID/rollback/$D2")" = 303 ] && pass "roll forward to release #$D2" || fail "roll forward failed"
via node.localhost / | grep -q "node v2" && pass "proxy serves v2 after rolling forward" || fail "v2 not served after roll-forward"
P2=$(deploy_port "$D2")

# ---- proxy behaviour: routing errors, upgrades, rate limit, dashboard host ----
echo "proxy"
[ "$(via_code nobody.localhost /)" = 404 ] && pass "unknown host is a 404" || fail "unknown host did not 404"
EID=$(create empty-app "$WORK/static-app"); set_domains "$EID" empty.localhost >/dev/null
[ "$(via_code empty.localhost /)" = 503 ] && pass "project with no live release is a 503" || fail "no-release project did not 503"
[ "$(set_domains "$SID" "static.localhost%0Anode.localhost")" = 400 ] && pass "a domain owned by another project is refused" || fail "domain conflict accepted"
[ "$(set_domains "$SID" "Not_A_Domain")" = 400 ] && pass "an invalid domain is refused" || fail "invalid domain accepted"
via dash.localhost /healthz | grep -q '^ok$' && pass "dashboard reachable on its own hostname" || fail "dashboard host not routed"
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
curl -si -H 'Host: static.localhost' "$PROXY/" | grep -qi '^retry-after: ' && pass "429 carries Retry-After" || fail "no Retry-After header"
[ "$(via_code node.localhost /)" = 200 ] && pass "other projects are not rate limited" || fail "node project affected by static's limit"

# ---- real systemd: users, sandbox, secrets, self-healing ----
if [ "$MODE" = system ]; then
  echo "systemd sandbox"
  UNIT="serveit-$D2.service"
  NPID=$(systemctl show "$UNIT" -p MainPID --value)
  [ "$(ps -o user= -p "$NPID" | tr -d ' ')" = "sv-$NID" ] && pass "app process runs as sv-$NID, not root" || fail "app owner: $(ps -o user= -p "$NPID")"
  [ "$(systemctl show "$UNIT" -p User --value)" = "sv-$NID" ] && pass "unit is configured with User=sv-$NID" || fail "unit user wrong"
  peek() { curl -s "http://127.0.0.1:$P2/peek?$1"; }
  poke() { curl -s "http://127.0.0.1:$P2/poke?$1"; }
  [ "$(peek "$DATA/serveit.db")" = "ERR EACCES" ] && pass "app cannot read serveit's database" || fail "database readable: $(peek "$DATA/serveit.db")"
  [ "$(peek /etc/shadow)" = "ERR EACCES" ] && pass "app cannot read /etc/shadow" || fail "/etc/shadow readable"
  [ "$(peek "$DATA/projects/$SID/repo.git/HEAD")" = "ERR EACCES" ] && pass "app cannot read another project's git mirror" || fail "other project's mirror readable"
  [ "$(peek "$DATA/projects/$SID/releases/$D/index.html")" = "ERR EACCES" ] && pass "app cannot read another project's release" || fail "other project's release readable"
  if poke /etc/serveit-pwned | grep -q '^ERR' && [ ! -e /etc/serveit-pwned ]; then pass "app cannot write outside its directories"; else fail "app wrote to /etc"; fi
  [ "$(poke "$DATA/projects/$NID/releases/$D2/scratch")" = "WRITE-OK" ] && pass "app can write inside its own release" || fail "own release not writable"
  curl -s "http://127.0.0.1:$P2/whoami" | python3 -c "import sys,json; u,g,gs=json.load(sys.stdin); assert u!=0 and gs==[g], (u,g,gs)" \
    && pass "app has no supplementary groups and is not uid 0" || fail "whoami: $(curl -s "http://127.0.0.1:$P2/whoami")"
  built=$(curl -s "http://127.0.0.1:$P2/built")
  [ "$(echo "$built" | sed -n 1p)" != 0 ] && [ "$(echo "$built" | sed -n 2p | tr -d ' ')" = "$(echo "$built" | sed -n 1p)" ] \
    && pass "the build ran as the project user with supplementary groups dropped" || fail "build identity: $built"
  if curl -s "http://127.0.0.1:$P2/buildenv" | grep -qE 'hunter2|SERVEIT'; then fail "serveit's environment leaked into the build"; else pass "the build did not inherit serveit's environment"; fi
  if curl -s "http://127.0.0.1:$P2/env" | grep -q 'hunter2'; then fail "serveit's environment leaked into the app"; else pass "the app did not inherit serveit's environment"; fi
  curl -s "http://127.0.0.1:$P2/env" | python3 -c "import sys,json; e=json.load(sys.stdin); assert e['GREETING']=='hello world' and int(e['PORT'])==$P2" \
    && pass "project variables and PORT reach the app via the env file" || fail "app env wrong"
  [ "$(stat -c %a "$DATA/env/$D2.env")" = 600 ] && pass "env file is mode 600" || fail "env file mode $(stat -c %a "$DATA/env/$D2.env")"
  # `hello worl[d]` so the grep process does not match its own command line.
  if ps -eo args | grep -q 'hello worl[d]'; then fail "a variable value appears in a process command line"; else pass "variable values are not in any command line"; fi
  if systemctl show "$UNIT" -p Environment --value | grep -q 'hello world'; then fail "value visible in systemctl show"; else pass "variable values are not visible in systemctl show"; fi
  [ "$(stat -c %a "$DATA/serveit.db")" = 600 ] && pass "database file is mode 600" || fail "database mode $(stat -c %a "$DATA/serveit.db")"
  [ "$(stat -c %a "$DATA")" = 711 ] && pass "data directory is traverse-only (711)" || fail "data dir mode $(stat -c %a "$DATA")"
  SU=$(lsof -nP -iTCP:"$SP" -sTCP:LISTEN -Fu | sed -n 's/^u//p' | head -1)
  [ -n "$SU" ] && [ "$SU" != 0 ] && pass "static site is served by a non-root process (uid $SU)" || fail "static site served by uid '$SU'"
  [ "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$SP/shadow-link")" != 200 ] && pass "a symlink to /etc/shadow in a repo is not served" || fail "static server served /etc/shadow"
  if curl -s "http://127.0.0.1:$SP/shadow-link" | grep -q 'root:'; then fail "shadow content served"; fi

  echo "self-healing"
  OLDPID=$NPID
  kill -9 "$OLDPID"
  for _ in $(seq 1 60); do [ "$(via_code node.localhost /)" = 200 ] && break; sleep 0.5; done
  NEWPID=$(systemctl show "$UNIT" -p MainPID --value)
  [ "$NEWPID" != "$OLDPID" ] && [ "$NEWPID" != 0 ] && [ "$(via_code node.localhost /)" = 200 ] \
    && pass "systemd restarted the app after a crash (pid $OLDPID -> $NEWPID) and the proxy serves it again" || fail "app not restarted"
  systemd-run --quiet --collect --unit=serveit-99999 sleep 1000 && pass "planted an orphan unit for the sweep" || fail "could not plant orphan"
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
[ "$(wait_deploy "$AD1")" = live ] && via auto.localhost / | grep -q 'auto v1 -' && pass "first deploy by hand is live" || fail "auto-app first deploy failed"

[ "$(post -d 'auto_deploy=on' "$BASE/projects/$AID/auto-deploy")" = 303 ] && pass "auto-deploy switched on" || fail "could not enable auto-deploy"
SECRET=$(api "/projects/$AID" | python3 -c "import sys,re; print(re.search(r'id=\"webhook-secret\">([0-9a-f]+)<', sys.stdin.read()).group(1))")
[ "${#SECRET}" = 64 ] && pass "a 64-character webhook secret was generated and shown on the project page" || fail "no webhook secret on the page"
if { api /api/v1/projects; proj_json "$AID"; } | grep -qE "$SECRET|webhook_secret|prod-only-value"; then fail "a secret leaked through the JSON API"; else pass "neither the webhook secret nor the variables appear in the JSON API"; fi

echo "webhook authentication"
body=$(push_body main "$(head_of main)")
expect "a wrong secret is rejected with 401" "$(hook "$AID" push "$body" wrong-secret)" '*\[401\]'
expect "a missing signature header is rejected with 401" "$(curl -s -w ' [%{http_code}]' -H 'X-GitHub-Event: push' -H 'Content-Type: application/json' --data-binary "$body" "$BASE/hooks/github/$AID")" '*\[401\]'
sig=$(printf '%s' "$body" | sign "$SECRET")
expect "a valid signature over a different body is rejected" "$(curl -s -w ' [%{http_code}]' -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: $sig" -H 'Content-Type: application/json' --data-binary "${body}x" "$BASE/hooks/github/$AID")" '*\[401\]'
expect "a project without a webhook secret is a 404" "$(hook "$SID" push "$body")" '*\[404\]'
expect "an unknown project is a 404" "$(hook 99999 push "$body")" '*\[404\]'
expect "a form-encoded delivery gets a 415 telling you what to change" "$(curl -s -w ' [%{http_code}]' -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: $sig" -H 'Content-Type: application/x-www-form-urlencoded' --data-binary "$body" "$BASE/hooks/github/$AID")" '*application/json*\[415\]'
expect "ping answers pong" "$(hook "$AID" ping '{"zen":"hi"}')" '*pong*\[200\]'
expect "other events are ignored" "$(hook "$AID" issues '{"action":"opened"}')" '*ignored*\[200\]'
expect "a tag push is ignored" "$(hook "$AID" push "$(printf '{"ref":"refs/tags/v1","after":"%s"}' "$(head_of main)")")" '*not a branch push*'
expect "a malformed commit id is ignored" "$(hook "$AID" push "$(push_body main not-a-sha)")" '*no valid commit id*'

echo "push to main deploys"
write_app v2; commit "$WORK/auto-app" v2
V2=$(head_of main)
out=$(hook "$AID" push "$(push_body main "$V2")")
expect "a signed push to the deployed branch is accepted (202)" "$out" '*"deploying"*\[202\]'
wait_latest "$AID" webhook live && pass "the webhook deploy went live" || fail "webhook deploy did not go live: $(latest "$AID")"
via auto.localhost / | grep -q 'auto v2 -' && pass "the new commit is being served" || fail "v2 not served"
proj_json "$AID" | json "d['deploys'][0]['commit_sha']" | grep -q "$V2" && pass "the deploy records the pushed commit" || fail "commit not recorded"
n1=$(deploy_count "$AID")
expect "redelivering the same push creates nothing" "$(hook "$AID" push "$(push_body main "$V2")")" '*already has a deploy*\[200\]'
sleep 2; [ "$(deploy_count "$AID")" = "$n1" ] && pass "still $n1 deploys after the replay" || fail "replay created a deploy"

echo "auto-deploy off"
post -d '' "$BASE/projects/$AID/auto-deploy" >/dev/null
write_app v3; commit "$WORK/auto-app" v3
expect "a push is ignored while auto-deploy is off" "$(hook "$AID" push "$(push_body main "$(head_of main)")")" '*auto-deploy is off*\[200\]'
sleep 6
[ "$(deploy_count "$AID")" = "$n1" ] && via auto.localhost / | grep -q 'auto v2 -' && pass "neither the webhook nor the poller deployed it (still v2)" || fail "deployed while off"

echo "polling"
post -d 'auto_deploy=on' "$BASE/projects/$AID/auto-deploy" >/dev/null
wait_latest "$AID" poll live && pass "the poller deployed a commit no webhook ever announced" || fail "poller did not deploy: $(latest "$AID")"
via auto.localhost / | grep -q 'auto v3 -' && pass "and it is being served" || fail "v3 not served"

echo "a failing commit is not retried forever"
echo "process.exit(1)" >"$WORK/auto-app/server.js"; commit "$WORK/auto-app" broken
wait_latest "$AID" poll failed && pass "the poller tried the broken commit once and it failed its health gate" || fail "broken commit not attempted: $(latest "$AID")"
nb=$(deploy_count "$AID"); sleep 9
[ "$(deploy_count "$AID")" = "$nb" ] && pass "no further deploys over 4+ poll intervals ($nb in total)" || fail "the failing commit was redeployed: $nb -> $(deploy_count "$AID")"
via auto.localhost / | grep -q 'auto v3 -' && pass "production kept serving the last good release" || fail "production lost its release"
write_app v4; commit "$WORK/auto-app" v4
wait_latest "$AID" poll live && via auto.localhost / | grep -q 'auto v4 -' && pass "pushing a fix deploys it" || fail "fix not deployed"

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
expect "a preview has no webhook endpoint of its own (404)" "$(hook "$XID" push "$(push_body feature/x "$(head_of feature/x)")")" '*\[404\]'
PX=feature-x-auto-app.pv.localhost
via "$PX" / | grep -q 'auto PREVIEW-x from-preview-env' && pass "the preview serves its own branch at $PX, with the preview variables" || fail "preview content wrong: $(via "$PX" /)"
via auto.localhost / | grep -q 'auto v4 -' && pass "production is unaffected by the preview" || fail "production changed"
via "$PX" /env | python3 -c "import sys,json; e=json.load(sys.stdin); assert 'PROD_SECRET' not in e and e['PREVIEW_ONLY']=='from-preview-env'" \
  && pass "the preview does NOT see production's variables" || fail "preview can see PROD_SECRET"
via auto.localhost /env | python3 -c "import sys,json; e=json.load(sys.stdin); assert e['PROD_SECRET']=='prod-only-value' and 'PREVIEW_ONLY' not in e" \
  && pass "(control) production still has its own variable and not the preview's" || fail "production env wrong"
out=$(page /); echo "$out" | grep -q 'auto-app' && ! echo "$out" | grep -q 'auto-app-feature-x' && echo "$out" | grep -q '+1 preview' \
  && pass "the dashboard lists the project with '+1 preview', not the preview itself" || fail "dashboard shows previews wrongly"

echo "opt in to production variables"
git -C "$WORK/auto-app" checkout -q feature/x; echo "// touch" >>"$WORK/auto-app/server.js"; commit "$WORK/auto-app" "x again"; git -C "$WORK/auto-app" checkout -q main
curl -s -b "$JAR" -o /dev/null --data-urlencode 'preview_env=PREVIEW_ONLY=from-preview-env' \
  -d 'previews_enabled=on&preview_domain=pv.localhost&max_previews=2&preview_inherit_env=on' "$BASE/projects/$AID/previews/settings"
expect "pushing to an existing preview redeploys that preview" "$(hook "$AID" push "$(push_body feature/x "$(head_of feature/x)")")" '*auto-app-feature-x*"deploying"*\[202\]'
wait_latest "$XID" webhook live || fail "preview redeploy: $(latest "$XID")"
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

# ---- the server-rendered UI and the live log stream ----
echo "ui"
page() { curl -s -b "$JAR" -w '\n%{http_code}' "$BASE$1"; }
out=$(page /); [ "${out##*$'\n'}" = 200 ] && echo "$out" | grep -q 'node-app' && echo "$out" | grep -q 'static-app' \
  && echo "$out" | grep -q "http://node.localhost:$PPORT" && echo "$out" | grep -q 'rel="icon"' \
  && pass "dashboard lists the projects, links their domains, and declares a favicon" || fail "dashboard page wrong"
out=$(page "/projects/$NID"); [ "${out##*$'\n'}" = 200 ] && echo "$out" | grep -q 'Deploy main' && echo "$out" | grep -q 'GREETING=hello world' \
  && echo "$out" | grep -q 'node.localhost' && echo "$out" | grep -q "Served at" && echo "$out" | grep -q "Roll back" \
  && pass "project page shows deploys, variables, domains and a rollback button" || fail "project page wrong"
out=$(page "/projects/$NID/deploys/$D3"); [ "${out##*$'\n'}" = 200 ] && echo "$out" | grep -q 'EventSource' \
  && pass "deploy page renders" || fail "deploy page wrong"
stream=$(curl -s -N --max-time 8 -b "$JAR" "$BASE/projects/$NID/deploys/$D3/stream" || true)
echo "$stream" | grep -q 'event: done' && echo "$stream" | grep -q 'health check' && echo "$stream" | grep -q 'event: status' \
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
if [ "$MODE" = system ]; then KEEP_PID=$(systemctl show "serveit-$D2.service" -p MainPID --value); fi
kill -TERM "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""
if [ "$MODE" = system ]; then
  curl -sf "http://127.0.0.1:$P2/" | grep -q "node v2" && pass "apps keep serving while serveit is down" || fail "app died with serveit"
else
  port_open "$P2" && fail "app outlived serveit" || pass "apps stopped with serveit"
fi
start_server
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
for _ in $(seq 1 60); do [ "$(via_code node.localhost /)" = 200 ] && break; sleep 0.5; done
via node.localhost / | grep -q "node v2" && pass "live release is routed again through the proxy" || fail "release not relaunched"
via static.localhost / | grep -q "static v1" && pass "static site is routed again" || fail "static site not relaunched"
[ "$(via_code empty.localhost /)" = 503 ] && pass "domains reloaded from the database" || fail "domains not reloaded"
if [ "$MODE" = system ]; then
  [ "$(systemctl show "serveit-$D2.service" -p MainPID --value)" = "$KEEP_PID" ] && [ "$(deploy_port "$D2")" = "$P2" ] \
    && pass "the running app was adopted: same pid ($KEEP_PID) and port ($P2), not restarted" || fail "app was restarted instead of adopted"
  for _ in $(seq 1 20); do systemctl is-active --quiet serveit-99999.service || break; sleep 0.5; done
  if systemctl is-active --quiet serveit-99999.service; then fail "orphaned unit was not swept"; else pass "an orphaned unit left by a crash was stopped on startup"; fi
fi

# ---- delete ----
echo "delete"
NP=$(deploy_port "$D2")
curl -s -b "$JAR" -o /dev/null -X POST "$BASE/projects/$NID/delete"
port_open "$NP" && fail "deleted project still running" || pass "delete stops the app"
[ "$(via_code node.localhost /)" = 404 ] && pass "delete removes its domain route" || fail "route survived delete"
[ ! -d "$DATA/projects/$NID" ] && pass "delete removes its files" || fail "files left behind"
if [ "$MODE" = system ]; then
  if systemctl is-active --quiet "serveit-$D2.service"; then fail "unit still active after delete"; else pass "delete stops the unit"; fi
  [ ! -e "$DATA/env/$D2.env" ] && pass "delete removes the env file" || fail "env file left behind"
  if id "sv-$NID" >/dev/null 2>&1; then fail "project user left behind"; else pass "delete removes the project user"; fi
fi

echo
echo "all smoke checks passed"
