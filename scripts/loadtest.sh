#!/usr/bin/env bash
# Load and behaviour tests for the proxy, rate limiting, request metrics and resource use.
#
#   scripts/loadtest.sh             dev mode, against a release build
#   RHINOSERVE_MODE=system ...         the real systemd runner (as root, on Linux)
#
# Every check states its pass criterion. Throughput figures are printed but not asserted, since
# they depend on the machine; what is asserted is behaviour that must hold on any machine:
# nothing is dropped or misrouted, the rate limit lets through the right number of requests, the
# counters equal what was sent, and memory does not grow with traffic.
set -euo pipefail
# Nothing of the developer's: Apple's Git asks the macOS keychain for every http(s) address, and stores there
# what worked. Rhino Serve passes this on to the Git it starts.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0

cd "$(dirname "$0")/.."
MODE="${RHINOSERVE_MODE:-dev}"
if [ -z "${RHINOSERVE_BIN:-}" ] || [ -z "${BENCH_BIN:-}" ]; then
  cargo build --release -q -p rhinoserve -p rhinoserve-bench
fi
RHINOSERVE="${RHINOSERVE_BIN:-$PWD/target/release/rhinoserve}"
BENCH="${BENCH_BIN:-$PWD/target/release/rhinoserve-bench}"
WORK="${1:-$(mktemp -d)}"
PORT="${PORT:-19400}"
PPORT=$((PORT + 1000))
BASE="http://127.0.0.1:$PORT"
JAR="$WORK/jar"
if [ "$MODE" = system ]; then DATA=/srv/rhinoserve-load; DEVARG=(); else DATA="$WORK/data"; DEVARG=(--dev); fi
SPID=""
trap '[ -n "$SPID" ] && kill "$SPID" 2>/dev/null || true; wait 2>/dev/null || true' EXIT
ulimit -n 8192 2>/dev/null || true

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- server log ---"; tail -30 "$WORK/server.log" 2>/dev/null || true; exit 1; }
note() { printf '  \033[2m....\033[0m %s\n' "$1"; }
has()  { grep -c -- "$1" >/dev/null; }
j() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
rss_kb() { ps -o rss= -p "$SPID" | tr -d ' '; }
check() { # description, python expression (true = pass)
  if [ "$(python3 -c "print(1 if ($2) else 0)")" = 1 ]; then pass "$1"; else fail "$1   [$2]"; fi
}
live() { api /api/v1/proxy/stats | j "[p for p in d['projects'] if p['name']=='$1'][0]['$2']"; }

echo "mode: $MODE   release binaries: $(ls -la "$RHINOSERVE" | awk '{printf "%.1f MB", $5/1048576}') rhinoserve"
mkdir -p "$WORK/app" "$WORK/open" "$WORK/site"
mkrepo() { # dir, extra rhinoserve.toml lines
  git -C "$1" init -q -b main
  printf '[app]\nstart = "%s serve --port $PORT --body %s"\nhealth = "/"\n%s' "$BENCH" "${3:-v1}" "$2" >"$1/rhinoserve.toml"
  git -C "$1" add -A && git -C "$1" -c user.name=t -c user.email=t@t commit -q -m init
}
mkrepo "$WORK/app" $'[app.rate_limit]\nrequests_per_second = 100\nburst = 200\n'
mkrepo "$WORK/open" ""
git -C "$WORK/site" init -q -b main && echo "<h1>site</h1>" >"$WORK/site/index.html"
git -C "$WORK/site" add -A && git -C "$WORK/site" -c user.name=t -c user.email=t@t commit -q -m site

printf 'load-password' | "$RHINOSERVE" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" init --username admin --password-stdin >/dev/null
"$RHINOSERVE" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" \
  --monitor-interval 2 --check-interval 2 --poll-interval 0 </dev/null >"$WORK/server.log" 2>&1 &
SPID=$!
for _ in $(seq 1 50); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=load-password' "$BASE/login"

create() { curl -s -b "$JAR" -o /dev/null -d "name=$1&repo_url=$2&branch=main" "$BASE/projects"
  api /api/v1/projects | j "[p['id'] for p in d if p['name']=='$1'][0]"; }
deploy() { local did; did=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$1/deploy" | j "d['deploy_id']")
  for _ in $(seq 1 240); do
    case "$(api "/api/v1/deploys/$did" | j "d['status']")" in live) echo "$did"; return;; failed) echo "deploy failed" >&2; cat "$WORK/server.log" >&2; exit 1;; esac
    sleep 0.5
  done
  echo "deploy timed out" >&2; exit 1; }
APP=$(create app "$WORK/app"); OPEN=$(create open "$WORK/open"); SITE=$(create site "$WORK/site")
for pair in "$APP:app.localhost" "$OPEN:open.localhost" "$SITE:site.localhost"; do
  curl -s -b "$JAR" -o /dev/null -d "domains=${pair#*:}" "$BASE/projects/${pair%%:*}/domains"
done
D_APP=$(deploy "$APP"); D_OPEN=$(deploy "$OPEN"); deploy "$SITE" >/dev/null
sleep 3

bench() { "$BENCH" "$@"; }
field() { python3 -c "import sys,json; print(json.loads(sys.argv[1])['$2'])" "$1"; }

# =====================================================================================
echo "idle footprint"
c0=$(ps -o time= -p "$SPID" | python3 -c "
import sys; t=sys.stdin.read().strip(); p=[float(x) for x in t.split(':')]; s=0
for x in p: s=s*60+x
print(s)")
sleep 20
c1=$(ps -o time= -p "$SPID" | python3 -c "
import sys; t=sys.stdin.read().strip(); p=[float(x) for x in t.split(':')]; s=0
for x in p: s=s*60+x
print(s)")
IDLE_RSS=$(( $(rss_kb) / 1024 ))
IDLE_CPU=$(python3 -c "print(round(($c1 - $c0) / 20 * 100, 2))")
note "idle with 3 apps deployed and 2s check/sample intervals: ${IDLE_CPU}% CPU, ${IDLE_RSS} MB RSS"
check "idle CPU stays under 2% even with checks and sampling every 2s" "$IDLE_CPU < 2"
check "idle memory stays under 100 MB" "$IDLE_RSS < 100"

# =====================================================================================
echo "correctness under concurrency (64 keep-alive connections, 8s)"
before=$(live open requests); bytes0=$(live open bytes_out)
R=$(bench --addr "127.0.0.1:$PPORT" --host open.localhost -c 64 -d 8)
note "$(field "$R" rps) req/s, p50 $(field "$R" p50_ms) ms, p99 $(field "$R" p99_ms) ms"
check "no request failed or was dropped (sent == completed, 0 errors)" "$(field "$R" errors) == 0 and $(field "$R" sent) == $(field "$R" completed)"
check "every response was a 200" "$(field "$R" s2xx) == $(field "$R" completed)"
sleep 1
after=$(live open requests); bytes1=$(live open bytes_out)
check "the proxy counted exactly the requests that were sent ($(field "$R" completed))" "$after - $before == $(field "$R" completed)"
check "bytes served are counted exactly (2 bytes x requests)" "$bytes1 - $bytes0 == 2 * $(field "$R" completed)"
check "nothing is left in flight" "$(live open inflight) == 0"
check "connections were reused (far fewer connects than requests)" "$(field "$R" connects) <= 64"

# =====================================================================================
echo "rate limiting: 100 req/s per client, burst 200"
sleep 3   # let the bucket refill to its burst
L0=$(live app limited)
R=$(bench --addr "127.0.0.1:$PPORT" --host app.localhost -c 16 -d 10 -r 400)
OK=$(field "$R" s2xx); LIM=$(field "$R" s4xx)
note "offered 400/s for 10s ($(field "$R" sent) requests): $OK allowed, $LIM rejected"
check "allowed = burst + rate x time = 200 + 100x10 = 1200 (+-6%)" "1128 <= $OK <= 1272"
check "everything not allowed was a 429 (none lost, none 5xx)" "$OK + $LIM == $(field "$R" completed) and $(field "$R" s5xx) == 0 and $(field "$R" errors) == 0"
check "every 429 carries Retry-After" "$(field "$R" retry_after) == $LIM"
sleep 1
check "the limiter counter matches the 429s clients saw" "$(live app limited) - $L0 == $LIM"
sleep 3
R=$(bench --addr "127.0.0.1:$PPORT" --host app.localhost -n 150 -c 1)
check "after a pause the burst is available again (150 rapid requests, all allowed)" "$(field "$R" s2xx) == 150"
sleep 3
R=$(bench --addr "127.0.0.1:$PPORT" --host app.localhost -c 8 -d 5 -r 400 --header 'X-Forwarded-For: 9.9.9.9')
check "a forged X-Forwarded-For does not get around the limit (allowed ~700, not 2000)" "$(field "$R" s2xx) <= 760 and $(field "$R" s4xx) > 0"
sleep 3
if bench --addr "127.0.0.1:$PPORT" --host open.localhost --bind 127.0.0.2 -n 1 | has '"errors":0'; then
  bench --addr "127.0.0.1:$PPORT" --host app.localhost -c 8 -d 7 -r 400 >"$WORK/blast.json" &
  BLAST=$!
  sleep 3
  R=$(bench --addr "127.0.0.1:$PPORT" --host app.localhost --bind 127.0.0.2 -c 2 -d 3 -r 40)
  wait "$BLAST"
  check "a second client on another address is unaffected while the first is being limited (0 x 429)" "$(field "$R" s4xx) == 0 and $(field "$R" s2xx) == $(field "$R" completed) and $(field "$R" completed) > 0"
else
  note "SKIP per-client isolation: needs a second loopback address (127.0.0.2); it runs in the Linux container"
fi
check "unlimited projects are not limited (open.localhost: 5000 rapid requests, all allowed)" "$(field "$(bench --addr "127.0.0.1:$PPORT" --host open.localhost -n 5000 -c 16)" s4xx) == 0"

# =====================================================================================
echo "zero-downtime redeploy under load (32 connections, 1500 req/s)"
bench --addr "127.0.0.1:$PPORT" --host open.localhost -c 32 -d 18 -r 1500 >"$WORK/redeploy.json" &
LOAD=$!
sleep 4
sed -i.bak 's/--body v1/--body v2/' "$WORK/open/rhinoserve.toml" && rm "$WORK/open/rhinoserve.toml.bak"
git -C "$WORK/open" -c user.name=t -c user.email=t@t commit -q -am v2
OLD_PORT=$(api "/api/v1/deploys/$D_OPEN" | j "d['port']")
D_OPEN2=$(deploy "$OPEN")
wait "$LOAD"
R=$(cat "$WORK/redeploy.json")
note "$(field "$R" completed) requests across the swap, p99 $(field "$R" p99_ms) ms, max $(field "$R" max_ms) ms"
check "not one request failed or got an error status during the redeploy" "$(field "$R" errors) == 0 and $(field "$R" s2xx) == $(field "$R" completed) and $(field "$R" completed) == $(field "$R" sent)"
check "traffic is now served by the new release (v2)" "'$(curl -s -H 'Host: open.localhost' "http://127.0.0.1:$PPORT/")' == 'v2'"
if lsof -nP -iTCP:"$OLD_PORT" -sTCP:LISTEN >/dev/null 2>&1; then fail "the old release is still listening on $OLD_PORT"; else pass "the old release was stopped (port $OLD_PORT is free)"; fi

# =====================================================================================
echo "slow upstream and many connections"
( for _ in $(seq 1 12); do sleep 0.5; live open inflight; done | sort -n | tail -1 >"$WORK/peak-inflight" ) &
PEEK=$!
R=$(bench --addr "127.0.0.1:$PPORT" --host open.localhost --path '/delay?ms=300' -c 100 -d 5)
wait "$PEEK" 2>/dev/null || true
check "100 concurrent slow requests (300 ms each) all complete with 200s" "$(field "$R" errors) == 0 and $(field "$R" s2xx) == $(field "$R" completed) and $(field "$R" completed) > 500"
check "latency reflects the upstream delay, with little added queueing (p50 within 300-340 ms)" "300 <= $(field "$R" p50_ms) <= 340"
check "the in-flight gauge saw the concurrency (peak >= 50)" "$(cat "$WORK/peak-inflight") >= 50"
R=$(bench --addr "127.0.0.1:$PPORT" --host open.localhost -c 800 -d 5 -r 4000)
check "800 simultaneous connections: no errors, nothing dropped" "$(field "$R" errors) == 0 and $(field "$R" completed) == $(field "$R" sent)"

# =====================================================================================
echo "an upstream that dies"
if [ "$MODE" = system ]; then systemctl stop "rhinoserve-$D_OPEN2.service"
else kill -9 -- "-$(api "/api/v1/deploys/$D_OPEN2" | j "d['pid']")"; fi
sleep 1
U0=$(live open upstream_errors)
R=$(bench --addr "127.0.0.1:$PPORT" --host open.localhost -n 300 -c 8)
check "requests to a dead upstream fail fast with 502, not hang (300 x 502, p99 under 250 ms)" "$(field "$R" s5xx) == 300 and $(field "$R" errors) == 0 and $(field "$R" p99_ms) < 250"
sleep 1
check "the proxy counted them as upstream errors (+300)" "$(live open upstream_errors) - $U0 == 300"
check "other projects keep serving while one is down" "$(field "$(bench --addr "127.0.0.1:$PPORT" --host site.localhost -n 200 -c 4)" s2xx) == 200"
D_OPEN3=$(deploy "$OPEN")
R=$(bench --addr "127.0.0.1:$PPORT" --host open.localhost -n 300 -c 8)
check "after a redeploy the project serves normally again (300 x 200)" "$(field "$R" s2xx) == 300"

# =====================================================================================
echo "the dashboard itself under load"
COOKIE=$(awk '/rhinoserve_session/ {print $7}' "$JAR")
R=$(bench --addr "127.0.0.1:$PORT" --path / -c 16 -d 4 --header "Cookie: rhinoserve_session=$COOKIE")
note "dashboard: $(field "$R" rps) renders/s, p99 $(field "$R" p99_ms) ms"
check "the dashboard stays correct and fast under concurrent load (0 errors, all 200, p99 < 100 ms)" "$(field "$R" errors) == 0 and $(field "$R" s2xx) == $(field "$R" completed) and $(field "$R" p99_ms) < 100"
R=$(bench --addr "127.0.0.1:$PORT" --path "/projects/$APP" -c 16 -d 4 --header "Cookie: rhinoserve_session=$COOKIE")
note "project page: $(field "$R" rps) renders/s, p99 $(field "$R" p99_ms) ms"
check "so does a project page with charts (0 errors, p99 < 150 ms)" "$(field "$R" errors) == 0 and $(field "$R" s2xx) == $(field "$R" completed) and $(field "$R" p99_ms) < 150"
R=$(bench --addr "127.0.0.1:$PORT" --path /nope-not-a-page -c 4 -n 400)
check "unauthenticated and unknown pages stay cheap (400 x redirect/404, 0 errors)" "$(field "$R" errors) == 0"

# =====================================================================================
echo "memory does not grow with traffic"
bench --addr "127.0.0.1:$PPORT" --host open.localhost -n 200000 -c 64 >/dev/null
R1=$(( $(rss_kb) / 1024 ))
bench --addr "127.0.0.1:$PPORT" --host open.localhost -n 1000000 -c 64 >/dev/null
bench --addr "127.0.0.1:$PPORT" --host app.localhost -n 100000 -c 32 >/dev/null   # includes the limiter's buckets
sleep 3
R2=$(( $(rss_kb) / 1024 ))
note "RSS after 200k requests: ${R1} MB; after 1.3M more: ${R2} MB"
check "1.3 million more requests grew memory by under 15 MB (no per-request leak)" "$R2 - $R1 < 15"
check "no requests are still in flight" "$(live open inflight) == 0 and $(live app inflight) == 0"
# Only sockets on the ports clients connect to. The proxy deliberately keeps idle keep-alive
# connections to upstreams for 30 s, so those are not counted here.
ESTAB=$(lsof -nP -a -p "$SPID" -iTCP:"$PPORT" -iTCP:"$PORT" -sTCP:ESTABLISHED 2>/dev/null | tail -n +2 | wc -l | tr -d ' ' || true)
check "client connections were released (under 20 established sockets left)" "$ESTAB < 20"

# =====================================================================================
echo "recorded metrics equal what the proxy counted"
sleep 6   # a few 2-second sampling ticks with no traffic
for name in app open site; do
  id=$(api /api/v1/projects | j "[p['id'] for p in d if p['name']=='$name'][0]")
  recorded=$(api "/api/v1/projects/$id/metrics" | j "sum(p['req'] or 0 for p in d['points'])")
  counted=$(live "$name" requests)
  check "$name: sampled request total ($recorded) == live counter ($counted)" "$recorded == $counted"
  s5=$(api "/api/v1/projects/$id/metrics" | j "sum(p['s5xx'] or 0 for p in d['points'])")
  check "$name: sampled 5xx ($s5) == live 5xx ($(live "$name" s5xx))" "$s5 == $(live "$name" s5xx)"
done
check "unknown hosts were counted separately, not against any project" "$(api /api/v1/proxy/stats | j "d['unrouted']") == 0"
R=$(bench --addr "127.0.0.1:$PPORT" --host nobody.localhost -n 100 -c 4)
check "100 requests for an unknown host: all 404, counted as unrouted (+100)" "$(field "$R" s4xx) == 100 and $(api /api/v1/proxy/stats | j "d['unrouted']") == 100"
out=$(curl -s -b "$JAR" "$BASE/"); echo "$out" | has 'Requests · 24h' && echo "$out" | has 'Server errors' && echo "$out" | has 'Rate limited' \
  && pass "the dashboard shows the request metrics (requests, errors, rate limited)" || fail "dashboard lacks request metrics"
out=$(curl -s -b "$JAR" "$BASE/projects/$APP"); echo "$out" | has 'p95 latency' && echo "$out" | has '<svg' && echo "$out" | has 'Rate limited' \
  && pass "and so does the project page (latency, charts, rate-limited count)" || fail "project page lacks request metrics"

# =====================================================================================
echo "requests per route"
bench --addr "127.0.0.1:$PPORT" --host open.localhost --path /orders/11 -n 300 -c 8 >/dev/null
bench --addr "127.0.0.1:$PPORT" --host open.localhost --path /orders/222 -n 200 -c 8 >/dev/null
bench --addr "127.0.0.1:$PPORT" --host open.localhost --path /users/abc/profile -n 100 -c 4 >/dev/null
sleep 6
OPEN_ID=$(api /api/v1/projects | j "[p['id'] for p in d if p['name']=='open'][0]")
ROUTES=$(api "/api/v1/projects/$OPEN_ID/routes?hours=24")
check "two ids of /orders are one route with all 500 requests" "$(echo "$ROUTES" | j "[r['req'] for r in d['routes'] if r['route']=='GET /orders/:id'][0]") == 500"
check "a named path stays its own route (100 requests)" "$(echo "$ROUTES" | j "[r['req'] for r in d['routes'] if r['route']=='GET /users/abc/profile'][0]") == 100"
check "per-route totals add up to the project's counter (nothing lost or double counted)" \
  "$(echo "$ROUTES" | j "sum(r['req'] for r in d['routes'])") == $(live open requests)"
check "server errors per route add up to the project's 5xx counter" \
  "$(echo "$ROUTES" | j "sum(r['s5xx'] for r in d['routes'])") == $(live open s5xx)"
APP_ROUTES=$(api "/api/v1/projects/$APP/routes?hours=24")
check "rate-limited requests are attributed to routes and match the limiter counter" \
  "$(echo "$APP_ROUTES" | j "sum(r['limited'] for r in d['routes'])") == $(live app limited)"
out=$(curl -s -b "$JAR" "$BASE/projects/$OPEN_ID"); echo "$out" | has 'Routes' && echo "$out" | has '/orders/:id' \
  && pass "the project page lists the routes" || fail "project page lacks the routes table"

echo
echo "rhinoserve at the end:$(( $(rss_kb) / 1024 )) MB RSS after ~2.6 million requests"
echo "all load checks passed"
