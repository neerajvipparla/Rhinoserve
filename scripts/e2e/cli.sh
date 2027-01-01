#!/usr/bin/env bash
# End-to-end test of the command line against a running server: log in, deploy, follow logs, set a
# variable, roll back, stop and start, upload a folder, and what it says when things go wrong.
#
# Needs git, curl and python3, and RHINOSERVE_BIN. With RHINOSERVE_MODE=system (root and real systemd) apps
# run as on a server; only do that on a machine made for testing: it stops every rhinoserve-* unit and
# removes every sv-* user it finds.
set -euo pipefail

MODE="${RHINOSERVE_MODE:-dev}" DEV=""
BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN to the rhinoserve binary}"
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")
WORK=$(mktemp -d)
# Nothing of the developer's: no keychain, no Git settings.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
unset RHINOSERVE_URL RHINOSERVE_TOKEN RHINOSERVE_ALLOW_HTTP RHINOSERVE_CA_FILE
if [ "$MODE" = system ]; then
  [ "$(id -u)" = 0 ] && [ "$(uname)" = Linux ] || { echo "run this as root, on Linux"; exit 1; }
  [ ! -e /etc/systemd/system/rhinoserve.service ] || { echo "refusing to run: Rhino Serve is installed on this machine"; exit 1; }
  DATA=/srv/rhinoserve-e2e-cli # not under /tmp: units get a private one and would not see it
else
  DATA="$WORK/data"; DEV=--dev
fi
PORT="${PORT:-18600}"
PPORT="${PPORT:-18650}"
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
TLSPORT="${TLSPORT:-18690}"
SERVER_PID="" FOLLOW_PID="" WATCH_PID="" TLS_PID=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
FAILED=0
say_failed() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; FAILED=$((FAILED + 1)); }
show_state() {
  echo "--- last command ---"; cat "$WORK/out" "$WORK/err" 2>/dev/null || true
  echo "--- server log ---"; tail -40 "$WORK/server.log" 2>/dev/null || true
}
fail() { say_failed "$1"; show_state; exit 1; } # the rest cannot run without this
check() { # description command... A failure is counted, and the rest still runs.
  local what="$1"; shift
  if "$@"; then pass "$what"; else say_failed "$what"; show_state; fi
}
clean_machine() {
  [ "$MODE" = system ] || return 0
  systemctl stop 'rhinoserve-*' 2>/dev/null || true
  systemctl reset-failed 'rhinoserve-*' 2>/dev/null || true
  for user in $(cut -d: -f1 /etc/passwd | grep -E '^sv-[0-9]+$' || true); do
    pkill -KILL -u "$user" 2>/dev/null || true
    sleep 0.1
    userdel "$user" 2>/dev/null || true
  done
  rm -rf "$DATA"
}
cleanup() {
  for pid in $FOLLOW_PID $WATCH_PID $TLS_PID $SERVER_PID; do kill "$pid" 2>/dev/null || true; done
  [ -z "$SERVER_PID" ] || wait "$SERVER_PID" 2>/dev/null || true
  clean_machine
  rm -rf "$WORK"
}
trap cleanup EXIT
clean_machine

has() { grep -c -F -- "$1" >/dev/null; } # reads all of its input; `grep -q` would break the pipe
json() { python3 -I -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
# Run the command line with its own saved login. Leaves the exit code in $CODE.
cli() { CODE=0; RHINOSERVE_CONFIG="$CONFIG" "$BIN" "$@" >"$WORK/out" 2>"$WORK/err" </dev/null || CODE=$?; }
says() { cat "$WORK/out" "$WORK/err" | has "$1"; }
exits() { [ "$CODE" = "$1" ] || { echo "    exit code $CODE, not $1"; return 1; }; }
# The command with --json: the exit code as given, and every line of standard output is JSON.
cli_json() { # exit-code python-expression-over-the-last-value args...
  local want="$1" expr="$2"; shift 2
  cli "$@" --json
  exits "$want" && python3 -I -c '
import sys, json
lines = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
assert lines, "no output"
d = lines[-1]
assert eval(sys.argv[2]), d' "$WORK/out" "$expr"
}
via() { curl -s -m 10 -H "Host: $1.localhost" "http://127.0.0.1:$PPORT$2"; }
serves() { for _ in $(seq 1 50); do via "$1" "$2" | has "$3" && return; sleep 0.2; done; return 1; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
post() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$@"; }
start_server() {
  "$BIN" $DEV --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --poll-interval 0 --no-repos-dir >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 100); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "the server did not start"
}
stop_server() { kill -TERM "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }
commit() { git -C "$WORK/$1" add -A && git -C "$WORK/$1" -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -q --allow-empty -m "$2"; }
create() { # name repository-or-nothing
  post -d "name=$1&repo_url=$2&branch=main" "$BASE/projects" >/dev/null
  local id; id=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='$1'][0]")
  post -d "domains=$1.localhost" "$BASE/projects/$id/domains" >/dev/null
  echo "$id"
}
new_token() { # project-id-or-nothing name
  curl -s -b "$JAR" -d "name=$2&project=$1&days=&password=correct+horse+battery" "$BASE/account/tokens" |
    python3 -I -c 'import sys; print(sys.stdin.read().split("<pre class=\"log\">")[1].split("</pre>")[0].strip())'
}
status_is() { cli status "$1" --json; exits 0 && [ "$(json "d['project']['status']" <"$WORK/out")" = "$2" ]; }
newest() { cli status "$1" --json; json "d['deploys'][0]['id']" <"$WORK/out"; }

# ---------- a server with an app from a repository, and a project for uploads ----------
start_server
printf 'correct horse battery' | "$BIN" $DEV --data-dir "$DATA" init --username admin --password-stdin >/dev/null
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=correct+horse+battery' "$BASE/login"
mkdir "$WORK/app" && git -C "$WORK/app" init -q -b main
cat >"$WORK/app/server.py" <<'PY'
import http.server, os
print("started with GREETING=" + os.environ.get("GREETING", "none"), flush=True)
print("\033[31mred\033[0m \033]0;title\007 \033[2J end", flush=True)
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = (open("version").read().strip() + os.environ.get("GREETING", "none")).encode()
        print("visit " + self.path, flush=True)
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
PY
# The build commands of this app, for one to fail or take long.
builds_with() { printf '[app]\nstart = "python3 server.py"\n[build]\ncommands = [%s]\n' "$1" >"$WORK/app/rhinoserve.toml"; commit app "$2"; }
echo one >"$WORK/app/version"; builds_with "" "version one"
APP=$(create shop "$WORK/app")
SITE=$(create brochure "")
TOKEN=$(new_token "" laptop)
ONLY=$(new_token "$APP" ci)
[ "${TOKEN:0:4}" = rhs_ ] && [ "${ONLY:0:4}" = rhs_ ] || fail "no API token from the Account page"
CONFIG="$WORK/config/cli.json"

echo "== logging in"
cli status shop
check "without a login it says to log in" eval 'exits 3 && says "rhinoserve login"'
CODE=0; echo "rhs_0000" | RHINOSERVE_CONFIG="$CONFIG" "$BIN" login "$BASE" >"$WORK/out" 2>"$WORK/err" || CODE=$?
check "a wrong token is refused and not saved" eval 'exits 3 && [ ! -e "$CONFIG" ] && ! says rhs_0000'
cli login "$BASE" "$TOKEN"
check "a token given as an argument is refused, without repeating it" eval 'exits 2 && says Revoke && ! says "$TOKEN"'
CODE=0; echo "$TOKEN" | RHINOSERVE_CONFIG="$CONFIG" "$BIN" login http://192.0.2.1 >"$WORK/out" 2>"$WORK/err" || CODE=$?
check "plain HTTP to another machine is refused" eval 'exits 2 && says "plain HTTP"'
CODE=0; echo "$TOKEN" | RHINOSERVE_CONFIG="$CONFIG" "$BIN" login "$BASE" --json >"$WORK/out" 2>"$WORK/err" || CODE=$?
check "the token is read from standard input" eval 'exits 0 && [ "$(json "d[\"projects\"]" <"$WORK/out")" = 2 ]'
check "only its owner can read the file" python3 -I -c 'import os,sys; sys.exit(os.stat(sys.argv[1]).st_mode & 0o777 != 0o600)' "$CONFIG"
check "fit tells whether another app fits" cli_json 0 'd["new_app"]["fits"] in ("yes", "tight", "no", "unknown") and d["new_app"]["why"] and [p["name"] for p in d["projects"]] == ["brochure", "shop"]' fit
check "projects, as JSON" cli_json 0 '[p["name"] for p in d["projects"]] == ["brochure", "shop"]' projects

echo "== over HTTPS"
if command -v openssl >/dev/null; then
  ( cd "$WORK" && openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 1 -subj /CN=e2e-ca &&
    openssl req -newkey rsa:2048 -nodes -keyout tls.key -out tls.csr -subj /CN=localhost &&
    printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n' >tls.ext &&
    openssl x509 -req -in tls.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out tls.pem -days 1 -extfile tls.ext ) >/dev/null 2>&1 || fail "no test certificate"
  cat >"$WORK/tls.py" <<'PY'
import http.server, os, ssl, sys, urllib.request
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        request = urllib.request.Request(sys.argv[1] + self.path, headers={"Authorization": self.headers["Authorization"]})
        body = urllib.request.urlopen(request).read()
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
server = http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[2])), H)
open("tls.pid", "w").write(str(os.getpid()))
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); context.load_cert_chain("tls.pem", "tls.key")
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
PY
  [ -z "$(curl -sk "https://127.0.0.1:$TLSPORT/" -o /dev/null -w '%{http_code}' | grep -v 000)" ] || fail "port $TLSPORT is taken"
  (cd "$WORK" && exec python3 tls.py "$BASE" "$TLSPORT" >tls.log 2>&1) &
  for _ in $(seq 1 50); do [ -s "$WORK/tls.pid" ] && break; sleep 0.1; done
  TLS_PID=$(cat "$WORK/tls.pid") || fail "the HTTPS server did not start"
  CONFIG="$WORK/tls.json"
  CODE=0; echo "$TOKEN" | RHINOSERVE_CONFIG="$CONFIG" "$BIN" login "https://127.0.0.1:$TLSPORT" >"$WORK/out" 2>"$WORK/err" || CODE=$?
  check "a certificate nobody vouches for is refused, and nothing is saved" eval 'exits 4 && says certificate && [ ! -e "$CONFIG" ]'
  CODE=0; echo "$TOKEN" | RHINOSERVE_CA_FILE="$WORK/ca.pem" RHINOSERVE_CONFIG="$CONFIG" "$BIN" login "https://127.0.0.1:$TLSPORT" >"$WORK/out" 2>"$WORK/err" || CODE=$?
  check "with its authority named, HTTPS works" eval 'exits 0 && says "2 project"'
  CONFIG="$WORK/config/cli.json"
fi

echo "== deploying from the repository"
cli deploy shop --wait
check "deploy --wait follows the log and ends with 0" eval 'exits 0 && says "healthy: new release is live" && says "is live"'
check "the app answers" serves shop / onenone
FIRST=$(newest shop)
CODE=0; (cd "$WORK" && git clone -q app checkout)
(cd "$WORK/checkout" && RHINOSERVE_CONFIG="$CONFIG" "$BIN" status --json >"$WORK/out" 2>"$WORK/err") || CODE=$?
check "in a checkout, the project is found by its repository" eval 'exits 0 && [ "$(json "d[\"project\"][\"name\"]" <"$WORK/out")" = shop ]'
echo two >"$WORK/app/version"; commit app "version two"
check "deploy --wait --json: one object on standard output" cli_json 0 'd["status"] == "live" and d["deploy"]["commit_message"] == "version two"' deploy shop --wait
SECOND=$(newest shop)
builds_with '"exit 3"' broken
cli deploy shop --wait
check "a deploy that fails ends with 5 and says why" eval 'exits 5 && says "exited with code 3"'
check "and with --json" cli_json 5 'd["code"] == "deploy_failed"' deploy shop --wait
builds_with "" mended

echo "== logs"
cli logs shop --build
check "the build log of the newest deploy" eval 'exits 0 && says "exit 3"'
cli logs shop --build --deploy "$FIRST"
check "or of an older one" eval 'exits 0 && says "healthy: new release is live"'
cli logs shop
check "what the app wrote" eval 'exits 0 && says "started with GREETING=none"'
check "without anything that steers the terminal" eval '! grep -c "$(printf "\033")\|$(printf "\007")" "$WORK/out" >/dev/null'
check "the app log as JSON" cli_json 0 'd["deploy_id"] and "visit /" in d["log"]' logs shop
check "the build log as JSON" cli_json 0 '"deploy failed" in d["log"]' logs shop --build
: >"$WORK/follow"
RHINOSERVE_CONFIG="$CONFIG" "$BIN" logs shop --follow >"$WORK/follow" 2>"$WORK/follow.err" </dev/null &
FOLLOW_PID=$!
followed() { for _ in $(seq 1 50); do grep -c -F -- "$1" "$WORK/follow" >/dev/null && return; sleep 0.2; done; return 1; }
followed "started with" || true
via shop /first-visit >/dev/null
check "logs --follow shows what is written while it watches" followed "visit /first-visit"

echo "== variables"
CODE=0; printf '%s\n' 'sk-very secret' | RHINOSERVE_CONFIG="$CONFIG" "$BIN" env set shop GREETING >"$WORK/out" 2>"$WORK/err" || CODE=$?
check "a value is read from standard input and not repeated" eval 'exits 0 && says GREETING && ! says "sk-very"'
cli env set shop GREETING sk-argument
check "a value is not taken as an argument, and not repeated" eval 'exits 2 && ! says sk-argument'
cli env list shop
check "the list has names only" eval 'exits 0 && says GREETING && ! says "sk-very"'
check "values are there when asked for" cli_json 0 'd["variables"] == [{"name": "GREETING", "value": "sk-very secret"}]' env list shop --values
check "restart" cli_json 0 'd["already"] is False' restart shop
check "the app got the variable" serves shop / "twosk-very secret"
check "--follow went on across the restart" followed "started with GREETING=sk-very secret"
kill "$FOLLOW_PID" 2>/dev/null || true; wait "$FOLLOW_PID" 2>/dev/null || true; FOLLOW_PID=""
check "unset" cli_json 0 'd["removed"] == ["GREETING"]' env unset shop GREETING

echo "== rollback, stop and start"
check "rollback goes to the release before" cli_json 0 "d['deploy_id'] == $FIRST" rollback shop
check "and it answers" serves shop / one
check "or to the one named" cli_json 0 "d['deploy_id'] == $SECOND" rollback shop "$SECOND"
check "stop" cli_json 0 'd["status"] == "stopped"' stop shop
check "status says stopped" status_is shop stopped
cli stop shop
check "stopping twice is not an error" eval 'exits 0 && says "already"'
check "start" cli_json 0 'd["status"] == "live"' start shop
check "the app answers again" serves shop / two

echo "== uploading a folder"
mkdir -p "$WORK/built/.git" "$WORK/built/css"
echo '<h1>uploaded</h1>' >"$WORK/built/index.html"; echo 'body{}' >"$WORK/built/css/a.css"
echo 'SECRET=sk-env' >"$WORK/built/.env"
cli deploy brochure
check "a project without a repository says to upload" eval 'exits 1 && says "--upload"'
cli deploy brochure --upload "$WORK/built" --wait
check "upload and wait" eval 'exits 0 && says "left out: .env, .git"'
check "the site answers" serves brochure / uploaded
check "the .env file stayed here" eval '! via brochure /.env | has sk-env'
ln -s /etc/hosts "$WORK/built/hosts"
cli deploy brochure --upload "$WORK/built"
check "a link out of the folder is refused before anything is sent" eval 'exits 1 && says "outside the folder" && ! says uploading'
rm "$WORK/built/hosts"

echo "== waiting for a deploy that is replaced, interrupted, or cut off"
builds_with '"sleep 20"' slow
check "deploy without --wait returns at once" cli_json 0 'd["deploy_id"]' deploy shop
SLOW=$(json "d['deploy_id']" <"$WORK/out")
watch_upload() { # starts a waiting upload in the background; its exit code goes to $WORK/watch.code
  : >"$WORK/watch.err"
  ( code=0; RHINOSERVE_CONFIG="$1" exec "$BIN" deploy brochure --upload "$WORK/built" --wait >"$WORK/watch" 2>"$WORK/watch.err" </dev/null ) &
  WATCH_PID=$!
}
watching() { for _ in $(seq 1 100); do grep -c -F "waiting: only one build" "$WORK/watch" >/dev/null && return; sleep 0.1; done; return 1; }
watch_upload "$CONFIG"
check "a queued deploy shows that it waits, and for which project" eval 'watching && grep -c "and shop (deploy" "$WORK/watch" >/dev/null'
cli deploy brochure --upload "$WORK/built"
CODE=0; wait "$WATCH_PID" || CODE=$?; WATCH_PID=""
check "a deploy that a newer upload replaces ends with 6" exits 6
watch_upload "$CONFIG"
watching || true
kill -INT "$WATCH_PID"; CODE=0; wait "$WATCH_PID" || CODE=$?; WATCH_PID=""
check "Ctrl-C ends with 130 and says that the deploy goes on" eval 'exits 130 && grep -c "goes on" "$WORK/watch.err" >/dev/null'

echo "== a token for one project"
MAIN_CONFIG="$CONFIG"; CONFIG="$WORK/one.json"
CODE=0; echo "$ONLY" | RHINOSERVE_CONFIG="$CONFIG" "$BIN" login "$BASE" >"$WORK/out" 2>"$WORK/err" || CODE=$?
check "it logs in and sees its project only" eval 'exits 0 && says "1 project"'
cli status brochure
check "another project does not exist for it" eval 'exits 1 && says "no project"'
check "and what the whole server has is not for it" cli_json 3 'd["code"] == "forbidden"' fit
check "also by number, as JSON" cli_json 1 'd["code"] == "not_found"' logs "$SITE"
OTHER=$(curl -s -H "Authorization: Bearer $ONLY" "$BASE/api/v1/projects/$SITE")
check "the API refuses it, in JSON" eval '[ "$(json "d[\"code\"]" <<<"$OTHER")" = forbidden ]'
# Another project holds the build turn while this one deploys.
mkdir "$WORK/hidden" && git -C "$WORK/hidden" init -q -b main
echo hi >"$WORK/hidden/index.html"; printf '[build]\ncommands = ["sleep 8"]\n' >"$WORK/hidden/rhinoserve.toml"; commit hidden slow
HIDDEN=$(create secret-project "$WORK/hidden")
post "$BASE/api/v1/projects/$HIDDEN/deploy" >/dev/null
builds_with "" "quick again"
cli deploy shop --wait
check "its build log does not name the other project" eval 'exits 0 && says "waiting: only one build" && ! says secret-project'
CONFIG="$MAIN_CONFIG"

echo "== a server that goes away"
builds_with '"sleep 30"' "slow again"
: >"$WORK/watch"
RHINOSERVE_CONFIG="$CONFIG" "$BIN" deploy shop --wait >"$WORK/watch" 2>"$WORK/watch.err" </dev/null &
WATCH_PID=$!
for _ in $(seq 1 100); do grep -c -F "sleep 30" "$WORK/watch" >/dev/null && break; sleep 0.1; done
stop_server
sleep 3
start_server
CODE=0; wait "$WATCH_PID" || CODE=$?; WATCH_PID=""
check "--wait comes back after a restart and reports the deploy as failed" eval 'exits 5 && grep -c "was restarted" "$WORK/watch.err" >/dev/null && grep -c "trying again" "$WORK/watch.err" >/dev/null'
stop_server
cli status shop
check "a server that is down ends with 4 and says what to check" eval 'exits 4 && says "cannot reach"'
check "and as JSON" cli_json 4 'd["code"] == "unreachable"' projects

echo "== help for agents"
cli help --agents
check "one page on how to deploy and debug" eval 'exits 0 && says "Exit codes" && [ "$(wc -l <"$WORK/out")" -lt 60 ]'
cli logout
check "logout forgets the token" eval 'exits 0 && [ ! -e "$CONFIG" ]'

[ "$FAILED" = 0 ] || { echo "$FAILED check(s) failed"; exit 1; }
echo "all checks passed"
