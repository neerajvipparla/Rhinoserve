#!/usr/bin/env bash
# End-to-end test of HTTPS through Caddy in front of rhinoserve, with a real Caddy and real
# certificates (from Caddy's own private CA, so no internet, domain or Let's Encrypt is needed).
#
#   CADDY_BIN=/path/to/caddy scripts/test-caddy.sh      # or have `caddy` on PATH
#
# Needs: caddy, git, curl, node, python3. Caddy runs on high ports with its own data directory and
# never touches the system trust store. rhinoserve runs in dev mode against a temporary directory.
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
B="${B:-19100}"; P=$((B + 1)); H=$((B + 2)); S=$((B + 3))   # dashboard, proxy, caddy http, caddy https
BASE="http://127.0.0.1:$B"; JAR="$WORK/cookies.txt"
SERVER_PID=""; CADDY_PID=""
pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- rhinoserve ---"; tail -20 "$WORK/rhinoserve.log" 2>/dev/null || true; echo "--- caddy ---"; tail -25 "$WORK/caddy.log" 2>/dev/null || true; exit 1; }
cleanup() { [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true; [ -n "$CADDY_PID" ] && kill "$CADDY_PID" 2>/dev/null || true; }
trap cleanup EXIT
# Counting matches reads all of the input; `grep -q` would kill the producer with SIGPIPE under pipefail.
has() { grep -c -- "$1" >/dev/null; }
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
# A request through Caddy: the name is resolved to this machine, the certificate is not verified
# (it comes from Caddy's private CA), and the name is sent for SNI like a browser would.
tls() { local name="$1" path="$2"; shift 2; curl -sk --max-time 10 --resolve "$name:$S:127.0.0.1" "$@" "https://$name:$S$path"; }

echo "workdir: $WORK   caddy: $("$CADDY" version | cut -d' ' -f1)"
mkdir -p "$WORK/app"
git -C "$WORK/app" init -q -b main
printf '{"name":"echo","version":"1.0.0","scripts":{"start":"node server.js"}}' >"$WORK/app/package.json"
cat >"$WORK/app/server.js" <<'EOF'
require('http').createServer((req, res) => {
  const h = req.headers;
  res.end(JSON.stringify({ path: req.url, host: h.host, xff: h['x-forwarded-for'], xfp: h['x-forwarded-proto'], xfh: h['x-forwarded-host'] }) + '\n');
}).listen(process.env.PORT, '127.0.0.1');
EOF
git -C "$WORK/app" add -A && git -C "$WORK/app" -c user.name=t -c user.email=t@t commit -q -m v1

# ---- rhinoserve, behind Caddy: proxy on loopback only, forwarding headers trusted ----
printf 'password123' | "$BIN" --dev --data-dir "$WORK/data" init --username admin --password-stdin >/dev/null
"$BIN" --dev --data-dir "$WORK/data" serve --bind "127.0.0.1:$B" --proxy-bind "127.0.0.1:$P" \
  --dashboard-host dash.localhost --trust-local-proxy --secure-cookies >"$WORK/rhinoserve.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 50); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"

# ---- Caddy: the generated Caddyfile, plus one line only a test needs ----
"$BIN" caddy-config --dashboard "127.0.0.1:$B" --upstream "127.0.0.1:$P" --internal --http-port "$H" --https-port "$S" \
  | awk 'done == 0 && /^[{]$/ { print; print "\tskip_install_trust"; done = 1; next } { print }' >"$WORK/Caddyfile"
# Never let a test touch the machine's trust store (Caddy would otherwise try to `sudo`).
awk '/skip_install_trust/ {n++} END {exit n == 1 ? 0 : 1}' "$WORK/Caddyfile" || fail "the test Caddyfile does not skip trust installation"
"$CADDY" validate --config "$WORK/Caddyfile" --adapter caddyfile >"$WORK/validate.log" 2>&1 && pass "the generated Caddyfile is valid Caddy configuration" || { cat "$WORK/validate.log"; fail "caddy rejected the generated Caddyfile"; }
XDG_DATA_HOME="$WORK/caddy-data" XDG_CONFIG_HOME="$WORK/caddy-config" "$CADDY" run --config "$WORK/Caddyfile" --adapter caddyfile >"$WORK/caddy.log" 2>&1 &
CADDY_PID=$!
for _ in $(seq 1 50); do curl -sk --max-time 2 -o /dev/null --resolve "dash.localhost:$S:127.0.0.1" "https://dash.localhost:$S/healthz" && break; sleep 0.2; done

if curl -s --max-time 2 -o /dev/null http://127.0.0.1:2019/config/; then fail "Caddy's control port is open to every program here"; else pass "Caddy's control port is off"; fi

# ---- a project ----
curl -s -b "$JAR" -o /dev/null -d "name=echo&repo_url=$WORK/app&branch=main" "$BASE/projects"
ID=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='echo'][0]")
curl -s -b "$JAR" -o /dev/null -d 'domains=app.localhost' "$BASE/projects/$ID/domains"
D=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$ID/deploy" | json "d['deploy_id']")
for _ in $(seq 1 120); do s=$(api "/api/v1/deploys/$D" | json "d['status']"); case $s in live|failed) break;; esac; sleep 0.5; done
[ "$s" = live ] && pass "the project is deployed" || fail "deploy ended $s"

echo "permission check"
ask() { curl -s -o /dev/null -w '%{http_code}' "$BASE/api/v1/caddy/ask?domain=$1"; }
[ "$(ask app.localhost)" = 200 ] && pass "rhinoserve approves a certificate for a domain a project uses" || fail "ask refused app.localhost"
[ "$(ask dash.localhost)" = 200 ] && pass "and for the dashboard's own host name" || fail "ask refused the dashboard host"
[ "$(ask evil.localhost)" = 404 ] && pass "but not for a name nothing serves" || fail "ask approved an unknown name"
[ "$(ask '')" = 404 ] && pass "and not for an empty request" || fail "ask approved an empty name"

echo "https"
out=$(tls app.localhost /hdrs) || fail "no HTTPS answer from app.localhost"
echo "$out" | has '"path":"/hdrs"' && pass "HTTPS reaches the app through Caddy and rhinoserve" || fail "unexpected answer: $out"
echo "$out" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); assert d['xfp']=='https', d" && pass "the app is told the visitor used https (X-Forwarded-Proto)" || fail "app was told http: $out"
echo "$out" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); assert d['xff']=='127.0.0.1', d" && pass "the app sees the visitor's address, not Caddy's hop" || fail "wrong client address: $out"
spoofed=$(tls app.localhost /hdrs -H 'X-Forwarded-For: 6.6.6.6' -H 'X-Forwarded-Proto: http')
echo "$spoofed" | python3 -c "import sys,json; d=json.loads(sys.stdin.read()); assert d['xff']=='127.0.0.1' and d['xfp']=='https', d" \
  && pass "a visitor cannot forge their address or the scheme: Caddy overwrites both" || fail "forged headers got through: $spoofed"
curl -skv --max-time 10 --resolve "app.localhost:$S:127.0.0.1" "https://app.localhost:$S/" 2>&1 | awk '/issuer:/ {print}' | has 'Caddy Local Authority' && pass "the certificate was issued on demand by Caddy" || fail "certificate issuer not as expected"

echo "http to https"
read -r code url < <(curl -s -o /dev/null -w '%{http_code} %{redirect_url}\n' --max-time 10 --resolve "app.localhost:$H:127.0.0.1" "http://app.localhost:$H/some/path?x=1")
[ "$code" = 301 ] && [ "$url" = "https://app.localhost:$S/some/path?x=1" ] && pass "plain HTTP is redirected to HTTPS, path and query kept" || fail "redirect was $code $url"

echo "names rhinoserve does not serve"
if curl -sk --max-time 10 -o /dev/null --resolve "evil.localhost:$S:127.0.0.1" "https://evil.localhost:$S/"; then fail "a certificate was issued for a name nothing serves"; else pass "no certificate is issued for it, so the TLS handshake fails"; fi
tail -50 "$WORK/caddy.log" | has 'evil.localhost' && pass "(Caddy logged the refusal)" || pass "(the refusal is not in Caddy's log, but the handshake failed)"

echo "domains change without touching Caddy"
curl -s -b "$JAR" -o /dev/null --data-urlencode $'domains=app.localhost\nsecond.localhost' "$BASE/projects/$ID/domains"
tls second.localhost /hdrs | has '"host":"second.localhost:'"$S"'"' && pass "a domain added in rhinoserve gets HTTPS with no change to Caddy" || fail "new domain not served over HTTPS"
curl -s -b "$JAR" -o /dev/null --data-urlencode 'domains=app.localhost' "$BASE/projects/$ID/domains"
[ "$(ask second.localhost)" = 404 ] && pass "a removed domain is no longer approved" || fail "removed domain still approved"
[ "$(tls second.localhost /hdrs -o /dev/null -w '%{http_code}')" = 404 ] && pass "and rhinoserve stops serving it (the cached certificate is not enough)" || fail "removed domain still served"

echo "dashboard over https"
code=$(tls dash.localhost /login -o /dev/null -w '%{http_code}')
[ "$code" = 200 ] && pass "the dashboard is served on its own host name over HTTPS" || fail "dashboard login page gave $code"
rm -f "$WORK/jar2"
curl -sk --max-time 10 --resolve "dash.localhost:$S:127.0.0.1" -c "$WORK/jar2" -o /dev/null -d 'username=admin&password=password123' "https://dash.localhost:$S/login"
tail -1 "$WORK/jar2" | has 'rhinoserve_session' && pass "logging in over HTTPS sets a Secure session cookie" || fail "no session cookie"
awk '/rhinoserve_session/ {print $4}' "$WORK/jar2" | has 'TRUE' && pass "(the cookie is marked Secure)" || fail "cookie not marked Secure"
[ "$(curl -sk --max-time 10 --resolve "dash.localhost:$S:127.0.0.1" -b "$WORK/jar2" -o /dev/null -w '%{http_code}' "https://dash.localhost:$S/")" = 200 ] && pass "and that session works on the dashboard" || fail "session did not work over HTTPS"

echo "direct access"
[ "$(curl -s --max-time 5 -o /dev/null -w '%{http_code}' -H 'Host: app.localhost' "http://127.0.0.1:$P/")" = 200 ] && pass "rhinoserve's own proxy still answers on loopback (Caddy is the only way in from outside)" || fail "proxy not answering"

echo
echo "all caddy checks passed"
