#!/usr/bin/env bash
# End to end: the proxy, public ports, dashboard and webhook endpoint against slow and hostile
# clients, with the real limits (so it takes about a minute). Needs: git, curl, node, npm, python3.
# Usage: scripts/e2e/proxy.sh [workdir]
#
# RHINOSERVE_MODE=dev (default)  plain child processes; runs anywhere.
# RHINOSERVE_MODE=system         the real systemd runner; needs root + systemd + RHINOSERVE_BIN.
set -euo pipefail

MODE="${RHINOSERVE_MODE:-dev}"
if [ -n "${RHINOSERVE_BIN:-}" ]; then
  BIN="$RHINOSERVE_BIN"
else
  cd "$(dirname "$0")/../.."
  cargo build -q
  BIN="$PWD/target/debug/rhinoserve"
fi
DEVARG=()
[ "$MODE" = dev ] && DEVARG=(--dev)
WORK="${1:-$(mktemp -d)}"
PORT="${PORT:-28180}"
PPORT=$((PORT + 1))
XPORT=$((PORT + 2))   # a fixed public port
BASE="http://127.0.0.1:$PORT"
# Not under /tmp in system mode: units get a private /tmp and would not see the releases.
if [ "$MODE" = system ]; then DATA=/srv/rhinoserve-e2e-proxy; else DATA="$WORK/data"; fi
JAR="$WORK/jar"
SPID=""
PROJECTS=()

pass() { printf '  \033[32mPASS\033[0m %s\n' "$1"; }
fail() { printf '  \033[31mFAIL\033[0m %s\n' "$1"; echo "--- server log ---"; tail -40 "$WORK/server.log" 2>/dev/null || true; exit 1; }
cleanup() { # deletes the projects too, so that no unit or user is left behind in system mode
  for id in ${PROJECTS[@]+"${PROJECTS[@]}"}; do curl -s -m 20 -b "$JAR" -o /dev/null -X POST "$BASE/projects/$id/delete" || true; done
  [ -n "$SPID" ] && kill "$SPID" 2>/dev/null || true
  wait 2>/dev/null || true
}
trap cleanup EXIT
j() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)"; }
api() { curl -sS -b "$JAR" "$BASE$1"; }
code() { curl -s -m 20 -o /dev/null -w '%{http_code}' "$@" || true; }

start_server() { # [open files limit]
  ( [ -z "${1:-}" ] || ulimit -n "$1"
    exec "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" serve --bind "127.0.0.1:$PORT" --proxy-bind "127.0.0.1:$PPORT" \
      --poll-interval 0 </dev/null >>"$WORK/server.log" 2>&1 ) &
  SPID=$!
  for _ in $(seq 1 100); do curl -sf "$BASE/healthz" >/dev/null 2>&1 && return; sleep 0.1; done
  fail "server did not start"
}

echo "mode: $MODE   workdir: $WORK"
mkdir -p "$WORK/app"
echo '{"name":"fixture","version":"1.0.0","scripts":{"start":"node server.js"}}' >"$WORK/app/package.json"
cat >"$WORK/app/server.js" <<'JS'
const server = require('http').createServer((req, res) => {
  if (req.url === '/hang') return; // never answers
  res.setHeader('Set-Cookie', ['rhinoserve_session=from-app', 'mine=1']);
  res.end(JSON.stringify(req.headers.cookie ?? null));
});
server.on('upgrade', (req, socket) => {
  socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n');
  socket.on('data', (d) => socket.write(d));
  socket.on('error', () => {});
});
server.listen(process.env.PORT, '127.0.0.1');
JS
git -C "$WORK/app" init -q -b main
git -C "$WORK/app" add -A && git -C "$WORK/app" -c user.name=t -c user.email=t@t commit -q -m v1

printf 'password123' | "$BIN" ${DEVARG[@]+"${DEVARG[@]}"} --data-dir "$DATA" init --username admin --password-stdin >/dev/null
start_server
curl -s -c "$JAR" -o /dev/null -d 'username=admin&password=password123' "$BASE/login"
for name in one stuck; do
  curl -s -b "$JAR" -o /dev/null -d "name=$name&repo_url=$WORK/app&branch=main" "$BASE/projects"
  id=$(api /api/v1/projects | j "[p['id'] for p in d if p['name']=='$name'][0]")
  PROJECTS+=("$id")
  curl -s -b "$JAR" -o /dev/null -d "domains=$name.localhost" "$BASE/projects/$id/domains"
  did=$(curl -s -b "$JAR" -X POST "$BASE/api/v1/projects/$id/deploy" | j "d['deploy_id']")
  s=""; for _ in $(seq 1 240); do s=$(api "/api/v1/deploys/$did" | j "d['status']"); case "$s" in live|failed) break;; esac; sleep 0.5; done
  [ "$s" = live ] || { api "/projects/$id/deploys/$did/log"; fail "$name did not go live: $s"; }
done
ONE=${PROJECTS[0]}
[ "$(code -b "$JAR" -d "port=$XPORT" "$BASE/projects/$ONE/public-port")" = 200 ] || fail "could not open public port $XPORT"
pass "two apps are live, one of them on a public port as well"

# What these do needs real sockets, held open side by side.
python3 - "$PORT" "$PPORT" "$XPORT" "$ONE" <<'PY' || fail "see above"
import re, resource, socket, subprocess, sys, time
dash, proxy, public, project = map(int, sys.argv[1:])
hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
resource.setrlimit(resource.RLIMIT_NOFILE, (4096 if hard == resource.RLIM_INFINITY else min(4096, hard), hard))

def check(ok, what, detail=""):
    print(f"  \033[32mPASS\033[0m {what}" if ok else f"  \033[31mFAIL\033[0m {what}   {detail}", flush=True)
    if not ok: sys.exit(1)

def send(port, data=b""):
    s = socket.create_connection(("127.0.0.1", port), timeout=20)
    s.sendall(data)
    return s

def request(port, host, path="/", headers="", method="GET"):
    """The raw answer, and how long it took."""
    began = time.time()
    with send(port, f"{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n".encode()) as s:
        answer = b""
        while (part := s.recv(65536)): answer += part
    return answer.decode(), time.time() - began

def echoes(ws):
    ws.sendall(b"ping")
    return ws.recv(16) == b"ping"

print("slow clients")
ws = send(proxy, b"GET / HTTP/1.1\r\nHost: one.localhost\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
check(b" 101 " in ws.recv(4096) and echoes(ws), "a WebSocket opens through the proxy")
slow = {name: send(port, b"GET / HTTP/1.1\r\nX-Slow: ") for name, port in [("proxy", proxy), ("public port", public), ("dashboard", dash)]}
began, dropped = time.time(), {}
while len(dropped) < 3 and time.time() - began < 45:
    for name, s in slow.items():
        if name in dropped: continue
        try:
            s.sendall(b"a")            # one more byte of the header, every half second
            s.settimeout(0.01)
            if s.recv(1) == b"": raise ConnectionError
        except socket.timeout: pass
        except OSError: dropped[name] = time.time() - began
    time.sleep(0.5)
for name in slow:
    took = dropped.get(name)
    check(took is not None and 28 <= took <= 35, f"the {name} drops a client that sends its headers a byte at a time after 30s", f"took {took}")
check(echoes(ws), "the WebSocket, quiet all that time, still works")
if sys.platform == "linux":
    out = subprocess.run(["ss", "-tnoH", "state", "established", f"sport = :{proxy}"], capture_output=True, text=True).stdout
    check("timer:(keepalive," in out, "and TCP keep-alive would notice if its client vanished", out)

print("an app that never answers")
waiting = [send(proxy, b"GET /hang HTTP/1.1\r\nHost: stuck.localhost\r\n\r\n") for _ in range(200)]
time.sleep(1)
answer, took = request(proxy, "stuck.localhost")
check(answer.startswith("HTTP/1.1 503") and "retry-after: " in answer and took < 1, "beyond 200 requests in flight it gets a quick 503 with Retry-After", answer)
answer, took = request(proxy, "one.localhost")
check(answer.startswith("HTTP/1.1 200") and took < 1, "the other app answers as usual", f"{took:.2f}s {answer}")
for s in waiting: s.close()
time.sleep(1)
check(request(proxy, "stuck.localhost")[0].startswith("HTTP/1.1 200"), "once those visitors have left, the app is reachable again")

print("2,500 idle connections")
idle = []
for _ in range(25):                    # in portions that fit into macOS's short queue
    idle += [send(proxy if i % 2 else dash, b"GET / HTTP/1.1\r\n" if i % 3 else b"") for i in range(100)]
    for port in (proxy, dash): request(port, "one.localhost", "/login")
for name, port, host, path in [("an app", proxy, "one.localhost", "/"), ("its public port", public, "x", "/"), ("the dashboard", dash, "x", "/login")]:
    answer, took = request(port, host, path)
    check(answer.startswith("HTTP/1.1 200") and took < 2, f"a new visitor still reaches {name}", f"{took:.2f}s {answer[:200]}")
check(echoes(ws), "the WebSocket was not closed to make room")
for s in idle: s.close()

print("the sign-in cookie")
cookies = "Cookie: theme=dark; rhinoserve_session=secret; cart=7\r\n"
for name, port in [("proxy", proxy), ("public port", public)]:
    answer, _ = request(port, "one.localhost", headers=cookies)
    check(answer.endswith('"theme=dark; cart=7"') and "set-cookie: mine=1" in answer and "rhinoserve_session" not in answer, f"never reaches an app through the {name}, and the app cannot set it", answer)

print("webhooks from strangers")
known, took = request(dash, "x", f"/hooks/github/{project}", "Content-Length: 5000000\r\n", "POST")
unknown, _ = request(dash, "x", "/hooks/github/99999", "Content-Length: 5000000\r\n", "POST")
undated = lambda a: re.sub("date: .*", "", a)
check(known.startswith("HTTP/1.1 401") and took < 1, "without a signature they are refused before any of the body is read", f"{took:.2f}s {known}")
check(undated(known) == undated(unknown), "and cannot tell a project from one that does not exist", known + unknown)
PY

echo "out of file descriptors"
kill "$SPID"; wait "$SPID" 2>/dev/null || true
start_server 256
for app in one stuck; do
  for _ in $(seq 1 60); do [ "$(code -H "Host: $app.localhost" "http://127.0.0.1:$PPORT/")" = 200 ] && break; sleep 0.5; done
done
python3 - "$PPORT" "$SPID" <<'PY' || fail "see above"
import socket, subprocess, sys, time
port, pid = int(sys.argv[1]), sys.argv[2]
def cpu():
    total = 0.0
    for part in subprocess.check_output(["ps", "-o", "time=", "-p", pid], text=True).strip().split(":"): total = total * 60 + float(part)
    return total
# Requests that are never answered: none of these can be closed to make room for the rest.
waiting = []
for _ in range(4):
    for _ in range(75):
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=20)
            s.sendall(b"GET /hang HTTP/1.1\r\nHost: stuck.localhost\r\n\r\n")
            waiting.append(s)
        except ConnectionError: pass   # macOS drops a visitor it has no descriptor for; Linux lets it wait
    time.sleep(1)
before = cpu(); time.sleep(5); used = cpu() - before
ok = used < 2
print(f"  \033[{'32mPASS' if ok else '31mFAIL'}\033[0m with more visitors than it may open sockets for, it waits without spinning ({used:.1f}s of CPU in 5s)")
sys.exit(not ok)
PY
grep -q "cannot accept a connection, trying again" "$WORK/server.log" && grep -q "raise the limit" "$WORK/server.log" \
  && pass "and says so in its log, with what to do about it" || fail "nothing in the log about it"
ok=""; for _ in $(seq 1 20); do [ "$(code -H 'Host: one.localhost' "http://127.0.0.1:$PPORT/")" = 200 ] && ok=1 && break; sleep 0.5; done
[ -n "$ok" ] && pass "and serves visitors again once they have gone" || fail "still not serving"

echo
echo "all proxy checks passed"
