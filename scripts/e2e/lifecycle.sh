#!/usr/bin/env bash
# End-to-end test of what a project has besides its app, on real systemd: kept folders, the command
# before a deploy, workers, scheduled jobs, and the memory limit they all share.
#
# Needs root, systemd, git, curl and python3, and RHINOSERVE_MODE=system with a built RHINOSERVE_BIN. Only for
# a machine made for testing: it stops every rhinoserve-* unit and removes every sv-* user it finds.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

[ "${RHINOSERVE_MODE:-}" = system ] || { echo "skipped: needs RHINOSERVE_MODE=system"; exit 0; }
[ "$(id -u)" = 0 ] || { echo "run this as root"; exit 1; }
[ ! -e /etc/systemd/system/rhinoserve.service ] || { echo "refusing to run: Rhino Serve is installed on this machine"; exit 1; }

BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN to the rhinoserve binary}"
WORK=$(mktemp -d)
# Not under /tmp: units get a private one and would not see it.
DATA=/srv/rhinoserve-e2e-lifecycle
VICTIM=/srv/rhinoserve-e2e-lifecycle-victim
PORT="${PORT:-18480}"
PPORT="${PPORT:-19480}"
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
SERVER_PID=""

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
FAILED=0
say_failed() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; FAILED=$((FAILED + 1)); }
show_state() {
  echo "--- server log ---"; tail -40 "$WORK/server.log" 2>/dev/null || true
  for l in $(ls -t "$DATA"/projects/*/logs/*.log 2>/dev/null | head -6); do echo "--- $l ---"; tail -c 2000 "$l"; done
  echo "--- units ---"; systemctl list-units --all --no-pager 'rhinoserve*' || true
  journalctl -n 60 --no-pager -u 'rhinoserve-*' 2>/dev/null || true
}
fail() { say_failed "$1"; show_state; exit 1; } # the rest cannot run without this
check() { # description command... A failure is counted, and the rest still runs.
  local what="$1"; shift
  if "$@"; then pass "$what"; else say_failed "$what"; fi
}
clean_machine() {
  systemctl stop 'rhinoserve-*' 2>/dev/null || true
  systemctl reset-failed 'rhinoserve-*' 2>/dev/null || true
  for user in $(cut -d: -f1 /etc/passwd | grep -E '^sv-[0-9]+$' || true); do
    pkill -KILL -u "$user" 2>/dev/null || true
    sleep 0.1
    userdel "$user" 2>/dev/null || true
  done
  rm -rf "$DATA" "$VICTIM"
}
cleanup() {
  [ -z "$SERVER_PID" ] || kill "$SERVER_PID" 2>/dev/null || true
  clean_machine
  rm -rf "$WORK"
}
trap cleanup EXIT

has()  { grep -c -F -- "$1" >/dev/null; } # reads all of its input; `grep -q` would break the pipe
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api()  { curl -sS -b "$JAR" "$BASE$1"; }
post() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$@"; }
via()  { curl -s -m 20 -H "Host: $1.localhost" "http://127.0.0.1:$PPORT$2"; }
inside() { curl -s -m 20 -H "Host: $1.localhost" --data-binary "$2" "http://127.0.0.1:$PPORT/sh"; } # run a command as a hostile app would
sql()  { python3 - "$DATA/rhinoserve.db" "$1" <<'PY'
import sqlite3, sys
for row in sqlite3.connect(sys.argv[1], timeout=10).execute(sys.argv[2]): print(*row, sep="|")
PY
}
start_server() {
  RHINOSERVE_BEFORE_DEPLOY_TIMEOUT_SECS=5 RHINOSERVE_BUILD_MEMORY_MB=300 "$BIN" --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --poll-interval 0 --no-repos-dir >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 100); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "the server did not start"
}
stop_server() { kill "-$1" "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }
commit() { git -C "$WORK/$1" add -A && git -C "$WORK/$1" -c user.name=t -c user.email=t@t commit -q --allow-empty -m x; }
toml() { cat >"$WORK/$1/rhinoserve.toml"; commit "$1"; } # name, file on stdin
# An app that does what it is told, as one that was broken into would.
app() {
  mkdir "$WORK/$1" && git -C "$WORK/$1" init -q -b main
  cat >"$WORK/$1/server.py" <<'PY'
import http.server, os, subprocess
ballast = bytearray(int(os.environ.get("BALLAST_MB", "0")) << 20)
for i in range(0, len(ballast), 4096): ballast[i] = 1
class H(http.server.BaseHTTPRequestHandler):
    def reply(self, body):
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_GET(self): self.reply(str(os.getpid()).encode())
    def do_POST(self):
        script = self.rfile.read(int(self.headers["Content-Length"])).decode()
        self.reply(subprocess.run(["/bin/sh", "-c", script], stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout)
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
PY
}
create() {
  post -d "name=$1&repo_url=$WORK/$1&branch=main" "$BASE/projects" >/dev/null
  local id; id=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='$1'][0]")
  post -d "domains=$1.localhost" "$BASE/projects/$id/domains" >/dev/null
  echo "$id"
}
deploy() { curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$1/deploy" | json "d['deploy_id']"; }
status_of() { api "/api/v1/deploys/$1" | json "d['status']"; }
error_of() { api "/api/v1/deploys/$1" | json "d['error']"; }
build_log() { cat "$DATA/projects/$1/logs/build-$2.log" 2>/dev/null || true; }
# A deploy is over when its log says what became of the version before it.
over() { ! api "/api/v1/deploys/$1" | grep -qE '"status":"(queued|cloning|building|starting)"'; }
goes_live() {
  for _ in $(seq 1 240); do over "$1" && break; sleep 0.25; done
  [ "$(status_of "$1")" = live ] || fail "deploy $1: $(error_of "$1")"
  settled
}
fails() { for _ in $(seq 1 240); do over "$1" && break; sleep 0.25; done; [ "$(status_of "$1")" = failed ]; }
settled() { sleep 0.5; } # a job asked for next waits for the project anyway
says() { local e; e=$(error_of "$2"); if has "$3" <<<"$e"; then pass "$1"; else say_failed "$1. It says: $e"; fi; }
soon() { for _ in $(seq 1 100); do "$@" && return; sleep 0.2; done; return 1; }
units() { systemctl list-units --all --plain --no-legend --no-pager "$@" | awk '{print $1}'; }
workers() { units "rhinoserve-worker-$1-*.service"; }
main_pid() { systemctl show -p MainPID --value "$1"; }
slice_max() { systemctl show -p MemoryMax --value "rhinoserve-$1.slice"; }
runs() { sql "SELECT id, ok, skipped, detail FROM job_runs WHERE project_id=$1 AND job='$2' ORDER BY id"; }
limits() { ls /run/systemd/system.control 2>/dev/null | grep '^rhinoserve-[0-9]*\.slice\.d$' || true; } # projects with a limit set
ours() { units 'rhinoserve-[0-9]*' 'rhinoserve-build-*' 'rhinoserve-worker-*' 'rhinoserve-job-*'; } # not Caddy, which other tests use
nothing() { [ -z "$1" ] || { echo "    left: $(tr '\n' ' ' <<<"$1")"; return 1; }; }
kept() { cat "$DATA/projects/$1/keep/$2" 2>/dev/null; }

clean_machine
# Tests that ran before this one clear their projects away by force, so the limits of those are still set.
# Only here: what this test finds at its end comes from its own projects.
echo "limits from before this test: $(limits | tr '\n' ' ')"
for dir in $(limits); do rm -rf "/run/systemd/system.control/$dir"; done
systemctl daemon-reload
printf 'password123' | "$BIN" --data-dir "$DATA" init --username admin --password-stdin >/dev/null
start_server
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"

echo "== kept folders"
mkdir "$VICTIM" && echo secret >"$VICTIM/secret" && chmod 755 "$VICTIM" && chmod 644 "$VICTIM/secret" && VICTIM_IS=$(stat -c '%u:%g %a' "$VICTIM" "$VICTIM/secret")
app shop
mkdir "$WORK/shop/uploads" && echo shipped >"$WORK/shop/uploads/logo"
toml shop <<'TOML'
[app]
start = "exec python3 server.py"
[build]
commands = ["cat uploads/logo", "echo x >uploads/from-build || echo 'the build cannot write there'"]
[storage]
keep = ["uploads", "data/db"]
TOML
S=$(create shop)
D1=$(deploy "$S"); goes_live "$D1"
check "a build can read a kept folder, and not write to it" has 'the build cannot write there' <<<"$(build_log "$S" "$D1")"
check "it starts with the files of the repository" [ "$(inside shop 'cat uploads/logo; echo photo >uploads/photo; echo row >data/db/x; echo ok')" = "shipped
ok" ]
echo "shipped later" >"$WORK/shop/uploads/logo"; commit shop
D2=$(deploy "$S"); goes_live "$D2"
check "which belong to the project's user, in a place that does not" [ "$(stat -c %U "$DATA/projects/$S/keep/uploads/logo" "$DATA/projects/$S/keep/uploads" "$DATA/projects/$S/keep" | tr '\n' ' ')" = "sv-$S sv-$S root " ]
check "a file the app wrote survives a deploy" [ "$(inside shop 'cat uploads/photo data/db/x uploads/logo')" = "photo
row
shipped" ]
check "the log says that shipped files are not used any more" has 'those the repository has there are not used' <<<"$(build_log "$S" "$D2")"
inside shop 'echo second >>uploads/photo' >/dev/null
post "$BASE/projects/$S/rollback/$D1" >/dev/null
check "and a rollback" [ "$(inside shop 'pwd; cat uploads/photo')" = "$DATA/projects/$S/releases/$D1
photo
second" ]

echo "== a hostile app and its kept folders"
OUT=$(inside shop "rm uploads; ln -s $VICTIM uploads; ln -s $VICTIM data/db/out; ln -s /etc/shadow data/db/shadow
  echo x >uploads/planted; echo x >data/db/out/planted; cat data/db/shadow
  cd $DATA/projects/$S/keep && rm -rf uploads; mv data+db gone; ln -s $VICTIM uploads; ln -s $VICTIM other; echo done")
check "it cannot read what it links to" [ -z "$(has root: <<<"$OUT" && echo yes)" ]
check "it cannot put a link in the place of the real folder" [ -d "$DATA/projects/$S/keep/uploads" -a ! -L "$DATA/projects/$S/keep/uploads" -a ! -L "$DATA/projects/$S/keep/data+db" -a ! -e "$DATA/projects/$S/keep/other" ]
inside shop "echo mine | tee $DATA/projects/$S/keep/uploads/photo >$DATA/projects/$S/keep/uploads/logo" >/dev/null # it could delete those
D3=$(deploy "$S"); goes_live "$D3"
inside shop "echo x >data/db/out/planted; echo x >uploads/../$(basename "$VICTIM")/planted; chmod 777 data/db/out" >/dev/null
check "a planted link gives nothing away after the next deploy" [ "$(ls "$VICTIM")" = secret -a "$(stat -c '%u:%g %a' "$VICTIM" "$VICTIM/secret")" = "$VICTIM_IS" ]
check "the link it put in its own version is gone" [ "$(readlink "$DATA/projects/$S/releases/$D3/uploads")" = "$DATA/projects/$S/keep/uploads" ]
check "its unit can only write where it should" [ "$(systemctl show -p ReadWritePaths --value "rhinoserve-$D3")" = "$DATA/projects/$S/releases/$D3 $DATA/projects/$S/home $DATA/projects/$S/keep/data+db $DATA/projects/$S/keep/uploads" ]
app linked && ln -s "$VICTIM" "$WORK/linked/uploads"
toml linked <<<$'[app]\nstart = "exec python3 server.py"\n[storage]\nkeep = ["uploads"]'
L=$(create linked); D=$(deploy "$L")
check "a link in the repository is refused" fails "$D"
says "and the message says where it is" "$D" '`uploads` is a link in the repository'

echo "== the command before a deploy"
before() { toml shop <<<$'[app]\nstart = "exec python3 server.py"\n[storage]\nkeep = ["uploads", "data/db"]\n[deploy]\nbefore = '"'''$1'''"; }
before 'id -un >data/db/ran-as; echo migrated >>data/db/migrations; pwd'
D4=$(deploy "$S"); goes_live "$D4"
check "it runs once, in the new version, as the project's user" [ "$(kept "$S" data+db/migrations)$(kept "$S" data+db/ran-as)" = "migratedsv-$S" ]
check "its output is in the deploy's log" has "$DATA/projects/$S/releases/$D4" <<<"$(build_log "$S" "$D4")"
WAS=$(via shop /)
before 'echo no such table; (setsid sleep 7171 &); exit 3'
D=$(deploy "$S"); check "a failing one fails the deploy" fails "$D"
says "with the reason" "$D" 'exited with code 3; the previous release is still live'
check "the old version is untouched" [ "$(via shop /)" = "$WAS" ]
check "nothing it started is left" [ -z "$(pgrep -f 'sleep 7171' || true)" ]
before 'sleep 7272'
D=$(deploy "$S"); check "one that hangs is stopped" fails "$D"
says "with the reason" "$D" 'took longer than its time limit'
D=$(deploy "$S"); soon eval '[ "$(status_of '"$D"')" = starting ]'
soon eval 'pgrep -f "sleep 7272" >/dev/null'
check "one can be cancelled" [ "$(post "$BASE/projects/$S/deploys/$D/cancel")" = 303 ]
check "which ends it" [ -z "$(pgrep -f 'sleep 7272' || true)" ]

echo "== workers"
worker() { # version
  cat >"$WORK/shop/worker.sh" <<SH
echo "start $1 \$(date +%s.%N)" >>data/db/worker
trap 'sleep 1; echo "end $1 \$(date +%s.%N)" >>data/db/worker; exit 0' TERM
while :; do sleep 0.2; done
SH
  toml shop <<'TOML'
[app]
start = "exec python3 server.py"
memory = "200M"
[storage]
keep = ["uploads", "data/db"]
[workers]
queue = "exec sh worker.sh"
crash = "sleep 1; exit 7"
[cron.every]
schedule = "* * * * *"
timezone = "Europe/Berlin"
run = "date +%S >>data/db/every"
[cron.slow]
schedule = "* * * * *"
run = "echo in >>data/db/slow; sleep 90; echo out >>data/db/slow"
[cron.long]
schedule = "0 0 29 2 *"
run = "sleep 12; echo finished"
[cron.broken]
schedule = "0 0 29 2 *"
run = "(setsid sleep 7373 &); echo no such table; exit 4"
TOML
}
post -d "memory=200&branch=main&env=" "$BASE/projects/$S/settings" >/dev/null
worker v1; D5=$(deploy "$S"); goes_live "$D5"
check "they run next to the app" soon eval '[ "$(kept '"$S"' data+db/worker | cut -d" " -f1,2)" = "start v1" ]'
worker v2; D6=$(deploy "$S"); goes_live "$D6"
check "a new version replaces them" soon eval '[ "$(kept '"$S"' data+db/worker | cut -d" " -f1,2 | tail -1)" = "start v2" ]'
check "and the old one has ended before the new one starts" [ "$(kept "$S" data+db/worker | cut -d' ' -f1,2 | tr '\n' ,)" = "start v1,end v1,start v2," ]
check "no worker of the old version is left" [ "$(workers "$S")" = "rhinoserve-worker-$S-$D6-crash.service
rhinoserve-worker-$S-$D6-queue.service" ]
check "one that crashes is started again" soon eval '[ "$(systemctl show -p NRestarts --value rhinoserve-worker-'"$S-$D6"'-crash)" -ge 1 ]'
check "the page shows their state" has 'started again' <<<"$(api "/projects/$S/background")"
check "a worker is as locked in as the app" [ "$(systemctl show -p User -p ProtectSystem -p NoNewPrivileges -p CapabilityBoundingSet -p Slice --value "rhinoserve-worker-$S-$D6-queue" | tr '\n' ' ')" = "$(systemctl show -p User -p ProtectSystem -p NoNewPrivileges -p CapabilityBoundingSet -p Slice --value "rhinoserve-$D6" | tr '\n' ' ')" ]

echo "== jobs, and a restart of Rhino Serve"
run_job() { post -d "name=$1" "$BASE/projects/$S/jobs/run"; }
check "a job can be run by hand" [ "$(run_job broken)" = 303 ]
check "it fails with the reason" soon eval '[ "$(runs '"$S"' broken | cut -d"|" -f2,4)" = "0|exited with code 4" ]'
check "that raises an alert" has 'the scheduled job broken exited with code 4' <<<"$(api /api/v1/alerts)"
check "nothing it started is left, and its unit is cleared away" soon eval '[ -z "$(pgrep -f "sleep 7373" || true)$(units "rhinoserve-job-*broken*")" ]'
run_job long >/dev/null
check "not a second time while it runs" [ "$(run_job long)" = 400 ]
PID=$(main_pid "rhinoserve-worker-$S-$D6-queue") APP=$(via shop /)
stop_server KILL
sleep 1
start_server
check "a crash of Rhino Serve changes nothing for the app and its workers" soon eval '[ "$(via shop /)" = '"$APP"' -a "$(main_pid rhinoserve-worker-'"$S-$D6"'-queue)" = '"$PID"' ]'
check "no second worker came" [ "$(pgrep -f -c 'sh worker.sh')" = 1 ]
check "a job that ran through it has its result" soon eval '[ "$(runs '"$S"' long | cut -d"|" -f2)" = 1 ]'
check "and its log" has finished <<<"$(cat "$DATA/projects/$S/logs/job-"*-long.log)"
# Two full minutes after the jobs were deployed, at least.
for _ in $(seq 1 170); do [ "$(runs "$S" every | wc -l)" -ge 3 ] && break; sleep 1; done
check "a job runs on time" eval '[ -z "$(kept '"$S"' data+db/every | awk "\$1 > 10")" ]'
echo "    it ran at these seconds: $(kept "$S" data+db/every | tr '\n' ' ')"
check "once a minute" [ "$(sql "SELECT COUNT(*)-COUNT(DISTINCT due) FROM job_runs WHERE job='every'")" = 0 ]
check "one that takes longer than a minute is not started twice at once" eval '[ "$(kept '"$S"' data+db/slow | uniq -d)" = "" ]'
check "and it is noted that it was due" [ "$(sql "SELECT MAX(skipped)>=1 FROM job_runs WHERE job='slow'")" = 1 ]

echo "== one memory limit"
MB=$((1024 * 1024))
app hog
toml hog <<'TOML'
[app]
start = "exec python3 server.py"
[workers]
a = "exec python3 -c 'import time; b = bytearray(50 << 20); [b.__setitem__(i, 1) for i in range(0, len(b), 4096)]; print(\"full\", flush=True); time.sleep(600)'"
TOML
H=$(create hog)
post --data-urlencode "env=BALLAST_MB=45" -d "memory=160&branch=main" "$BASE/projects/$H/settings" >/dev/null
# As if it had been measured two hours ago, or "will it fit" would only guess.
python3 - "$DATA/rhinoserve.db" "$H" <<'PY'
import sqlite3, sys, time
with sqlite3.connect(sys.argv[1], timeout=10) as db:
    db.execute("INSERT INTO metrics_1m (scope, ts, mem_bytes) VALUES (?, ?, ?)", ("p:" + sys.argv[2], int(time.time()) - 7200, 100 << 20))
PY
D7=$(deploy "$H"); goes_live "$D7"
check "app and worker fit under it" soon eval 'has full <"'"$DATA/projects/$H/logs/worker-$D7-a.log"'"'
check "the limit is the project's" [ "$(slice_max "$H")" = $((160 * MB)) ]
watch_max() { while :; do slice_max "$H"; sleep 0.1; done >"$WORK/max"; }
watch_max & WATCH=$!
D8=$(deploy "$H"); goes_live "$D8"
soon eval '[ "$(slice_max '"$H"')" = '$((160 * MB))' ]' || true
kill "$WATCH"; wait "$WATCH" 2>/dev/null || true
check "a new version starts next to the old one, though both do not fit under it" has $((320 * MB)) <"$WORK/max"
check "after that it is back" [ "$(slice_max "$H")" = $((160 * MB)) ]
HAVE=$(cat "/sys/fs/cgroup/rhinoserve.slice/rhinoserve-$H.slice/memory.events" | awk '$1=="oom_kill"{print $2}')
check "and nobody ran out of memory" [ "$HAVE" = 0 ]

echo "== will it fit"
fit() { api /api/v1/server | json "[p for p in d['projects'] if p['id']==$1][0]['$2']"; }
between() { echo "    $(($2 / MB)) MB, expected $1 to $3"; [ "$2" -ge $(($1 * MB)) ] && [ "$2" -le $(($3 * MB)) ]; }
check "the memory of the server is the kernel's number" [ "$(api /api/v1/server | json "d['memory']['total']//1024")" = "$(awk '$1=="MemTotal:"{print $2}' /proc/meminfo)" ]
check "app and worker count together, against the limit they share" between 95 "$(fit "$H" memory_now)" 145
check "with the limit they have" [ "$(fit "$H" memory_limit)" = $((160 * MB)) ]
for _ in $(seq 1 70); do [ "$(fit "$H" measured_secs)" -ge 3600 ] && break; sleep 1; done # it is read once a minute
WHY=$(fit "$H" deploy); echo "    $WHY"
check "only the app runs twice during a deploy, not its worker" between 35 "$(($(sed -nE 's/.*next to the old one\. It needs about ([0-9]+) MB.*/\1/p' <<<"$WHY") * MB))" 85
NOW=$(fit "$H" memory_now)
inside hog 'dd if=/dev/zero of=big bs=1M count=100 conv=fsync 2>&1' >/dev/null
CACHED=$(cat "/sys/fs/cgroup/rhinoserve.slice/rhinoserve-$H.slice/memory.current")
echo "    with the files it wrote, the kernel counts $((CACHED / MB)) MB"
check "(precondition) writing files makes the kernel's number grow" [ "$CACHED" -ge $((NOW + 20 * MB)) ]
check "files that are only kept in memory are not counted" between $((NOW / MB - 10)) "$(fit "$H" memory_now)" $((NOW / MB + 10))
inside hog 'rm big' >/dev/null
check "an app that has been up for minutes has a highest use" between 5 "$(fit "$S" memory_highest | sed 's/None/0/')" 200
printf '[build]\ncommands = ["python3 fill.py"]\n' >>"$WORK/hog/rhinoserve.toml"
cat >"$WORK/hog/fill.py" <<'PY'
import time
held = []
for _ in range(900): held.append(b"x" * (1 << 20)); time.sleep(0.005) # more than a build may use, with swap too
PY
commit hog
DO=$(deploy "$H")
check "a build that needs more than it may use fails" fails "$DO"
says "with the reason" "$DO" 'ran out of memory. Either it reached the 300 MB'
check "how much it had is known" between 200 "$(fit "$H" build_ran_out | sed 's/None/0/')" 620
check "so the next one is not expected to fit" has "'fits': 'no', 'about': 'build', 'why': 'The last build seems to have run out of memory" <<<"$(fit "$H" deploy)"
echo 'import time; b = bytearray(150 << 20); [b.__setitem__(i, 1) for i in range(0, len(b), 4096)]; time.sleep(2)' >"$WORK/hog/fill.py"; commit hog
DB=$(deploy "$H"); goes_live "$DB"
check "its log says so, and it goes on" has 'this may not fit on the server. The last build seems to have run out of memory' <<<"$(build_log "$H" "$DB")"
check "once a build got to its end, that is forgotten" [ "$(fit "$H" build_ran_out)" = None ]
check "what a build needed is known" between 150 "$(fit "$H" build_highest | sed 's/None/0/')" 200

# Each of them stays below the limit by itself, even with swap. Together they do not.
SHOP=$(via shop /) SHOP_WORKER=$(main_pid "rhinoserve-worker-$S-$D6-queue")
toml hog <<'TOML'
[app]
start = "exec python3 server.py"
[workers]
a = "exec python3 hog.py"
b = "exec python3 hog.py"
c = "exec python3 hog.py"
d = "exec python3 hog.py"
TOML
echo 'import time; b = bytearray(110 << 20); [b.__setitem__(i, 1) for i in range(0, len(b), 4096)]; time.sleep(600)' >"$WORK/hog/hog.py"; commit hog
D9=$(deploy "$H"); goes_live "$D9"
killed() { [ "$(awk '$1=="oom_kill"{print $2}' "/sys/fs/cgroup/rhinoserve.slice/rhinoserve-$H.slice/memory.events")" -gt 0 ]; }
check "app and workers together hit the limit" soon killed
check "a log says so" soon eval 'cat "'"$DATA/projects/$H/logs/"'"*.log | has "ran out of memory and was stopped. Either it reached its limit of 160 MB"'
check "their own app goes on" [ "$(systemctl show -p NRestarts --value "rhinoserve-$D9")$(systemctl is-active "rhinoserve-$D9")" = 0active ]
check "another app does not notice" [ "$(via shop /)" = "$SHOP" -a "$(main_pid "rhinoserve-worker-$S-$D6-queue")" = "$SHOP_WORKER" ]

echo "== who goes first when memory runs short"
app lean
cat >"$WORK/lean/grow.py" <<'PY'
import time
held = []
while True: # a little more every moment, until something stops it
    held.append(bytearray(1 << 20))
    for i in range(0, 1 << 20, 4096): held[-1][i] = 1
    print(len(held), flush=True)
    time.sleep(0.02)
PY
toml lean <<'TOML'
[app]
start = "exec python3 server.py"
[workers]
small = "while [ ! -e go ]; do sleep 0.2; done; exec python3 grow.py"
[cron.small]
schedule = "0 0 29 2 *"
run = "exec python3 grow.py"
TOML
M=$(create lean)
post --data-urlencode "env=BALLAST_MB=140" -d "memory=200&branch=main" "$BASE/projects/$M/settings" >/dev/null
D10=$(deploy "$M"); goes_live "$D10"
soon eval '[ "$(slice_max '"$M"')" = '$((200 * MB))' ]' || fail "the limit of the project is $(slice_max "$M")"
systemctl set-property --runtime "rhinoserve-$M.slice" MemorySwapMax=0 # or it would take the server's swap to fill first
LEAN=$(via lean /)
post -d name=small "$BASE/projects/$M/jobs/run" >/dev/null
check "a job that fills the rest of the limit is stopped for it" soon eval 'runs '"$M"' small | has "|ran out of memory"'
HAD=$(grep -hE '^[0-9]+$' "$DATA/projects/$M/logs/job-"*-small.log | tail -1)
echo "    it had $HAD MB, and the app 140 MB"
check "though it had far less than the app" [ "$HAD" -lt 70 ]
check "and the app goes on" [ "$(via lean /)" = "$LEAN" ]
inside lean 'touch go' >/dev/null
check "the same with a worker" soon eval 'has "this worker ran out of memory and was stopped" <"'"$DATA/projects/$M/logs/worker-$D10-small.log"'"'
check "and the app goes on again" [ "$(via lean /)" = "$LEAN" ]
inside lean 'rm go' >/dev/null

echo "== stop and delete"
inside hog 'sleep 3' >/dev/null & # so that the stop has to wait
sleep 0.5
check "(precondition) the browser leaves before a stop is done" [ "$(post -m 1 "$BASE/projects/$H/stop" || true)" = 000 ]
check "the project is stopped all the same" soon eval '[ "$(status_of '"$D9"')" = stopped -a -z "$(workers '"$H"')$(units rhinoserve-'"$D9"'.service)" ]'
inside shop "ln -s $VICTIM uploads/out; (setsid sleep 7474 >/dev/null 2>&1 &)" >/dev/null # with our output it would hold up the answer
run_job long >/dev/null
check "(precondition) a job and a process of its own are running" soon eval '[ -n "$(units "rhinoserve-job-'"$S"'-*long*")" -a -n "$(pgrep -f "sleep 7474")" ]'
check "(precondition) the projects have a limit set" has "rhinoserve-$S.slice.d" <<<"$(limits)"
post "$BASE/projects/$S/delete" >/dev/null
post "$BASE/projects/$H/delete" >/dev/null
post "$BASE/projects/$L/delete" >/dev/null
post "$BASE/projects/$M/delete" >/dev/null
check "no unit, slice or timer is left" nothing "$(ours; systemctl list-timers --all --no-legend 'rhinoserve*')"
check "no process is left" [ -z "$(ps -eo user:20,pid,args | grep -E '^sv-' || true)$(pgrep -f 'sleep 7474|worker\.sh|hog\.py' || true)" ]
check "no user, no files, no variables" [ -z "$(grep '^sv-' /etc/passwd || true)$(ls "$DATA/projects")$(ls "$DATA/env")" ]
check "no limit is left for the next project with the same number" nothing "$(limits)"
check "what the links in kept folders point to is still there" [ "$(ls "$VICTIM")" = secret ]
stop_server TERM

echo
[ "$FAILED" = 0 ] || { echo "$FAILED lifecycle checks failed"; show_state; exit 1; }
echo "all lifecycle checks passed"
