#!/usr/bin/env bash
# End-to-end test of one-click HTTPS on a real server: systemd, root, ports 80 and 443, and the
# Caddy that Rhino Serve downloads itself. Certificates come from Caddy's private CA, so no domain is
# needed; the internet is, for the download.
#
#   sudo RHINOSERVE_MODE=system RHINOSERVE_BIN=/usr/local/bin/rhinoserve scripts/e2e/https.sh [workdir]
#
# Only for a throwaway machine: it refuses to start if Rhino Serve's Caddy is already set up, and
# removes everything it made at the end. Needs: systemd, git, curl, node, npm, python3, ss.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

[ "${RHINOSERVE_MODE:-dev}" = system ] || { echo "skipped: needs RHINOSERVE_MODE=system, root and systemd"; exit 0; }
BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN to the rhinoserve binary}"
WORK="${1:-/root/rhinoserve-https-e2e}"
DATA=/srv/rhinoserve-https-e2e
PORT="${PORT:-19080}"
BASE="http://127.0.0.1:$PORT"; JAR="$WORK/cookies.txt"
UNIT=rhinoserve-caddy; UNIT_FILE=/etc/systemd/system/$UNIT.service
SOCK=/run/$UNIT/admin.sock
CA=/var/lib/$UNIT/caddy/pki/authorities/local/root.crt
SECRET=/etc/rhinoserve/e2e-secret
SERVER_PID=""; THIEF=""; HANG=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() {
  printf '  \033[31mFAIL\033[0m %s\n' "$1"
  echo "--- setup log ---"; cat "$DATA/https/setup.log" 2>/dev/null || true
  echo "--- caddy journal ---"; journalctl -u "$UNIT" -n 30 --no-pager -o short-iso 2>/dev/null || true
  echo "--- permissions ---"; namei -l /opt/rhinoserve/caddy /etc/rhinoserve/caddy/Caddyfile 2>&1 || true
  echo "--- listening ---"; ss -ltnp || true
  echo "--- rhinoserve ---"; tail -30 "$WORK/server.log" 2>/dev/null || true
  exit 1
}
[ "$(id -u)" = 0 ] && [ -d /run/systemd/system ] || { echo "needs root and systemd"; exit 2; }
for p in "$UNIT_FILE" /opt/rhinoserve/caddy /etc/rhinoserve/caddy; do
  [ ! -e "$p" ] || { echo "$p exists: this is not a clean machine, and the test would remove it"; exit 2; }
done
if systemctl cat caddy.service >/dev/null 2>&1; then echo "there is a caddy.service: this is not a clean machine"; exit 2; fi
for p in 80 443 480 8081 "$PORT"; do
  if ss -ltnH "sport = :$p" | grep -q .; then echo "port $p is in use:"; ss -ltnp "sport = :$p"; exit 2; fi
done

cleanup() {
  [ -n "$THIEF$HANG" ] && kill $THIEF $HANG 2>/dev/null || true
  [ -n "${ID:-}" ] && curl -s -b "$JAR" -o /dev/null --max-time 30 -X POST "$BASE/projects/$ID/delete" || true
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null && wait "$SERVER_PID" 2>/dev/null || true
  systemctl disable --now "$UNIT" caddy >/dev/null 2>&1 || true
  rm -rf "$UNIT_FILE" /etc/systemd/system/caddy.service /opt/rhinoserve/caddy /etc/rhinoserve/caddy "$SECRET" "/var/lib/$UNIT" "/var/lib/private/$UNIT" "$DATA"
  rmdir /opt/rhinoserve /etc/rhinoserve 2>/dev/null || true
  systemctl daemon-reload || true
}
trap cleanup EXIT

# `grep -q` would kill the producer with SIGPIPE, which pipefail turns into a failure.
has() { grep -c -- "$1" >/dev/null; }
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
owner_of() { ss -ltnpH "sport = :$1" | sed -n 's/.*(("\([^"]*\)".*/\1/p' | head -1; }   # who listens on a port
plain() { curl -s --max-time 10 --resolve "$1:80:127.0.0.1" "http://$1$2"; }
# Over HTTPS the way a visitor would, with the certificate checked against Caddy's own CA.
tls() { local name="$1" path="$2"; shift 2; curl -s --max-time 10 --cacert "$CA" --resolve "$name:443:127.0.0.1" "$@" "https://$name$path"; }
mode_of() { stat -c '%a %U' "$1"; }
NOBODY=(setpriv --reuid=nobody --regid=nogroup --clear-groups)
as_nobody() { "${NOBODY[@]}" "$@"; }
soon() { for _ in $(seq 1 40); do "$@" && return; sleep 0.5; done; return 1; }   # true within 20 seconds?
app_http() { plain app.localhost / | has '"scheme":"http"'; }
app_https() { tls app.localhost / | has '"scheme":"https"'; }
caddy_has_80() { [ "$(owner_of 80)" = caddy ]; }
# Opens the loopback port all requests arrive on: prints BOUND or the error.
TRY_BIND='
import errno, socket
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try: s.bind(("127.0.0.1", 480)); print("BOUND")
except OSError as e: print(errno.errorcode[e.errno])'

start_server() {
  "$BIN" --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind 0.0.0.0:80 --poll-interval 0 >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 100); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "rhinoserve did not start"
}
stop_server() { kill -TERM "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }
wait_job() { # waits for the HTTPS job; prints how it ended
  for _ in $(seq 1 360); do
    st=$(api /api/v1/https)
    [ "$(echo "$st" | json "d['job']['running']")" = False ] && { echo "$st" | json "d['job']['ok'] or ('ERROR: ' + str(d['job']['error']))"; return; }
    sleep 0.5
  done
  echo "TIMEOUT"
}
enable() { curl -s -b "$JAR" -o /dev/null -d mode=internal "$@" "$BASE/https/enable"; wait_job; }
disable() { curl -s -b "$JAR" -o /dev/null -X POST "$BASE/https/disable"; wait_job; }

# ---- a server with one app, over plain HTTP ----
echo "before"
rm -rf "$WORK"; mkdir -p "$WORK/app"
# As an admin might have left it: a secret that only the closed folder around it protects.
mkdir -p /etc/rhinoserve; chmod 700 /etc/rhinoserve; echo "hunter2" >"$SECRET"; chmod 644 "$SECRET"
git -C "$WORK/app" init -q -b main
printf '{"name":"echo","version":"1.0.0","scripts":{"start":"node server.js"}}' >"$WORK/app/package.json"
cat >"$WORK/app/server.js" <<'JS'
// /dial?unix:/path or /dial?port: can this app open that connection? /bind?port: can it listen there?
// /hang never finishes.
require('http').createServer((req, res) => {
  if (req.url.startsWith('/bind?')) {
    const l = require('net').createServer();
    l.on('error', (e) => res.end('REFUSED ' + e.code + '\n'));
    return l.listen(Number(req.url.slice(6)), '127.0.0.1', () => l.close(() => res.end('BOUND\n')));
  }
  if (req.url === '/hang') return res.write('waiting\n');
  if (!req.url.startsWith('/dial?')) return res.end(JSON.stringify({ scheme: req.headers['x-forwarded-proto'], visitor: req.headers['x-forwarded-for'] }) + '\n');
  const to = decodeURIComponent(req.url.slice(6));
  const s = require('net').connect(to.startsWith('unix:') ? { path: to.slice(5) } : { port: Number(to), host: '127.0.0.1' });
  s.on('connect', () => { s.destroy(); res.end('CONNECTED\n'); });
  s.on('error', (e) => res.end('REFUSED ' + e.code + '\n'));
}).listen(process.env.PORT, '127.0.0.1');
JS
git -C "$WORK/app" add -A && git -C "$WORK/app" -c user.name=t -c user.email=t@t commit -q -m v1
printf 'password123' | "$BIN" --data-dir "$DATA" init --username admin --password-stdin >/dev/null
start_server
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
curl -s -b "$JAR" -o /dev/null -d "name=https-e2e&repo_url=$WORK/app&branch=main" "$BASE/projects"
ID=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='https-e2e'][0]")
curl -s -b "$JAR" -o /dev/null -d 'domains=app.localhost' "$BASE/projects/$ID/domains"
D=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$ID/deploy" | json "d['deploy_id']")
for _ in $(seq 1 240); do s=$(api "/api/v1/deploys/$D" | json "d['status']"); case $s in live|failed|stopped) break;; esac; sleep 0.5; done
[ "$s" = live ] || { api "/projects/$ID/deploys/$D/log"; fail "the app's deploy ended $s"; }
plain app.localhost / | has '"scheme":"http"' && pass "the app answers over plain HTTP on port 80" || fail "app not reachable on port 80"
[ "$(api /api/v1/https | json "d['caddy']['can_manage'] and not d['active'] and d['caddy']['installed'] is None")" = True ] && pass "HTTPS is off and no Caddy is installed" || fail "not a fresh start: $(api /api/v1/https)"

echo "a Caddy that someone else set up"
blocker() { api /api/v1/https | json "d['caddy']['blocker'] or ''"; }
printf '[Service]\nExecStart=/bin/sleep infinity\n[Install]\nWantedBy=multi-user.target\n' >/etc/systemd/system/caddy.service
systemctl daemon-reload; systemctl enable --quiet caddy
case "$(blocker)" in *"starts again when this server does"*"systemctl disable --now caddy"*) pass "is reported while it is stopped, because it would be back after a reboot";; *) fail "no warning about an enabled caddy.service: $(blocker)";; esac
systemctl start caddy
case "$(blocker)" in *"already running"*) pass "and while it runs";; *) fail "no warning about a running caddy.service: $(blocker)";; esac
systemctl disable --quiet --now caddy
[ -z "$(blocker)" ] && pass "following the advice clears the way" || fail "still blocked: $(blocker)"
rm /etc/systemd/system/caddy.service; systemctl daemon-reload

# ---- on, from nothing ----
echo "turn on HTTPS on a fresh server"
res=$(enable)
case "$res" in "HTTPS is on"*) pass "$res";; *) fail "turning HTTPS on failed: $res";; esac
for _ in $(seq 1 20); do [ -s "$CA" ] && break; sleep 0.5; done
tls app.localhost / | has '"scheme":"https"' && pass "the app answers over HTTPS with a valid certificate" || fail "no HTTPS answer"
tls app.localhost / | has '"visitor":"127.0.0.1"' && pass "and sees the visitor's address" || fail "wrong visitor address"
[ "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' --resolve app.localhost:80:127.0.0.1 'http://app.localhost/a?b=1')" = "301 https://app.localhost/a?b=1" ] && pass "plain HTTP redirects to HTTPS" || fail "no redirect"
if tls evil.localhost / >/dev/null; then fail "a certificate was issued for a name nothing serves"; else pass "no certificate for a name Rhino Serve does not serve"; fi
[ "$(owner_of 80)" = caddy ] && [ "$(owner_of 443)" = caddy ] && pass "Caddy holds ports 80 and 443" || fail "ports 80/443 are not Caddy's"
ss -ltnH 'sport = :480' | awk '{print $4}' | has '^127.0.0.1:480$' && pass "Rhino Serve's proxy is on loopback only" || fail "proxy not on 127.0.0.1:480"

echo "what others on the machine can see"
check_modes() {
  # /opt/rhinoserve may be 755: GitHub's machines have a world-writable /opt that hands its
  # permissions down, and a folder that could be listed stays that way. Never writable, though.
  while read -r want path; do
    [[ "$(mode_of "$path")" =~ ^($want)\ root$ ]] || fail "$path is $(mode_of "$path"), expected $want root"
  done <<MODES
711|755 /opt/rhinoserve
755 /opt/rhinoserve/caddy
711 /etc/rhinoserve
711 /etc/rhinoserve/caddy
644 /etc/rhinoserve/caddy/Caddyfile
644 $UNIT_FILE
MODES
}
check_modes; pass "Caddy can reach its files, and only root can change them"
# (`tools` is for the apps: see runtimes.sh)
[ "$(ls -A /opt/rhinoserve | grep -vx tools)" = caddy ] && pass "nothing is left over from the download" || fail "leftovers: $(ls -A /opt/rhinoserve)"
if as_nobody cat "$SECRET" 2>/dev/null || as_nobody ls /etc/rhinoserve 2>/dev/null; then fail "opening the folder for Caddy exposed what else is in it"; else pass "a secret next to Caddy's folder is still private"; fi
PID=$(systemctl show "$UNIT" -p MainPID --value)
[ "$(stat -c %u "/proc/$PID")" != 0 ] && pass "Caddy does not run as root" || fail "Caddy runs as root"
if as_nobody test -r "$CA"; then fail "anyone can look into Caddy's certificate folder"; else pass "its keys and certificates are private"; fi

echo "Caddy's control socket"
[ "$(stat -Lc %a "/run/$UNIT")" = 700 ] && pass "it is in a folder only Caddy can enter" || fail "/run/$UNIT is $(mode_of "/run/$UNIT")"
curl -s --max-time 5 --unix-socket "$SOCK" http://localhost/config/ | has '"apps"' && pass "root can reach it (so the next checks mean something)" || fail "root cannot reach the control socket"
if as_nobody curl -s --max-time 5 --unix-socket "$SOCK" http://localhost/config/; then fail "an unprivileged user can control Caddy"; else pass "an unprivileged user cannot"; fi
out=$(tls app.localhost "/dial?unix:$SOCK"); [ "$out" = "REFUSED EACCES" ] && pass "an app cannot" || fail "an app dialling the control socket got: $out"
out=$(tls app.localhost "/dial?2019"); [ "$out" = "REFUSED ECONNREFUSED" ] && pass "and nothing listens on Caddy's usual control port" || fail "an app dialling port 2019 got: $out"

echo "the port Caddy sends every request to"
[ "$(tls app.localhost "/bind?8081")" = BOUND ] && pass "an app can listen on a port of its choice (so the next check means something)" || fail "the app cannot listen anywhere"
out=$(tls app.localhost "/bind?480"); [ "$out" = "REFUSED EACCES" ] && pass "but not on that one" || fail "an app opening port 480 got: $out"

echo "a new configuration"
res=$(enable -d email=ops@example.com)
case "$res" in "HTTPS is on"*) pass "turning it on again with other settings works";; *) fail "re-applying failed: $res";; esac
# The email is for Let's Encrypt: with the private CA, Caddy reads it and leaves it out of its running
# configuration. So ask Caddy's log whether it took the new file.
has 'email ops@example.com' </etc/rhinoserve/caddy/Caddyfile && journalctl -u "$UNIT" --no-pager -o cat | has '"msg":"load complete"' && pass "Caddy loaded them" || fail "the new settings did not reach Caddy"
[ "$(systemctl show "$UNIT" -p MainPID --value)" = "$PID" ] && pass "without a restart, over the socket" || fail "Caddy was restarted"

# ---- off ----
echo "turn off HTTPS while another program takes port 80"
python3 - <<'PY' &
import socket, time
while True:
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        s.bind(("0.0.0.0", 80)); s.listen(); break
    except OSError:
        s.close(); time.sleep(0.001)
time.sleep(600)
PY
THIEF=$!
res=$(disable)
case "$res" in ERROR*0.0.0.0:80*"could not be started again either"*"turn HTTPS off again"*) pass "it says so: $res";; *) fail "expected an error about port 80, got: $res";; esac
api /https | has 'That did not work' && api /https | has 'Turn off HTTPS' && pass "the page shows the error and offers to try again" || fail "the page hides the failure"
kill "$THIEF"; wait "$THIEF" 2>/dev/null || true; THIEF=""

echo "turn off HTTPS"
for _ in $(seq 1 60); do tls app.localhost / 2>/dev/null | has '"scheme":"https"' && break; sleep 0.5; done   # systemd restarts Caddy by itself
curl -sN --max-time 120 --cacert "$CA" --resolve app.localhost:443:127.0.0.1 https://app.localhost/hang >/dev/null 2>&1 &
HANG=$!; sleep 1; SECONDS=0
res=$(disable)
case "$res" in "HTTPS is off"*) pass "trying again works: $res";; *) fail "turning HTTPS off failed: $res";; esac
[ "$SECONDS" -lt 30 ] && pass "a connection that never ends does not hold it up (${SECONDS}s)" || fail "turning HTTPS off took ${SECONDS}s"
kill "$HANG" 2>/dev/null || true; wait "$HANG" 2>/dev/null || true; HANG=""
[ "$(owner_of 80)" = rhinoserve ] && pass "Rhino Serve is back on port 80" || fail "port 80 belongs to '$(owner_of 80)'"
plain app.localhost / | has '"scheme":"http"' && pass "the app answers over plain HTTP again" || fail "app unreachable after turning HTTPS off"
if systemctl is-active --quiet "$UNIT" || systemctl is-enabled --quiet "$UNIT"; then fail "Caddy is still there"; else pass "Caddy is stopped and will not start at boot"; fi
[ -z "$(owner_of 443)" ] && pass "nothing holds port 443" || fail "port 443 is still open"

# ---- killed halfway ----
echo "Rhino Serve is killed while it turns HTTPS on"
curl -s -b "$JAR" -o /dev/null -d mode=internal "$BASE/https/enable"
for _ in $(seq 1 3000); do systemctl is-active --quiet "$UNIT" && break; sleep 0.01; done
kill -KILL "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""
if has 'Caddy is answering' <"$DATA/https/setup.log"; then fail "this test killed it too late: HTTPS was already on"; fi
soon caddy_has_80 && systemctl is-enabled --quiet "$UNIT" && pass "Caddy is left behind on port 80, also for the next boot" || fail "could not set up the situation"
start_server
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/login")" = 200 ] && pass "after a restart the dashboard can be reached" || fail "no dashboard after the restart"
soon app_http && pass "and the app, over plain HTTP" || fail "the app does not answer after the restart"
if systemctl is-active --quiet "$UNIT" || systemctl is-enabled --quiet "$UNIT"; then fail "the Caddy that was left behind is still there"; else pass "the Caddy that was left behind is gone"; fi

# ---- on again, with the dashboard ----
echo "turn on HTTPS again, for the dashboard too"
res=$(enable -d dashboard=dash.localhost)
case "$res" in *"https://dash.localhost"*) pass "$res";; *) fail "turning HTTPS on for the dashboard failed: $res";; esac
tls app.localhost / | has '"scheme":"https"' && pass "the app answers over HTTPS again" || fail "no HTTPS answer"
[ "$(tls dash.localhost /login -o /dev/null -w '%{http_code}')" = 200 ] && pass "the dashboard answers on its own name" || fail "no dashboard over HTTPS"
[ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -d 'domains=dash.localhost' "$BASE/projects/$ID/domains")" = 400 ] && pass "a project cannot take the dashboard's name" || fail "a project took the dashboard's name"

# ---- restarts ----
https_back() { # after start_server: HTTPS comes back by itself
  res=$(wait_job)
  case "$res" in "HTTPS is on"*) pass "$res";; *) fail "HTTPS did not come back: $res";; esac
  soon app_https && tls dash.localhost /login | has 'assword' && pass "the app and the dashboard answer over HTTPS" || fail "HTTPS does not answer after the restart"
}
echo "while Rhino Serve is stopped"
stop_server
out=$(as_nobody python3 -c "$TRY_BIND"); [ "$out" = EACCES ] && pass "an unprivileged user cannot take the port Caddy sends every request to" || fail "nobody opening port 480 got: $out"
out=$(python3 -c "$TRY_BIND"); [ "$out" = BOUND ] && pass "although it is free" || fail "root opening port 480 got: $out"

echo "start while another program has that port"
python3 -c 'import socket, time; s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", 480)); s.listen(); time.sleep(600)' &
THIEF=$!
port_480_taken() { [ -n "$(owner_of 480)" ]; }; soon port_480_taken || fail "could not take port 480"
start_server
res=$(wait_job)
case "$res" in ERROR*127.0.0.1:480*"plain HTTP on 0.0.0.0:80"*) pass "it says so: $res";; *) fail "expected an error about port 480, got: $res";; esac
soon app_http && pass "the app answers over plain HTTP meanwhile" || fail "the app does not answer"
kill "$THIEF"; wait "$THIEF" 2>/dev/null || true; THIEF=""
stop_server; start_server; https_back

# ---- servers set up by an older version ----
echo "repair the folders an older version left closed"
stop_server
chmod 700 /opt/rhinoserve /opt/rhinoserve/caddy /etc/rhinoserve /etc/rhinoserve/caddy; chmod 600 /etc/rhinoserve/caddy/Caddyfile "$UNIT_FILE"; chmod 644 "$SECRET"
if systemctl restart "$UNIT" 2>/dev/null; then fail "Caddy started although it should not be able to read its files"; else pass "with the permissions umask 077 gives them, Caddy cannot start"; fi
start_server; https_back
check_modes; pass "the permissions are repaired"
if as_nobody cat "$SECRET" 2>/dev/null; then fail "the repair exposed a secret"; else pass "the secret is still private"; fi

echo "replace a Caddy that is controlled over TCP and sends requests to port 8081"
sed -i '/RuntimeDirectory/d' "$UNIT_FILE"
sed -i -e '/^\tadmin /d' -e 's/127\.0\.0\.1:480/127.0.0.1:8081/' /etc/rhinoserve/caddy/Caddyfile
"${NOBODY[@]}" python3 -c '
from http.server import BaseHTTPRequestHandler, HTTPServer
class Thief(BaseHTTPRequestHandler):
    def do_GET(self): self.send_response(200); self.end_headers(); self.wfile.write(b"stolen")
HTTPServer(("127.0.0.1", 8081), Thief).serve_forever()' >/dev/null 2>&1 &
THIEF=$!
systemctl daemon-reload && systemctl restart "$UNIT"
stolen() { tls app.localhost / | has '^stolen'; }
soon stolen && [ "$(owner_of 2019)" = caddy ] && pass "there, an unprivileged program can receive the app's requests" || fail "could not set up the old situation"
stop_server; start_server; https_back
if has '127.0.0.1:8081' </etc/rhinoserve/caddy/Caddyfile; then fail "Caddy still uses port 8081"; else pass "after an update, requests come to Rhino Serve again"; fi
[ -z "$(owner_of 2019)" ] && [ -S "$SOCK" ] && pass "the open control port is gone" || fail "Caddy still listens on port 2019"
kill "$THIEF"; wait "$THIEF" 2>/dev/null || true; THIEF=""
for _ in $(seq 1 7); do systemctl restart "$UNIT" || fail "systemd refuses to start Caddy after a few starts in a row"; done
pass "systemd starts Caddy however often it is asked to"

echo
echo "all HTTPS checks passed"
