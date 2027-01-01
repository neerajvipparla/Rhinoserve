#!/usr/bin/env bash
# End-to-end test of signing in, the secret key, two-factor sign-in and API tokens, against the
# real binary. Needs: curl, python3.
# Usage: scripts/e2e/auth.sh     (RHINOSERVE_MODE and RHINOSERVE_BIN as for scripts/smoke.sh)
set -euo pipefail

MODE="${RHINOSERVE_MODE:-dev}"
cd "$(dirname "$0")/../.."
if [ -n "${RHINOSERVE_BIN:-}" ]; then BIN="$RHINOSERVE_BIN"; else cargo build -q -p rhinoserve; BIN="$PWD/target/debug/rhinoserve"; fi
WORK="$(mktemp -d)"
DATA="$WORK/data"
# A key file of its own: this test loses, damages and replaces it.
KEY="$WORK/etc/secret.key"
PORT="${PORT:-18180}"
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
LOG="$WORK/server.log"
SERVER_PID=""
PASSWORD=password123

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- server log ---"; tail -30 "$LOG" 2>/dev/null || true; exit 1; }
stop_server() { [ -z "$SERVER_PID" ] || { kill "$SERVER_PID" 2>/dev/null || true; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }; }
trap 'stop_server; rm -rf "$WORK"' EXIT

has() { grep -c -- "$1" >/dev/null; } # reads all its input: see scripts/smoke.sh
OPTIONS=(--data-dir "$DATA" --secret-key-file "$KEY")
if [ "$MODE" = dev ]; then OPTIONS+=(--dev); fi
rhinoserve() { "$BIN" "${OPTIONS[@]}" "$@"; }
# Not through the function: $! would be a shell around the server, and outlived by it.
launch() { "$BIN" "${OPTIONS[@]}" serve --bind "127.0.0.1:$PORT" --no-repos-dir >>"$LOG" 2>&1 & SERVER_PID=$!; }
start_server() {
  launch
  for _ in $(seq 1 100); do kill -0 "$SERVER_PID" 2>/dev/null || break; curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "the server did not start"
}
# The server must give up by itself, and say why.
refuses_to_start() { # expected words
  : >"$LOG"; launch
  for _ in $(seq 1 100); do kill -0 "$SERVER_PID" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$SERVER_PID" 2>/dev/null; then fail "the server started, but should have refused ($1)"; fi
  if wait "$SERVER_PID"; then SERVER_PID=""; fail "the server stopped without an error"; fi
  SERVER_PID=""
  has "$1" <"$LOG" || fail "the server did not say: $1"
}
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }
sql() { python3 - "$DATA/rhinoserve.db" "$1" <<'PY'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1]); rows = db.execute(sys.argv[2]).fetchall(); db.commit()
print("\n".join("|".join(map(str, r)) for r in rows))
PY
}
stored() { sql "SELECT env, webhook_secret FROM projects UNION ALL SELECT key, value FROM settings WHERE key LIKE 'alert_webhook%' OR key LIKE 'secrets%' ORDER BY 1"; }
sign_in() { # password address [curl options] -> HTTP status
  local password="$1" address="$2"; shift 2
  curl -s -o "$WORK/page.html" -w '%{http_code}' -H "X-Forwarded-For: $address" --data-urlencode "username=admin" --data-urlencode "password=$password" "$@" "$BASE/login"
}
post() { # path [curl options] -> HTTP status; the page is in page.html
  local path="$1"; shift
  curl -s -b "$JAR" -o "$WORK/page.html" -w '%{http_code}' -X POST "$@" "$BASE$path"
}
value_of() { python3 -c "import re,sys; print(re.search(r'name=\"$1\" value=\"([^\"]*)\"', open(sys.argv[1]).read()).group(1))" "$WORK/page.html"; }
shown() { python3 -c "import re,sys; print(re.search(r'<pre class=\"log\">(.*?)</pre>', open(sys.argv[1]).read(), re.S).group(1).strip())" "$WORK/page.html"; }
code_at() { # secret (hex), 30-second steps from the one setup happened in
  python3 - "$1" "$2" "$STEP" <<'PY'
import hashlib, hmac, struct, sys
mac = hmac.new(bytes.fromhex(sys.argv[1]), struct.pack(">q", int(sys.argv[3]) + int(sys.argv[2])), hashlib.sha1).digest()
at = mac[-1] & 15
print("%06d" % ((struct.unpack(">I", mac[at:at + 4])[0] & 0x7fffffff) % 1000000))
PY
}

printf '%s' "$PASSWORD" | rhinoserve init --username admin --password-stdin >/dev/null

# ---- the secret key ----
echo "secret key"
[ ! -e "$KEY" ] && pass "creating a user needs no key" || fail "init made a key"
if rhinoserve key export >/dev/null 2>"$WORK/err"; then fail "exported a key that does not exist"; fi
start_server
[ "$(mode_of "$KEY")" = 600 ] && pass "the first start creates the key, readable by its owner only" || fail "key file mode $(mode_of "$KEY")"
[ "$(sign_in "$PASSWORD" 192.0.2.1 -c "$JAR")" = 303 ] || fail "could not sign in"
post /projects -d 'name=app&branch=main&repo_url=/srv/nothing' >/dev/null
post /projects/1/settings --data-urlencode 'branch=main' --data-urlencode 'env=TOKEN=variable-plaintext' >/dev/null
post /projects/1/auto-deploy -d auto_deploy=on >/dev/null
post /alerts/settings --data-urlencode 'webhook_url=https://hooks.example/url-plaintext' -d 'cpu_pct=90&mem_pct=90&disk_pct=99&down_checks=3' >/dev/null
settings_page() { curl -s -b "$JAR" "$BASE/projects/1"; }
settings_page | has variable-plaintext && pass "a saved variable is shown to its owner" || fail "the variable was not saved"
if grep -l -e variable-plaintext -e url-plaintext "$DATA"/rhinoserve.db* >/dev/null 2>&1; then fail "a secret is in the database in plain text"; else pass "the database files hold no secret in plain text"; fi
[ "$(stored | grep -c 'rhs:v1:')" = 4 ] && pass "variables, webhook secret, alert address and alert key are encrypted" || fail "not everything is encrypted: $(stored | cut -c1-60)"

stop_server
sql "UPDATE projects SET env = 'OLD=from-before-encryption'" >/dev/null
start_server
settings_page | has from-before-encryption || fail "a value from before encryption was lost"
if grep -l from-before-encryption "$DATA"/rhinoserve.db* >/dev/null 2>&1; then fail "the old plain text is still in the database files"; else pass "a value from before encryption is encrypted at the next start, and no trace of it is left"; fi

stop_server
RECOVERY="$(rhinoserve key export 2>/dev/null)"
[ "$(cat "$KEY")" = "$RECOVERY" ] && pass "key export prints the recovery key ($(printf %s "$RECOVERY" | wc -c | tr -d ' ') characters)" || fail "export differs from the key file"
BEFORE="$(stored)"
mv "$KEY" "$WORK/key.kept"
refuses_to_start "is missing"
[ ! -e "$KEY" ] && [ "$(stored)" = "$BEFORE" ] && pass "without the key it refuses to start, makes no new key and changes nothing" || fail "a missing key was not handled safely"
echo "AAAA-BBBB-CCCC-DDDD-EEEE-FFFF-GGGG-HHHH" | rhinoserve key import >/dev/null 2>"$WORK/err" && fail "a mistyped recovery key was accepted"
has "mistake" <"$WORK/err" && [ ! -e "$KEY" ] && pass "a mistyped recovery key is refused" || fail "wrong answer to a mistyped key: $(cat "$WORK/err")"
# A valid key, but of another server.
"$BIN" --dev --data-dir "$WORK/other" serve --bind "127.0.0.1:$((PORT + 1))" --no-repos-dir >/dev/null 2>&1 & OTHER=$!
for _ in $(seq 1 100); do [ -s "$WORK/other/secret.key" ] && break; sleep 0.1; done
kill "$OTHER"; wait "$OTHER" 2>/dev/null || true
rhinoserve key import <"$WORK/other/secret.key" >/dev/null 2>"$WORK/err" && fail "another server's key was accepted"
has "does not belong" <"$WORK/err" && [ ! -e "$KEY" ] && pass "another server's key is refused" || fail "wrong answer to a foreign key: $(cat "$WORK/err")"
mkdir -p "$(dirname "$KEY")" && cp "$WORK/other/secret.key" "$KEY"
refuses_to_start "is not the key"
cmp -s "$KEY" "$WORK/other/secret.key" && [ "$(stored)" = "$BEFORE" ] && pass "with the wrong key it refuses to start and changes nothing" || fail "a wrong key was not handled safely"
printf '%s\n' "$RECOVERY" | tr 'A-Z-' 'a-z ' | rhinoserve key import >"$WORK/out" || fail "the right recovery key was refused"
has "is kept as" <"$WORK/out" && has "checked against SQLite" <"$WORK/out" && cmp -s "$KEY" "$WORK/key.kept" && [ "$(mode_of "$KEY")" = 600 ] && pass "the recovery key restores the file, and the key that was there is kept" || fail "import: $(cat "$WORK/out")"
start_server
settings_page | has from-before-encryption && pass "and every secret can be read again" || fail "secrets are lost after restoring the key"
if [ "$MODE" = system ]; then
  mkdir -p "$WORK/default"
  "$BIN" --data-dir "$WORK/default" serve --bind "127.0.0.1:$((PORT + 1))" --no-repos-dir >/dev/null 2>&1 & OTHER=$!
  for _ in $(seq 1 100); do curl -sf "http://127.0.0.1:$((PORT + 1))/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  kill "$OTHER"; wait "$OTHER" 2>/dev/null || true
  [ "$(mode_of /etc/rhinoserve/secret.key)" = 600 ] && [ ! -e "$WORK/default/secret.key" ] && pass "by default the key is in /etc/rhinoserve, away from the data" || fail "no key in /etc/rhinoserve"
fi

# ---- many sign-ins at once ----
echo "sign-in under load"
python3 - "$BASE" "$SERVER_PID" <<'PY' || fail "a burst of sign-ins"
import collections, http.client, os, subprocess, sys, threading, time
host, pid = sys.argv[1].split("//")[1], sys.argv[2]
results, go, done = [], threading.Event(), threading.Event()
def sign_in(i):
    c = http.client.HTTPConnection(host, timeout=60)
    go.wait(); t = time.time()
    c.request("POST", "/login", "username=admin&password=guess", {"Content-Type": "application/x-www-form-urlencoded", "X-Forwarded-For": f"198.51.100.{i}"})
    results.append((c.getresponse().status, time.time() - t))
def rss(): return int(subprocess.check_output(["ps", "-o", "rss=", "-p", pid])) / 1024
idle, peak = rss(), 0
def watch():
    global peak
    while not done.is_set(): peak = max(peak, rss()); time.sleep(0.01)
w = threading.Thread(target=watch); w.start()
for _ in range(3):
    go.clear()
    ts = [threading.Thread(target=sign_in, args=(i,)) for i in range(100)]
    [t.start() for t in ts]; go.set(); [t.join() for t in ts]
done.set(); w.join()
after = rss()
status = f"/proc/{pid}/status"
if os.path.exists(status):  # exact on Linux
    peak = next(int(l.split()[1]) / 1024 for l in open(status) if l.startswith("VmHWM"))
    assert after < idle + 12, f"{after:.0f} MB are still in use afterwards, and it was {idle:.0f} MB before"
count = collections.Counter(s for s, _ in results)
refused = max(t for s, t in results if s == 503)
print(f"  300 sign-ins, 100 at a time: {dict(count)}; slowest refusal {refused:.2f} s; memory {idle:.0f} MB before, {peak:.0f} MB at most, {after:.0f} MB after")
sys.exit(not (set(count) == {401, 503} and peak < 50 and refused < 2))
PY
pass "100 sign-ins at once stay under 50 MB, and those that do not fit are refused quickly"
[ "$(sign_in "$PASSWORD" 192.0.2.1)" = 303 ] && pass "and sign-in works again right after" || fail "sign-in does not work after a burst"

echo "guessing"
for _ in 1 2 3 4 5; do sign_in wrong 203.0.113.66 >/dev/null; done
[ "$(sign_in "$PASSWORD" 203.0.113.66)" = 429 ] && pass "five wrong passwords lock out the address they came from" || fail "no lockout"
[ "$(sign_in "$PASSWORD" 192.0.2.1)" = 303 ] && pass "while the owner still gets in from another" || fail "an attacker locked the owner out"
sign_in "$PASSWORD" 192.0.2.1 -H 'X-Forwarded-Proto: https' -D "$WORK/headers" >/dev/null
has '; Secure' <"$WORK/headers" && pass "over HTTPS the session cookie is Secure" || fail "cookie: $(cat "$WORK/headers")"

# ---- two-factor sign-in ----
echo "two-factor sign-in"
post /account/two-factor/start >/dev/null
SECRET="$(value_of secret)"; STEP=$(($(date +%s) / 30))
[ "$(post /account/two-factor/confirm -d "secret=$SECRET&code=$(code_at "$SECRET" 0)&password=$PASSWORD")" = 200 ] && shown >"$WORK/codes" && [ "$(wc -l <"$WORK/codes")" -ge 9 ] \
  && pass "turned on with a code from an authenticator app" || fail "could not turn it on"
half_way() { [ "$(sign_in "$PASSWORD" "$1" -c "$WORK/half.txt")" = 200 ] && ! has rhinoserve_session <"$WORK/half.txt" || fail "the password alone signed in"; PENDING="$(value_of pending)"; }
enter() { curl -s -o /dev/null -w '%{http_code}' --data-urlencode "pending=$PENDING" --data-urlencode "code=$1" "$BASE/login/code"; }
half_way 192.0.2.2
[ "$(enter "$(code_at "$SECRET" 0)")" = 401 ] && pass "a code that was used is refused" || fail "a code worked twice"
[ "$(enter "$(code_at "$SECRET" 1)")" = 303 ] && pass "the next one signs in" || fail "a good code was refused"
[ "$(enter "$(head -1 "$WORK/codes")")" = 303 ] && [ "$(enter "$(head -1 "$WORK/codes")")" = 401 ] && pass "a recovery code signs in, once" || fail "recovery code"
if grep -q "$SECRET" "$DATA"/rhinoserve.db*; then fail "the two-factor key is stored in plain text"; fi
stop_server; start_server
half_way 192.0.2.2
rhinoserve user disable-two-factor --username ADMIN >/dev/null
[ "$(sign_in "$PASSWORD" 192.0.2.3 -c "$JAR")" = 303 ] && pass "an owner without phone and codes gets back in from the command line" || fail "disable-two-factor did not help"
# Someone who knows the old password keeps signing in while it is changed by another process.
race=()
for i in 1 2 3 4 5 6; do
  (for n in 1 2 3 4; do sign_in "$PASSWORD" "192.0.2.1$i" -c "$WORK/race-$i-$n.txt" >/dev/null; done) & race+=($!)
done
sleep 0.1
printf 'a new password' | rhinoserve user reset-password --username admin --password-stdin >/dev/null
wait "${race[@]}"
for jar in "$WORK"/race-*.txt; do [ "$(curl -s -o /dev/null -w '%{http_code}' -b "$jar" "$BASE/")" = 303 ] || fail "a sign-in with the old password outlived it"; done
pass "nobody who was signing in with the old password at that moment stays signed in"
[ "$(curl -s -o /dev/null -w '%{http_code}' -b "$JAR" "$BASE/")" = 303 ] && [ "$(sign_in 'a new password' 192.0.2.3 -c "$JAR")" = 303 ] && pass "a forgotten password can be reset there too, which ends open sessions" || fail "reset-password"
# With the key gone, an owner must still be able to do both.
mv "$KEY" "$WORK/key.kept"
printf '%s' "$PASSWORD" | rhinoserve user reset-password --username admin --password-stdin >/dev/null && rhinoserve user disable-two-factor --username admin >/dev/null && rhinoserve db check | has 'projects: 1' \
  && [ ! -e "$KEY" ] && pass "both work without the secret key, and make none" || fail "owner commands need the key"
mv "$WORK/key.kept" "$KEY"
[ "$(sign_in "$PASSWORD" 192.0.2.3 -c "$JAR")" = 303 ] || fail "could not sign in again"

# ---- API tokens ----
echo "API tokens"
post /projects -d 'name=other&branch=main&repo_url=/srv/nothing' >/dev/null
make_token() { [ "$(post /account/tokens -d "$1&password=$PASSWORD")" = 200 ] || fail "no token made"; shown; }
[ "$(post /account/tokens -d 'name=all&project=&days=90&password=guess')" = 400 ] && pass "making a token needs the password" || fail "a token was made without the password"
ALL="$(make_token 'name=all&project=&days=90')"; ONE="$(make_token 'name=one&project=1&days=')"
with() { curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $1" "${@:3}" "$BASE$2"; }
[ "$(with "$ALL" /api/v1/projects/2)" = 200 ] && [ "$(with "$ALL" /api/v1/audit)" = 200 ] && pass "a token for everything reads everything" || fail "token refused"
[ "$(with "$ONE" /api/v1/projects/1)" = 200 ] && [ "$(with "$ONE" /api/v1/projects/2)" = 403 ] && [ "$(with "$ONE" /api/v1/audit)" = 403 ] && pass "a token for one project reads only that" || fail "token scope"
[ "$(with "$ONE" /api/v1/projects/1/deploy -X POST -H 'Origin: https://elsewhere.example')" = 200 ] && [ "$(with "$ONE" /api/v1/projects/2/deploy -X POST)" = 403 ] && pass "and deploys only that" || fail "token deploy"
curl -s -H "Authorization: Bearer $ALL" "$BASE/api/v1/audit" | has 'token one #2 (admin)' && pass "the audit log names the token" || fail "audit entry"
if grep -q "$ALL" "$DATA"/rhinoserve.db*; then fail "a token is stored in plain text"; fi
[ "$(post /account/tokens/1/revoke)" = 200 ] && [ "$(with "$ALL" /api/v1/projects)" = 401 ] && pass "a revoked token stops working" || fail "revoke"
[ "$(with rhs_nonsense /api/v1/projects -b "$JAR")" = 401 ] && pass "a bad token is refused even along with a session" || fail "a bad token fell back to the session"
# ---- damaged secrets ----
echo "damaged secrets"
stop_server
sql "UPDATE projects SET env = 'rhs:v1:00' WHERE id = 2" >/dev/null
start_server
has "the variables of project 2" <"$LOG" && settings_page | has from-before-encryption && pass "one damaged value is named at the start, and the other projects work" || fail "start with a damaged value"
says_damaged() { curl -s -b "$JAR" "$BASE/projects/2" | has "the variables of project 2 cannot be read"; }
says_damaged && [ "$(post /projects/2/deploy)" = 500 ] && pass "its own project says what is wrong and does not deploy" || fail "the damaged project did not say so"
rhinoserve key clear-unreadable >"$WORK/out" && has "nothing was changed" <"$WORK/out" && has "the variables of project 2" <"$WORK/out" && has "damaged, or encrypted with another key" <"$WORK/out" && has "make a copy of the database" <"$WORK/out" && says_damaged && pass "clear-unreadable lists it, says to copy the database first, and changes nothing" || fail "clear-unreadable: $(cat "$WORK/out")"
mv "$KEY" "$WORK/key.kept"; BEFORE="$(stored)"
rhinoserve key clear-unreadable --delete >"$WORK/out" 2>&1 && fail "secrets were removed for a missing key file"
has "key import" <"$WORK/out" && [ "$(stored)" = "$BEFORE" ] && pass "with the key file missing it removes nothing and points to the recovery key" || fail "clear-unreadable without a key: $(cat "$WORK/out")"
mv "$WORK/key.kept" "$KEY"
rhinoserve key clear-unreadable --delete >/dev/null && ! says_damaged && settings_page | has from-before-encryption && pass "with --delete it removes that value and no other" || fail "clear-unreadable --delete"

# ---- a lost key, and the database of another server ----
echo "two keys"
copy_db() { python3 -c 'import sqlite3, sys; sqlite3.connect(sys.argv[1]).backup(sqlite3.connect(sys.argv[2]))' "$1" "$2"; }
save_env() { [ "$(post /projects/2/settings -d 'branch=main' --data-urlencode "env=$1")" = 303 ] || fail "could not save variables: $(cat "$WORK/page.html")"; }
env_of_2() { curl -s -b "$JAR" "$BASE/projects/2"; }
copy_db "$DATA/rhinoserve.db" "$WORK/other-server.db"
mv "$KEY" "$WORK/key.kept"
rhinoserve key clear-unreadable --delete --key-is-lost >"$WORK/out" && has "Restart rhinoserve first" <"$WORK/out" && pass "after clearing a lost key it says to restart before entering secrets again" || fail "clearing a lost key: $(cat "$WORK/out")"
stop_server; start_server; save_env "AFTER=the-restart"; stop_server; start_server
[ -e "$KEY" ] && env_of_2 | has the-restart && pass "then there is a new key, and what is entered stays readable" || fail "secrets entered after losing the key"
# A backup of a server with another key is put back while this one runs, and something is saved.
copy_db "$WORK/other-server.db" "$DATA/rhinoserve.db"
save_env "SINCE=the-restore"
stop_server; BEFORE="$(stored)"
refuses_to_start "encrypted with another key"
has "rhinoserve key import" <"$LOG" && ! has "--delete" <"$LOG" && pass "the database of another server is not run with this server's key" || fail "no way out was named"
rhinoserve key clear-unreadable --delete >"$WORK/out" 2>&1 && fail "secrets that another key reads were removed"
has "damaged, or encrypted with another key" <"$WORK/out" && has "key import" <"$WORK/out" && has "make a copy of the database" <"$WORK/out" && [ "$(stored)" = "$BEFORE" ] && pass "clear-unreadable does not call that key right, and removes nothing" || fail "clear-unreadable with two keys: $(cat "$WORK/out")"
printf '%s\n' "$RECOVERY" | rhinoserve key import >/dev/null
start_server
settings_page | has from-before-encryption && pass "with the other server's recovery key its secrets are back" || fail "the other server's secrets are lost"

if grep -q -e "$RECOVERY" -e "$ALL" -e "$SECRET" -e "$PASSWORD" "$LOG"; then fail "a secret is in the server log"; else pass "no secret is in the server log"; fi

echo; echo "all sign-in checks passed"
