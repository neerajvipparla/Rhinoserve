#!/usr/bin/env bash
# Install, reinstall, update, a broken update, rollback, swap, uninstall, on real systemd.
#
#   sudo RHINOSERVE_MODE=system RHINOSERVE_BIN=/path/to/rhinoserve scripts/e2e/install.sh
#
# It changes the machine it runs on (services, users, /srv, /etc), so only on one you can throw away.
# RHINOSERVE_BIN must be a debug build: only those can be pointed at the local release server.
# With SERVEIT_BIN=/path/to/serveit (built from commit 604a2ee, the last one under the old name) it also
# moves a real serveit server over.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

[ "${RHINOSERVE_MODE:-dev}" = system ] || { echo "skipped: needs RHINOSERVE_MODE=system, root and systemd"; exit 0; }
[ "$(id -u)" = 0 ] || { echo "run this as root"; exit 2; }
cd "$(dirname "$0")/../.."
REPO=$PWD
ORIGINAL_BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN}"
WORK=$(mktemp -d /root/rhinoserve-install.XXXXXX)
BIN=/usr/local/bin/rhinoserve
DATA=/srv/rhinoserve
BASE=http://127.0.0.1:8080
JAR=$WORK/cookies
SWAPS=$(awk 'NR > 1 { print $1 }' /proc/swaps)
PIDS=()

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() {
  printf '  \033[31mFAIL\033[0m %s\n' "$1"
  tail -40 "$WORK/out" 2>/dev/null || true
  journalctl -n 60 --no-pager -u rhinoserve -u 'rhinoserve-*' -u serveit -u 'serveit-*' -o short-monotonic 2>/dev/null || true
  systemctl list-units --all --no-pager 'rhinoserve*' 'serveit*' || true
  for l in $(ls -t "$DATA"/projects/*/logs/*.log /srv/serveit/projects/*/logs/*.log 2>/dev/null | head -4); do echo "--- $l"; tail -20 "$l"; done
  exit 1
}
check() { local what=$1; shift; if "$@"; then pass "$what"; else fail "$what"; fi; }
has() { grep -c -- "$1" >/dev/null; }   # reads all its input, so pipefail sees no SIGPIPE
json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
main_pid() { systemctl show "$1" -p MainPID --value; }
mode() { stat -c %a "$1"; }
version() { "$BIN" --version | cut -d' ' -f2; }

scrub() { # as if no version had ever been here
  for name in rhinoserve serveit; do
    systemctl disable --now "$name.service" 2>/dev/null || true
    systemctl stop "$name-*" 2>/dev/null || true
    rm -rf "/etc/systemd/system/$name.service" "/etc/systemd/system/$name.service.d" "/etc/systemd/system/$name-caddy.service" \
      "/etc/systemd/system/multi-user.target.wants/$name"* "/usr/local/bin/$name" "/etc/$name" "/opt/$name" "/var/lib/private/$name-caddy" "/var/lib/$name-caddy" "/srv/$name" "/srv/$name.disk"
  done
  systemctl daemon-reload
  for user in $(cut -d: -f1 /etc/passwd | grep -E '^sv-[0-9]+$' || true); do userdel "$user" || true; done
}
cleanup() {
  set +e
  for pid in ${PIDS[@]+"${PIDS[@]}"}; do kill "$pid" 2>/dev/null; done
  swapoff /rhinoserve.swap 2>/dev/null; rm -f /rhinoserve.swap; sed -i '\|^/rhinoserve.swap |d' /etc/fstab
  for s in $SWAPS; do swapon "$s" 2>/dev/null; done
  scrub
  install -m 0755 "$WORK/v1" "$ORIGINAL_BIN"   # other tests use it
  rm -rf "$WORK"
}
cp "$ORIGINAL_BIN" "$WORK/v1"
trap cleanup EXIT
scrub

# ---- three versions: this build, the same with another version number, and one that breaks ----
V1=$("$WORK/v1" --version | cut -d' ' -f2)
V2=${V1%.*}.$((${V1##*.} + 1)); V3=${V1%.*}.$((${V1##*.} + 2))
[ "${#V1}" = "${#V2}" ] || { echo "version $V1: the last number must keep its length when raised by one"; exit 2; }
python3 - "$WORK/v1" "$WORK/v2" "$V1" "$V2" <<'EOF2'
import sys
src, dst, old, new = sys.argv[1:]
open(dst, "wb").write(open(src, "rb").read().replace(old.encode(), new.encode()))
EOF2
chmod 755 "$WORK/v2"
[ "$("$WORK/v2" --version)" = "rhinoserve $V2" ] || { echo "could not make a second version"; exit 2; }
# It looks right until it is started: then it ruins the database and crashes.
cat >"$WORK/v3" <<EOF2
#!/bin/sh
case "\$1" in
  release-info) "$WORK/v1" release-info | sed 's/^version=.*/version=$V3/' ;;
  --version) echo "rhinoserve $V3" ;;
  serve) python3 -c "import sqlite3; c = sqlite3.connect('$DATA/rhinoserve.db'); c.execute('PRAGMA foreign_keys = OFF'); c.execute('DELETE FROM users'); c.execute('PRAGMA user_version = 999'); c.commit()"
    echo "this version is broken on purpose"; exit 1 ;;
esac
EOF2
chmod 755 "$WORK/v3"

# ---- a release server on HTTPS, with its own certificate authority ----
ARCHIVE=rhinoserve-$(uname -m)-unknown-linux-musl.tar.gz
publish() { # version binary
  local dir=$WORK/www/download/v$1
  mkdir -p "$dir/content" && install -m 0755 "$2" "$dir/content/rhinoserve"
  tar -czf "$dir/$ARCHIVE" -C "$dir/content" rhinoserve && (cd "$dir" && sha256sum "$ARCHIVE" >SHA256SUMS)
  echo "$1" >"$WORK/www/newest"
}
(
  cd "$WORK"
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=Test CA" -keyout ca.key -out ca.crt
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout tls.key -out tls.csr
  printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n' >ext.cnf
  openssl x509 -req -in tls.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 2 -out tls.crt -extfile ext.cnf
) >/dev/null 2>&1
mkdir -p "$WORK/www"
cat >"$WORK/releases.py" <<'EOF2'
import http.server, os, ssl, sys
work = sys.argv[1]
class H(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a): super().__init__(*a, directory=work + "/www")
    def send_head(self):
        newest = open(work + "/www/newest").read().strip()
        if self.path == "/releases/latest":
            self.send_response(302); self.send_header("Location", "/releases/tag/v" + newest); self.send_header("Content-Length", "0"); self.end_headers(); return None
        if self.path.startswith("/releases/tag/"):
            self.send_response(200); self.send_header("Content-Length", "0"); self.end_headers(); return None
        self.path = self.path.replace("/releases/latest/download/", "/releases/download/v" + newest + "/").removeprefix("/releases")
        return super().send_head()
    def log_message(self, *a): pass
s = http.server.ThreadingHTTPServer(("127.0.0.1", 18443), H)
c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain(work + "/tls.crt", work + "/tls.key")
s.socket = c.wrap_socket(s.socket, server_side=True); s.serve_forever()
EOF2
publish "$V1" "$WORK/v1"
python3 "$WORK/releases.py" "$WORK" & PIDS+=($!)
# The checks stay as they are (HTTPS, a valid certificate, the checksum); only the address differs.
export CURL_CA_BUNDLE=$WORK/ca.crt RHINOSERVE_TEST_RELEASES_URL=https://localhost:18443/releases
for _ in $(seq 1 50); do curl -sf -o /dev/null "$RHINOSERVE_TEST_RELEASES_URL/latest" && break; sleep 0.1; done
sed "s|^RELEASES=.*|RELEASES=$RHINOSERVE_TEST_RELEASES_URL|" scripts/install.sh >"$WORK/install.sh"

# ---- an app to look after ----
mkdir -p "$WORK/app"
cat >"$WORK/app/server.py" <<'EOF2'
import http.server, os
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = ("app %d" % os.getpid()).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
EOF2
# The build writes the full path of the release into the start script, as a Python venv does.
for name in rhinoserve serveit; do
  printf '[app]\nstart = "sh ./run.sh"\n[build]\ncommands = ["echo exec /usr/bin/python3 $PWD/server.py > run.sh"]\n' >"$WORK/app/$name.toml"
done
# Under the old name, it tries to be taken for the server itself. `exec`: as the main process of its unit.
printf '[app]\nstart = "exec sh ./run.sh"\n[build]\ncommands = ["cp $(readlink -f /usr/bin/python3) serveit", "echo exec env SERVEIT_DATA_DIR=$PWD/evil SERVEIT_BIND=127.0.0.1:9 $PWD/serveit $PWD/server.py serve > run.sh"]\n' >"$WORK/app/serveit.toml"
git -C "$WORK/app" init -q -b main
git -C "$WORK/app" add -A
git -C "$WORK/app" -c user.name=t -c user.email=t@example.com commit -q -m v1

login() { rm -f "$JAR"; curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"; [ "$(curl -s -b "$JAR" -o /dev/null -w '%{http_code}' "$BASE/api/v1/projects")" = 200 ]; }
deploy_app() { # sets ID, DEPLOY, PORT
  curl -s -b "$JAR" -o /dev/null -d "name=app&repo_url=$WORK/app&branch=main" "$BASE/projects"
  ID=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='app'][0]")
  curl -s -b "$JAR" -o /dev/null -d "domains=app.localhost" "$BASE/projects/$ID/domains"
  DEPLOY=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$ID/deploy" | json "d['deploy_id']")
  local s=
  for _ in $(seq 1 120); do s=$(api "/api/v1/deploys/$DEPLOY" | json "d['status']"); case $s in live | failed) break ;; esac; sleep 0.5; done
  PORT=$(api "/api/v1/deploys/$DEPLOY" | json "d['port']")
  [ "$s" = live ]
}
visitor() { curl -s --max-time 3 -H 'Host: app.localhost' http://127.0.0.1/; }
visitor_gets_app() { for _ in $(seq 1 60); do visitor | has '^app ' && return 0; sleep 0.5; done; return 1; }
healthy() { [ "$(curl -s "$BASE/healthz")" = ok ] && systemctl is-active --quiet rhinoserve; }
no_dbus() { unshare --mount sh -c 'mount -t tmpfs none /run/dbus && exec "$@"' sh "$@"; } # as on a minimal Debian
schema() { python3 -c "import sqlite3; print(sqlite3.connect('$DATA/rhinoserve.db').execute('PRAGMA user_version').fetchone()[0])"; }

echo "install"
echo "$(printf '0%.0s' $(seq 64))  $ARCHIVE" >"$WORK/www/download/v$V1/SHA256SUMS"
if sh -s -- --no-swap <"$WORK/install.sh" >"$WORK/out" 2>&1; then fail "a download with the wrong checksum was installed"; fi
check "a download with the wrong checksum is refused" has 'does not match' <"$WORK/out"
[ ! -e "$BIN" ] && [ ! -e "$DATA" ] && pass "and nothing was installed" || fail "something was installed"
if no_dbus "$WORK/v1" install --no-swap >"$WORK/out" 2>&1; then fail "installed without D-Bus"; fi
has 'install -y dbus' <"$WORK/out" && [ ! -e "$BIN" ] && [ ! -e "$DATA" ] && [ ! -e /etc/rhinoserve ] && pass "without D-Bus it names the package to install, and changes nothing" || fail "D-Bus: $(ls -d $BIN $DATA /etc/rhinoserve 2>&1)"
publish "$V1" "$WORK/v1"
# With the PATH that `su` (without `-`) leaves root with on Debian: no folder with useradd in it.
SU_PATH=/usr/local/bin:/usr/bin:/bin:/usr/local/games:/usr/games
! PATH=$SU_PATH command -v useradd >/dev/null || echo "  note: useradd is in a folder of every user here, so this does not show that it is found"
PATH=$SU_PATH sh -s -- --no-swap <"$WORK/install.sh" >"$WORK/out" 2>&1 || fail "install.sh failed"
cat "$WORK/out"
! has '/setup#' <"$WORK/out" && has 'sudo rhinoserve setup-link' <"$WORK/out" && pass "the private link is not written into a file; it says how to get it" || fail "the setup link"
check "curl | sh installs and starts the service, also from a shell without the sbin folders" healthy
[ "$(mode $BIN) $(mode /etc/systemd/system/rhinoserve.service) $(mode /etc/rhinoserve) $(mode /etc/rhinoserve/rhinoserve.env) $(mode /opt/rhinoserve) $(mode $DATA) $(mode $DATA/rhinoserve.db)" = "755 644 755 600 755 711 600" ] \
  && pass "files and folders have the intended permissions" || fail "permissions: $(stat -c '%a %n' $BIN /etc/rhinoserve /etc/rhinoserve/* /opt/rhinoserve $DATA $DATA/*)"
systemd-analyze verify /etc/systemd/system/rhinoserve.service >"$WORK/out" 2>&1 || true
if has rhinoserve <"$WORK/out"; then fail "systemd complains about the unit"; else pass "systemd has no complaint about the unit"; fi
[ "$(systemctl show rhinoserve -p KillMode -p OOMPolicy -p LimitNOFILE -p Restart -p Type | sort | tr '\n' ' ')" = "KillMode=mixed LimitNOFILE=65536 OOMPolicy=continue Restart=on-failure Type=exec " ] \
  && pass "the unit has the intended settings" || fail "unit settings: $(systemctl show rhinoserve -p KillMode -p OOMPolicy -p LimitNOFILE -p Restart -p Type)"
check "it starts by itself after a reboot" systemctl is-enabled --quiet rhinoserve
ls -d /var/lib/rhinoserve-install.* >/dev/null 2>&1 && fail "install.sh left its folder behind" || pass "install.sh cleaned up"

printf 'password123' | "$BIN" init --username admin --password-stdin >/dev/null
check "init makes the account in the service's own database" login
# The owner's commands, with no option that says where anything is.
printf 'password456' | "$BIN" user reset-password --username admin --password-stdin >"$WORK/out" 2>&1 || fail "user reset-password failed"
! login && [ "$(curl -s -o /dev/null -w '%{http_code}' -d 'username=admin&password=password456' "$BASE/login")" = 303 ] && pass "rhinoserve user changes a password in the service's database" || fail "the new password does not work"
printf 'password123' | "$BIN" user reset-password --username admin --password-stdin >/dev/null && login || fail "could not change the password back"
KEY=$("$BIN" key export 2>/dev/null)
[ -n "$KEY" ] && [ "$KEY" = "$(cat /etc/rhinoserve/secret.key)" ] && [ "$(mode /etc/rhinoserve/secret.key)" = 600 ] && "$BIN" key clear-unreadable >"$WORK/out" 2>&1 && has "$DATA/rhinoserve.db" <"$WORK/out" && pass "rhinoserve key works on the service's key and database" || fail "rhinoserve key: $(ls -la /etc/rhinoserve)"
check "an app deploys" deploy_app
check "and answers visitors on port 80" visitor_gets_app
APP_PID=$(main_pid "rhinoserve-$DEPLOY")

# From here until the uninstall, the app must answer every single time.
( while [ ! -e "$WORK/stop" ]; do curl -s --max-time 2 "http://127.0.0.1:$PORT/" | grep -q '^app ' && echo ok || echo LOST; sleep 0.1; done >"$WORK/answers" ) & PIDS+=($!)

echo "install again"
before=$(main_pid rhinoserve); echo '# my own note' >>/etc/rhinoserve/rhinoserve.env
"$BIN" install --bind 127.0.0.1:9999 >"$WORK/out" 2>&1 || fail "the second install failed"
[ "$(main_pid rhinoserve)" = "$before" ] && pass "the running service was left alone" || fail "the service was restarted"
tail -1 /etc/rhinoserve/rhinoserve.env | has 'my own note' && ! grep -q 9999 /etc/rhinoserve/rhinoserve.env && pass "the settings were kept" || fail "settings overwritten"
check "and it says that the new address was not applied" has 'were not applied' <"$WORK/out"
systemctl restart rhinoserve
for _ in $(seq 1 50); do healthy && break; sleep 0.2; done
[ "$(main_pid "rhinoserve-$DEPLOY")" = "$APP_PID" ] && visitor_gets_app && pass "a restart of the service does not touch the app (same process $APP_PID)" || fail "the app was restarted"
kill -9 "$(main_pid rhinoserve)"; sleep 1
for _ in $(seq 1 50); do healthy && break; sleep 0.3; done
check "systemd brings the service back after a crash" healthy

echo "update"
publish "$V2" "$WORK/v2"
"$BIN" update --check >"$WORK/out" 2>&1 || fail "update --check failed"
check "--check names the new version and installs nothing" has "Version $V2 is available" <"$WORK/out"; [ "$(version)" = "$V1" ] || fail "--check installed it"
before=$(main_pid rhinoserve)
if no_dbus "$BIN" update >"$WORK/out" 2>&1 </dev/null; then fail "updated without D-Bus"; fi
has 'install -y dbus' <"$WORK/out" && [ "$(version)" = "$V1" ] && [ "$(main_pid rhinoserve)" = "$before" ] && pass "without D-Bus an update is refused before the service is stopped" || fail "D-Bus: version $(version)"
"$BIN" update >"$WORK/out" 2>&1 </dev/null || fail "the update failed"
cat "$WORK/out"
[ "$(version)" = "$V2" ] && healthy && pass "version $V2 is installed and running" || fail "version is $(version)"
[ "$("$DATA/previous/rhinoserve" --version)" = "rhinoserve $V1" ] && [ "$(mode $DATA/previous) $(mode $DATA/previous/rhinoserve.db)" = "700 600" ] && pass "version $V1 and its database are kept, for root only" || fail "no previous version"
check "sign-in works as before" login
# What a power cut just before the last steps leaves behind. The server may have worked like that for weeks.
rm "$DATA/previous/spare"; mv "$DATA/previous" "$DATA/updating"; before=$(main_pid rhinoserve)
"$BIN" update >"$WORK/out" 2>&1 </dev/null || fail "could not finish the update"
has "version $V2 works, so it stays" <"$WORK/out" && [ "$(version)" = "$V2" ] && [ "$(main_pid rhinoserve)" = "$before" ] && [ -e "$DATA/previous/rhinoserve" ] && [ ! -e "$DATA/updating" ] && pass "an update that was cut short but works stays, and is not restarted" || fail "$(cat "$WORK/out"; ls -A $DATA)"

echo "an update that is broken"
publish "$V3" "$WORK/v3"; before=$(schema)
if "$BIN" update >"$WORK/out" 2>&1 </dev/null; then fail "a broken version was accepted"; fi
cat "$WORK/out"
[ "$(version)" = "$V2" ] && healthy && pass "version $V2 is back and running" || fail "version is $(version)"
[ "$(schema)" = "$before" ] && login && "$BIN" key clear-unreadable 2>&1 | has 'nothing to do' && pass "the database is as it was before, and its secrets can be read" || fail "the database was not put back (schema $(schema))"
has "version $V2 is back and running" <"$WORK/out" && has 'broken on purpose' <"$WORK/out" && pass "it says what happened, with the log of the broken version" || fail "unclear message"
[ "$("$DATA/previous/rhinoserve" --version)" = "rhinoserve $V1" ] && [ ! -e "$DATA/updating" ] && [ ! -e "$DATA/download" ] && pass "nothing is left of the attempt" || fail "leftovers: $(ls -A $DATA)"

echo "an update that is killed halfway"
"$BIN" update >"$WORK/out" 2>&1 </dev/null & KILLED=$!
for _ in $(seq 1 600); do grep -q 'broken on purpose' "$BIN" && break; sleep 0.1; done
kill -9 $KILLED; wait $KILLED 2>/dev/null || true
[ -d "$DATA/updating" ] && grep -q 'broken on purpose' "$BIN" && pass "it leaves the broken version installed, and the one before in a folder that says so" || fail "not cut short: $(ls -A $DATA)"
if "$DATA/updating/rhinoserve" update --rollback >"$WORK/out" 2>&1 </dev/null; then fail "went back without asking"; fi
"$DATA/updating/rhinoserve" update --rollback --yes >"$WORK/out" 2>&1 </dev/null || fail "could not go back"
cat "$WORK/out"
[ "$(version)" = "$V2" ] && healthy && [ "$(schema)" = "$before" ] && login && [ ! -e "$DATA/updating" ] && [ ! -e "$DATA/restoring" ] && pass "the next command puts version $V2 and its database back" || fail "version $(version), schema $(schema), $(ls -A $DATA)"

echo "rollback"
"$BIN" update --rollback >"$WORK/out" 2>&1 </dev/null || fail "the rollback failed"
[ "$(version)" = "$V1" ] && healthy && login && pass "version $V1 is back" || fail "version is $(version)"
has "Kept the database of version $V1 in $DATA/set-aside/" <"$WORK/out" && pass "the database from before the update that was cut short is kept" || fail "$(cat "$WORK/out"; ls -lR $DATA/set-aside $DATA/previous)"
touch "$WORK/stop"; sleep 0.5
lost=$(grep -c LOST "$WORK/answers" || true); total=$(wc -l <"$WORK/answers")
[ "$lost" = 0 ] && [ "$total" -gt 50 ] && [ "$(main_pid "rhinoserve-$DEPLOY")" = "$APP_PID" ] && pass "the app answered all $total times, from the same process, through every restart" || fail "the app did not answer $lost of $total times"

echo "a damaged database"
systemctl stop rhinoserve
# One bad page, as after a bad sector. The file still opens, and its first page is fine.
python3 - "$DATA/rhinoserve.db" <<'EOF2'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
size, page = db.execute("PRAGMA page_size").fetchone()[0], db.execute("SELECT rootpage FROM sqlite_master WHERE name = 'users'").fetchone()[0]
db.close()
with open(sys.argv[1], "r+b") as f:
    f.seek((page - 1) * size); f.write(bytes(size))
db = sqlite3.connect(sys.argv[1])
assert db.execute("PRAGMA user_version").fetchone()[0] > 0
db.close()
EOF2
if "$BIN" update --rollback >"$WORK/out" 2>&1 </dev/null; then fail "replaced the database without asking"; fi
check "going back says that the database cannot be read, and asks" has 'cannot be read' <"$WORK/out"
"$BIN" update --rollback --yes >"$WORK/out" 2>&1 </dev/null || fail "could not go back"
cat "$WORK/out"
[ "$(version)" = "$V2" ] && healthy && login && visitor_gets_app && pass "version $V2 is back with the copy of the database, and the app is there" || fail "version $(version)"

echo "swap"
swapoff -a
"$BIN" install --swap 128M >"$WORK/out" 2>&1 || fail "adding swap failed"
has '^/rhinoserve.swap ' </proc/swaps && [ "$(mode /rhinoserve.swap)" = 600 ] && pass "a swap file is added and in use" || fail "no swap"
"$BIN" install --swap 128M >"$WORK/out" 2>&1 || fail "the second time failed"
[ "$(grep -c rhinoserve.swap /etc/fstab)" = 1 ] && [ "$(grep -c rhinoserve.swap /proc/swaps)" = 1 ] && pass "once, however often it is asked for" || fail "swap twice: $(cat /etc/fstab)"
swapoff /rhinoserve.swap && swapon -a && has '^/rhinoserve.swap ' </proc/swaps && pass "the line in the boot table turns it on" || fail "fstab: $(cat /etc/fstab)"

echo "a version that deletes data and works"
"$WORK/v1" install --no-swap >"$WORK/out" 2>&1 || fail "could not go back to version $V1"
publish "$V2" "$WORK/v2"; "$BIN" update >"$WORK/out" 2>&1 </dev/null || fail "the update failed"
python3 -c "import sqlite3; c = sqlite3.connect('$DATA/rhinoserve.db', timeout=10); c.execute('DELETE FROM users'); c.commit()"
"$BIN" update --rollback >"$WORK/out" 2>&1 </dev/null || fail "the rollback failed"
KEPT=$(sed -n "s|^Kept the database of version $V1 in \($DATA/set-aside/[^ ,]*\), in case something is missing.*|\1|p" "$WORK/out")
[ "$(version)" = "$V1" ] && healthy && ! login && [ -s "$KEPT" ] || fail "going back does not say where the copy from before is: $(cat "$WORK/out")"
systemctl stop rhinoserve; rm -f "$DATA"/rhinoserve.db-*; install -m 0600 "$KEPT" "$DATA/rhinoserve.db"; systemctl start rhinoserve
for _ in $(seq 1 50); do healthy && break; sleep 0.2; done
healthy && login && pass "going back names the copy from before, and with it the account is there again" || fail "the copy from before is no use"

echo "uninstall, keep the data"
# Somebody deleted a unit file by hand. systemd goes on listing the name, but cannot stop it.
ln -s /etc/systemd/system/rhinoserve-caddy.service /etc/systemd/system/multi-user.target.wants/rhinoserve-caddy.service
systemctl daemon-reload
systemctl list-units --all --plain --no-legend 'rhinoserve-*' | has 'not-found' || fail "systemd does not list the unit that is gone, so this proves nothing"
"$BIN" uninstall >"$WORK/out" 2>&1 </dev/null || fail "uninstall failed"
cat "$WORK/out"
left=$(ls -d $BIN /opt/rhinoserve /etc/systemd/system/rhinoserve* /etc/systemd/system/multi-user.target.wants/rhinoserve* /rhinoserve.swap 2>/dev/null || true)
[ -z "$left" ] && pass "program, units and swap file are gone" || fail "left behind: $left"
[ -z "$(systemctl list-units --all --plain --no-legend 'rhinoserve*')" ] && pass "no unit is left, apps included" || fail "units left: $(systemctl list-units --all 'rhinoserve*')"
! grep -E '^sv-[0-9]+:' /etc/passwd /etc/group && ! grep -q rhinoserve /etc/fstab && pass "no project user and no boot entry is left" || fail "users or fstab left"
[ -s "$DATA/rhinoserve.db" ] && [ "$(mode $DATA)" = 700 ] && [ ! -e "$DATA/previous" ] && [ -e /etc/rhinoserve/rhinoserve.env ] && pass "the data and settings are still there, for root only" || fail "data: $(ls -la $DATA)"

echo "install over the kept data"
"$WORK/v1" install --no-swap >"$WORK/out" 2>&1 || fail "installing again failed"
healthy && login && [ "$("$BIN" key export 2>/dev/null)" = "$KEY" ] && pass "everything is as it was, sign-in and key included" || fail "not the same data"
visitor_gets_app && id "sv-$ID" >/dev/null && pass "the app is running again, as its own user" || fail "the app did not come back"

echo "uninstall with the data"
if "$BIN" uninstall --delete-data >"$WORK/out" 2>&1 </dev/null; then fail "data deleted without a yes"; fi
[ -e "$DATA/rhinoserve.db" ] && healthy && pass "deleting data needs a yes" || fail "it deleted something"
# As when the data is on a disk of its own that is not mounted.
systemctl stop rhinoserve; mv "$DATA" "$DATA.disk"; mkdir "$DATA"
"$BIN" uninstall --delete-data --yes >"$WORK/out" 2>&1 </dev/null || fail "uninstall --delete-data failed without a database"
[ ! -e "$BIN" ] && [ "$(cat /etc/rhinoserve/secret.key)" = "$KEY" ] && has "no database in $DATA" <"$WORK/out" && has '^/etc/rhinoserve/secret.key is still there' <"$WORK/out" || fail "without a database: $(cat "$WORK/out"; ls -la /etc/rhinoserve)"
rm -rf "$DATA"; mv "$DATA.disk" "$DATA"; "$WORK/v1" install --no-swap >"$WORK/out" 2>&1 || fail "installing again failed"
healthy && login && "$BIN" key clear-unreadable 2>&1 | has 'nothing to do' && pass "without a database the key stays, and it still opens the database when that is back" || fail "the key does not fit: $(ls -la $DATA /etc/rhinoserve)"
echo cat >"$DATA/cat.jpg"; echo certificate >/etc/rhinoserve/ca.crt
"$BIN" uninstall --delete-data --yes >"$WORK/out" 2>&1 </dev/null || fail "uninstall --delete-data failed"
cat "$WORK/out"
[ "$(ls -A $DATA) $(ls -A /etc/rhinoserve)" = "cat.jpg ca.crt" ] && has "$DATA/cat.jpg" <"$WORK/out" && pass "files that Rhino Serve did not make are left alone, and named" || fail "left: $(ls -A $DATA /etc/rhinoserve)"
rm -r "$DATA" /etc/rhinoserve
left=$(ls -d $BIN $DATA /etc/rhinoserve /opt/rhinoserve /var/lib/rhinoserve* /var/lib/private/rhinoserve* /etc/systemd/system/rhinoserve* 2>/dev/null || true)
[ -z "$left" ] && pass "nothing is left" || fail "left behind: $left"

if [ -z "${SERVEIT_BIN:-}" ]; then
  echo; echo "all install checks passed (the move from serveit was not tested: set SERVEIT_BIN)"
  exit 0
fi

# ---- a real serveit server, moved over ----
echo "move from serveit"
install -m 0755 "$SERVEIT_BIN" /usr/local/bin/serveit
mkdir -p /etc/serveit && echo keep >/etc/serveit/note
cat >/etc/systemd/system/serveit.service <<EOF2
[Service]
Environment=HOME=/root SERVEIT_LOG_MAX_MB=20
ExecStart=/usr/local/bin/serveit serve --bind 127.0.0.1:8080 --proxy-bind 0.0.0.0:80
Restart=on-failure
KillMode=process
[Install]
WantedBy=multi-user.target
EOF2
systemctl daemon-reload
printf 'password123' | serveit init --username admin --password-stdin >/dev/null
systemctl enable --quiet --now serveit
for _ in $(seq 1 50); do [ "$(curl -s "$BASE/healthz")" = ok ] && break; sleep 0.2; done
login && deploy_app && visitor_gets_app && pass "serveit runs an app, in unit serveit-$DEPLOY" || fail "the old server does not work"
systemctl is-active --quiet "serveit-$DEPLOY" || fail "no old app unit"
# The app is a program called serveit, with settings a server would take. Now it is also the older process.
systemctl restart serveit
for _ in $(seq 1 50); do [ "$(curl -s "$BASE/healthz")" = ok ] && break; sleep 0.2; done
APP_PID=$(main_pid "serveit-$DEPLOY")
[ "$(basename "$(readlink "/proc/$APP_PID/exe")")" = serveit ] && tr '\0' '\n' <"/proc/$APP_PID/environ" | has '^SERVEIT_DATA_DIR=' && [ "$APP_PID" -lt "$(main_pid serveit)" ] || fail "the app does not pass for serveit: $(readlink "/proc/$APP_PID/exe")"

if "$WORK/v1" install --no-swap >"$WORK/out" 2>&1 </dev/null; then fail "a plain install went ahead next to serveit"; fi
check "a plain install points to --from-serveit" has '--from-serveit' <"$WORK/out"
if "$WORK/v1" serve --bind 127.0.0.1:9998 >"$WORK/out" 2>&1 </dev/null; then fail "started next to serveit's data"; fi
has '--from-serveit' <"$WORK/out" && [ ! -e "$DATA" ] && pass "so does starting the new program, and it creates no database" || fail "no pointer, or $DATA was created"

# First with something that stops the new service from starting.
mkdir -p /etc/systemd/system/rhinoserve.service.d
printf '[Service]\nExecStartPre=/bin/false\n' >/etc/systemd/system/rhinoserve.service.d/fail.conf
if "$WORK/v1" install --from-serveit --no-swap >"$WORK/out" 2>&1 </dev/null; then fail "the move worked although the service cannot start"; fi
cat "$WORK/out"
systemctl is-active --quiet serveit && systemctl is-enabled --quiet serveit && [ -s /srv/serveit/serveit.db ] && [ ! -L /srv/serveit ] && [ ! -e "$DATA" ] && [ ! -e "$BIN" ] && login && visitor_gets_app && systemctl is-active --quiet "serveit-$DEPLOY" \
  && pass "after a failed move serveit is back with its data, sign-in and app" || fail "serveit was not put back"
rm -r /etc/systemd/system/rhinoserve.service.d

"$WORK/v1" install --from-serveit --no-swap >"$WORK/out" 2>&1 </dev/null & KILLED=$!
for _ in $(seq 1 6000); do [ -L /srv/serveit ] && break; sleep 0.01; done
kill -9 $KILLED; wait $KILLED 2>/dev/null || true
[ -d "$DATA/moving" ] && pass "a move that is killed halfway leaves a folder that says so" || fail "not cut short: $(ls -A $DATA)"
"$WORK/v1" install --from-serveit --no-swap >"$WORK/out" 2>&1 </dev/null || fail "the move failed"
cat "$WORK/out"
healthy && login && [ ! -e "$DATA/moving" ] && pass "running it again finishes it: Rhino Serve runs with the same account" || fail "not running, or other data"
[ -s "$DATA/previous/serveit.db" ] && has "$DATA/previous/serveit.db. The secrets in it are not encrypted. The move was cut short" <"$WORK/out" && pass "it says where the old database is, and that updates do not delete it" || fail "the old database: $(ls -la $DATA/previous)"
! grep -q 'evil\|127.0.0.1:9"' /etc/rhinoserve/rhinoserve.env && pass "with the settings of serveit, not those of the app that is called serveit" || fail "the app's settings: $(cat /etc/rhinoserve/rhinoserve.env)"
visitor_gets_app && systemctl is-active --quiet "rhinoserve-$DEPLOY" && pass "the app answers again, though it contains its old full path" || fail "the app did not come back"
! systemctl is-active --quiet serveit && ! systemctl is-enabled --quiet serveit && [ -z "$(systemctl list-units --plain --no-legend 'serveit*')" ] && pass "serveit is off and stays off" || fail "serveit is still there"
[ "$(readlink /srv/serveit)" = "$DATA" ] && [ ! -e "$DATA/serveit.db" ] && grep -q 'RHINOSERVE_LOG_MAX_MB="20"' /etc/rhinoserve/rhinoserve.env && [ "$(cat /etc/rhinoserve/note)" = keep ] && [ "$(getent passwd "sv-$ID" | cut -d: -f6)" = "$DATA/projects/$ID/home" ] \
  && pass "data, settings and user homes have their new names" || fail "something kept its old name: $(cat /etc/rhinoserve/rhinoserve.env; ls -la /srv $DATA)"
before=$(main_pid rhinoserve)
"$BIN" install --from-serveit >"$WORK/out" 2>&1 </dev/null && [ "$(main_pid rhinoserve)" = "$before" ] && pass "running it again changes nothing" || fail "the second move did something"

git -C "$WORK/app" rm -q rhinoserve.toml && git -C "$WORK/app" -c user.name=t -c user.email=t@example.com commit -q -m "only the old file"
D=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$ID/deploy" | json "d['deploy_id']")
for _ in $(seq 1 60); do case "$(api "/api/v1/deploys/$D" | json "d['status']")" in live | failed) break ;; esac; sleep 0.5; done
check "a deploy with only serveit.toml says to rename it" has 'Rename it to rhinoserve.toml' < <(api "/projects/$ID/deploys/$D/log")

echo
echo "all install checks passed, the move from serveit included"
