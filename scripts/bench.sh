#!/usr/bin/env bash
# Measures rhinoserve's own resource use and proxy overhead, so changes can be compared.
#
#   scripts/bench.sh [label]          # builds release binaries, writes bench-<label>.json
#
# What it reports:
#   idle      rhinoserve's memory (RSS) and CPU with deployed apps and nothing happening
#   proxy     throughput and latency of an app reached through the proxy vs directly, plus the
#             CPU and memory rhinoserve used to proxy it
#   static    the same for a static site served by rhinoserve itself
#   dashboard how fast the dashboard's HTML pages render under load
#
# Numbers from a laptop (or from Docker Desktop) are indicative, not absolute: compare runs of
# the same machine. Knobs: IDLE_SECS (default 60), RUN_SECS (10), CONNS (64).
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

cd "$(dirname "$0")/.."
LABEL="${1:-run}"
IDLE_SECS="${IDLE_SECS:-60}"
RUN_SECS="${RUN_SECS:-10}"
CONNS="${CONNS:-64}"
cargo build --release -q -p rhinoserve -p rhinoserve-bench
# RHINOSERVE_BIN lets you measure a previously built binary (for before/after comparisons).
RHINOSERVE="${RHINOSERVE_BIN:-$PWD/target/release/rhinoserve}"
BENCH="$PWD/target/release/rhinoserve-bench"
WORK="${WORK:-$(mktemp -d)}"
PORT="${PORT:-19300}"
PPORT=$((PORT + 1000))
DATA="$WORK/data"
JAR="$WORK/jar"
BASE="http://127.0.0.1:$PORT"
OUT="$PWD/bench-$LABEL.json"
SPID=""
trap '[ -n "$SPID" ] && kill "$SPID" 2>/dev/null || true; wait 2>/dev/null || true' EXIT

json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
cpu_secs() { # seconds of CPU time used so far by a pid, from ps's cumulative TIME column
  ps -o time= -p "$1" | python3 -c "
import sys
t = sys.stdin.read().strip()
days, _, rest = t.rpartition('-')
parts = [float(x) for x in rest.split(':')]
secs = 0.0
for p in parts: secs = secs * 60 + p
print(secs + (float(days) * 86400 if days else 0))"
}
rss_kb() { ps -o rss= -p "$1" | tr -d ' '; }

echo "label: $LABEL   binaries: $(ls -la "$RHINOSERVE" | awk '{print $5}') bytes (rhinoserve)"
mkdir -p "$WORK/app" "$WORK/site"

# ---- fixtures: an app that is the (very fast) bench server, and a static site ----
git -C "$WORK/app" init -q -b main
cat >"$WORK/app/rhinoserve.toml" <<EOF
[app]
start = "$BENCH serve --port \$PORT --body v1"
health = "/"
EOF
git -C "$WORK/app" add -A && git -C "$WORK/app" -c user.name=b -c user.email=b@b commit -q -m app
git -C "$WORK/site" init -q -b main
echo "<h1>static</h1>" >"$WORK/site/index.html"
git -C "$WORK/site" add -A && git -C "$WORK/site" -c user.name=b -c user.email=b@b commit -q -m site

printf 'bench-password' | "$RHINOSERVE" --dev --data-dir "$DATA" init --username admin --password-stdin >/dev/null
# Defaults on purpose: this is what a real install does when idle.
"$RHINOSERVE" --dev --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" \
  ${RHINOSERVE_FLAGS:-} </dev/null >"$WORK/server.log" 2>&1 &
SPID=$!
for _ in $(seq 1 50); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=bench-password' "$BASE/login"

create() { curl -s -b "$JAR" -o /dev/null -d "name=$1&repo_url=$2&branch=main" "$BASE/projects"
  curl -s -b "$JAR" "$BASE/api/v1/projects" | json "[p['id'] for p in d if p['name']=='$1'][0]"; }
deploy() { # id -> waits for live, prints the direct port
  local did; did=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$1/deploy" | json "d['deploy_id']")
  for _ in $(seq 1 120); do
    st=$(curl -s -b "$JAR" "$BASE/api/v1/deploys/$did" | json "d['status']")
    [ "$st" = live ] && break; [ "$st" = failed ] && { echo "deploy failed"; cat "$WORK/server.log"; exit 1; }; sleep 0.5
  done
  curl -s -b "$JAR" "$BASE/api/v1/deploys/$did" | json "d['port']"
}
APP=$(create app "$WORK/app"); SITE=$(create site "$WORK/site")
curl -s -b "$JAR" -o /dev/null -d 'domains=app.localhost' "$BASE/projects/$APP/domains"
curl -s -b "$JAR" -o /dev/null -d 'domains=site.localhost' "$BASE/projects/$SITE/domains"
APPPORT=$(deploy "$APP"); deploy "$SITE" >/dev/null
sleep 3

run() { # name, bench args... -> runs the load, records rhinoserve's CPU/RSS during it
  local name="$1"; shift
  local c0 t0 peak=0 r
  c0=$(cpu_secs "$SPID"); t0=$(python3 -c 'import time; print(time.time())')
  "$BENCH" "$@" >"$WORK/$name.json" &
  local bp=$!
  while kill -0 "$bp" 2>/dev/null; do
    r=$(rss_kb "$SPID"); [ "$r" -gt "$peak" ] && peak=$r; sleep 0.5
  done
  wait "$bp"
  local c1 t1; c1=$(cpu_secs "$SPID"); t1=$(python3 -c 'import time; print(time.time())')
  python3 - "$WORK/$name.json" "$c0" "$c1" "$t0" "$t1" "$peak" "$name" >>"$WORK/results.txt" <<'EOF'
import sys, json
d = json.load(open(sys.argv[1])); c0, c1, t0, t1, peak = map(float, sys.argv[2:7]); name = sys.argv[7]
wall = t1 - t0
cpu = c1 - c0
done = max(d['completed'], 1)
row = {'name': name, 'rps': d['rps'], 'p50_ms': d['p50_ms'], 'p99_ms': d['p99_ms'], 'errors': d['errors'],
       'non2xx': d['completed'] - d['s2xx'], 'rhinoserve_cpu_pct': round(cpu / wall * 100, 1),
       'rhinoserve_cpu_us_per_req': round(cpu / done * 1e6, 1), 'rhinoserve_peak_rss_mb': round(peak / 1024, 1)}
print(json.dumps(row))
EOF
}
: >"$WORK/results.txt"

# ---- idle: apps deployed, no traffic, default intervals ----
echo "idle for ${IDLE_SECS}s ..."
c0=$(cpu_secs "$SPID"); peak=0; total=0; n=0
for _ in $(seq 1 $((IDLE_SECS / 5))); do
  sleep 5; r=$(rss_kb "$SPID"); [ "$r" -gt "$peak" ] && peak=$r; total=$((total + r)); n=$((n + 1))
done
c1=$(cpu_secs "$SPID")
IDLE=$(python3 -c "print(round(($c1 - $c0) / $IDLE_SECS * 100, 3), round($total / $n / 1024, 1), round($peak / 1024, 1))")
echo "idle: cpu% / avg rss MB / peak rss MB = $IDLE"

# ---- throughput ----
echo "running load ($CONNS connections, ${RUN_SECS}s each) ..."
"$BENCH" --addr "127.0.0.1:$APPPORT" -c "$CONNS" -d 2 >/dev/null              # warm up
"$BENCH" --addr "127.0.0.1:$APPPORT" -c "$CONNS" -d "$RUN_SECS" >"$WORK/direct.json"
run proxy_app --addr "127.0.0.1:$PPORT" --host app.localhost -c "$CONNS" -d "$RUN_SECS"
run proxy_static --addr "127.0.0.1:$PPORT" --host site.localhost -c "$CONNS" -d "$RUN_SECS"
# The dashboard: an authenticated page render per request.
COOKIE=$(awk '/rhinoserve_session/ {print $7}' "$JAR")
run dashboard --addr "127.0.0.1:$PORT" --path / -c 16 -d "$RUN_SECS" --header "Cookie: rhinoserve_session=$COOKIE"
run project_page --addr "127.0.0.1:$PORT" --path "/projects/$APP" -c 16 -d "$RUN_SECS" --header "Cookie: rhinoserve_session=$COOKIE"

python3 - "$WORK/direct.json" "$WORK/results.txt" "$OUT" "$LABEL" "$IDLE" <<'EOF'
import sys, json
direct = json.load(open(sys.argv[1]))
rows = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
idle = sys.argv[5].split()
out = {'label': sys.argv[4], 'idle': {'cpu_pct': float(idle[0]), 'avg_rss_mb': float(idle[1]), 'peak_rss_mb': float(idle[2])},
       'direct_app': {'rps': direct['rps'], 'p50_ms': direct['p50_ms'], 'p99_ms': direct['p99_ms']}, 'runs': rows}
json.dump(out, open(sys.argv[3], 'w'), indent=1)
print()
print(f"{'':16}{'req/s':>10}{'p50 ms':>9}{'p99 ms':>9}{'non-2xx':>9}{'cpu %':>8}{'µs cpu/req':>12}{'peak MB':>9}")
print(f"{'app (direct)':16}{direct['rps']:>10.0f}{direct['p50_ms']:>9.3f}{direct['p99_ms']:>9.3f}")
for r in rows:
    print(f"{r['name']:16}{r['rps']:>10.0f}{r['p50_ms']:>9.3f}{r['p99_ms']:>9.3f}{r['non2xx']:>9}{r['rhinoserve_cpu_pct']:>8}{r['rhinoserve_cpu_us_per_req']:>12}{r['rhinoserve_peak_rss_mb']:>9}")
print(f"\nidle: {idle[0]}% CPU, {idle[1]} MB average RSS, {idle[2]} MB peak   (written to {sys.argv[3]})")
EOF
