#!/usr/bin/env bash
# End-to-end test of a new owner's first visit: from the printed setup link to a live app, with
# nothing but the link and HTTP requests. Needs: curl, git, python3.
# Usage: scripts/e2e/setup.sh     (RHINOSERVE_MODE and RHINOSERVE_BIN as for scripts/smoke.sh)
# In system mode it starts with `rhinoserve install`, which changes the machine (service, users, /etc,
# /srv), so only on one you can throw away.
set -euo pipefail

MODE="${RHINOSERVE_MODE:-dev}"
cd "$(dirname "$0")/../.."
if [ -n "${RHINOSERVE_BIN:-}" ]; then BIN="$RHINOSERVE_BIN"; else cargo build -q -p rhinoserve; BIN="$PWD/target/debug/rhinoserve"; fi
# Not under /tmp in system mode: units get a private one and would not see it.
if [ "$MODE" = system ]; then
  WORK="$(mktemp -d /root/rhinoserve-setup.XXXXXX)"; DATA=/srv/rhinoserve-e2e-setup
  [ ! -e /etc/systemd/system/rhinoserve.service ] && [ ! -e /etc/rhinoserve/rhinoserve.env ] || { echo "Rhino Serve is installed here already. Uninstall it first"; exit 2; }
else
  WORK="$(mktemp -d)"; DATA="$WORK/data"
  # Nothing of the developer's: no keychain (Apple's Git asks it for every http(s) address, and stores
  # there what worked), no Git settings, no SSH agent. The server passes this on to the Git it starts.
  export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 HOME="$WORK/home"
  unset SSH_AUTH_SOCK
  mkdir -p "$HOME"
  [ -z "$(git config --get-all credential.helper)" ] || { echo "refusing to run: Git would use a credential helper"; exit 1; }
fi
[ ! -e "$DATA" ] || { echo "$DATA exists: left by an earlier run? Remove it first"; exit 2; }
PORT="${PORT:-18280}"
PPORT="${PPORT:-$((PORT + 1000))}"
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
LOG="$WORK/server.log"
SINCE="@$(date +%s)"
SERVER_PID=""
PASSWORD='correct horse & battery'
PROJECT=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() {
  printf '  \033[31mFAIL\033[0m %s\n' "$1"
  echo "--- page ---"; text 2>/dev/null | tail -30 || true
  echo "--- server log ---"; log | tail -30 || true
  exit 1
}
log() { if [ "$MODE" = system ]; then journalctl --since "$SINCE" --no-pager -o cat; else cat "$LOG"; fi; }
stop_server() {
  if [ "$MODE" = system ]; then systemctl stop rhinoserve; return; fi
  [ -z "$SERVER_PID" ] || { kill "$SERVER_PID" 2>/dev/null || true; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }
}
cleanup() {
  # An app outlives the server in system mode, so it is deleted first.
  [ -z "$PROJECT" ] || curl -s -b "$JAR" -o /dev/null --max-time 30 -X POST "$BASE/projects/$PROJECT/delete" || true
  if [ "$MODE" = system ]; then
    "$WORK/rhinoserve" uninstall --delete-data --yes >/dev/null 2>&1 </dev/null || echo "could not uninstall Rhino Serve"
    [ -e "$BIN" ] || install -m 0755 "$WORK/rhinoserve" "$BIN" # other tests use it
  else stop_server; fi
  rm -rf "$WORK" "$DATA"
}
trap cleanup EXIT

has() { grep -c -- "$1" >/dev/null; } # reads all its input: see scripts/smoke.sh
# On an installed server the owner's commands know where everything is.
if [ "$MODE" = system ]; then OPTIONS=(); else OPTIONS=(--dev --data-dir "$DATA" --secret-key-file "$WORK/etc/secret.key"); fi
on_terminal() { # command...: what it prints to a terminal
  python3 -c 'import os, pty, subprocess, sys
ours, its = pty.openpty()
p = subprocess.Popen(sys.argv[1:], stdin=subprocess.DEVNULL, stdout=its); os.close(its)
try:
    while data := os.read(ours, 4096): sys.stdout.buffer.write(data)
except OSError: pass # how Linux says that the other end is closed
sys.exit(p.wait())' "$@" | tr -d '\r'
}
start_server() {
  if [ "$MODE" = system ]; then systemctl start rhinoserve
  else "$BIN" "${OPTIONS[@]}" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --no-repos-dir >>"$LOG" 2>&1 & SERVER_PID=$!; fi
  for _ in $(seq 1 100); do [ -z "$SERVER_PID" ] || kill -0 "$SERVER_PID" 2>/dev/null || break; curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "the server did not start"
}
sql() { python3 - "$DATA/rhinoserve.db" "$1" <<'PY'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1], timeout=10); rows = db.execute(sys.argv[2]).fetchall(); db.commit()
print("\n".join("|".join(map(str, r)) for r in rows))
PY
}
text() { python3 - "$WORK/page.html" <<'PY'
import html, re, sys
page = re.sub(r"<(script|svg|style)\b.*?</\1>", "", open(sys.argv[1]).read(), flags=re.S)
print(re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", page))))
PY
}
get() { curl -s -b "$JAR" -o "$WORK/page.html" -w '%{http_code}' "$BASE$1" "${@:2}"; }
post() { curl -s -b "$JAR" -c "$JAR" -o "$WORK/page.html" -w '%{http_code}' -X POST "$BASE$1" "${@:2}"; }
# Each call starts a new link, as the owner would get one.
new_link() { if [ "$MODE" = system ]; then "$BIN" setup-link; else "$BIN" "${OPTIONS[@]}" setup-link --bind "127.0.0.1:$PORT"; fi; }
code_in() { sed -n "s|^ *http://localhost:$PORT/setup#\([0-9a-f]*\)\$|\1|p" <<<"$1"; }
claim() { # code [user name] [curl options] -> HTTP status
  post /setup --data-urlencode "code=$1" --data-urlencode "username=${2:-admin}" --data-urlencode "password=$PASSWORD" --data-urlencode "repeat=$PASSWORD" "${@:3}"
}
users() { sql "SELECT count(*) FROM users"; }
step() { get /setup >/dev/null; python3 -c 'import re,sys; print(re.search(r"aria-current=\"step\".*?<span[^>]*>([A-Z][^<]*)<", open(sys.argv[1]).read(), re.S).group(1))' "$WORK/page.html"; }
# What the page that is open says its form is about, to send along with it.
about() { get "/setup?step=$1" >/dev/null; python3 -c 'import html,re,sys; print(html.unescape(re.search(r"name=\"project\" value=\"([^\"]*)\"", open(sys.argv[1]).read()).group(1)))' "$WORK/page.html"; }

if [ "$MODE" = system ]; then
  cp "$BIN" "$WORK/rhinoserve"
  OUTPUT="$(on_terminal "$BIN" --data-dir "$DATA" install --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --no-swap --yes)" || fail "rhinoserve install failed: $OUTPUT"
  curl -sf "$BASE/healthz" >/dev/null || fail "the installed service does not answer"
else
  start_server
  OUTPUT="$(new_link)"
fi

# ---- the link ----

[ "$(get /login)" = 200 ] && text | has "setup-link" || fail "a server without an account should say how to get the setup link"
FIRST="$(code_in "$OUTPUT")"
[ "${#FIRST}" -ge 32 ] || fail "no setup link in: $OUTPUT"
has "ssh -L $PORT:127.0.0.1:$PORT" <<<"$OUTPUT" || fail "the SSH way is not offered: $OUTPUT"
if has "Without SSH" <<<"$OUTPUT"; then fail "a dashboard that listens on this machine only cannot be opened without SSH"; fi
PLACES=("$DATA"); [ "$MODE" = dev ] || PLACES+=(/etc/rhinoserve /etc/systemd/system)
if grep -rqF -- "$FIRST" "${PLACES[@]}"; then fail "the link's code is stored as it is"; fi
if log | has "$FIRST"; then fail "the link's code is in the log"; fi
pass "$([ "$MODE" = dev ] && echo "the command" || echo "rhinoserve install") prints a link for an SSH tunnel, and stores only its hash"

[ "$(get /setup -H "Host: box.example:$PORT")" = 200 ] && text | has "This connection is not encrypted" || fail "no warning before a password goes over plain HTTP"
[ "$(get /setup)" = 200 ] && ! text | has "not encrypted" || fail "a warning inside the SSH tunnel"
pass "asking for a password over plain HTTP comes with a warning"

[ "$(claim 0000000000000000000000000000000000000000000000000000000000000000)" = 410 ] || fail "a made-up code was not refused"
CODE="$(code_in "$(new_link)")"
[ "$(claim "$FIRST")" = 410 ] || fail "a link still works after a newer one was made"
sql "UPDATE settings SET value = substr(value, 1, instr(value, ' ')) || '1' WHERE key = 'setup.link'" >/dev/null
[ "$(claim "$CODE")" = 410 ] && text | has "setup-link" || fail "an expired link was not refused, or the page does not say what to do"
[ "$(users)" = 0 ] || fail "a refused link made an account"
pass "a made-up, a replaced and an expired link are refused"

CODE="$(code_in "$(new_link)")"
RACERS=""
for i in 1 2 3 4 5 6; do
  curl -s -c "$WORK/jar$i" -o /dev/null -w '%{http_code}\n' -X POST "$BASE/setup" --data-urlencode "code=$CODE" -d "username=owner$i" \
    --data-urlencode "password=$PASSWORD" --data-urlencode "repeat=$PASSWORD" >"$WORK/race$i" & RACERS="$RACERS $!"
done
wait $RACERS
[ "$(cat "$WORK"/race? | grep -c 303)" = 1 ] && [ "$(users)" = 1 ] || fail "one link, six people at once: $(cat "$WORK"/race? | tr '\n' ' ') and $(users) accounts"
WINNER="$(grep -l 303 "$WORK"/race? | sed 's/.*race//')"
cp "$WORK/jar$WINNER" "$JAR"
[ "$(sql "SELECT username FROM users")" = "owner$WINNER" ] || fail "the account is not the winner's"
pass "six people open the link at once, and one of them becomes the owner"

[ "$(curl -s -o "$WORK/page.html" -w '%{http_code}' -X POST "$BASE/setup" -d "code=$CODE&username=second" --data-urlencode "password=$PASSWORD" --data-urlencode "repeat=$PASSWORD")" = 410 ] || fail "the link worked a second time"
if OUTPUT="$(new_link 2>&1)"; then fail "a setup link was made although there is an owner: $OUTPUT"; fi
has "set up already" <<<"$OUTPUT" || fail "no reason given: $OUTPUT"
if [ "$MODE" = system ]; then
  OUTPUT="$(on_terminal "$BIN" install --no-swap --yes)" || fail "the second install failed: $OUTPUT"
  if has "/setup#" <<<"$OUTPUT" || ! has "^Dashboard: " <<<"$OUTPUT"; then fail "install makes a setup link although there is an owner: $OUTPUT"; fi
fi
# Even a link that somehow got into the database does not make a second owner.
sql "INSERT INTO settings (key, value) VALUES ('setup.link', '$(printf %s "$CODE" | python3 -c 'import hashlib,sys; print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())') 99999999999')" >/dev/null
[ "$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/setup" -d "code=$CODE&username=second" --data-urlencode "password=$PASSWORD" --data-urlencode "repeat=$PASSWORD")" = 410 ] && [ "$(users)" = 1 ] || fail "a link worked although there is an owner"
[ "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' "$BASE/setup")" = "303 $BASE/login" ] || fail "the setup is open to someone who is not signed in"
pass "the link is refused the second time, and once there is an owner"

# ---- the steps ----

[ "$(step)" = Domain ] || fail "the first step after the account is $(step)"
[ "$(post /setup/domain -d 'domain=localhost&mode=internal&email=')" = 400 ] && text | has "is not a full domain name" || fail "a bad domain is not explained"
[ "$(post /setup/skip -d step=domain)" = 303 ] && [ "$(step)" = "Recovery key" ] || fail "the domain step cannot be skipped"

[ "$(post /setup/key -d password=wrong-password)" = 400 ] || fail "the recovery key is shown without the password"
[ "$(post /setup/key --data-urlencode "password=$PASSWORD")" = 200 ] || fail "the recovery key is not shown"
KEY="$("$BIN" "${OPTIONS[@]}" key export 2>/dev/null | grep -oE '[A-Z0-9]{4}(-[A-Z0-9]{4})+' | head -1)"
[ -n "$KEY" ] && text | has "$KEY" || fail "the page shows another key than \`rhinoserve key export\`"
[ "$(post /setup/key/saved -d '')" = 400 ] || fail "the step ends without a word that the key was saved"
[ "$(post /setup/key/saved -d saved=yes)" = 303 ] && [ "$(step)" = Project ] || fail "the recovery key step does not end"
pass "the recovery key needs the password, and the owner's word that it is saved"

mkdir "$WORK/hello" && git -C "$WORK/hello" init -q -b main && echo '<h1>Hello from the setup</h1>' >"$WORK/hello/index.html"
git -C "$WORK/hello" add -A && git -C "$WORK/hello" -c user.name=t -c user.email=t@t commit -q -m "first"
[ "$(post /setup/project -d 'repo_url=nonsense&name=hello&branch=main')" = 400 ] && text | has "The repository address must start with" || fail "a bad repository address is not explained"
[ "$(post /setup/project --data-urlencode "repo_url=$WORK/helo" -d 'name=hello&branch=main')" = 303 ] || fail "the project was not created"
PROJECT="$(sql "SELECT id FROM projects")"
[ "$(post /setup/address --data-urlencode "project=$(about project)" --data-urlencode "repo_url=$WORK/hello")" = 303 ] || fail "the address was not saved"
[ "$(sql "SELECT id, repo_url FROM projects")" = "$PROJECT|$WORK/hello" ] || fail "the address was not corrected"
pass "a mistyped address is corrected without a new project"

stop_server; start_server
[ "$(step)" = Database ] || fail "after a restart the setup is at $(step)"
pass "the setup goes on where it was after a restart"

ABOUT="$(about database)"
for host in 127.0.0.1 localhost 169.254.169.254 10.0.0.1 '[::1]' 0x7f000001; do
  [ "$(post /setup/database -d action=check --data-urlencode "project=$ABOUT" --data-urlencode "url=postgresql://app:hunter2secret@$host:5432/app")" = 400 ] || fail "the database check went to $host"
  if has hunter2secret <"$WORK/page.html"; then fail "the page repeats the database password"; fi
done
if log | has hunter2secret; then fail "the database password is in the log"; fi
[ "$(post /setup/database -d action=save -d 'project=7 1 another' --data-urlencode "url=postgresql://app:hunter2secret@db.example.com:5432/app")" = 409 ] && text | has "Nothing was saved" || fail "a page about another project could save an address"
[ "$(post /setup/database -d action=save --data-urlencode "project=$ABOUT" --data-urlencode "url=postgresql://app:hunter2secret@db.example.com:5432/app")" = 303 ] || fail "the database address was not saved"
[ "$(step)" = Deploy ] || fail "after the database the setup is at $(step)"
if sql "SELECT env FROM projects" | has hunter2secret; then fail "the database address is stored as it is"; fi
pass "the database check does not reach inside the network, and the address is stored encrypted, for the project the page named"

[ "$(post /setup/deploy --data-urlencode "project=$(about deploy)")" = 303 ] || fail "the deploy did not start"
get /setup >/dev/null
SRC="$(python3 -c 'import re,sys; print(re.search(r"data-src=\"([^\"]*)\"", open(sys.argv[1]).read()).group(1))' "$WORK/page.html")"
curl -sN -b "$JAR" --max-time 120 "$BASE$SRC" >"$WORK/stream" || true
has "healthy" <"$WORK/stream" || { cat "$WORK/stream"; fail "the live log does not end with a running app"; }
for _ in $(seq 1 60); do get /setup >/dev/null; text | has "hello is running" && break; sleep 0.5; done
text | has "hello is running" || fail "the setup does not say that the app runs"
APP="$(python3 -c 'import re,sys; print(re.search(r"is running.*?href=\"(http[^\"]*)\"", open(sys.argv[1]).read(), re.S).group(1))' "$WORK/page.html")"
curl -s --max-time 10 "$APP" | has "Hello from the setup" || fail "nothing answers at the link to the app, $APP"
pass "the deploy shows its log, and the link opens the running app"

[ "$(post /setup/finish -d '')" = 303 ] || fail "the setup does not end"
[ "$(get /)" = 200 ] && ! text | has "Finish setting up" || fail "the dashboard still asks to finish the setup"
[ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' "$BASE/setup")" = 303 ] || fail "the setup can be opened again"
for secret in "$FIRST" "$CODE" "$KEY" "$PASSWORD"; do
  if log | has "$secret"; then fail "a secret is in the server's log"; fi
done
pass "the setup is over, and no code, key or password is in the log"
echo "all setup checks passed"
