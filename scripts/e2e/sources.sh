#!/usr/bin/env bash
# End-to-end test of where code comes from: private repositories with a key per project, hostile
# repositories, and uploads of finished builds.
#
# Needs git, curl, python3, jq, ssh and sshd. With RHINOSERVE_MODE=system (root and real systemd) it also
# checks what a fetch and a build are allowed to see; only run that on a machine made for testing: it
# stops every rhinoserve-* unit and removes every sv-* user it finds.
set -euo pipefail

MODE="${RHINOSERVE_MODE:-dev}" DEV=""
BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN to the rhinoserve binary}"
WORK=$(mktemp -d)
FULL=/srv/rhinoserve-e2e-sources-full
if [ "$MODE" = system ]; then
  [ "$(id -u)" = 0 ] && [ "$(uname)" = Linux ] || { echo "run this as root, on Linux"; exit 1; }
  [ ! -e /etc/systemd/system/rhinoserve.service ] || { echo "refusing to run: Rhino Serve is installed on this machine"; exit 1; }
  DATA=/srv/rhinoserve-e2e-sources # not under /tmp: units get a private one and would not see it
  export HOME=/root # where the units look, whatever `sudo` kept
  ls /usr/lib/*/libnss_systemd.so.2 >/dev/null 2>&1 || DEBIAN_FRONTEND=noninteractive apt-get install -y -qq libnss-systemd >/dev/null
else
  DATA="$WORK/data"; DEV=--dev
  # Nothing of the developer's: no keychain (Apple's Git asks it for every http(s) address, and stores
  # there what worked), no Git settings, no SSH agent. The server passes this on to the Git it starts.
  export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 HOME="$WORK/home"
  unset SSH_AUTH_SOCK
  mkdir -p "$HOME"
  [ -z "$(git config --get-all credential.helper)" ] || { echo "refusing to run: Git would use a credential helper"; exit 1; }
fi
SSHD=$(command -v sshd || echo /usr/sbin/sshd)
for tool in jq "$SSHD"; do command -v "$tool" >/dev/null || { echo "skipped: $tool is not installed"; exit 0; }; done
PORT="${PORT:-18430}"
PPORT="${PPORT:-19430}"
SSHPORT="${SSHPORT:-18832}"
WEBPORT="${WEBPORT:-18833}"
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
ME=$(id -un)
SERVER_PID="" SSHD_PID="" LOOK_PID="" WEB_PID="" WATCH_PID="" OWN_SSH="" OWN_GIT=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
FAILED=0
say_failed() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; FAILED=$((FAILED + 1)); }
fail() { # the rest cannot run without this
  say_failed "$1"
  show_state
  exit 1
}
show_state() {
  echo "--- server log ---"; tail -40 "$WORK/server.log" 2>/dev/null || true
  echo "--- sshd log ---"; tail -15 "$WORK/sshd.log" 2>/dev/null || true
  for l in $(ls -t "$DATA"/projects/*/logs/*.log 2>/dev/null | head -3); do echo "--- $l ---"; tail -c 3000 "$l"; done
  [ "$MODE" != system ] || journalctl -n 40 --no-pager -u 'rhinoserve-*' 2>/dev/null || true
}
check() { # description command... A failure is counted, and the rest still runs.
  local what="$1"; shift
  if "$@"; then pass "$what"; else say_failed "$what"; fi
}
clean_machine() {
  [ "$MODE" = system ] || return 0
  systemctl stop 'rhinoserve-*.service' 2>/dev/null || true
  systemctl reset-failed 'rhinoserve-*.service' 2>/dev/null || true
  for user in $(cut -d: -f1 /etc/passwd | grep -E '^sv-[0-9]+$' || true); do
    pkill -KILL -u "$user" 2>/dev/null || true
    sleep 0.1
    userdel "$user" 2>/dev/null || true
  done
  umount "$FULL" 2>/dev/null || true
  rm -rf "$DATA" "$FULL"
}
cleanup() {
  for pid in $SERVER_PID $SSHD_PID $LOOK_PID $WEB_PID $WATCH_PID; do kill "$pid" 2>/dev/null || true; done
  [ -z "$SERVER_PID" ] || wait "$SERVER_PID" 2>/dev/null || true
  [ -z "$OWN_SSH" ] || rm -f "$HOME/.ssh/config" "$HOME/.ssh/rhinoserve-e2e" "$HOME/.ssh/rhinoserve-e2e.pub"
  [ -z "$OWN_GIT" ] || { rm -f "$HOME/.git-credentials" "$HOME/rhinoserve-e2e-credentials"; git config --system --unset-all credential.helper || true; }
  clean_machine
  rm -rf "$WORK"
}
trap cleanup EXIT
clean_machine

has()  { grep -c -F -- "$1" >/dev/null; } # reads all of its input; `grep -q` would break the pipe
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api()  { curl -sS -b "$JAR" "$BASE$1"; }
via()  { curl -s -m 10 -H "Host: $1.localhost" "http://127.0.0.1:$PPORT$2"; }
source_form() { curl -s -b "$JAR" -o "$WORK/page.html" -w '%{http_code}' --data-urlencode "action=$2" "${@:3}" "$BASE/projects/$1/source"; } # project action
alert() { # what the last page says at its top, as text
  python3 -c "import re,sys,html; print(html.unescape(re.sub('<[^>]*>',' ',' '.join(re.findall(r'<div class=\"alert[^>]*>.*?</div>', open(sys.argv[1]).read(), re.S)))))" "$WORK/page.html"
}
told() { # description text: the last page says it
  if alert | has "$2"; then pass "$1"; else say_failed "$1. It says: $(alert)"; fi
}
status_of() { api "/api/v1/deploys/$1" | json "d['status']"; }
error_of() { api "/api/v1/deploys/$1" | json "d.get('error') or ''"; }
log_of() { cat "$DATA"/projects/*/logs/*"$1.log"; }
wait_status() { # deploy status...
  local s="" d="$1"; shift
  for _ in $(seq 1 480); do
    s=$(status_of "$d")
    for want in "$@"; do [ "$s" = "$want" ] && return; done
    sleep 0.25
  done
  fail "deploy $d is $s, expected $*: $(error_of "$d")"
}
went_live() { wait_status "$1" live failed; [ "$(status_of "$1")" = live ] || { echo "    deploy $1: $(error_of "$1")"; return 1; }; }
goes_live() { went_live "$1" || { say_failed "deploy $1 did not go live"; log_of "$1" | tail -5 | sed 's/^/    /'; }; }
says() { # description deploy text: the deploy failed, and its error contains the text
  wait_status "$2" live failed
  local error; error=$(error_of "$2")
  if [ "$(status_of "$2")" = failed ] && has "$3" <<<"$error"; then pass "$1"; else say_failed "$1. It says: $error"; fi
}
soon() { for _ in $(seq 1 100); do "$@" && return; sleep 0.1; done; return 1; }
count_deploys() { api "/api/v1/projects/$1" | json "len(d['deploys'])"; }
nothing_left() { [ -z "$(ls -A "$DATA/uploads" "$DATA/fetch" 2>/dev/null | grep -v ':$' | grep -v '^$')" ]; }

start_server() { # data-dir
  # Without HOME, as systemd starts services of root's that do not ask for it.
  # shellcheck disable=SC2086
  ([ "$MODE" != system ] || unset HOME; RHINOSERVE_BUILD_MEMORY_MB=384 exec "$BIN" --data-dir "$1" serve $DEV --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --dashboard-host dash.localhost --poll-interval 0 --no-repos-dir \
    >>"$WORK/server.log" 2>&1) &
  SERVER_PID=$!
  soon curl -sf -o /dev/null "$BASE/healthz" || fail "the server did not start"
}
stop_server() { kill "-$1" "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }
sign_up() { # data-dir
  printf 'password123' | "$BIN" --data-dir "$1" init --username admin --password-stdin >/dev/null
  start_server "$1"
  curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
}
create() { # name address -> project id
  curl -s -b "$JAR" -o /dev/null --data-urlencode "name=$1" --data-urlencode "repo_url=$2" -d branch=main "$BASE/projects"
  local id; id=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='$1'][0]")
  curl -s -b "$JAR" -o /dev/null -d "domains=$1.localhost" "$BASE/projects/$id/domains"
  echo "$id"
}
deploy() { curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$1/deploy" | json "d['deploy_id']"; }
public_key() { api "/api/v1/projects/$1" | json "d['project']['deploy_key_public']"; }
make_token() { # project
  curl -s -b "$JAR" -d "name=t$1&project=$1&days=30&password=password123" "$BASE/account/tokens" | grep -o 'rhs_[A-Za-z0-9_-]*' | head -1
}
commit() { git -C "$1" add -A && git -C "$1" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false commit -q --allow-empty -m "$2"; }
PAM=""; [ "$MODE" != system ] || PAM="-o UsePAM=yes" # without it, sshd turns away a root that has no password
start_sshd() { # host key
  # shellcheck disable=SC2086
  "$SSHD" -D -e -f /dev/null -p "$SSHPORT" -h "$1" -o ListenAddress=127.0.0.1 -o PidFile=none -o "AuthorizedKeysFile=$WORK/authorized_keys" \
    -o StrictModes=no -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no -o PermitRootLogin=prohibit-password $PAM 2>>"$WORK/sshd.log" &
  SSHD_PID=$!
  soon nc -z 127.0.0.1 "$SSHPORT" 2>/dev/null || fail "sshd did not start"
}
stop_sshd() { kill "$SSHD_PID"; wait "$SSHD_PID" 2>/dev/null || true; SSHD_PID=""; }
allow() { # key command: the key may do this and nothing else
  echo "restrict,command=\"$2\" $1" >>"$WORK/authorized_keys"
}

for port in "$PORT" "$PPORT" "$SSHPORT" "$WEBPORT"; do ! nc -z 127.0.0.1 "$port" 2>/dev/null || { echo "port $port is in use"; exit 1; }; done
[ "$MODE" != system ] || mkdir -p /run/sshd
ssh-keygen -q -t ed25519 -N '' -f "$WORK/hostkey"; ssh-keygen -q -t ed25519 -N '' -f "$WORK/otherhostkey"
touch "$WORK/authorized_keys" "$WORK/sshd.log"
start_sshd "$WORK/hostkey"
sign_up "$DATA"

echo "a private repository with a key of its own"
mkdir "$WORK/private" && git -C "$WORK/private" init -q -b main
# An app that also answers what it can find. Its build looks for any private key, for as long as another
# project's fetch is running. The decoy proves that the search works.
LOOK_IN="$WORK/private" # a developer's own files are no part of this
[ "$MODE" != system ] || LOOK_IN="$DATA:/run/credentials:/tmp:/var/tmp:/root:/home:/etc/rhinoserve:$DATA/env:$DATA/fetch"
cat >"$WORK/private/look.py" <<'PY'
import os, sys, time
MARK = " ".join(["OPENSSH", "PRIVATE", "KEY"]).encode() # put together late, or this file's .pyc would match
ROOTS = os.environ["LOOK_IN"].split(":") + [os.getcwd()]
def search():
    found = set()
    def read(path):
        try:
            with open(path, "rb") as f:
                if MARK in f.read(1 << 20): found.add(path)
        except OSError: pass
    for root in ROOTS:
        for folder, dirs, files in os.walk(root):
            for name in files: 
                path = os.path.join(folder, name)
                if os.path.isfile(path): read(path)
    for pid in filter(str.isdigit, os.listdir("/proc") if os.path.isdir("/proc") else []):
        for part in ("environ", "cmdline"): read(f"/proc/{pid}/{part}")
        try:
            for fd in os.listdir(f"/proc/{pid}/fd"):
                # Not the kernel's own: /proc/kmsg, which a system log keeps open, never ends.
                path = f"/proc/{pid}/fd/{fd}"
                if os.path.isfile(path) and not os.readlink(path).startswith(("/proc/", "/sys/")): read(path)
            for folder, _, files in os.walk(f"/proc/{pid}/root/run/credentials"):
                for name in files: read(os.path.join(folder, name))
        except OSError: pass
    return found
PY
cat >"$WORK/private/build.py" <<'PY'
import time, look
end, found, rounds = time.time() + float(open("seconds").read()), set(), 0
while True:
    found |= look.search(); rounds += 1
    if time.time() > end: break
    time.sleep(0.05)
open("report", "w").write(f"{rounds} rounds\n" + "".join(f"found {p}\n" for p in sorted(found)))
PY
cat >"$WORK/private/server.py" <<'PY'
import os, http.server, look
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = {"/": lambda: open("page").read(), "/report": lambda: open("report").read(), "/now": lambda: "\n".join(sorted(look.search()))}[self.path]().encode()
        self.send_response(200); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
PY
cat >"$WORK/private/rhinoserve.toml" <<TOML
[app]
start = "LOOK_IN=$LOOK_IN python3 server.py"
[build]
commands = ["LOOK_IN=$LOOK_IN python3 build.py"]
TOML
echo "-----BEGIN OPENSSH PRIVATE KEY----- decoy" >"$WORK/private/decoy"
echo "private page" >"$WORK/private/page"; echo 0 >"$WORK/private/seconds"
commit "$WORK/private" "First page"
URL="ssh://$ME@127.0.0.1:$SSHPORT$WORK/private"

P=$(create private "$URL")
if [ "$MODE" = system ]; then
  check "without a key there is no access" [ "$(source_form "$P" check)" = 400 ]
  told "and it says what to do" "Create a key for this project"
  source_form "$P" forget-hosts >/dev/null
fi
check "a key is made" [ "$(source_form "$P" create-key)" = 200 ]
KEY=$(public_key "$P")
check "its public half is on the page" has "$KEY" <"$WORK/page.html"
check "and its private half is not" [ "$(grep -c 'PRIVATE KEY' "$WORK/page.html")" = 0 ]
check "the private half is encrypted in the database" [ "$(cat "$DATA"/rhinoserve.db* | grep -c -a 'OPENSSH PRIVATE KEY')" = 0 ]
check "a key the repository does not know has no access" [ "$(source_form "$P" check)" = 400 ]
told "and it says so" "does not accept this project's key"
allow "$KEY" "git-upload-pack '$WORK/private'"
check "once it is added there is access" [ "$(source_form "$P" check)" = 200 ]
told "and the branch is found" "Access works. Branch main is at commit $(git -C "$WORK/private" rev-parse HEAD | cut -c1-8)"
FINGERPRINT=$(ssh-keygen -lf "$WORK/hostkey.pub" | cut -d' ' -f2)
check "the page shows the fingerprint of the host that was trusted" has "$FINGERPRINT" <"$WORK/page.html"
check "and the audit log has it" has "$FINGERPRINT" <<<"$(api /api/v1/audit)"
D=$(deploy "$P"); goes_live "$D"
check "the private repository goes live" [ "$(via private /)" = "private page" ]
check "with its commit message in the list" has "First page" <<<"$(api "/api/v1/deploys/$D")"

echo "a build and an app that look for a key"
# The second project's fetch takes its time, and its key is in use all the while.
SLOW=8; [ "$MODE" != system ] || SLOW=22 # a check may take 30 seconds
S=$(create slow "$URL"); source_form "$S" create-key >/dev/null
allow "$(public_key "$S")" "sleep $SLOW; git-upload-pack '$WORK/private'"
echo 4 >"$WORK/private/seconds"; commit "$WORK/private" "Look for four seconds"
source_form "$S" check >"$WORK/slow.code" & LOOK_PID=$!
key_in_use() { if [ "$MODE" = system ]; then ls /run/credentials/rhinoserve-fetch-*/key; else ls "$DATA"/fetch/*/key; fi >/dev/null 2>&1; }
if [ "$MODE" = system ]; then
  check "(precondition) another project's key is in use" soon key_in_use
  UNIT=$(systemctl list-units --plain --no-legend 'rhinoserve-fetch-*' | awk '{print $1; exit}')
  shows() { systemctl show "$UNIT" -p "$1" --value; }
  started() { PID=$(shows MainPID); [ "$(cat "/proc/$PID/comm" 2>/dev/null)" = rhinoserve ]; }
  soon started || say_failed "(precondition) the fetch is running: $UNIT"
  FETCH_UID=$(awk '/^Uid:/{print $2}' "/proc/$PID/status")
  check "a fetch does not run as root" [ "${FETCH_UID:-0}" != 0 ]
  check "nor as a user that exists at other times" [ "$(shows DynamicUser)" = yes ]
  check "nor with any special right" [ "$(awk '/^Cap(Eff|Bnd|Prm)/{print $2}' "/proc/$PID/status" | sort -u)" = 0000000000000000 ]
  check "a look may use less memory than a build" [ "$(shows MemoryMax)" = $((256 << 20)) ]
  check "its time is limited" [ "$(shows TimeoutStartUSec)" != infinity ]
  # As root the same search finds the key, so it looks in the right places.
  ROOT_FOUND=$(cd "$WORK/private" && LOOK_IN="$DATA/env:$DATA/fetch:/run/credentials" PYTHONDONTWRITEBYTECODE=1 python3 -c 'import look; print("\n".join(look.search()))' | grep -v '/decoy$' || true)
  check "(control) for root, the search finds the key that is in use" [ -n "$ROOT_FOUND" ]
  inside() { nsenter -t "$PID" -m setpriv --reuid "$FETCH_UID" --clear-groups "$@"; }
  check "it cannot see the database" [ -z "$(inside ls "$DATA" | grep -v '^fetch$')" ]
  check "(control) which is there" [ -e "$DATA/rhinoserve.db" ]
  check "it cannot write anywhere else" [ "$(inside sh -c 'touch /srv/x /etc/x /root/x' 2>&1 | grep -c -i 'read-only\|denied')" = 3 ]
fi
D=$(deploy "$P"); goes_live "$D"
[ "$MODE" != system ] || check "(precondition) the key was still in use when the build ended" key_in_use
REPORT=$(via private /report)
check "(control) the build searched and found the decoy" has "/decoy" <<<"$REPORT"
if [ "$MODE" = system ]; then
  other_keys() { ! grep -v -E '/decoy$|rounds$|^$' | sed 's/^/    /' | grep .; } # shows what it finds
  check "the build found no other key in $(head -1 <<<"$REPORT")" other_keys <<<"$REPORT"
  NOW=$(via private /now)
  key_in_use || say_failed "(precondition) the key was still in use when the app looked"
  check "(control) the running app finds the decoy" has /decoy <<<"$NOW"
  check "and nothing else" other_keys <<<"$NOW"
fi
wait "$LOOK_PID" || true; LOOK_PID=""
check "the slow fetch itself worked" [ "$(cat "$WORK/slow.code")" = 200 ]
check "no key is left behind" [ "$(ls "$DATA"/env 2>/dev/null | grep -c fetch)" = 0 ]
check "no folder is left behind" nothing_left
echo 0 >"$WORK/private/seconds"

echo "a server that is killed during a fetch"
source_form "$S" check >/dev/null & LOOK_PID=$!
check "(precondition) a key is in use" soon key_in_use
stop_server KILL
wait "$LOOK_PID" || true; LOOK_PID=""
check "(precondition) the key is still there" key_in_use
[ "$MODE" != system ] || check "(precondition) also where the server keeps it" eval 'ls "$DATA"/env/fetch-*.key >/dev/null'
fetch_units() { systemctl list-units --all --plain --no-legend 'rhinoserve-fetch-*' | grep . >/dev/null; }
[ "$MODE" != system ] || check "(precondition) and the fetch still runs" fetch_units
start_server "$DATA"
check "the next start deletes its folder" soon nothing_left
check "and the key" [ "$(ls "$DATA/env" 2>/dev/null | grep -c fetch)" = 0 ]
if [ "$MODE" = system ]; then
  check "and ends it" soon eval '! fetch_units'
  check "and systemd has no copy of the key either" [ -z "$(ls -d /run/credentials/rhinoserve-fetch-* 2>/dev/null)" ]
fi

echo "a changed host key"
stop_sshd; start_sshd "$WORK/otherhostkey"
echo "second page" >"$WORK/private/page"; commit "$WORK/private" "Second page"
: >"$WORK/sshd.log"
D=$(deploy "$P")
says "a deploy is refused" "$D" "did not show the host key we know it by"
check "and says which key it was shown" has "$(ssh-keygen -lf "$WORK/otherhostkey.pub" | cut -d' ' -f2)" <<<"$(error_of "$D")"
check "nothing was asked of that host" [ "$(grep -c Accepted "$WORK/sshd.log")" = 0 ]
check "what was live still is" [ "$(via private /)" = "private page" ]
source_form "$P" check >/dev/null; told "the check says the same" "did not show the host key we know it by"
source_form "$P" forget-hosts >/dev/null
check "after forgetting the old one there is access again" [ "$(source_form "$P" check)" = 200 ]
D=$(deploy "$P"); goes_live "$D"
check "and the deploy goes live" [ "$(via private /)" = "second page" ]

echo "replacing and removing the key"
source_form "$P" create-key >/dev/null
check "a new key has no access until it is added" [ "$(source_form "$P" check)" = 400 ]
check "it is another key" [ "$(public_key "$P")" != "$KEY" ]
source_form "$P" remove-key >/dev/null
check "a removed key is gone" [ "$(public_key "$P")" = None ]

if [ "$MODE" = system ] && [ ! -e "$HOME/.ssh/config" ]; then
  echo "the server's own SSH setup"
  OWN_SSH=1; mkdir -p -m 700 "$HOME/.ssh"
  ssh-keygen -q -t ed25519 -N '' -f "$HOME/.ssh/rhinoserve-e2e"
  printf 'Host e2e-alias\n  HostName 127.0.0.1\n  Port %s\n  IdentityFile ~/.ssh/rhinoserve-e2e\n' "$SSHPORT" >"$HOME/.ssh/config"
  allow "$(cat "$HOME/.ssh/rhinoserve-e2e.pub")" "sleep 3; git-upload-pack '$WORK/private'"
  O=$(create own "ssh://$ME@e2e-alias$WORK/private")
  source_form "$O" check >"$WORK/slow.code" & LOOK_PID=$!
  running() { UNIT=$(systemctl list-units --plain --no-legend 'rhinoserve-fetch-*' | awk '{print $1; exit}'); [ -n "$UNIT" ]; }
  soon running || say_failed "(precondition) a fetch with root's keys is running"
  SOCKETS=$(shows RestrictAddressFamilies)
  check "a fetch as root has the network and no local sockets: $SOCKETS" eval 'has AF_INET <<<"$SOCKETS" && ! has AF_UNIX <<<"$SOCKETS"'
  wait "$LOOK_PID" || true; LOOK_PID=""
  check "it has access all the same" [ "$(cat "$WORK/slow.code")" = 200 ]
  if getent ahosts github.com >/dev/null; then
    check "and names are found without local sockets" systemd-run --quiet --wait -p "RestrictAddressFamilies=$SOCKETS" getent ahosts github.com
  fi
  D=$(deploy "$O"); goes_live "$D"
  check "a repository that uses root's keys and names keeps working" [ "$(via own /)" = "second page" ]
fi

if [ "$MODE" = system ] && [ ! -e "$HOME/.git-credentials" ] && ! git config --system credential.helper >/dev/null; then
  echo "the server's own Git credentials"
  git clone -q --bare "$WORK/private" "$WORK/web.git" && git -C "$WORK/web.git" update-server-info
  cat >"$WORK/web.py" <<'PY'
# Files behind a password.
import base64, functools, http.server, sys
class H(http.server.SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.headers.get("Authorization") == "Basic " + base64.b64encode(b"bob:s3cret").decode(): return super().do_GET()
        self.send_response(401); self.send_header("WWW-Authenticate", 'Basic realm="x"'); self.end_headers()
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), functools.partial(H, directory=sys.argv[2])).serve_forever()
PY
  python3 "$WORK/web.py" "$WEBPORT" "$WORK" & WEB_PID=$!
  soon nc -z 127.0.0.1 "$WEBPORT" || say_failed "(precondition) the web server answers"
  W=$(create web "http://127.0.0.1:$WEBPORT/web.git")
  check "without them a repository behind a password cannot be read" [ "$(source_form "$W" check)" = 400 ]
  told "and it says so" "asks for a password"
  OWN_GIT=1
  (umask 077; echo "http://bob:s3cret@127.0.0.1:$WEBPORT" >"$HOME/.git-credentials")
  git config --system credential.helper store
  D=$(deploy "$W"); goes_live "$D"
  check "with them it goes live" [ "$(via web /)" = "second page" ]
  check "and the password is not in the log" [ "$(log_of "$D" | grep -c s3cret)" = 0 ]
  # Where they are is known from the settings for the whole machine alone.
  mv "$HOME/.git-credentials" "$HOME/rhinoserve-e2e-credentials"
  git config --system credential.helper "store --file=$HOME/rhinoserve-e2e-credentials"
  check "also when only /etc/gitconfig says where they are" [ "$(source_form "$W" check)" = 200 ]
  kill "$WEB_PID"; WEB_PID=""
fi

echo "hostile repositories"
for bad in "git@[127.0.0.1:$SSHPORT]:x" "ext::sh -c touch% $WORK/pwned" "--upload-pack=touch $WORK/pwned" "fd::17" "-oProxyCommand=touch"; do
  check "the address '${bad:0:16}...' is refused" [ "$(source_form "$P" address --data-urlencode "repo_url=$bad")" = 400 ]
done
for bad in "--upload-pack=touch" "-x" "a b" 'a$(id)' "../x"; do
  code=$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' --data-urlencode "branch=$bad" -d 'env=&memory=' "$BASE/projects/$P/settings")
  check "the branch '$bad' is refused" [ "$code" = 400 ]
done
mkdir "$WORK/hostile" && git -C "$WORK/hostile" init -q -b main
H=$(create hostile "$WORK/hostile")
echo "<p>fine</p>" >"$WORK/hostile/index.html"
git -C "$WORK/hostile" update-index --add --cacheinfo "160000,$(git -C "$WORK/private" rev-parse HEAD),sub"
printf '[submodule "sub"]\n\tpath = sub\n\turl = ext::sh -c touch%% %s\n' "$WORK/pwned" >"$WORK/hostile/.gitmodules"
printf '*.bin filter=lfs diff=lfs merge=lfs -text\n' >"$WORK/hostile/.gitattributes"
printf 'version https://git-lfs.github.com/spec/v1\noid sha256:%064d\nsize 5\n' 0 >"$WORK/hostile/big.bin"
git -C "$WORK/hostile" -c filter.lfs.clean=cat -c filter.lfs.required=false add index.html .gitmodules .gitattributes big.bin
git -C "$WORK/hostile" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false commit -q -m "Submodules and LFS"
# A hook and a setting in the repository itself, which git would run for its owner.
printf '#!/bin/sh\ntouch %s/pwned\n' "$WORK" | tee "$WORK/hostile/.git/hooks/post-checkout" "$WORK/hostile/.git/hooks/reference-transaction" >/dev/null; chmod +x "$WORK/hostile/.git/hooks/"*
git -C "$WORK/hostile" config core.fsmonitor "touch $WORK/pwned"
D=$(deploy "$H"); goes_live "$D"
check "a repository with submodules and LFS files goes live without them" has fine <<<"$(via hostile /)"
check "and the log says that they are missing" [ "$(log_of "$D" | grep -c -i 'submodule\|LFS')" -ge 2 ]
git -C "$WORK/hostile" config --unset core.fsmonitor
rm "$WORK/hostile/.git/hooks/"*
save() { git -C "$WORK/hostile" add "$1"; git -C "$WORK/hostile" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false commit -q -m "$1"; }
if [ "$MODE" = system ]; then
  ln -s /etc/shadow "$WORK/hostile/notes.txt"; ln -s "$DATA/rhinoserve.db" "$WORK/hostile/db.txt"; save notes.txt; save db.txt
  D=$(deploy "$H"); goes_live "$D"
  check "links to the server's files lead nowhere for the app" [ "$( (via hostile /notes.txt; via hostile /db.txt) | grep -c -a 'root:\|SQLite')" = 0 ]
fi
# The server itself reads this file, as root.
echo 'start = "open sesame' >"$WORK/outside.toml"; chmod 600 "$WORK/outside.toml"
ln -s "$WORK/outside.toml" "$WORK/hostile/rhinoserve.toml"; save rhinoserve.toml
D=$(deploy "$H"); says "a link in place of a file that the server reads is refused" "$D" "rhinoserve.toml"
check "and nothing of what it leads to is shown" [ "$( (error_of "$D"; log_of "$D") | grep -c sesame)" = 0 ]
check "what was live still is" has fine <<<"$(via hostile /)"
check "nothing in them was run" [ ! -e "$WORK/pwned" ]

echo "an upload, sent by the GitHub Actions example"
U=$(create uploads "")
check "a project without a repository takes no deploys from one" [ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$BASE/api/v1/projects/$U/deploy")" = 400 ]
TOKEN=$(make_token "$U"); OTHER=$(make_token "$P")
[ -n "$TOKEN" ] && [ -n "$OTHER" ] || fail "no tokens"
api "/projects/$U" >"$WORK/page.html"
mkdir "$WORK/action" && git -C "$WORK/action" init -q -b main
echo 'It'"'"'s "$(touch pwned)" `id` ${{ x }}' >"$WORK/message"
git -C "$WORK/action" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false commit -q --allow-empty -F "$WORK/message"
SHA=$(git -C "$WORK/action" rev-parse HEAD)
cat >"$WORK/step.py" <<'PY'
# The last step of an example on the page, as GitHub would run it: its environment and its script.
import html, re, sys
text = html.unescape(re.search(r'id="example-%s"[^>]*>(.*?)</pre>' % sys.argv[2], open(sys.argv[1]).read(), re.S)[1])
env, script = text.split("- name: Upload")[1].split("        run: |\n")
want = dict(re.findall(r'^          (SERVER|PROJECT): "?([^"\n]*)"?$', env, re.M))
for name, value in want.items(): print(f"export {name}='{value}'")
print("\n".join(line[10:] for line in script.splitlines()))
PY
for example in rust node; do
  python3 "$WORK/step.py" "$WORK/page.html" "$example" >"$WORK/step-$example.sh"
  check "the example for $example has the dashboard's own address" has "export SERVER='http://dash.localhost:$PPORT'" <"$WORK/step-$example.sh"
  mkdir "$WORK/$example-app"
done
cat >"$WORK/rust-app/my-api" <<'PY'
#!/usr/bin/env python3
import os, http.server
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), http.server.SimpleHTTPRequestHandler).serve_forever()
PY
chmod +x "$WORK/rust-app/my-api"; echo "one program" >"$WORK/rust-app/which"
run_step() { # example token
  tar -czf "$WORK/action/app.tar.gz" -C "$WORK/$1-app" .
  (cd "$WORK/action" && TOKEN="$2" bash --noprofile --norc -eo pipefail "$WORK/step-$1.sh")
}
if run_step rust "$TOKEN" >"$WORK/step.out" 2>&1; then pass "its script uploads a single program and waits until it is live"; else say_failed "the script of the example: $(cat "$WORK/step.out")"; fi
check "the program runs" [ "$(via uploads /which)" = "one program" ]
LIVE=$(api "/api/v1/projects/$U" | json "d['deploys'][0]['id']")
check "its commit is in the list" [ "$(api "/api/v1/deploys/$LIVE" | json "d['commit_sha']")" = "$SHA" ]
check "and its message, letter by letter" [ "$(api "/api/v1/deploys/$LIVE" | json "d['commit_message']")" = "$(cat "$WORK/message")" ]
check "nothing in the message was run" [ ! -e "$WORK/action/pwned" ]
if run_step rust "$OTHER" >"$WORK/step.out" 2>&1; then say_failed "the script says nothing about a wrong token"; else pass "with the token of another project it fails: $(head -c 90 "$WORK/step.out" | tr '\n' ' ')"; fi
if command -v node >/dev/null; then
  echo '{"scripts":{"start":"node app.js"}}' >"$WORK/node-app/package.json"
  echo 'require("http").createServer((q,r)=>r.end("a node app")).listen(process.env.PORT,"127.0.0.1")' >"$WORK/node-app/app.js"
  run_step node "$TOKEN" >"$WORK/step.out" 2>&1 || say_failed "the Node.js example: $(cat "$WORK/step.out")"
  check "the example for Node.js goes live without an install or a build" [ "$(via uploads /)" = "a node app" ]
fi
if [ "$MODE" = system ]; then
  check "an app that was uploaded belongs to its own user" [ "$(stat -c %U "$DATA/projects/$U/releases/$LIVE/my-api")" = "sv-$U" ]
fi
curl -s -b "$JAR" -o /dev/null -X POST "$BASE/projects/$U/rollback/$LIVE"
check "an earlier upload can be rolled back to" soon eval '[ "$(via uploads /which)" = "one program" ]'

echo "slow uploads, and uploads that are refused"
send() { # token file curl-options... -> the HTTP status; the answer is in $WORK/answer
  curl -s -o "$WORK/answer" -w '%{http_code}' -H "Authorization: Bearer $1" -X POST -T "$2" "${@:3}" "$BASE/api/v1/projects/$U/upload"
}
head -c 3000000 /dev/urandom >"$WORK/rust-app/noise"; tar -czf "$WORK/large.tar.gz" -C "$WORK/rust-app" .; rm "$WORK/rust-app/noise"
# Forms have to arrive within 30 seconds; an upload only has to go on.
CODE=$(send "$TOKEN" "$WORK/large.tar.gz" --limit-rate 80k -w '%{http_code} %{time_total}')
check "one that takes longer than 30 seconds arrives: $CODE" eval '[ "${CODE% *}" = 202 ] && [ "$(cut -d. -f1 <<<"${CODE#* }")" -gt 31 ]'
went_live "$(json "d['deploy_id']" <"$WORK/answer")" || say_failed "and goes live"
GOOD="$WORK/action/app.tar.gz"
CODE=$(curl -s -o "$WORK/answer" -w '%{http_code}' -H 'Host: dash.localhost' -H "Authorization: Bearer $TOKEN" -X POST -T "$GOOD" "http://127.0.0.1:$PPORT/api/v1/projects/$U/upload")
check "one through the proxy, at the dashboard's own name" [ "$CODE" = 202 ]
went_live "$(json "d['deploy_id']" <"$WORK/answer")" || say_failed "and goes live"
BEFORE=$(count_deploys "$U")
check "with a token for another project" [ "$(send "$OTHER" "$GOOD")" = 403 ]
check "with no valid token" [ "$(send rhs_nonsense "$GOOD")" = 401 ]
check "with another SHA-256" [ "$(send "$TOKEN" "$GOOD" -H "X-SHA256: $(printf '%064d' 0)")" = 400 ]
has 'damaged on the way' <"$WORK/answer" || say_failed "the answer does not say why: $(cat "$WORK/answer")"
echo hello >"$WORK/hello.txt"; check "a file that is no archive" [ "$(send "$TOKEN" "$WORK/hello.txt")" = 400 ]
cat >"$WORK/cut.py" <<'PY'
# Send a part of a file and go away.
import socket, sys, time
port, project, token, path, share = sys.argv[1:]
body = open(path, "rb").read()
s = socket.create_connection(("127.0.0.1", int(port)))
s.sendall(f"POST /api/v1/projects/{project}/upload HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {len(body)}\r\n\r\n".encode())
try: s.sendall(body[:int(len(body) * float(share))])
except ConnectionError: pass # the server was killed meanwhile
time.sleep(1)
PY
part_there() { ls "$DATA"/uploads/*.part >/dev/null 2>&1; }
python3 "$WORK/cut.py" "$PORT" "$U" "$TOKEN" "$WORK/large.tar.gz" 0.5 & CUT=$!
check "(precondition) half of an upload is on the disk" soon part_there
wait "$CUT"
check "one that is cut off halfway leaves no file" soon nothing_left
check "none of these made a deploy" [ "$(count_deploys "$U")" = "$BEFORE" ]
python3 "$WORK/cut.py" "$PORT" "$U" "$TOKEN" "$WORK/large.tar.gz" 0.5 & CUT=$!
soon part_there || say_failed "(precondition) half of an upload"
stop_server KILL; wait "$CUT" || true
check "(precondition) a server that is killed meanwhile leaves the part" part_there
start_server "$DATA"
check "and its next start deletes it" soon nothing_left

echo "archives that are refused"
cat >"$WORK/bad.py" <<'PY'
# Archives made to attack whoever unpacks them, one file each.
import gzip, io, os, sys, tarfile
out, big = sys.argv[1], int(sys.argv[2])
def make(name, *members, level=6):
    with tarfile.open(f"{out}/{name}.tar.gz", "w:gz", compresslevel=level, format=tarfile.PAX_FORMAT) as t:
        for m in [("index.html", b"hi"), *members]:
            info = tarfile.TarInfo(m[0])
            if isinstance(m[1], bytes):
                info.size = len(m[1]); t.addfile(info, io.BytesIO(m[1]))
            else:
                for k, v in m[1].items(): setattr(info, k, v)
                t.addfile(info, io.BytesIO(b"x" * info.size))
link, hard = tarfile.SYMTYPE, tarfile.LNKTYPE
make("absolute", ("/tmp/rhinoserve-pwned", b"x"))
make("parent", ("a/../../rhinoserve-pwned", b"x"))
make("link-absolute", ("l", dict(type=link, linkname="/etc/passwd")))
make("link-parent", ("d/l", dict(type=link, linkname="../../x")))
make("through-link", ("d", dict(type=link, linkname="sub")), ("d/x", b"x"))
make("hard-outside", ("h", dict(type=hard, linkname="/etc/passwd")))
make("hard-unknown", ("h", dict(type=hard, linkname="../job.json")))
make("char-device", ("n", dict(type=tarfile.CHRTYPE, devmajor=1, devminor=3)))
make("block-device", ("n", dict(type=tarfile.BLKTYPE, devmajor=8, devminor=0)))
make("pipe", ("p", dict(type=tarfile.FIFOTYPE)))
make("setuid", ("s", dict(mode=0o4755, size=1)))
make("setgid", ("s", dict(mode=0o2755, size=1)))
make("twice", ("f", b"1"), ("f", b"2"))
whole = open(f"{out}/through-link.tar.gz", "rb").read()
make("noise", ("noise", os.urandom(200000)))
whole = open(f"{out}/noise.tar.gz", "rb").read()
open(f"{out}/cut.tar.gz", "wb").write(whole[:len(whole) // 2])
open(f"{out}/flipped.tar.gz", "wb").write(whole[:-6] + b"\0\0" + whole[-4:])
open(f"{out}/no-tar.tar.gz", "wb").write(gzip.compress(os.urandom(5000)))
os.remove(f"{out}/noise.tar.gz")
if big:
    # 2.1 GB of zeros in a few MB, and one file more than is allowed.
    class Zeros(io.RawIOBase):
        def read(self, n=-1): return bytes(n)
    with tarfile.open(f"{out}/bomb.tar.gz", "w:gz", compresslevel=1) as t:
        for n in range(3):
            info = tarfile.TarInfo(f"zeros{n}"); info.size = 750 << 20; t.addfile(info, Zeros())
    with tarfile.open(f"{out}/many.tar.gz", "w:gz", compresslevel=1) as t:
        for n in range(200_001): t.addfile(tarfile.TarInfo(f"f{n}"))
PY
mkdir "$WORK/bad"; python3 "$WORK/bad.py" "$WORK/bad" 1
STILL=$(via uploads /which)
refused() { # archive text
  [ "$(send "$TOKEN" "$WORK/bad/$1.tar.gz")" = 202 ] || { say_failed "$1: $(cat "$WORK/answer")"; return; }
  D=$(json "d['deploy_id']" <"$WORK/answer")
  says "$1" "$D" "$2"
  [ ! -e "$DATA/projects/$U/releases/$D" ] || say_failed "$1 left files behind"
}
refused absolute "absolute path"
refused parent ".."
refused link-absolute "points outside"
refused link-parent "points outside"
refused through-link "not a folder"
refused hard-outside "not in the archive"
refused hard-unknown "not in the archive"
refused char-device "device"
refused block-device "device"
refused pipe "pipe"
refused setuid "setuid"
refused setgid "setuid"
refused twice "twice"
refused cut "damaged"
refused flipped "damaged"
refused no-tar "not a tar file"
refused bomb "MB unpacked, which is the limit"
refused many "files and folders, which is the limit"
check "nothing was written outside" [ -z "$(find /tmp/rhinoserve-pwned "$DATA" -name rhinoserve-pwned 2>/dev/null)" ]
check "nothing of them is left" nothing_left
check "what was live still is" [ "$(via uploads /which)" = "$STILL" ]

if [ "$MODE" = system ]; then
  echo "an archive that needs more memory than there is"
  cat >"$WORK/name.py" <<'PY'
# A file whose name is 1 GB long. Whoever unpacks it has to hold the name in memory.
import io, sys, tarfile
class Name(io.RawIOBase):
    def read(self, n=-1): return b"a" * n
with tarfile.open(sys.argv[1], "w:gz", compresslevel=1, format=tarfile.GNU_FORMAT) as t:
    name = tarfile.TarInfo("././@LongLink"); name.type, name.size = tarfile.GNUTYPE_LONGNAME, 1 << 30
    t.addfile(name, Name()); t.addfile(tarfile.TarInfo("x"))
PY
  python3 "$WORK/name.py" "$WORK/bad/memory.tar.gz"
  (while sleep 0.1; do curl -sf -m 2 -o /dev/null "$BASE/healthz" || echo away >>"$WORK/away"; done) & WATCH_PID=$!
  refused memory "ran out of memory"
  kill "$WATCH_PID"; WATCH_PID=""
  check "the server answers all the while" [ ! -e "$WORK/away" ]
  check "nothing of it is left" nothing_left

  echo "a large upload, and a full disk"
  head -c 300000000 /dev/urandom >"$WORK/rust-app/noise"; tar -cf - -C "$WORK/rust-app" . | gzip -1 >"$WORK/large.tar.gz"; rm "$WORK/rust-app/noise"
  echo 5 >"/proc/$SERVER_PID/clear_refs"; peak() { awk '/^VmHWM/{print int($2/1024)}' "/proc/$SERVER_PID/status"; }
  M0=$(peak); send "$TOKEN" "$WORK/large.tar.gz" >/dev/null; D=$(json "d['deploy_id']" <"$WORK/answer"); goes_live "$D"; M1=$(peak)
  check "300 MB goes live while the server's memory goes from $M0 to at most $M1 MB" [ "$M1" -lt $((M0 + 60)) ]
  stop_server TERM
  truncate -s 200M "$WORK/small.img" && mkfs.ext4 -q "$WORK/small.img" && mkdir -p "$FULL" && mount -o loop "$WORK/small.img" "$FULL"
  sign_up "$FULL"; U=$(create uploads ""); TOKEN=$(make_token "$U")
  check "an upload to a full disk is refused before it is read" [ "$(send "$TOKEN" "$GOOD")" = 507 ]
  has "disk" <"$WORK/answer" || say_failed "it does not say why: $(cat "$WORK/answer")"
fi
stop_server TERM

echo
[ "$FAILED" = 0 ] || { echo "$FAILED source checks failed"; show_state; exit 1; }
echo "all source checks passed"
