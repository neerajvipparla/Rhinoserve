#!/usr/bin/env bash
# End-to-end test of how projects are built and run, on real systemd: what a build may leave behind,
# memory limits, the queue, cancelling, restarts and secrets.
#
# Needs root, systemd, git, curl and python3, and RHINOSERVE_MODE=system with a built RHINOSERVE_BIN. Only for
# a machine made for testing: it stops every rhinoserve-* unit and removes every sv-* user it finds.
set -euo pipefail

[ "${RHINOSERVE_MODE:-}" = system ] || { echo "skipped: needs RHINOSERVE_MODE=system"; exit 0; }
[ "$(id -u)" = 0 ] || { echo "run this as root"; exit 1; }
[ ! -e /etc/systemd/system/rhinoserve.service ] || { echo "refusing to run: Rhino Serve is installed on this machine"; exit 1; }

BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN to the rhinoserve binary}"
WORK=$(mktemp -d)
# Not under /tmp: units get a private one and would not see it.
DATA=/srv/rhinoserve-e2e-engine
FULL=/srv/rhinoserve-e2e-full
VICTIM=/srv/rhinoserve-e2e-victim
PORT="${PORT:-18380}"
PPORT="${PPORT:-19380}"
DPORT="${DPORT:-18880}" # the stand-in for api.doppler.com
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
SERVER_PID="" DOP_PID="" ATTACK_PID="" LOOP_PID=""
BUILD_TIMEOUT=600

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
  for l in $(ls -t "$DATA"/projects/*/logs/*.log 2>/dev/null | head -3); do echo "--- $l ---"; tail -c 3000 "$l"; done
  echo "--- units ---"; systemctl list-units --all --no-pager 'rhinoserve-*' || true
  journalctl -n 40 --no-pager -u 'rhinoserve-*' 2>/dev/null || true
}
check() { # description command... A failure is counted, and the rest still runs.
  local what="$1"; shift
  if "$@"; then pass "$what"; else say_failed "$what"; fi
}
clean_machine() {
  systemctl stop 'rhinoserve-*.service' 2>/dev/null || true
  systemctl reset-failed 'rhinoserve-*.service' 2>/dev/null || true
  for user in $(cut -d: -f1 /etc/passwd | grep -E '^sv-[0-9]+$' || true); do
    pkill -KILL -u "$user" 2>/dev/null || true
    sleep 0.1
    userdel "$user" 2>/dev/null || true
  done
  umount "$FULL" 2>/dev/null || true
  rm -rf "$DATA" "$FULL" "$VICTIM" /srv/rhinoserve-e2e-attack.py
}
cleanup() {
  for pid in $SERVER_PID $DOP_PID $ATTACK_PID $LOOP_PID; do kill "$pid" 2>/dev/null || true; done
  clean_machine
  rm -rf "$WORK"
}
trap cleanup EXIT

has()  { grep -c -F -- "$1" >/dev/null; } # reads all of its input; `grep -q` would break the pipe
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api()  { curl -sS -b "$JAR" "$BASE$1"; }
post() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$@"; }
via()  { curl -s -m 10 -H "Host: $1.localhost" "http://127.0.0.1:$PPORT$2"; }

start_server() { # data-dir
  RHINOSERVE_DOPPLER_API="http://127.0.0.1:$DPORT" RHINOSERVE_BUILD_MEMORY_MB=256 RHINOSERVE_BUILD_TIMEOUT_SECS="$BUILD_TIMEOUT" \
    "$BIN" --data-dir "$1" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --poll-interval 0 --no-repos-dir \
    >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 100); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "the server did not start"
}
stop_server() { # signal
  kill "-$1" "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""
}
sign_up() { # data-dir
  printf 'password123' | "$BIN" --data-dir "$1" init --username admin --password-stdin >/dev/null
  start_server "$1"
  curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
}
commit() { git -C "$WORK/$1" add -A && git -C "$WORK/$1" -c user.name=t -c user.email=t@t commit -q --allow-empty -m x; }
build_with() { # name, build script on stdin
  cat >"$WORK/$1/build.sh"; commit "$1"
}
create() { # name -> project id. A small web app with a build script that does nothing yet.
  mkdir "$WORK/$1" && git -C "$WORK/$1" init -q -b main
  cp "$WORK/server.py" "$WORK/$1/"
  # The second command only works if the shell, not systemd, gets to replace its variables.
  cat >"$WORK/$1/rhinoserve.toml" <<'TOML'
[app]
start = "python3 server.py"
[build]
commands = ["sh -e build.sh", 'X=shell; [ "${X}" = shell ] && [ "$$" -gt 1 ]']
TOML
  build_with "$1" </dev/null
  post -d "name=$1&repo_url=$WORK/$1&branch=main" "$BASE/projects" >/dev/null
  local id; id=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='$1'][0]")
  post -d "domains=$1.localhost" "$BASE/projects/$id/domains" >/dev/null
  echo "$id"
}
deploy() { curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$1/deploy" | json "d['deploy_id']"; }
status_of() { api "/api/v1/deploys/$1" | json "d['status']"; }
error_of() { api "/api/v1/deploys/$1" | json "d['error']"; }
build_log() { cat "$DATA/projects/$1/logs/build-$2.log" 2>/dev/null || true; }
wait_status() { # deploy status...
  local s="" d="$1"; shift
  for _ in $(seq 1 480); do
    s=$(status_of "$d")
    for want in "$@"; do [ "$s" = "$want" ] && return; done
    sleep 0.25
  done
  fail "deploy $d is $s, expected $*: $(error_of "$d")"
}
says() { # description deploy text: the deploy's error contains it
  local error; error=$(error_of "$2")
  if has "$3" <<<"$error"; then pass "$1"; else say_failed "$1. It says: $error"; fi
}
goes_live() { wait_status "$1" live failed; [ "$(status_of "$1")" = live ] || fail "deploy $1: $(error_of "$1")"; }
soon() { # command: true within 20 seconds
  for _ in $(seq 1 100); do "$@" && return; sleep 0.2; done
  return 1
}
no_sleepers() { ! pgrep -u "sv-$1" -x sleep >/dev/null; }
sleepers() { pgrep -u "sv-$1" -x sleep >/dev/null; }
unit_gone() { [ -z "$(systemctl list-units --all --plain --no-legend "rhinoserve-build-$1.service")" ]; }
no_build_env() { ! ls "$DATA"/env/build-* >/dev/null 2>&1; }
no_release() { [ ! -e "$DATA/projects/$1/releases/$2" ]; }
set_memory() { [ "$(post --data-urlencode "memory=$2" -d 'branch=main&env=' "$BASE/projects/$1/settings")" = 303 ] || fail "saving the memory limit"; }

# Starts two processes that try to outlive the build: in sessions of their own, deaf to polite signals.
LEAVE_BEHIND='
setsid sh -c "trap \"\" TERM HUP INT; exec sleep 9999" </dev/null >/dev/null 2>&1 &
python3 -c "
import os, signal
if os.fork() == 0:
    os.setsid()
    if os.fork() == 0:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.execvp(\"sleep\", [\"sleep\", \"9999\"])
    os._exit(0)
"
sleep 0.5'

cat >"$WORK/server.py" <<'PY'
import http.server, json, os

def eat():
    hog = []
    while True:
        hog.append(b'x' * (8 << 20))

class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        if self.path == '/eat':
            eat()
        body = 'ok\n'
        if self.path == '/env':
            body = json.dumps(dict(os.environ))
        elif self.path == '/build-env':
            body = open('build-env.json').read()
        self.send_response(200); self.end_headers(); self.wfile.write(body.encode())

if os.path.exists('eat-at-start'):
    eat()
http.server.ThreadingHTTPServer(('127.0.0.1', int(os.environ['PORT'])), H).serve_forever()
PY

clean_machine
sign_up "$DATA"

echo "nothing a build starts outlives it"
A=$(create app-a)
{ echo "$LEAVE_BEHIND"
  cat <<'SH'
pgrep -u "$(id -u)" -x sleep >/dev/null || { echo "the leftovers did not start"; exit 1; }
# Things build tools do that the sandbox of an app would not allow.
grep -q MemTotal /proc/meminfo
python3 -c 'import socket; socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0).close()'
touch "$TMPDIR/scratch"
[ "$TMPDIR" = "$HOME/tmp" ]
# And what it must not.
[ "$(id -u)" != 0 ]
if touch "$HOME/../nope" 2>/dev/null; then echo "wrote outside the release and the home"; exit 1; fi
SH
} | build_with app-a
D=$(deploy "$A"); goes_live "$D"
check "processes that left the build's session and ignore SIGTERM are gone" no_sleepers "$A"
check "the build's unit is gone" unit_gone "$D"
check "and so is the file with its variables" no_build_env
check "the app itself runs" has ok <<<"$(via app-a /)"
build_with app-a <<<"$LEAVE_BEHIND
exit 3"
D2=$(deploy "$A"); wait_status "$D2" failed
check "a failing build leaves none either" no_sleepers "$A"
says "it says how it ended" "$D2" 'exited with code 3'
check "its files are deleted" soon no_release "$A" "$D2"
check "and the live release still answers" has ok <<<"$(via app-a /)"

echo "a release cannot be used to take other files over"
mkdir "$VICTIM" && echo secret >"$VICTIM/secret" && chmod 600 "$VICTIM/secret"
mkdir -p "$WORK/app-a/many" "$WORK/app-a/sub" && echo mine >"$WORK/app-a/sub/secret"
(cd "$WORK/app-a/many" && seq 1 5000 | xargs touch)
ln -s "$VICTIM/secret" "$WORK/app-a/planted-file" && ln -s "$VICTIM" "$WORK/app-a/planted-dir"
build_with app-a <<<'true'
# What a process left over from an earlier build would do: wait for the next release to appear and,
# the moment it can, put a link to somebody else's directory where one of its own was.
cat >/srv/rhinoserve-e2e-attack.py <<'PY'
import os, sys, time
sub, victim = sys.argv[1:]
end = time.time() + 120
while time.time() < end:
    try:
        os.rename(sub, sub + '.old')
        os.symlink(victim, sub)
        break
    except OSError:
        pass
PY
NEXT=$((D2 + 1))
setpriv --reuid "$(id -u "sv-$A")" --regid "$(id -g "sv-$A")" --clear-groups \
  python3 /srv/rhinoserve-e2e-attack.py "$DATA/projects/$A/releases/$NEXT/sub" "$VICTIM" &
ATTACK_PID=$!
D=$(deploy "$A"); [ "$D" = "$NEXT" ] || fail "expected deploy $NEXT, got $D"
goes_live "$D"
check "(precondition) the attacker did swap the directory for a link" soon test -L "$DATA/projects/$A/releases/$D/sub"
ATTACK_PID=""; rm -f /srv/rhinoserve-e2e-attack.py
check "files outside the release kept their owner and mode" [ "$(stat -c '%U %a' "$VICTIM/secret") $(stat -c %U "$VICTIM")" = "root 600 root" ]
check "the release itself belongs to the project" [ "$(stat -c %U "$DATA/projects/$A/releases/$D" "$DATA/projects/$A/releases/$D/many/1" | sort -u)" = "sv-$A" ]

echo "memory"
check "a new project's app is limited to 512 MB" [ "$(systemctl show -p MemoryMax --value "rhinoserve-$D")" = $((512 * 1024 * 1024)) ]
B=$(create app-b)
build_with app-b <<<"python3 -c 'hog = [b\"x\" * (8 << 20) for _ in range(400)]'"
: >"$WORK/codes"
( while :; do curl -s -m 2 -o /dev/null -w '%{http_code}\n' -H 'Host: app-a.localhost' "http://127.0.0.1:$PPORT/" >>"$WORK/codes" || true; sleep 0.1; done ) &
LOOP_PID=$!
D=$(deploy "$B"); wait_status "$D" failed
kill "$LOOP_PID"; LOOP_PID=""
says "a build over its limit fails and says so" "$D" 'ran out of memory: a build on this server may use 256 MB'
says "and what to do about it" "$D" '--build-memory-mb'
check "meanwhile another app kept answering ($(wc -l <"$WORK/codes") requests)" [ "$(sort -u "$WORK/codes")" = 200 ]
build_with app-b </dev/null
touch "$WORK/app-b/eat-at-start"; commit app-b
set_memory "$B" 64
D=$(deploy "$B"); wait_status "$D" failed
says "an app that runs out while starting says so, with its limit" "$D" 'the app ran out of memory. Its limit is 64 MB'
says "a first deploy does not claim an older release is live" "$D" 'no live release yet'
rm "$WORK/app-b/eat-at-start"; commit app-b
D=$(deploy "$B"); goes_live "$D"
check "the limit from the settings is in force" [ "$(systemctl show -p MemoryMax --value "rhinoserve-$D")" = $((64 * 1024 * 1024)) ]
via app-b /eat >/dev/null || true
explained() { has '[rhinoserve] the app ran out of memory and was stopped. Its limit is 64 MB' <"$DATA/projects/$B/logs/app-$D.log"; }
answers() { via app-b / | has ok; }
check "a live app that runs out has it explained in its log" soon explained
check "and comes back by itself" soon answers

if command -v node >/dev/null; then
  N=$(create node-app)
  echo '{"name":"n","version":"1.0.0"}' >"$WORK/node-app/package.json"
  echo 'const hog = []; for (;;) hog.push(new Array(1e5).fill(hog.length + 0.5));' >"$WORK/node-app/hog.js"
  sed -i 's/^commands.*/install = "true"\ncommands = ["node hog.js"]/' "$WORK/node-app/rhinoserve.toml"; commit node-app
  D=$(deploy "$N"); wait_status "$D" failed
  says "a Node.js build is given a heap that fits its limit, and told when that is full" "$D" 'Node.js may use 192 MB of the 256 MB'
else
  echo "  skipped the Node.js check: node is not installed"
fi

echo "cancel, queue and restart"
build_with app-b <<<"$LEAVE_BEHIND
sleep 9999"
SLOW=$(deploy "$B"); wait_status "$SLOW" building; soon sleepers "$B" || fail "the slow build did not start"
QUEUED=$(deploy "$A")
waits() { build_log "$A" "$QUEUED" | has "only one build runs at a time, and app-b (deploy $SLOW) is building"; }
check "a second project's deploy waits and says for what" soon waits
check "and stays queued" [ "$(status_of "$QUEUED")" = queued ]
post "$BASE/projects/$B/deploys/$SLOW/cancel" >/dev/null
check "a cancelled deploy is marked as such" [ "$(status_of "$SLOW")" = cancelled ]
check "everything it started is gone" no_sleepers "$B"
check "its unit is gone" unit_gone "$SLOW"
check "its files are deleted" soon no_release "$B" "$SLOW"
check "the live release was not disturbed" answers
goes_live "$QUEUED"; pass "the waiting deploy gets its turn"
check "no variables of a build are left on disk" no_build_env

for signal in KILL TERM; do
  SLOW=$(deploy "$B"); wait_status "$SLOW" building; soon sleepers "$B" || fail "the slow build did not start"
  QUEUED=$(deploy "$A"); soon waits || fail "the second deploy does not wait"
  stop_server "$signal"
  if [ "$signal" = KILL ]; then check "(precondition) the build survives a crash of rhinoserve" sleepers "$B"
  else check "stopping rhinoserve ends the build" no_sleepers "$B"; fi
  start_server "$DATA"
  check "SIG$signal: the interrupted build is over" no_sleepers "$B"
  says "SIG$signal: its deploy failed and says why" "$SLOW" 'Rhino Serve was restarted while this deploy was building'
  check "SIG$signal: its files are deleted" soon no_release "$B" "$SLOW"
  goes_live "$QUEUED"; pass "SIG$signal: the waiting deploy ran after the restart"
done
check "apps kept running through it" answers

echo "time and log limits"
stop_server TERM; BUILD_TIMEOUT=5; start_server "$DATA"
D=$(deploy "$B"); wait_status "$D" failed
says "a build that takes too long is stopped and says so" "$D" 'took longer than 5 seconds'
check "with everything it started" no_sleepers "$B"
stop_server TERM; BUILD_TIMEOUT=600; start_server "$DATA"
build_with app-b <<<'echo THE-START; yes "a line of output" | head -c 40000000; echo THE-END'
D=$(deploy "$B"); goes_live "$D"
L="$DATA/projects/$B/logs/build-$D.log"
check "a very long build log is cut to size ($(stat -c %s "$L") bytes)" [ "$(stat -c %s "$L")" -le $((10 * 1024 * 1024)) ]
for line in THE-START 'the middle of this log was cut' THE-END 'new release is live'; do check "it still has: $line" has "$line" <"$L"; done

echo "secrets arrive as they are"
python3 - "$WORK/secrets.json" <<'PY'
import json, sys
json.dump({
    'PRIVATE_KEY': '-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC+/8=\nq83vEjRWeJA=\n-----END PRIVATE KEY-----\n',
    'QUOTES': '''say "hi" and 'bye' "''',
    'BACKSLASHES': 'C:\\new\\table \\\\ \\$x \\" \\` ends in one\\',
    'BACKSLASH_BEFORE_BREAK': 'one\\\ntwo',
    'DOLLARS': '$HOME ${HOME} $$ $(id) `id`',
    'HASHES': '# not a comment ; # either',
    'SPACES': '  padded\t \r\n lines  ',
    'JSON': json.dumps({'key': 'a\nb', 'path': 'c:\\d'}),
    'INJECTED': 'x"\nLD_PRELOAD="/tmp/evil.so',
    'UNICODE': 'pässwörd ✓',
}, open(sys.argv[1], 'w'))
PY
cat >"$WORK/doppler.py" <<'PY'
import http.server, sys
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        body = open(sys.argv[2], 'rb').read()
        self.send_response(200); self.send_header('Content-Length', str(len(body))); self.end_headers(); self.wfile.write(body)
http.server.ThreadingHTTPServer(('127.0.0.1', int(sys.argv[1])), H).serve_forever()
PY
python3 "$WORK/doppler.py" "$DPORT" "$WORK/secrets.json" & DOP_PID=$!
sleep 0.5
S=$(create secrets)
build_with secrets <<<"python3 -c 'import json, os; json.dump(dict(os.environ), open(\"build-env.json\", \"w\"))'"
[ "$(post -d 'action=save&token=dp.st.prd.E2ETOKEN1234567890' "$BASE/projects/$S/doppler")" = 200 ] || fail "connecting the stand-in Doppler"
D=$(deploy "$S"); goes_live "$D"
intact() {
  via secrets "$1" | python3 -c '
import json, sys
got, want = json.load(sys.stdin), json.load(open(sys.argv[1]))
bad = [k for k in want if got.get(k) != want[k]]
for k in bad: print("   ", k, "is", repr(got.get(k)), "not", repr(want[k]))
sys.exit(bool(bad) or "LD_PRELOAD" in got)' "$WORK/secrets.json"
}
check "the app gets a multi-line key, quotes, backslashes, \$ and # unchanged" intact /env
check "and so does the build" intact /build-env
check "only root can read the file they are in" [ "$(stat -c '%U %a' "$DATA/env/$D.env" "$DATA/env" | tr '\n' ' ')" = "root 600 root 700 " ]

echo "a user that cannot be removed is reported"
setpriv --reuid "$(id -u "sv-$S")" --regid "$(id -g "sv-$S")" --clear-groups sleep 300 & HOLD=$!
sleep 0.3
post "$BASE/projects/$S/delete" >/dev/null
kill "$HOLD" 2>/dev/null || true
check "the audit log says the project's user is still there" has "deleted, but not completely: removing the system user sv-$S" <<<"$(api '/api/v1/audit?limit=20')"
post "$BASE/projects/$B/delete" >/dev/null
gone() { ! id "$1" >/dev/null 2>&1; }
check "normally it is removed" gone "sv-$B"

echo "a full disk"
stop_server TERM
truncate -s 200M "$WORK/small.img" && mkfs.ext4 -q "$WORK/small.img" && mkdir "$FULL" && mount -o loop "$WORK/small.img" "$FULL"
sign_up "$FULL"
mv "$WORK/app-a" "$WORK/old-app-a"
C=$(create app-a)
D=$(deploy "$C"); wait_status "$D" failed
says "a deploy is refused before it starts, and says why" "$D" 'the disk is almost full'
check "nothing was fetched for it" [ ! -e "$FULL/projects/$C/repo.git" ]
stop_server TERM

echo
[ "$FAILED" = 0 ] || { echo "$FAILED engine checks failed"; show_state; exit 1; }
echo "all engine checks passed"
