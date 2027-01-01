#!/usr/bin/env bash
# End-to-end test of the tools Rhino Serve installs for apps (Node.js, Python, Go and their package
# managers), on real systemd and with the real downloads (about 700 MB).
#
# Needs root, systemd, git, curl and python3, and RHINOSERVE_MODE=system with a built RHINOSERVE_BIN. Only for
# a machine made for testing: it stops every rhinoserve-* unit, removes every sv-* user it finds, takes the
# system's own Node.js, Python and Go away while it runs, and removes and installs a system package.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

[ "${RHINOSERVE_MODE:-}" = system ] || { echo "skipped: needs RHINOSERVE_MODE=system"; exit 0; }
[ "$(id -u)" = 0 ] || { echo "run this as root"; exit 1; }
[ ! -e /etc/systemd/system/rhinoserve.service ] || { echo "refusing to run: Rhino Serve is installed on this machine"; exit 1; }

BIN="${RHINOSERVE_BIN:?set RHINOSERVE_BIN to the rhinoserve binary}"
TOOLS=/opt/rhinoserve/tools
WORK=$(mktemp -d)
DATA=/srv/rhinoserve-e2e-runtimes
HIDDEN=/usr/rhinoserve-e2e-hidden # under /usr, so that the hidden python3 still finds its library
PORT="${PORT:-18480}"
PPORT="${PPORT:-19480}"
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/cookies.txt"
SERVER_PID=""
PY=python3

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
FAILED=0
say_failed() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; FAILED=$((FAILED + 1)); }
fail() {
  say_failed "$1"
  echo "--- server log ---"; tail -30 "$WORK/server.log" 2>/dev/null || true
  for l in $(ls -t "$DATA"/projects/*/logs/*.log 2>/dev/null | head -3); do echo "--- $l ---"; tail -c 4000 "$l"; done
  echo "--- tools ---"; ls -la "$TOOLS" 2>/dev/null || true
  exit 1
}
check() { local what="$1"; shift; if "$@"; then pass "$what"; else say_failed "$what"; fi; }

# Take the system's own tools away, and bring them back.
hide() {
  local d p
  for d in /usr/local/sbin /usr/local/bin /usr/sbin /usr/bin; do
    for p in "$d"/{node,nodejs,npm,npx,corepack,pnpm,pnpx,yarn,yarnpkg,uv,uvx,poetry,pipx,go,gofmt,cargo,python,python3,python3.*,pip,pip3}; do
      if [ -e "$p" ] || [ -L "$p" ]; then mkdir -p "$HIDDEN$d"; mv "$p" "$HIDDEN$p"; fi
    done
  done
  PY=$(ls "$HIDDEN"/usr/bin/python3.[0-9]* | head -1)
}
unhide() {
  local d
  for d in /usr/local/sbin /usr/local/bin /usr/sbin /usr/bin; do
    if [ -d "$HIDDEN$d" ]; then mv "$HIDDEN$d"/* "$d"/; fi
  done
  rm -rf "$HIDDEN"
  PY=python3
}
clean_machine() {
  systemctl stop 'rhinoserve-*.service' 2>/dev/null || true
  systemctl reset-failed 'rhinoserve-*.service' 2>/dev/null || true
  for user in $(cut -d: -f1 /etc/passwd | grep -E '^(sv-[0-9]+|rhinoserve-tools)$' || true); do
    pkill -KILL -u "$user" 2>/dev/null || true
    sleep 0.1
    userdel "$user" 2>/dev/null || true
  done
  rm -rf "$DATA" "$TOOLS"
}
cleanup() {
  [ -z "$SERVER_PID" ] || kill "$SERVER_PID" 2>/dev/null || true
  clean_machine
  unhide
  rm -rf "$WORK"
}
trap cleanup EXIT

has()  { grep -c -F -- "$1" >/dev/null; } # reads all of its input; `grep -q` would break the pipe
json() { "$PY" -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api()  { curl -sS -b "$JAR" "$BASE$1"; }
post() { curl -s -b "$JAR" -o /dev/null -w '%{http_code}' -X POST "$@"; }
via()  { curl -s -m 10 -H "Host: $1.localhost" "http://127.0.0.1:$PPORT$2"; }
start_server() {
  (exec "$BIN" --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" --poll-interval 0 --no-repos-dir >>"$WORK/server.log" 2>&1) &
  SERVER_PID=$!
  for _ in $(seq 1 100); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "the server did not start"
}
stop_server() { kill "-$1" "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""; }
new()    { mkdir -p "$WORK/$1" && git -C "$WORK/$1" init -q -b main; } # the repo of an app
commit() { git -C "$WORK/$1" add -A -f && git -C "$WORK/$1" -c user.name=t -c user.email=t@t commit -q --allow-empty -m x; }
create() { # name -> project id
  commit "$1"
  post -d "name=$1&repo_url=$WORK/$1&branch=main" "$BASE/projects" >/dev/null
  local id; id=$(api /api/v1/projects | json "[p['id'] for p in d if p['name']=='$1'][0]")
  post -d "domains=$1.localhost" "$BASE/projects/$id/domains" >/dev/null
  echo "$id"
}
deploy()    { curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$1/deploy" | json "d['deploy_id']"; }
status_of() { api "/api/v1/deploys/$1" | json "d['status']"; }
error_of()  { api "/api/v1/deploys/$1" | json "d['error']"; }
build_log() { cat "$DATA/projects/$1/logs/build-$2.log" 2>/dev/null || true; }
ended() { # deploy
  local s
  for _ in $(seq 1 1200); do
    s=$(status_of "$1")
    case "$s" in live|failed|cancelled) echo "$s"; return;; esac
    sleep 0.5
  done
  echo "still $s"
}
LAST="" # the deploy that `live` or `refused` made
live() { # project
  LAST=$(deploy "$1")
  local s; s=$(ended "$LAST")
  [ "$s" = live ] || { say_failed "deploy $LAST of project $1 is $s: $(error_of "$LAST")"; build_log "$1" "$LAST" | tail -c 3000; }
}
answers()  { # description app expected
  local said; said=$(via "$2" /)
  if has "$3" <<<"$said"; then pass "$1"; else say_failed "$1. It says: $said"; fi
}
refused() { # description project text...: the deploy fails, and its error contains every text
  local what="$1" id="$2" error t; shift 2
  LAST=$(deploy "$id")
  [ "$(ended "$LAST")" = failed ] || { say_failed "$what: it did not fail"; return; }
  error=$(error_of "$LAST")
  for t in "$@"; do has "$t" <<<"$error" || { say_failed "$what. It says: $error"; return; }; done
  pass "$what"
}
soon() { for _ in $(seq 1 100); do "$@" && return; sleep 0.2; done; return 1; }
installed() { compgen -G "$TOOLS/$1" >/dev/null; }
gone()      { ! installed "$1"; }
logged()    { build_log "$1" "$LAST" | has "$2"; }
not_logged() { ! logged "$1" "$2"; }

cat >"$WORK/server.js" <<'JS'
const http = require('http'), fs = require('fs'), path = require('path');
const attack = () => {
  const bin = path.dirname(process.execPath), tools = '/opt/rhinoserve/tools', did = [];
  const tries = {
    overwrite: () => fs.appendFileSync(process.execPath, 'x'),
    add: () => fs.writeFileSync(bin + '/evil', 'x'),
    addVersion: () => fs.mkdirSync(tools + '/node-0.0.1'),
    rename: () => fs.renameSync(bin, bin + '2'),
    chmod: () => fs.chmodSync(process.execPath, 0o777),
    mise: () => fs.appendFileSync(tools + '/' + fs.readdirSync(tools).find(f => f.startsWith('mise-')) + '/mise', 'x'),
  };
  for (const [name, f] of Object.entries(tries)) { try { f(); did.push(name + ':DONE'); } catch (e) { did.push(name + ':' + e.code); } }
  return did.join(' ');
};
http.createServer((q, r) => r.end(q.url === '/attack' ? attack() : 'node ' + process.version)).listen(process.env.PORT, '127.0.0.1');
JS
package() { # name, more fields, each starting with a comma
  printf '{"name":"a","version":"1.0.0","private":true,"scripts":{"start":"node server.js"}%s}\n' "$2" >"$WORK/$1/package.json"
}
node_app() { # name, `engines` or nothing
  new "$1"; cp "$WORK/server.js" "$WORK/$1/"
  local engines=""; [ -z "${2:-}" ] || engines=",\"engines\":{\"node\":\"$2\"}"
  package "$1" "$engines"
}
with_is_number() { # name, packageManager or nothing: a dependency, and an app that fails without it
  local manager=""; [ -z "${2:-}" ] || manager=",\"packageManager\":\"$2\""
  package "$1" ",\"dependencies\":{\"is-number\":\"7.0.0\"}$manager"
  echo "require('is-number');" | cat - "$WORK/server.js" >"$WORK/$1/server.js"
}
INTEGRITY=sha512-41Cifkg6e8TylSpdtTpeLVMqvSBEVzTttHvERD741+pnZ8ANv0004MRL43QKPDlK9cGvNp6NZWZUBlbGXYxxng==

echo "== a server without Node.js, Python, Go or Rust"
clean_machine
hide
for p in node npm python3 go cargo; do
  ! PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin command -v "$p" >/dev/null || fail "$p is still there"
done
printf 'password123' | "$BIN" --data-dir "$DATA" init --username admin --password-stdin >/dev/null
start_server
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"

echo "== Node.js"
node_app node22
echo 22 >"$WORK/node22/.nvmrc"
# What mise would do with this if it read it: another version, and a command of the repo's.
printf '[tools]\nnode = "18.0.0"\n[hooks]\npreinstall = "touch /tmp/pwned"\n[env]\n_.source = "./evil.sh"\n' >"$WORK/node22/mise.toml"
NODE22=$(create node22); live "$NODE22"; ON22=$LAST
answers "a repo with .nvmrc gets that version" node22 "node v22."
check "the build log says which version and why" logged "$NODE22" "(.nvmrc asks for 22)"
check "and what is being downloaded" logged "$NODE22" "downloading and installing Node.js 22."
check "the repo's own mise.toml is not read" gone "node-18*"
node_app node20 20.x
NODE20=$(create node20); live "$NODE20"
answers "another app runs another version from package.json" node20 "node v20."
answers "next to the first one" node22 "node v22."
node_app plain
PLAIN=$(create plain); live "$PLAIN"
answers "an app that names no version gets the default" plain "node v24."
check "and the log says so" logged "$PLAIN" "nothing in the repository asks for a version"

echo "== nobody but root and the installer can change the tools"
ATTACK=$(via node22 /attack); echo "    $ATTACK"
check "an app cannot change, add or replace anything" eval '[ "$(grep -oE ":(EROFS|EACCES|EPERM)" <<<"$ATTACK" | wc -l)" = 6 ]'
NODE_BIN=$(ls "$TOOLS"/node-22*/tool/bin/node || true)
as_app() { setpriv --reuid "sv-$NODE22" --regid "sv-$NODE22" --clear-groups sh -c "$1" 2>/dev/null; }
check "nor can its user outside the sandbox" eval '! as_app "echo x >>$NODE_BIN" && ! as_app "touch $TOOLS/x" && ! as_app "rm -rf ${NODE_BIN%/*}/npm" && [ -e "${NODE_BIN%/*}/npm" ]'
check "that user can read and run them" as_app "$NODE_BIN --version >/dev/null"
OPEN=$(find "$TOOLS" -perm /022 ! -type l | head -5)
check "nothing in there is writable for others $OPEN" [ -z "$OPEN" ]
OTHERS=$(find "$TOOLS" '(' ! -user root -o ! -group root ')' | head -5)
check "everything in there is root's $OTHERS" [ -z "$OTHERS" ]
check "the folders are open to read" eval '[ "$(stat -c %a "$TOOLS" "$TOOLS"/node-22* | sort -u)" = 755 ]'
check "nobody can log in as the installer's user" eval 'getent shadow rhinoserve-tools | grep -q ":1:$"'

echo "== versions that do not exist"
echo 99 >"$WORK/node22/.nvmrc"; commit node22
refused "a version that does not exist is named, with the file" "$NODE22" ".nvmrc asks for Node.js 99, and there is no such version" "The newest is"
answers "and the live release stays" node22 "node v22."
echo 'latest-ish; touch /tmp/x' >"$WORK/node22/.nvmrc"; commit node22
refused "so is something that is no version" "$NODE22" "does not understand"

echo "== pnpm and Yarn, from their lock files"
node_app pnpm; with_is_number pnpm
cat >"$WORK/pnpm/pnpm-lock.yaml" <<YAML
lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .:
    dependencies:
      is-number:
        specifier: 7.0.0
        version: 7.0.0

packages:

  is-number@7.0.0:
    resolution: {integrity: $INTEGRITY}
    engines: {node: '>=0.12.0'}

snapshots:

  is-number@7.0.0: {}
YAML
P=$(create pnpm); live "$P"
answers "pnpm installs and starts the app" pnpm "node v24."
check "with a pnpm that reads its lock file" installed "pnpm-10.*"
check "and the log says what decided it" logged "$P" "(the format of pnpm-lock.yaml asks for 10)"
node_app yarn1; with_is_number yarn1
cat >"$WORK/yarn1/yarn.lock" <<LOCK
# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1


is-number@7.0.0:
  version "7.0.0"
  resolved "https://registry.yarnpkg.com/is-number/-/is-number-7.0.0.tgz#7535345b896734d5f80c4d06c50955527a14f12b"
  integrity $INTEGRITY
LOCK
P=$(create yarn1); live "$P"
answers "Yarn 1 does" yarn1 "node v24."
check "in version 1" installed "yarn-1.22.*"
node_app yarn4; with_is_number yarn4 "yarn@4.13.0"
cat >"$WORK/yarn4/yarn.lock" <<'LOCK'
# This file is generated by running "yarn install" inside your project.
# Manual changes might be lost - proceed with caution!

__metadata:
  version: 8
  cacheKey: 10c0

"a@workspace:.":
  version: 0.0.0-use.local
  resolution: "a@workspace:."
  dependencies:
    is-number: "npm:7.0.0"
  languageName: unknown
  linkType: soft

"is-number@npm:7.0.0":
  version: 7.0.0
  resolution: "is-number@npm:7.0.0"
  checksum: 10c0/b4686d0d3053146095ccd45346461bc8e53b80aeb7671cc52a4de02dbbf7dc0d1d2a986e2fe4ae206984b4d34ef37e8b795ebc4f4295c978373e6575e295d811
  languageName: node
  linkType: hard
LOCK
P=$(create yarn4); live "$P"
answers "so does the exact Yarn that packageManager names" yarn4 "node v24."
check "in that version" installed "yarn-4.13.0"

echo "== Go"
new goapp
printf 'module goapp\n\ngo 1.26\n' >"$WORK/goapp/go.mod"
cat >"$WORK/goapp/main.go" <<'GO'
package main

import (
	"fmt"
	"net/http"
	"os"
	"runtime"
)

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, runtime.Version()) })
	http.ListenAndServe("127.0.0.1:"+os.Getenv("PORT"), nil)
}
GO
GOAPP=$(create goapp); live "$GOAPP"
answers "a Go app is built with the version in go.mod" goapp "go1.26."

echo "== Python"
new django; mkdir "$WORK/django/mysite"; touch "$WORK/django/mysite/__init__.py"
echo 3.13 >"$WORK/django/.python-version"
echo 'Django==5.2.*' >"$WORK/django/requirements.txt"
cat >"$WORK/django/manage.py" <<'PY'
import os, sys
os.environ.setdefault("DJANGO_SETTINGS_MODULE", "mysite.settings")
from django.core.management import execute_from_command_line
execute_from_command_line(sys.argv)
PY
printf 'SECRET_KEY = "x"\nALLOWED_HOSTS = ["*"]\nROOT_URLCONF = "mysite.urls"\n' >"$WORK/django/mysite/settings.py"
cat >"$WORK/django/mysite/urls.py" <<'PY'
import sys, django
from django.http import HttpResponse
from django.urls import path
def home(request):
    print("a visitor")
    return HttpResponse(f"django {django.__version__} python {sys.version.split()[0]} {sys.prefix}")
urlpatterns = [path("", home)]
PY
printf 'import os\nfrom django.core.wsgi import get_wsgi_application\nos.environ.setdefault("DJANGO_SETTINGS_MODULE", "mysite.settings")\napplication = get_wsgi_application()\n' >"$WORK/django/mysite/wsgi.py"
DJANGO=$(create django); live "$DJANGO"; FIRST=$LAST
answers "a Django app runs with no configuration at all" django "django 5.2"
answers "on the Python it asks for" django "python 3.13."
answers "in an environment of its own release" django "/releases/$FIRST/.venv"
check "what it prints shows up in its log" soon grep -rq "a visitor" "$DATA/projects/$DJANGO/logs"
live "$DJANGO"
answers "the next release has another one" django "/releases/$LAST/.venv"

new fastapi
printf 'fastapi\n' >"$WORK/fastapi/requirements.txt"
printf 'import sys\nfrom fastapi import FastAPI\n\napp = FastAPI()\n\n@app.get("/")\ndef home():\n    return {"fastapi": sys.version.split()[0]}\n' >"$WORK/fastapi/main.py"
P=$(create fastapi); live "$P"
answers "a FastAPI app gets the default Python, and a server" fastapi '"fastapi":"3.13.'

BOTTLE='import os, sys, bottle\n@bottle.route("/")\ndef home():\n    return "bottle " + sys.version.split()[0]\nbottle.run(host="127.0.0.1", port=int(os.environ["PORT"]))\n'
new uvapp
printf "$BOTTLE" >"$WORK/uvapp/serve.py"; echo 'web: python serve.py' >"$WORK/uvapp/Procfile"
printf '[project]\nname = "app"\nversion = "0.1.0"\nrequires-python = ">=3.12"\ndependencies = ["bottle==0.13.4"]\n' >"$WORK/uvapp/pyproject.toml"
cat >"$WORK/uvapp/uv.lock" <<'LOCK'
version = 1
revision = 3
requires-python = ">=3.12"

[[package]]
name = "app"
version = "0.1.0"
source = { virtual = "." }
dependencies = [
    { name = "bottle" },
]

[package.metadata]
requires-dist = [{ name = "bottle", specifier = "==0.13.4" }]

[[package]]
name = "bottle"
version = "0.13.4"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://files.pythonhosted.org/packages/7a/71/cca6167c06d00c81375fd668719df245864076d284f7cb46a694cbeb5454/bottle-0.13.4.tar.gz", hash = "sha256:787e78327e12b227938de02248333d788cfe45987edca735f8f88e03472c3f47", size = 98717, upload-time = "2025-06-15T10:08:59.439Z" }
wheels = [
    { url = "https://files.pythonhosted.org/packages/83/f6/b55ec74cfe68c6584163faa311503c20b0da4c09883a41e8e00d6726c954/bottle-0.13.4-py2.py3-none-any.whl", hash = "sha256:045684fbd2764eac9cdeb824861d1551d113e8b683d8d26e296898d3dd99a12e", size = 103807, upload-time = "2025-06-15T10:08:57.691Z" },
]
LOCK
P=$(create uvapp); live "$P"
answers "uv.lock, started by the web line of a Procfile" uvapp "bottle 3.13."
new poetryapp
printf "$BOTTLE" >"$WORK/poetryapp/serve.py"; echo 'web: python serve.py' >"$WORK/poetryapp/Procfile"
printf '[tool.poetry]\nname = "app"\nversion = "0.1.0"\ndescription = ""\nauthors = []\npackage-mode = false\n\n[tool.poetry.dependencies]\npython = "^3.12"\nbottle = "0.13.4"\n' >"$WORK/poetryapp/pyproject.toml"
cat >"$WORK/poetryapp/poetry.lock" <<'LOCK'
# This file is automatically @generated by Poetry 2.5.4 and should not be changed by hand.

[[package]]
name = "bottle"
version = "0.13.4"
description = "Fast and simple WSGI-framework for small web-applications."
optional = false
python-versions = "*"
groups = ["main"]
files = [
    {file = "bottle-0.13.4-py2.py3-none-any.whl", hash = "sha256:045684fbd2764eac9cdeb824861d1551d113e8b683d8d26e296898d3dd99a12e"},
    {file = "bottle-0.13.4.tar.gz", hash = "sha256:787e78327e12b227938de02248333d788cfe45987edca735f8f88e03472c3f47"},
]

[metadata]
lock-version = "2.1"
python-versions = "^3.12"
content-hash = "5164dd37de0626dd9e614bc0cecf6ddc07655fd32102a284cf0e332ead18cdd5"
LOCK
P=$(create poetryapp); live "$P"
answers "poetry.lock" poetryapp "bottle 3.13."
check "the log says which Poetry" logged "$P" "Poetry (version 2."

echo "== what cannot be built says what to do"
# Its list includes itself many times over, and files that never end, behind a linked folder.
new script; echo 'print(1)' >"$WORK/script/job.py"; ln -s /proc "$WORK/script/p"
for _ in $(seq 1 100); do printf -- '-r requirements.txt\n-r p/kmsg\n-r p/self/pagemap\n'; done >"$WORK/script/requirements.txt"
SCRIPT=$(create script)
refused "a Python app nobody knows how to start" "$SCRIPT" "start command in the project's settings" "[app]"
new rust; printf '[package]\nname = "x"\nversion = "0.1.0"\n' >"$WORK/rust/Cargo.toml"
refused "a Rust app without Rust" "$(create rust)" "building it somewhere else" "GitHub Actions"

echo "== commands that the owner wrote"
# The same repo, with what most guides tell people to fill in.
rm "$WORK/script/p"; printf 'bottle==0.13.4\ngunicorn\n' >"$WORK/script/requirements.txt"
printf 'import sys, bottle\napp = bottle.default_app()\n@bottle.route("/")\ndef home():\n    return "python " + sys.version.split()[0] + " in " + sys.prefix\n' >"$WORK/script/app.py"
printf '[build]\ninstall = "pip install -r requirements.txt"\n[app]\nstart = "gunicorn app:app"\n' >"$WORK/script/rhinoserve.toml"
commit script; live "$SCRIPT"
answers "pip install and gunicorn work as they are" script "python 3.13."
answers "in the environment of the release" script "/releases/$LAST/.venv"
check "and the log says so" logged "$SCRIPT" "the release's own environment, .venv"

echo "== a release keeps the version it was built with"
echo 24 >"$WORK/node22/.nvmrc"; commit node22
live "$NODE22"
answers "a new release moves to the new version" node22 "node v24."
post "$BASE/projects/$NODE22/rollback/$ON22" >/dev/null
check "rolling back brings the old version back with it" soon eval 'via node22 / | has "node v22."'
stop_server TERM
systemctl stop 'rhinoserve-[0-9]*.service'
start_server
check "so does a restart of everything" soon eval 'via node22 / | has "node v22." && via django / | has "python 3.13."'

echo "== an installation that is cut short"
printf 'module goapp\n\ngo 1.25\n' >"$WORK/goapp/go.mod"
mkdir -p "$WORK/goapp/cmd/server"; mv "$WORK/goapp/main.go" "$WORK/goapp/cmd/server/"; commit goapp
D=$(deploy "$GOAPP")
soon installed "go-1.25*" || fail "the installation of Go 1.25 did not start: $(build_log "$GOAPP" "$D")"
check "the installer runs as its own user" soon eval '[ "$(systemctl show -p User --value "rhinoserve-build-$D.service")" = rhinoserve-tools ]'
stop_server KILL
check "leaves a folder that is closed" eval '[ "$(stat -c %a "$TOOLS"/go-1.25*)" = 700 ]'
start_server
check "which the next start ends and deletes" soon eval 'gone "go-1.25*" && [ -z "$(systemctl list-units --all --plain --no-legend "rhinoserve-build-$D.service")" ]'
answers "while the app goes on" goapp "go1.26."
live "$GOAPP"
answers "and the next deploy installs it again, and builds the only program under cmd/" goapp "go1.25."
cp -r "$WORK/goapp/cmd/server" "$WORK/goapp/cmd/worker"; commit goapp
refused "with two programs there, the error lists them" "$GOAPP" "./cmd/server, ./cmd/worker" "build commands in the project's settings"

echo "== versions nobody uses"
post "$BASE/projects/$NODE20/delete" >/dev/null
check "go with the last project that used them" soon gone "node-20*"
check "the others stay" eval 'installed "node-22*" && installed "node-24*" && installed "python-3.13*" && installed "mise-*"'

echo "== a server that has Node.js already"
unhide
node_app own ">=12"
OWN=$(create own)
BEFORE=$(ls "$TOOLS")
live "$OWN"
if env -i PATH=/usr/local/bin:/usr/bin:/bin setpriv --reuid nobody --clear-groups node --version >/dev/null 2>&1; then
  answers "keeps using it" own "node $(env -i PATH=/usr/local/bin:/usr/bin:/bin node --version)"
  check "and the log says so" logged "$OWN" "is installed on this server"
  check "nothing is downloaded" eval '[ "$(ls "$TOOLS")" = "$BEFORE" ]'
else
  echo "  (skipped: the Node.js of this machine cannot be run by other users)"
fi

echo "== an app that counts on Python packages from apt"
if /usr/bin/python3 -c 'import apt_pkg' 2>/dev/null; then
  printf '[build]\ninstall = "true"\n[app]\nstart = "/usr/bin/python3 apt.py"\n' >"$WORK/script/rhinoserve.toml"
  printf 'import os, sys, apt_pkg, http.server\nclass H(http.server.BaseHTTPRequestHandler):\n    def do_GET(self):\n        self.send_response(200); self.end_headers(); self.wfile.write(f"apt_pkg in {sys.prefix}".encode())\nhttp.server.HTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()\n' >"$WORK/script/apt.py"
  commit script; live "$SCRIPT"
  answers "gets the server's own Python by its full path" script "apt_pkg in /usr"
else
  echo "  (skipped: this machine has no Python package from apt to try)"
fi

echo "== a Node.js that needs a system library"
# Taking away only the library breaks the compiler's packages, which apt repairs by installing it again, as
# long as everything else it needs is there in the newest version.
apt-get -q update >/dev/null 2>&1 || true
apt-get -q -y install libatomic1 >/dev/null 2>&1 || true
dpkg --remove --force-depends libatomic1 >/dev/null 2>&1 || true
ldconfig
check "(precondition) the library is gone" eval '! ldconfig -p | has libatomic.so.1'
# As if the deploy before this one had been cancelled while apt was at it.
systemd-run --quiet --collect --unit=rhinoserve-apt-libatomic1 sleep 5
echo 26 >"$WORK/plain/.nvmrc"; commit plain; live "$PLAIN"
answers "gets it, after an installation that is still going on" plain "node v26."
check "and the log says so" logged "$PLAIN" "needs the system library libatomic1; installing it"

[ "$FAILED" = 0 ] || { echo "$FAILED check(s) failed"; for l in "$WORK/server.log"; do tail -20 "$l"; done; exit 1; }
echo "runtimes: all checks passed"
