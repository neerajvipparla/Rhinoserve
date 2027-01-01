# Rhino Serve design

A single-binary, Docker-free deploy and observability server for backends. Modeled on
deploywithox.com (ox) and Coolify, built in Rust.

Sections marked **Observed** come from ox's public docs (features, security, ox-skill.md,
operate/leaving). Sections marked **Ours** are our own design, because ox does not document them.

## Goals

- Connect a git repo, pick branches, push, and the app builds and goes live.
- Build and serve any branch, including per-branch previews.
- One dashboard with login: deploys, logs, metrics, uptime, alerts, env vars.
- No Docker. Light: one static binary, SQLite, no external services required.

## Non-goals (v1)

- Multi-server fleets (single server only; agent mode is a later milestone).
- Managed databases (Postgres/Redis provisioning) and backups.
- Team accounts and billing.

## Topology (Ours, chosen)

One `rhinoserve` binary on the server, running as root under a systemd unit `rhinoserve.service`.
It contains:

| Component | Job |
|---|---|
| `api` | JSON API + SSE streams, session and token auth |
| `ui` | Dashboard, embedded in the binary (server-rendered HTML with maud, one inline script for log streaming, no Node build step) |
| `git` | Clone/fetch via the system `git`; webhook receiver; polling fallback |
| `builder` | Stack detection, build steps, build logs |
| `runner` | Writes and controls one systemd unit per app release |
| `proxy` | Hostname router + TLS (ACME), zero-downtime upstream swap |
| `monitor` | Uptime checks, cgroup/proc metrics, alert rules |
| `store` | SQLite (WAL) for state; files under `/srv/rhinoserve` |

## Deploy pipeline

**Observed in ox:** build on the server, health-check, then switch traffic; a failed build leaves
the live release running; the last 3 releases are kept for instant rollback.

**Ours:**

1. Trigger: webhook push, poll tick, manual button, or `rhinoserve deploy`.
2. Resolve the commit for the branch and create a `deploy` row (`queued`).
3. Fetch that one commit, or unpack the uploaded build, in a unit of its own with hardly any rights
   (see "Where code comes from"), and move the files to `<data-dir>/projects/<id>/releases/<deploy-id>`.
4. Detect the stack (see below) and run install and build as the project user, in a transient
   sandboxed systemd unit per step, writing its output to the build log.
5. Allocate a free port and write `rhinoserve-<project>-<id>.service` (see Runtime).
6. Start the unit and poll the health path until healthy or timeout.
7. On healthy: atomically switch the proxy route to the new port, then stop the old unit after a
   drain period. On failure: stop the new unit, mark `failed`, keep the old release live.
8. Prune releases beyond the last 3. Rollback = start an old release's unit and switch the route.

Per-project deploy lock: one deploy at a time, newer pushes supersede queued ones. Builds also take
turns across all projects.

## Environments and branches

- A project has a production branch (default `main`), optional staging branch, and optional
  preview mode: any pushed branch (or PR, later) gets `<branch-slug>.<project>.<base-domain>`.
- Auto-deploy is a per-branch toggle. Previews are capped (default 3, oldest evicted).
- Variables: per project, with per-environment overrides; stored encrypted at rest (see Security).

## Stack detection and config

**Observed in ox:** zero-config detection for common stacks; optional `ox.toml` with app, static,
build, workers, cron, services, tools, storage and limits tables; the detected plan is shown before
running.

**Ours:** `rhinoserve.toml` in the repo, a subset of ox's schema for v1:

```toml
domains = ["api.example.com"]

[app]
start  = "./target/release/api"   # default: detected
health = "/healthz"               # default: any non-502-504 answer to GET /
memory = "512M"
port   = 0                        # 0 = allocate, passed as $PORT

[build]
install  = "npm ci"               # default: detected from lockfile
commands = ["npm run build"]

[workers]
queue = "node worker.js"

[deploy]
before = "npm run migrate"        # once, in the new release, before the swap

[cron.nightly]
schedule = "0 3 * * *"
timezone = "Europe/Berlin"        # default: UTC
run      = "node jobs/nightly.js"
timeout_minutes = 30              # default: 60

[storage]
keep = ["uploads"]                # persisted across releases
```

Detection order for v1: Rust (`Cargo.toml`), Go (`go.mod`), Node (`package.json` + lockfile),
Python (`uv.lock`, `poetry.lock`, `requirements.txt`, `pyproject.toml`), static (`index.html`). The versions of
Node.js, Python and Go come from the repo's own files and are installed on demand (see "Tools for apps"). Rust is
not: compiling it takes more memory than these servers have, so build it elsewhere.

## Runtime and isolation

**Observed in ox:** one system user per project; hardened systemd unit with no extra privileges;
cannot see other users' processes, load kernel modules, or write outside its directories; memory
and CPU limits per project slice; ports reachable only by the project and the proxy.

**Ours:** per release unit, generated from a template:

```ini
[Service]
User=sv-<project>
WorkingDirectory=/srv/rhinoserve/<project>/releases/<id>
EnvironmentFile=/srv/rhinoserve/<project>/env/<environment>.env   # root-owned, group-readable
Environment=PORT=<port>
ExecStart=<start>
Restart=on-failure
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/srv/rhinoserve/<project>/data
ProtectKernelModules=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryMax=<memory>
IPAddressDeny=169.254.169.254      # block cloud metadata
```

`Dev mode` (`rhinoserve --dev`) replaces systemd with a plain child-process supervisor so the whole
flow can be tested on macOS.

## Proxy and TLS

- Built on `hyper` + `rustls`. Routes by `Host` header from an in-memory table kept in sync with
  SQLite. Route updates are atomic (`ArcSwap`), which gives the zero-downtime switch.
- ACME HTTP-01 for each domain, certificates stored on disk, renewed at 30 days left. WebSocket
  upgrade passthrough.
- The dashboard is served on its own hostname through the same proxy.

## Rolling swap (Kubernetes-style, no pods)

The public address never changes: the proxy owns `:80/:443` and each app has a route
`host -> upstream`. A deploy replaces the upstream, not a port.

1. Start the new release on a fresh port (`PORT=<free>`), next to the old one.
2. Gate: poll `health` until it passes N times in a row (default 3, 1s apart), within a timeout.
   If it never passes, kill the new one and leave the old one serving.
3. Swap: atomically replace the route's upstream with the new port. New requests go to the new
   release; requests already in flight finish on the old one.
4. Drain: wait until the old upstream has no open requests or the drain timeout passes
   (default 30s; WebSockets get a close frame), then stop its unit.
5. The new release is now "current". Rollback is the same swap in reverse to a kept release.

Optional `replicas = N` runs N instances per release and rolls them one at a time
(`maxSurge=1`, `maxUnavailable=0`). The proxy round-robins across healthy instances. Apps that
cannot run two copies set `stop_before_start = true` and accept a short gap.

Caveats we do not hide: database migrations must be backward compatible while both releases
overlap, and the per-project deploy lock still allows only one rollout at a time.

## API gateway and rate limiting

Rhino Serve exposes two kinds of API:

- **Management API** (`/api/v1/...` on the dashboard hostname): drives the UI and CLI. Session
  cookie or API token auth, CSRF on browser calls, login throttling.
- **Front door for your backends:** the proxy is the entry point for every app, so it applies
  policy before a request reaches the app.

Per-route proxy policy, set in the dashboard or in `rhinoserve.toml`:

```toml
[app.rate_limit]
requests_per_second = 50      # token bucket per client IP
burst               = 100
key                 = "ip"    # or "header:X-Api-Key"
max_body            = "10M"
max_connections     = 1000    # per route
```

Over the limit returns `429` with `Retry-After`. Counters are in memory (`governor`), so they
reset on restart and are not shared across servers. Also applied globally: header size limits,
slow-client timeouts, and a lower limit on the dashboard's login endpoint.

## Observability

**Observed in ox:** live logs for apps, jobs and deploys; checks every minute; usage charts with
one-minute points for 24h and 15-minute points for 30 days; alerts for failed runs, crashing
processes, unresponsive sites, high CPU/memory, nearly full disk; email and signed webhooks.

**Ours:**

- Logs: `journalctl -u <unit> -o json -f`, streamed to the UI over SSE; build logs stored as files.
- Metrics: sample each unit's cgroup (`cpu.stat`, `memory.current`) and host `/proc` every 60s into
  SQLite, with rollup from 1-minute to 15-minute buckets.
- Uptime: HTTP check per domain every 60s.
- Alerts: rules evaluated by `monitor`; sinks are signed webhook (HMAC-SHA256) and SMTP.
- Audit log: logins, variable reads/writes, deploys, rollbacks, in SQLite.

## Auth and security

- Username + password (argon2id), optional TOTP, session cookie (`HttpOnly`, `Secure`,
  `SameSite=Lax`), CSRF token on mutating requests, login rate limiting.
- API tokens (hashed in DB) for the CLI.
- First run: `rhinoserve install` prints a private link to the setup in the browser, if its output goes to a
  terminal; `rhinoserve setup-link` prints a new one. It works once, for an hour, and only while there is no
  account. The code is in the part of the address after `#`, which
  browsers do not send, so it is in no log and no `Referer`. `rhinoserve init` makes the account without a browser.
- Variables are encrypted with a key stored in `/etc/rhinoserve/secret.key` (mode 0600).
- Webhooks are verified with `X-Hub-Signature-256`.
- Private repos: deploy key per project (generated by Rhino Serve; only its public half is ever shown).

## Data model (SQLite)

`users`, `sessions`, `api_tokens`, `projects`, `repos`, `branches`, `environments`, `variables`,
`deploys`, `releases`, `routes`, `domains`, `metrics_1m`, `metrics_15m`, `checks`, `alerts`,
`alert_events`, `audit`.

## Workspace layout

```
Cargo.toml                 # workspace
crates/rhinoserve-core        # config, models, store (rusqlite)
crates/rhinoserve-build       # detection, builder
crates/rhinoserve-run         # systemd + dev supervisor
crates/rhinoserve-proxy       # router + ACME
crates/rhinoserve-monitor     # metrics, checks, alerts
crates/rhinoserve-web         # axum API, SSE, templates, assets
crates/rhinoserve             # binary: server + CLI (clap)
```

## As built: milestones 1 to 5

Where the code differs from, or narrows, the design above:

- **Crates:** `rhinoserve-core`, `rhinoserve-build`, `rhinoserve-run`, `rhinoserve-proxy`, `rhinoserve-web` and
  the `rhinoserve` binary. `monitor` does not exist yet.
- **Data dir:** `--data-dir` (or `RHINOSERVE_DATA_DIR`) is the only path setting. Default is
  `./.rhinoserve` with `--dev`, else `/srv/rhinoserve`. Per project: `repo.git`, `releases/<deploy-id>`,
  `logs/build-<id>.log`, `logs/app-<id>.log`. Paths use ids, never names.
- **Runner:** a `Runner` trait with two implementations. `DevRunner` (`--dev`): plain child
  processes, each in its own process group so stopping `npm start` also stops its `node`; runs on
  macOS. `SystemdRunner` (default): see "Systemd runner" below. Without `--dev`, `serve` refuses
  to start unless it is root on a Linux host running systemd.
- **Static sites** are served in-process by `ServeDir` on a reserved port, so every release is
  "an upstream on a port", which is what the proxy routes to.
- **Ports:** `alloc_port()` returns a reservation that holds the socket bound until the runner
  takes it. Closing and re-binding left a window in which concurrent deploys could get the same
  port (found by a flaky test).
- **Deploys:** states `queued -> cloning -> building -> starting -> live | failed`, then
  `superseded` / `stopped`. Health gate: 3 consecutive passes within 60s; default accepts any
  answer to `GET /` except 502-504, a custom `app.health` path must answer 2xx/3xx. After the gate:
  promote in the database, swap the proxy route, drain the old release (up to 30s), stop it.
  The live release is always kept on disk, plus the 2 newest other live/superseded ones. Files of
  failed and cancelled deploys are deleted; their logs stay.
- **Build queue:** one build at a time on the machine (a first-come-first-served semaphore). A deploy
  takes its build turn *before* its project's lock, so a waiting one does not block a stop or rollback,
  and gives the turn back before the app is started. All build steps share one 30-minute deadline
  (`RHINOSERVE_BUILD_TIMEOUT_SECS`). A deploy is refused with under 256 MB of free disk. A build log over
  10 MB keeps its first 5 and last 2 MB. Build and app logs are kept for a project's newest 10 deploys,
  its releases on disk and deploys still going; the rest are deleted after each deploy and at startup.
- **Restart:** apps die with Rhino Serve in dev mode, so on startup Rhino Serve relaunches each project's
  live release from its stored plan on a fresh port. Deploys that were cloning, building or starting
  are failed with a message (whatever still runs for them is stopped first); queued ones run again.
- **`rhinoserve.toml`:** only `app.start`, `app.health`, `app.memory`, `build.install`, `build.commands`,
  `static.dir`, `static.spa`. Designed-but-unbuilt keys log a warning in the build log; unknown
  keys warn too.
- **Tools for apps** (`tools.rs`; versions and ranges in `rhinoserve-build`): Rhino Serve reads the version from the
  repo and passes it to a pinned `mise` as an argument. mise never sees the repo, because its configuration can
  name commands to run, and gets `MISE_NO_CONFIG=1`. It runs in the deploy's build unit as `rhinoserve-tools`, with the
  builds' sandbox, 512 MB, and one writable folder: `/opt/rhinoserve/tools/<tool>-<version>`. That folder is
  closed until root takes it over and opens it as the very last step, so "root's and open" means complete.
  `Plan::path` lists a release's folders and goes in front of `PATH` for its build and for every start; what no
  startable or unfinished deploy and no project's newest one lists is deleted after each deploy. One installation at
  a time. The default Node.js is 24 rather than 26, because 25 and later need `libatomic1`, which Debian 12 and Ubuntu 24.04 do not have
  (Rhino Serve installs it with apt when a repo asks for those). Corepack is not used: Node.js 26 comes without it.
- **Auth:** argon2id passwords; session token is 32 random bytes in an `HttpOnly; SameSite=Lax`
  cookie with only its SHA-256 stored; `Secure` with `--secure-cookies`, or when the sign-in came
  over HTTPS according to a proxy on this machine (not merely because HTTPS is on: an owner fixing
  HTTPS over plain HTTP must be able to sign in). CSRF is an `Origin`-vs-`Host` check on every
  non-GET. Guesses are counted in memory for a user *and* address (5 in 5 minutes) and for an
  address (60), where an IPv6 /64 is one address; so an attacker locks out themselves. Password
  checks cost 19 MB each and run one at a time, 8 may wait (2 places per address), and the rest get
  a 503. `check_password` in `routes.rs` is the one way to check a password. It returns the hash it
  checked against, and everything done on the strength of it (`Db::sign_in`, changing the password or
  two-factor sign-in, making an API token) fails if that is no longer the user's hash: otherwise
  someone waiting in the queue with the old password would get in after it was changed.
- **Two-factor sign-in:** TOTP (SHA-1, 6 digits, one step of drift, each code once), 10 wrong codes
  an hour per user. Ten recovery codes, stored hashed, are not held up by that limit. Between the
  password and the code the browser holds a signed claim; the server keeps nothing. Turning it on
  needs a code and the password, turning it off the password, or root on the server.
- **Secrets:** `secrets.rs` seals project and preview variables, webhook secrets, Doppler tokens,
  the alert webhook's address and key, and the two-factor key, with ChaCha20-Poly1305 inside the
  store, bound to table, column and row (`rhs:v1:<nonce, data and tag as hex>`). The key file holds
  the recovery key itself: 128 bits and a checksum in base32. It is never overwritten, and a new one
  is made only for a database with nothing encrypted in it. `Db::unlock` runs before anything else.
  The setting `secrets.key_check` is the mark of the key that belongs to the database. A key that opens
  it is the right one. One that opens nothing stops the start, and so does one that opens some values
  but neither the mark nor all the rest: the database is then probably another server's, and running
  would save more under the wrong key. `key import` solves that, and nothing is changed until then.
  If a key opens everything but the mark, the mark is written again.
  With the right key, a value that cannot be opened is reported at the start and then left alone:
  reading it is an error, nothing is saved over it, and only `rhinoserve key clear-unreadable
  --delete` removes it. Lists of projects still include such a project (`Project::secrets_ok`), so
  that its running app is kept and the others start, and `find_project` returns it for what needs no
  secrets: deleting it, and clearing out its old files. Plain text from older versions is encrypted at
  the first start, and the database file is then rewritten; `secrets.cleanup_pending` is set until
  that has worked.
- **API tokens:** `rhs_` and 64 hex digits, SHA-256 stored, for everything or one project with its
  previews. `ApiAuth` (`tokens.rs`) is the only way into `/api/`; what a project's token may reach
  is decided there from the form of the route, and anything it does not know is refused.
- **Not built yet:** TLS, firewall rules (`rhinoserve install` only names the ports),
  pull-request previews, email alerts (needs TLS, so it
  arrives with ACME), per-app CPU limits, webhooks and auto-deploy,
  stop/start buttons, `max_body` / `max_connections` limits.
- **Known limits:** each release builds from scratch (no build cache), and Git submodules
  and LFS files are not fetched (the deploy log says so).
- **Proxy (`rhinoserve-proxy`):** enabled with `serve --proxy-bind ADDR`; `--dashboard-host H` also
  serves the dashboard on `H`. Built on axum + the hyper-util client. Routes `Host` (lowercased,
  port and trailing dot dropped) to a project; request and response bodies are streamed with no
  size limit; hop-by-hop headers are stripped; `X-Forwarded-For/Host/Proto` are set by the proxy
  (the client IP is the TCP peer, never a client-supplied header). Upgrades (WebSocket) are
  tunnelled and keep the upstream "in flight" until they close. 404 unknown host, 503 no live
  release, 502 upstream failed, 504 no response headers within 120s of the app having the whole
  request (or all a slow visitor has sent so far), 429 rate limited or too much at once from one
  address.
- **Slow and hostile clients:** the proxy, the public ports and the dashboard share one accept loop
  (`rhinoserve-proxy/src/server.rs`). A client has 30s to send a whole request head, which is also
  how long an idle keep-alive connection lasts, and 60s to make some progress on a request body or
  on taking a response; how long an *app* takes is not counted. The dashboard wants a whole request
  body within 30s: its forms are small, and a byte now and then must not hold a place for ever. The
  upload of a build is the exception (`LongBody`): once the sender is known, it only has to keep sending
  (30s), with at least 20 KB a second on average and for at most two hours. Two may arrive at a time,
  but never two for one project or from one token. Request heads are read into at most 64 KB.
  Behind Caddy on the same machine the 30s for a request head become 150s, because Caddy reuses idle
  connections for two minutes.
  - At most 2,000 connections are open in all, WebSockets included. At the limit a new visitor takes
    the place of the connection that has been idle longest; if none is idle, visitors wait in the
    kernel's queue. Rhino Serve raises its own open files limit to 10,240 (systemd starts services
    with 1,024). If it still runs out, it says so in the log, waits and carries on. The dashboard's
    own port has 200 more that nobody else can take, so its owner can still get in and stop an app.
  - Each release may have 200 requests in flight, and the dashboard too; beyond that the answer is a
    503 with `Retry-After`, so one app that stops answering cannot take what the others need.
  - A request to an app first waits up to 5s for a place: over HTTP/2 a browser asks for a whole page
    of up to 250 pictures at once, and shows a broken one for each that is refused. It waits behind
    its own address's requests first and only then for one of the app's places, in order of arrival,
    so an address that asks for too much does not hold up others. At most 400 wait behind each
    address and 400 behind each release; any more are refused at once. Each of them also has one of
    the 2,000 connections. A deploy waits for them like for requests in flight (`inflight` in
    `/api/v1/proxy/stats` counts them too). The time an app has to answer starts when they get their
    place, and the response times leave the wait out.
    WebSockets and event streams do not count as requests in flight (up to 1,000 per release).
    Once a visitor or an app closes its side of a WebSocket, the other has 30s to do the same.
    At most 64 idle connections to an app are kept, for 20s.
  - One address may have about half of each of these: 1,000 connections (100 on the dashboard's own
    port), 100 requests in flight and 500 WebSockets and event streams per release, 100 requests in
    flight on the dashboard, and 4 of the 8 webhook bodies that are read at once. Half, because many
    people can share an address behind a mobile network or a CDN. An IPv6 /64 counts as one address.
    Over its connections, an address first loses its own idle ones and is then refused; over the
    others it gets a 429 (requests to an app: after the 5s above; webhooks: a 503 after 3s). Two addresses together can still fill a
    limit: this stops one careless or hostile client, not a distributed attack.
  - A reverse proxy on this machine is not one visitor. If it is trusted (managed HTTPS, or
    `--trust-local-proxy`), its connections are not counted per address; each request it passes on
    counts as one connection of the address it names last in `X-Forwarded-For`. An untrusted one
    counts as a single visitor, and so does a load balancer on another machine, always.
- **The sign-in cookie** (`rhinoserve_session`) never reaches an app: browsers send it to every port
  of the dashboard's host, and whoever has it is the admin. The proxy takes it out of `Cookie`
  (everything else stays byte for byte) and drops a `Set-Cookie` of that name coming from an app.
- **Swap:** the route table is `host -> project -> Arc<Upstream>`; swapping replaces the `Arc`
  under one write lock. Each `Upstream` counts in-flight requests via a guard that lives inside
  the response body, so the count drops only when the body finishes streaming.
- **Rollback:** `POST /projects/{id}/rollback/{deploy}` on a superseded release whose files and
  plan still exist. Same health gate, swap and drain as a deploy, no rebuild. It reuses the
  target deploy's row and log rather than creating a new deploy.
- **Domains:** managed in the dashboard (table `domains`, unique across projects, DNS-label
  validated, no wildcards), not in `rhinoserve.toml`; the `domains` key there still warns.
- **Rate limiting:** `[app.rate_limit] requests_per_second`, `burst` (default 2x) in
  `rhinoserve.toml`; a per-client-IP token bucket per project, in memory, so it resets on restart.
  The key is always the IP; header-keyed limits are not built.
- **Shutdown:** SIGTERM/Ctrl-C stops accepting, gives open connections 5s (SSE streams and
  WebSockets would otherwise block forever), then stops the apps (dev mode). The queue closes and builds end when the signal arrives,
  not after those 5s, or the end of one build would begin the next. If systemd says the machine is
  shutting down, a build that ends is left to the next start to report.
- **Systemd runner (`rhinoserve-run/src/systemd.rs`):**
  - One transient unit per release, `rhinoserve-<deploy-id>.service`, created with `systemd-run
    --collect`. Apps outlive rhinoserve: shutdown leaves them running and startup *adopts* a unit that
    is active and answering (same pid, same port), restarts one that is active but not answering,
    and stops units no project points at (orphans from a crash). `Restart=on-failure` makes systemd
    revive a crashed app on the same port.
  - One transient `oneshot` unit per build step, `rhinoserve-build-<deploy-id>.service`, run with
    `systemd-run --wait`. A process can leave its parent's session and process group but not its unit,
    so nothing a build starts outlives it. Not `--collect`: a failed unit stays until its `Result` has
    been read (`oom-kill`, `timeout`, exit code, signal). The unit belongs to systemd, so dropping the
    task that waits for it does not stop it: cancel, shutdown and startup do that by name. Apps and
    builds are both made by `Unit` in `systemd.rs`, which sets the user, variables, log, memory limit
    and sandbox.
  - Nothing outside the unit may run things for a project, or the unit would not hold it. Two ways did
    (seen on Ubuntu 24.04): asking logind over D-Bus to let the user "linger", and logging in over SSH
    with a key written to `~/.ssh`. Both start `user@<uid>.service`, which has no limits and runs
    whatever is in `~/.config/systemd/user`. So units see neither `/run/dbus` nor the snapd sockets, and
    of `/run/systemd` only `resolve` (DNS) and `journal`; and the account is expired, which PAM refuses.
    `scripts/e2e/engine.sh` tries every socket a build can find.
  - One system user per project, `sv-<project id>`, created on first deploy and removed when the
    project is deleted. Builds and the app both run as it. Builds start from a cleared
    environment (`PATH`, `HOME`, `TMPDIR`, project variables). A Node.js or Go of the server's own is used when it is on
    the system `PATH` and fits (per-user installs such as nvm are not visible to the project user).
  - Unit hardening: `NoNewPrivileges`, `ProtectSystem=strict` (writable only: the release and the
    project home), `ProtectHome`, `PrivateTmp`, `PrivateDevices`, `ProtectProc=invisible`, kernel and
    cgroup protections, no capabilities, `RestrictNamespaces`, `RestrictAddressFamilies`,
    `UMask=0077`, `TasksMax=4096`, a syscall filter that drops mounts, swap, reboot, modules, raw
    I/O, debugging and `io_uring`, and `IPAddressDeny=169.254.169.254`. Not set:
    `MemoryDenyWriteExecute` (breaks JIT runtimes). Builds have the same list, except that they may
    use netlink and read `/proc/meminfo` and `/proc/cpuinfo` (no `ProcSubset=pid`).
  - Memory: `MemoryMax` and an equal `MemorySwapMax`, so a leak ends instead of filling the swap.
    Builds get half of the machine's memory (`--build-memory-mb`), `OOMPolicy=kill` and
    `OOMScoreAdjust=1000`; Node.js in a build gets a heap of 75% of that through `NODE_OPTIONS`, unless the
    project sets its own. Apps get the project's setting, or else `app.memory`; it is read at every
    start. When systemd reports `oom-kill`, the deploy says which limit was hit, and for a live app an
    `ExecStopPost` line in the app's own log does.
  - Secrets: variables go in `<data-dir>/env/<deploy-id>.env` (root, mode 0600, read by systemd
    itself), never on a command line or in `systemctl show`. A build's are in `build-<deploy-id>.env`
    and are deleted when the step ends. In the file, values are double-quoted with only `"`, `\`, `` ` ``
    and `$` escaped; line breaks are written as they are, because systemd does not turn `\n` into one.
  - Static sites run `rhinoserve static-server` (hidden subcommand) as a unit under the project user,
    so a symlink in a repo cannot make root serve `/etc/shadow`.
  - Untrusted repo content: `package.json`, `Cargo.toml` and `rhinoserve.toml` are read through
    `read_regular`, which refuses symlinks, also as a folder in the path if it leads out of the release (a TOML
    error would otherwise echo the target file), and files over 4 MB;
    a release is extracted and read while only root can enter its directory, and then handed to the
    project user from the inside out, top directory last, without following symlinks. Root does not
    walk or read it again: the user may have processes that swap a directory for a link meanwhile.
  - Deleting a project ends every process of its user, deletes its files, removes the user and, last,
    the database row, so a deletion that was cut short can be repeated. SQLite reuses the number of the
    project deleted last, so a project's first deploy clears away anything already there under its number.
  - Filesystem: `umask 077` in non-dev mode; data root `0711`, `projects/<id>` `0711`, everything
    else private to root, database files forced to `0600`.
  - Known gaps: apps may bind `0.0.0.0` (hiding those ports is up to the owner's
    firewall; `rhinoserve install` changes none); the data directory must not contain whitespace and must not be
    under `/tmp`, `/home` or `/run`; no per-app CPU limits yet. A local mail server that runs commands
    from `~/.forward` (Postfix does by default) would run a project's outside its unit.
- **Auto-deploy (webhooks and polling):**
  - `POST /hooks/github/{project id}` accepts GitHub (and GitHub-compatible, e.g. Gitea) `push`
    events. The `X-Hub-Signature-256` HMAC-SHA256 is verified over the exact request bytes, in
    constant time, before the body is parsed. The same 401 for a missing or wrong signature, an
    unknown project, one with no secret (or an empty one), and a preview (hooks belong to the
    parent), so a stranger cannot learn which projects exist; 415 if the content type is not
    `application/json`; `ping` answers 200. The handler only decides and queues work and answers
    fast (GitHub gives up after ~10s); the reason it returns appears in GitHub's delivery log.
    Without a well-formed signature header no body is read. With one it is, even for an unknown
    project, because answering that sooner would give it away: at most 5 MiB, within 10s, 8 at a time
    of which 4 from one address. A delivery that gets no turn within 3s is refused with a 503, and
    GitHub does not send it again by itself. Polling then finds the commit for a project or preview
    that exists, but a new branch gets no preview until its next push.
  - The per-project secret (64 hex chars) is shown on the project page, can be regenerated, and is
    `#[serde(skip)]`: it never appears in the JSON API.
  - Polling is a fallback for repos that cannot send webhooks: `serve --poll-interval 60` (0 = off)
    runs `git ls-remote` for every auto-deploy project. It never starts a project's first deploy.
  - Dedupe is one atomic store call (`create_auto_deploy`): skip if the newest deploy of that branch
    already has this commit (failed ones included), or if one is still queued (the queued deploy
    resolves the branch tip when it clones, so its commit is just updated; an upload that waits does
    not count, because it brings its own files). The pushed commit is
    written onto the new row immediately, so a deploy that fails before cloning (bad variables)
    is not retried on every poll. A webhook and the poller racing on one push make one deploy.
- **Besides the app** (`background.rs`, `jobs.rs`, `kept.rs` in `rhinoserve-web`; settings in
  `rhinoserve-core/src/background.rs`). What a release runs is worked out at the deploy (page, else file)
  and stored in the deploy's `plan`, so nothing has to guess later what a release had.
  - **Kept folders:** `projects/<id>/keep/<path with / as +>`, each owned by the project's user inside a
    `keep` that belongs to root. systemd resolves `ReadWritePaths` as root, so the user must not be able
    to replace one with a link. The release gets an absolute link, placed while it is still root's alone;
    a link or file in the repository on the way there is refused. After the build root compares what the
    link says, without following it. A `+unused+<name>` mark stays until something of the app first runs,
    so a failed first deploy does not settle the contents. The repository's files are moved there, not copied,
    while the release is still root's alone. Giving them away and deleting others happens off the async
    threads and only inside the release, so a cancelled deploy can leave that running. What is inside is hostile: whoever copies
    or measures it must not follow links.
  - **The command before a deploy** uses the unit name of a build step, so cancelling, shutting down, the
    clean-up at startup and deletion cover it without more code. It is asked to stop with SIGTERM, not
    killed, and is never repeated by itself.
  - **Units:**

    | | `rhinoserve-worker-<project>-<deploy>-<name>` | `rhinoserve-job-<project>-<run>-<name>` |
    |---|---|---|
    | Started by | going live, a rollback, a relaunch | the clock in `jobs.rs`, "Run now" |
    | Rhino Serve is killed | keeps running, is adopted | keeps running; the result waits in systemd |
    | The machine restarts | started again with the app | recorded as failed, runs again when due |
    | Deploy, rollback | all old ones end before the first new one starts | goes on in its own release, which is not pruned |
    | A deploy is cancelled | not started yet at that point | not affected |
    | Stop, delete | stopped; the slice is the safety net on deletion | the same |
    | Left behind | ended at startup unless a live release has it | the same |

  - **Why not systemd timers:** the clock has to be there anyway for the history, alerts and "Run now", and
    there is one check that a job does not run twice (a unique index on unfinished runs). Time
    zones work on every systemd version, dev mode is the same, and no timer can be left behind.
    Each minute it looks for the latest due time in the last hour that has no run. So a restart, a slow
    minute or a clock that is set back need no case of their own.
  - **Memory:** everything but builds runs in `rhinoserve-<project>.slice`. Its limit is the sum of the limits
    of the app units that are running in it, plus that of a release about to start; it is worked out
    again when one of them is gone. Each unit keeps its own limit as well. Jobs and the command before a
    deploy have `OOMScoreAdjust=1000`, like builds, workers 999 and the app 0. The kernel adds these thousandths of
    the limit to what a process uses, so the app is the last to go whatever the others use. With
    900, an app at 95% of the limit would go before a small worker. An app that was started by
    an older Rhino Serve joins the slice with its next deploy.
- **Requests that change something** run in a task of their own (`guard` in `routes.rs`), to their end, also when
  the browser goes away. Before that, closing the tab left a stop or a rollback half done. Stopping and
  deleting write to the database first, so a restart in the middle finishes the stop. Only signing in goes
  with its request.
- **Where code comes from** (`fetch.rs` in `rhinoserve-run`, `sources.rs` and `uploads.rs` in
  `rhinoserve-web`): a repository and an archive are hostile input, so root never runs Git on them or
  unpacks them. A unit `rhinoserve-fetch-<name>` runs `rhinoserve fetch-worker <dir>`, and of the data
  directory it sees only that folder, `<data-dir>/fetch/<name>`, which root renames to the release when
  the unit has ended. It may use as much memory as a build (256 MB if it only looks for new commits),
  5 minutes and 200,000 files. The download may have 2 GB and the unpacked files another 2 GB, so for a
  short time it can take 4 GB of the disk.
  - Who it runs as: normally a user that exists only for that run. For an SSH address without a project
    key, and for http(s) if root has Git credentials (in its home or through `/etc/gitconfig`), it is
    root without capabilities, because only root can read root's keys. For a folder on this machine it is
    root with read access and no network. As root it cannot open local sockets, where databases and Docker
    would do what root says. Variables of the service, such as `HTTPS_PROXY` and `SSH_AUTH_SOCK`, do not
    reach Git: set a proxy in `/etc/gitconfig` (`http.proxy`).
  - Each fetch is a new shallow clone of one branch. Nothing of a repository is kept but the release.
    Hooks, submodules, LFS, tags and every protocol but the address's own are off.
  - `projects.deploy_key` is sealed like other secrets. During a fetch it is in `<data-dir>/env/`, which
    only root can read, and systemd hands it to the unit (`LoadCredential`).
  - Host keys: those of GitHub, GitLab and Bitbucket come with the program (`known_hosts` in
    `rhinoserve-core`). Another host's key is saved in `projects.repo_host_keys` on the first connection,
    shown with its fingerprint, and from then on a different one is refused.
  - `repo_url` is `''` for a project that only takes uploads (`Project::has_repo()`).
  - `POST /api/v1/projects/{id}/upload` streams to `<data-dir>/uploads/*.part` (at most 512 MB) and
    answers with a deploy ID, if the token and the project are still the same when the file is complete.
    The deploy waits for its turn like any other, and then starts the files as they are: no install and no
    build, except for the packages of a Python app, which cannot be packed on another computer. One upload per project can wait; a newer one takes its place.
  - A repository may hold links that lead outside it, because a build could make them anyway, and root
    follows none. In an upload they are refused, as are setuid files, devices and pipes in both.
- **Branch previews:** a preview is a child project (`parent_id`), so deploys, the proxy, rollback,
  deletion and the sandbox user are reused unchanged; the dashboard lists only top-level projects
  and shows "+N previews".
  - Created by a push to any other branch when previews are on, or by hand from "Deploy any branch
    as a preview" (works even with previews off). Existing previews redeploy on pushes to their branch
    (webhook, or polling), and are deleted when the branch is deleted (webhook `deleted` push, or
    the poller seeing the branch missing).
  - Served at `<branch-slug>-<project>.<base domain>` (set per project; point a wildcard DNS record
    at the server). Labels never contain `--` (Let's Encrypt reserves it), stay within 63 characters,
    and get a short branch-hash suffix on truncation or collision. Names fit the 40-character limit.
  - **Variables:** previews get only the project's *preview variables*. Production's are passed too
    only if "also give previews production variables" is ticked (off by default; the preview
    values win). A preview runs whatever anyone pushed to a branch, so it must not see production
    secrets unless asked to.
  - Limit (default 3, max 20): creating one over the limit evicts the least recently active
    preview. Deleting a project first deletes its previews through the normal path, so their
    processes, units, users and files go too (the database cascade alone would orphan them).
- **Observability (milestone 5).** The crate layout differs from the design: housekeeping,
  checks, sampling and alert evaluation live in `rhinoserve-web` (`monitor.rs`, `alerts.rs`,
  `logs.rs`, `charts.rs`) rather than a separate `monitor` crate.
  - **Audit log:** who did what, from where (`/audit`, `/api/v1/audit`). Recorded: logins (and
    failures, lockouts), logout, project create/delete, deploys with their trigger, rollbacks,
    settings changes (variable *names* added/removed/changed, never values), domains,
    auto-deploy, preview settings, webhook-secret regeneration, alert settings, automatic
    actions attributed to `webhook`, `poller` or `system` (including preview eviction). Never
    recorded: variable values, secrets, passwords, webhook URLs; repository URLs have their
    credentials stripped. The client address is the TCP peer; `X-Forwarded-For` is believed only
    when the peer is loopback (our own proxy). Entries anyone can cause without logging in
    (failed logins) are capped at 30 a minute. Kept a year, at most 100,000 rows.
  - **App logs:** apps' stdout/stderr go to `app-<deploy>.log` (both runners open it with
    `O_APPEND`). `/projects/{id}/logs` follows it live over SSE, starting from the last 16 KiB on a
    line boundary. Rotation (`--log-max-mb`, default 10) is copy-truncate: the last quarter is kept in
    `app-<id>.log.1` and the file truncated in place, which is safe only because writers append;
    a viewer whose file shrank is told ("log rotated") and re-reads from the top. Logs of pruned
    releases are deleted with them (this path is untested).
  - **Uptime checks:** every `--check-interval` (default 60s; 0 = off) each project with a live
    upstream is probed the way the proxy reaches it (the proxy's upstream, not the stored port),
    with the deploy's health rule and a 2s timeout, concurrently (16 at a time). A project with
    no upstream (mid-swap, or still being relaunched after a restart) is skipped, not counted as
    down. Checks are kept 30 days; the project page shows 24-hour uptime and a strip of recent checks.
  - **Alerts:** one open alert per (kind, scope), enforced by a partial unique index, so restarts
    and races cannot double-fire. `down`: 3 consecutive failed checks (configurable), resolved by one
    success; previews are checked but never page. Host `cpu_high` (load average as a percent of
    CPUs), `memory_high` (Linux only) and `disk_high`: fire after 3 samples in a row over the
    threshold, resolve 5 points below it, and an unmeasurable value never fires or resolves.
    Deploy failures are always announced; successes only if enabled.
  - **Delivery:** one HMAC-SHA256-signed JSON POST (`X-Rhinoserve-Signature-256`, `X-Rhinoserve-Event`) to a
    webhook URL; the body carries both `text` (Slack) and `content` (Discord). Sent by spawning
    `curl` (needs it installed). The URL is a secret and build scripts can read other processes'
    command lines, so it is never in argv: curl reads it and the signature header from a
    0600 config file that is deleted afterwards, the body arrives on stdin, redirects are off,
    protocols are limited to http(s), and each delivery has a timeout and runs in its own task. The
    last delivery error is shown on the alert, with the URL redacted. Without a key to sign with,
    nothing is sent, and the Alerts page says so. Email is not built.
  - **Metrics:** every `--monitor-interval` (default 60s) each live app and the host are
    sampled. Under systemd CPU comes from the app's cgroup (`cpu.stat` deltas), and memory from the
    project's slice, so with workers and jobs: `memory.current` with swap and without the page
    cache, which the kernel gives up before anything runs out. While two releases run, only the
    live one is measured. In dev mode from `ps` over the process group. CPU is always a delta of
    cumulative CPU time over wall time, so an instance's first sample has memory but no CPU
    (never a fake 0). Raw samples are kept 24h, then folded into 15-minute averages, of memory the
    highest value (idempotent,
    aligned to bucket boundaries, one transaction), kept 30 days. Keyed by project, so charts
    continue across redeploys. Charts are server-rendered SVG (`/projects/{id}`, `/system`); gaps
    in the data break the line. JSON: `/api/v1/projects/{id}/metrics`, `/api/v1/system/metrics`.
  - **"Will it fit?"** (`fit.rs`): one pure function from numbers to an answer, shown by the pages,
    the deploy log and `GET /api/v1/server`. A deploy is checked against what is free now: its build,
    and the new release next to the old one. A new or stopped app is checked against what is left with
    every running app at its highest of 7 days. Both also against the disk. "Yes" leaves a tenth of the
    memory to the system. "Tight" goes into that tenth, or needs swap (at most half of the memory
    counts), or depends on a guess. "No" is the rest, and the only one that warns. During a deploy only
    the app runs twice, so what its workers and jobs use is left out there. What was measured includes
    swap, so it can be up to twice a limit, which holds for memory and swap separately. The needs of a
    build are sampled four times a second and kept as the metrics scope `b:<project>`, the newest for as
    long as the project exists. If a build runs out of memory, what it had goes to `o:<project>`, and the
    answer is "No" until a build gets to its end. What a preview was not measured for is taken from its
    project. Folders are measured with `du` in the background, a project at a time, once a day and after
    each deploy. The highest numbers are read at most once a minute, everything else for every answer.
    The log of a deploy does not name other projects.
  - **Dev-mode caveat:** on Linux, `ps` reports CPU time to whole seconds, so dev-mode CPU there is
    coarse; systemd mode is exact.
  - **Request metrics:** the proxy counts every request it handles, per project, with lock-free
    atomics (no lock, allocation or syscall on the request path): total, 2xx/3xx/4xx/5xx, rate
    limited (429), upstream errors (502/504), bytes served, and a log-linear latency histogram
    (4 buckets per octave, so a reported p95 is within 25% of the truth). Counters are keyed by
    project, so they survive redeploys and swaps. Requests that match no route are counted
    separately ("unrouted"). The sampler reads the counters every tick, stores the delta (with the
    interval's length, so rates are exact) as `p:<id>`, `host` and `rhinoserve` rows, and rolls them up
    with SUM for counts and MAX for p95. The dashboard shows totals and a traffic chart; the project
    page shows requests/min, error rate, rate-limited count, p50/p95 and throughput;
    `/system` shows rhinoserve's own CPU and memory. JSON: `/api/v1/proxy/stats`.
  - **Per-route metrics:** inside each project the proxy also counts by route. A path is collapsed
    into a pattern (`/orders/42` and `/orders/97` are both `GET /orders/:id`: numbers, UUIDs, hex
    hashes, hashes inside file names and long opaque tokens become `:id`; at most 8 segments are
    kept; unusual HTTP methods share `OTHER`). Each pattern has the same lock-free counters as a
    project, so a request is counted twice with a few relaxed atomic adds and no allocation: the
    pattern is built in a stack buffer and looked up by `&str`. A project tracks at most 64 patterns;
    later ones go to `(other)` without taking a write lock, so a scanner probing random paths
    cannot grow memory. The sampler stores each tick's per-route deltas (only for routes that saw
    traffic) in `route_metrics`, kept 24 hours. The project page has a Routes table (1h/6h/24h):
    requests, served (2xx/3xx), rate limited, server errors, client errors (other 4xx) and p50/p95;
    JSON at `/api/v1/projects/{id}/routes`. "Not served" means rate limited plus server errors.
    Cost measured with `scripts/bench.sh`: proxying a fast app went from 45.9 to 46.6 µs of CPU per
    request with unchanged throughput.
  - **Dashboard UI:** server-rendered with maud and one embedded stylesheet (`ui.css`, served
    cached as `/static/app.css?v=<hash>`). It follows the Rust/UI (shadcn) design language: its
    oklch tokens, cards, badges, tables and buttons, light and dark by `prefers-color-scheme`.
    Rust/UI's own components are Leptos/WASM, which would add a client runtime to a single static
    binary, so only the design system is adopted. Charts are inline SVG; there is no JavaScript
    apart from the live log/deploy streams.
  - **Footprint:** release builds use fat LTO, one codegen unit and stripped symbols. SQLite runs
    WAL with `synchronous=NORMAL`; the sampler writes one batched transaction per tick; the
    dashboard uses bulk queries instead of one per project; cgroup paths are cached. Static sites
    are served from a bounded in-memory cache (files up to 512 KiB, 32 MiB and 2048 entries per
    release; never evicts because a release is immutable; only 200s for plain GETs, never ranges,
    HEAD or errors; conditional requests get a 304). A release's server is a separate process, so
    the cache disappears with it.
  - **Measured** (`scripts/bench.sh`, 64 connections, a laptop, release build; compare runs only on
    the same machine): idle 5 MB RSS and 0.0% CPU with two apps deployed (27.8 MB / 0.0% before
    this work; 15.5 MB on 2027-01-01, with the features added since). Proxying to a very fast app: 94k req/s, p50 0.67 ms, 46 µs of rhinoserve CPU per
    request (the app alone does 189k req/s; this is the proxy's cost). Static site through the proxy:
    90k req/s at 58 µs/request (was 39k at 175). Dashboard: 20k renders/s (was 10k). The project page
    got slower to render (99 to 125 µs of CPU) because it now draws request charts; it still does
    13k/s.
- **Database backends:** Rhino Serve's own data (users, sessions, projects, deploys, domains, audit,
  uptime checks, alerts, settings, metrics) lives in SQLite by default and in PostgreSQL when a URL
  is given. Repositories, releases and logs always stay on the machine's disk; only the metadata
  moves. Choose with `RHINOSERVE_DATABASE_URL`, `--database-url`, or `--database-url-file` (a file
  whose first line is the URL, for systemd; keeps the password out of the environment and `ps`).
  Any PostgreSQL works (Supabase, Neon, RDS, a container); the SQLite file is not created then.
  - **One body of SQL.** `store.rs` is written once in the SQL both databases share (`?1`
    placeholders, `ON CONFLICT`, `CAST(.. AS BIGINT)`, `RETURNING id`) against `sql::Conn`
    (`execute`, `query_all`, `query_row`, `insert_id`, `transaction`) and dynamically typed `Value`
    rows. `pg.rs` rewrites placeholders to `$n`, adds `RETURNING id` for inserts, decodes
    PostgreSQL's NUMERIC (what `SUM`/`AVG` return), and caches prepared statements per connection
    so a query costs one network round trip. Each backend has its own schema because the types
    differ (SQLite's INTEGER is 64-bit, PostgreSQL's 32-bit, so every integer there is BIGINT;
    usernames are matched with `lower()` on both). **A schema change is a new file in each of
    `crates/rhinoserve-core/migrations/sqlite/` and `.../postgres/`** (`NNNN_what_it_does.sql`,
    embedded into the binary by `build.rs` and applied automatically at startup, never by hand; see
    `migrations/README.md`). The build rejects gaps and misnamed files, a test pins every file's
    SHA-256 in `migrations/CHECKSUMS` so a released migration cannot be edited, and a test compares
    the tables and columns of the two databases and fails if they drift.
  - **Connection.** One connection used by one caller at a time, as with SQLite. The blocking
    `postgres` client runs its own runtime and panics inside an async one, so every operation runs
    on a short-lived scoped thread, after `block_in_place` when the caller is a worker of the
    multi-threaded runtime (a slow round trip then does not stall the proxy). A connection idle for
    20 s is tested before use and replaced if the server (or a pooler) closed it. Network failures
    surface as errors on the call that hit them.
  - **TLS.** Remote hosts default to `sslmode=require` (encrypted, certificate not checked, libpq's
    meaning); localhost defaults to `prefer`. For a verified connection use
    `?sslmode=verify-full` (public CAs built in) and, for a private CA such as Supabase's,
    `&sslrootcert=/path/ca.crt`. `disable` is available. The password never appears in logs,
    errors or the System page (which shows `host:port/database`).
  - **One server per database.** `rhinoserve serve` takes a session-level advisory lock (per schema)
    and refuses to start if another rhinoserve holds it, since two servers would fight over deploys
    and ports. To run two on one PostgreSQL, give each its own schema
    (`?options=-c%20search_path%3Drhinoserve_a`). The lock is released when the connection ends, so a
    crash never leaves it held.
  - **Supabase.** Use the connection string from Project Settings > Database. The direct
    connection (`db.<ref>.supabase.co:5432`) or the session pooler (port 5432) work; the
    transaction pooler (port 6543) does not, because rhinoserve relies on prepared statements and a
    session-level lock. If the server has no IPv6, use the session pooler. Tested against
    PostgreSQL 15 (Supabase's version) and 16, including TLS with a private CA; not against a live
    Supabase project.
  - **Moving.** `rhinoserve db import-sqlite` copies a SQLite database into an empty PostgreSQL one in
    a single transaction (ids kept, sequences advanced; it refuses a non-empty destination and
    leaves the SQLite file untouched). `rhinoserve db check` shows where the data lives.
  - **Cost.** Every dashboard page and the sampler issue queries, so a database far from the
    server adds its round-trip time to each (about ten queries for the dashboard). Keep rhinoserve
    and the database in the same region. Not yet optimised: sessions are checked on every request
    and the sampler writes one statement per project per tick.
  - **Tests.** CI runs the whole suite on SQLite and again on PostgreSQL, and
    `scripts/test-postgres-tls.sh` covers TLS with a private CA; both use an ordinary PostgreSQL.
    The same 152 tests run on both backends, and `scripts/smoke.sh` passes all 184 end-to-end
    checks with `RHINOSERVE_DATABASE_URL` set.
- **Doppler:** a project's environment variables can come from Doppler instead of the settings form.
  The owner pastes a Doppler *service token* (`dp.st.…`, which names one project and config by
  itself) on the project page; Rhino Serve verifies it against Doppler before saving it, and from then
  on downloads that config's secrets at every deploy. They are merged over the manually entered
  variables (**Doppler wins** on a clash; manual-only variables survive) and are what the build,
  the running app, restarts and rollbacks all see. The fetch happens before anything is cloned or
  built, so a Doppler problem stops a deploy early.
  - **No stale secrets.** If Doppler cannot be reached, a *new deploy fails* (the live release keeps
    serving) rather than shipping without, or with old, secrets. Restarting an app after rhinoserve
    restarts, and rolling back, fall back to the last successful fetch, kept in
    `<data dir>/doppler/<project>.json` (directory 0700, file 0600, root only), so an outage never
    blocks recovery. The copy is removed with the project or when its token is removed.
  - **Previews.** A branch preview never gets the production token. A project may have a second
    token for previews (a different Doppler config); production's secrets only reach previews if
    the owner also enabled "previews inherit production variables", and the preview's own secrets
    then win.
  - **Secret handling.** The request is made by `curl`, with the token in a 0600 config file that is
    deleted right after (the alert-delivery pattern), so it is never on a command line. Tokens are
    write-only in the UI (shown masked), never in the JSON API, errors, the audit log or the deploy
    log; the log records how many variables were fetched, never their names or values. Tokens are
    encrypted in the database like the other secrets here.
  - **Pieces.** `doppler.rs` (fetch, parse, merge, cache), `deploy::runtime_env`, the Doppler card
    and `POST /projects/{id}/doppler` (`save` verifies and stores, `test` lists variable names,
    `remove`), migration 10 (SQLite) / 3 (PostgreSQL). `RHINOSERVE_DOPPLER_API` overrides the API URL
    (tests, gateways). Not built: Doppler webhooks to redeploy when a secret changes (redeploy by
    hand for now).
  - **Tests.** Unit tests for token validation, response parsing, precedence, the cache, previews
    and the page; `scripts/smoke.sh` runs a stand-in Doppler and checks, with the real binary,
    that secrets reach the app and its build, win over manual values, never appear in `ps`, the
    log or the audit log, that an outage fails a deploy but not a restart, and that the cache is
    mode 600. Not run under real systemd, or against PostgreSQL, for this change.
- **Custom commands:** the project page has a "Build and start commands" card for an install
  command, build commands (one per line), a start command and a health path. A field that is set
  replaces what `rhinoserve.toml` or stack detection would use; a blank one leaves detection in
  charge. This covers stacks Rhino Serve does not know, wrong guesses, and toolchains installed off
  the default PATH (a missing tool shows as `go: not found` in the deploy log; install it on the
  server or put its full path in the command). The commands run exactly as detected ones do: in the
  release directory, as the project's own unprivileged user under systemd, with the project's
  environment (including Doppler's), `$PORT` set, and the build timeout. A preview uses its
  parent's commands. Stored in `projects` (migration 11 / 4); applied in `deploy::execute` through
  `ProjectConfig::apply_overrides`; the deploy log notes which were used; the audit log records
  which *fields* changed but never their text (a command line can carry a token). Input is limited
  to single-line commands, at most 20 build lines and 2000 characters each. A command is a shell
  string supplied by someone already logged in as an admin: this widens nothing the repository's
  own `rhinoserve.toml` could not already do.
- **Public ports:** a project can ask the proxy to also listen on a fixed port (project page >
  "Public port"), so a cloud firewall or security group can name one stable port and the project is
  reachable by IP with no hostname. A request on it goes to that project whatever its Host header
  says, or without one, through the same route as host routing: rate limiting, metrics (counted
  under the project, never as "unrouted"), the route table and zero-downtime swaps all apply. The
  app itself still gets a fresh internal `$PORT` on every deploy; only the public side is fixed, so
  a redeploy never changes what is exposed. The listener binds on the IP of `--proxy-bind`
  (`0.0.0.0:80` publishes on every interface, `127.0.0.1:80` keeps it local) and needs the proxy
  to be on.
  - **Safe changes.** New ports are opened before old ones are closed: a port something else
    holds, or one that needs root, is refused with the reason, and the old port stays open all the
    time. A port that goes to another project is handed over without closing. If going back to the
    old setting fails as well, the message says so. Changes happen one at a time, each to its end
    even if the browser is closed meanwhile. A port
    belongs to one project (unique index, friendly error). Moving or removing it closes the old
    listener and waits for the socket to be released, so the number can be reused at once; its open
    connections finish the request they are serving and then close, so that nobody goes on reaching
    the old project (WebSockets stay open). Deleting a project closes its port. After a restart,
    ports are reopened before serving; a failure is logged and shown on the page, and never stops
    rhinoserve from starting.
  - **Pieces.** `Proxy::serve_project` (+ `forward(.., fixed)`), `ports.rs` (`sync` makes open
    listeners match the database), `POST /projects/{id}/public-port`, migration 12 (SQLite) / 5
    (PostgreSQL), `db import-sqlite` copies the column. Previews have no public port (they use
    hostnames). The audit log records the port number (it is not a secret).
  - **Not built:** TLS on a public port (it is plain HTTP like the proxy), per-port IP allow lists,
    and opening the OS firewall: that stays in your cloud security rules, which is the point.
  - **Tests.** Proxy: any/no Host header, two ports two projects, rate limiting, redeploy, 503,
    closed on abort. Manager: follows the database, moves, busy port, no proxy. Handler: validation,
    revert on failure, audit. `scripts/smoke.sh` (19 checks): reached by IP and port, redeploy under
    load with no failed request, restored after a restart, closed on delete. Not run on PostgreSQL
    for this change.
- **HTTPS with Caddy:** Rhino Serve does not terminate TLS itself. Caddy does, in front of it, and
  Rhino Serve makes that safe and hands-off. Caddy owns ports 80 and 443, requests a Let's Encrypt
  certificate the first time a visitor reaches a domain (on-demand TLS), renews it, and forwards
  decrypted requests to Rhino Serve's proxy on loopback.
  - **One static Caddyfile.** `Rhino Serve caddy-config [--email you@x.com] [--dashboard 127.0.0.1:8080]
    [--upstream 127.0.0.1:480]` prints it (`--internal` uses Caddy's private CA, for tests and private
    networks; `--http-port/--https-port` for non-standard ports). It turns Caddy's control port off,
    because any program on the machine could use it to change the routing; restart Caddy after
    editing the file. Because certificates are on demand
    there is nothing to regenerate or reload when a project's domains change.
  - **Permission check.** Before requesting any certificate Caddy calls
    `GET /api/v1/caddy/ask?domain=...` on the dashboard listener. rhinoserve answers 200 only for a
    host name its proxy actually serves (a project domain, a preview host, or `--dashboard-host`)
    and only to a caller on this machine (decided with the same loopback rule the dashboard uses
    for client addresses); everything else is a bare 404. So nobody can make Caddy burn Let's Encrypt
    rate limits by pointing random domains at your IP, and a removed domain stops being approved.
  - **Real visitor and real scheme.** `rhinoserve serve --trust-local-proxy` makes the proxy believe
    `X-Forwarded-For` (the last entry, the one Caddy added) and `X-Forwarded-Proto`, but only on
    connections that come from loopback; from any other address, and when the flag is off, they are
    ignored exactly as before. Without it every visitor looks like 127.0.0.1, which collapses
    per-client rate limits into one shared bucket and tells apps the request was plain HTTP. Caddy
    overwrites both headers from what it observed, so a visitor cannot forge them (tested).
  - **Deployment shape.** `Rhino Serve serve --bind 127.0.0.1:8080 --proxy-bind 127.0.0.1:480
    --trust-local-proxy --dashboard-host dash.example.com [--secure-cookies]`, Caddy on 80 and 443
    with the printed Caddyfile (`caddy run --config Caddyfile`, or the packaged systemd service).
    Only 80 and 443 need to be open in the cloud firewall; rhinoserve's own ports stay on loopback.
    The proxy's port is below 1024 on purpose: a deployed app could take a higher one while Rhino Serve
    restarts, and Caddy would send it every site's requests.
    DNS for each domain must point at the machine (Let's Encrypt's HTTP/TLS challenge), and rhinoserve
    must be reachable by Caddy at the addresses in the Caddyfile.
  - **Public ports** (`Public port` card) are plain HTTP on the proxy's IP and are not covered by
    Caddy's certificates; reach a project over HTTPS by its domain instead.
  - **Tests.** Proxy unit tests for trusted forwarding (loopback only, IPv6, case, junk, per-visitor
    rate limits, off by default) and `knows_host`; web unit tests for the Caddyfile (options, refuses
    values that could rewrite the file) and the permission check. `scripts/test-caddy.sh` runs a
    **real Caddy** (`CADDY_BIN=...`, certificates from Caddy's private CA, high ports, own data
    directory, never touching the system trust store) in front of a real rhinoserve and a deployed
    app: 22 checks including HTTPS to the app, X-Forwarded-Proto/For correct and unforgeable, an
    on-demand certificate, HTTP-to-HTTPS redirect keeping path and query, no certificate for an
    unserved name, a domain added or removed in rhinoserve with no change to Caddy, and the dashboard
    over HTTPS with a Secure cookie. Not tested against Let's Encrypt itself (needs a public domain);
    the only differences are the issuer and the challenge, which Caddy handles.
  - **Not built:** Rhino Serve installing or supervising Caddy, wildcard certificates (need DNS-01 and a
    DNS provider), and built-in ACME (see the TLS section above).
- **HTTPS from the dashboard:** the *HTTPS* page (`/https`) turns the Caddy integration above into
  one click, so a customer never has to SSH in. "Turn on HTTPS" runs these steps in a background job
  whose log the page shows: (1) get Caddy: on a server, download `caddy_<version>_linux_<arch>.tar.gz`
  from Caddy's GitHub release into a root-only folder, verify it against the SHA-512 built into
  Rhino Serve (`CADDY_SHA512`; a mismatch is refused and the Caddy already there stays), and put it at
  `/opt/rhinoserve/caddy`; version pinned in `CADDY_VERSION` (the one the tests run against); (2) build the Caddyfile (`caddy.rs`, same generator as `rhinoserve caddy-config`) and
  have Caddy validate it; (3) **move Rhino Serve's own proxy** from `--proxy-bind` to
  `127.0.0.1:480` (8081 in `--dev`) *while running* (`ProxyControl`: the new address is opened before the old one
  closes, unless both are the same port on overlapping addresses), believing `X-Forwarded-For`/`-Proto` from loopback from before the first connection; (4) check
  ports 80 and 443 are free (a program holding one is named), then start Caddy as `rhinoserve-caddy.service`
  and wait until it answers; (5) save `https.enabled/mode/email` in the settings table. Any failure
  stops Caddy and puts the proxy back where it was; nothing is remembered. "Turn off" stops Caddy and
  restores the proxy and the previous header trust; if the public port cannot be taken back it says so,
  starts Caddy again and stays on. On startup, if HTTPS is on, the proxy binds to
  loopback straight away (never briefly on a public port) and Caddy is re-applied from the database,
  so a restart needs no human; if that port is taken it stops Caddy and falls back to `--proxy-bind`
  rather than serving nothing. If HTTPS is off but its Caddy service is there (Rhino Serve was killed
  while turning it on), that Caddy is stopped first, because it holds port 80.
  - **Modes.** *Let's Encrypt* (visitors connect directly), *Cloudflare* (proxied DNS: Cloudflare's
    published ranges are downloaded, the last good copy is kept in settings for when Cloudflare cannot
    be reached, the visitor address comes from `CF-Connecting-IP` believed only from those ranges,
    and there is no origin HTTP-to-HTTPS redirect, which would loop under Flexible SSL), and
    *Internal* (Caddy's private CA, for tests and private networks).
  - **The service.** `DynamicUser=yes` (no account to manage), `AmbientCapabilities` and bounding set
    limited to `CAP_NET_BIND_SERVICE`, `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`,
    `PrivateTmp`, its own `StateDirectory` for certificates, config in `/etc/rhinoserve/caddy/Caddyfile`
    (outside the root-only data directory, which a dynamic user could not read). Rhino Serve runs with
    umask 077, so it sets the permissions Caddy needs itself, on every start: folders can be passed
    through but not listed, and a readable file that only a closed `/etc/rhinoserve` protected is made
    private before the folder opens. Caddy's control API is a unix socket in `/run/rhinoserve-caddy`
    (0700), never `localhost:2019`. It reloads over that socket when only the configuration changed.
  - **The dashboard's own domain.** `https::start_dashboard(state, domain, mode, email)` (and the
    optional field on the form) turns HTTPS on, serves the dashboard on a name of its own, asks for the
    certificate and reports through `state.https.progress()`; on failure everything goes back.
    The *Dashboard address* card changes or removes the name later.
  - **Not hijacking a hand-made setup.** If a `caddy.service` that Rhino Serve did not create is running or enabled,
    the page says so and refuses to continue (and `rhinoserve caddy-config` is the way to feed that Caddy).
    The page also explains why it cannot manage Caddy on a machine that is not Linux, not systemd, or
    where rhinoserve is not root. In `--dev` mode Caddy is a child process on high ports
    (`RHINOSERVE_DEV_CADDY_PORTS=http:https`), so the whole flow runs on a laptop. It is the one in
    `RHINOSERVE_CADDY_BIN`, or else the downloaded one in the data directory, or else `caddy` on the `PATH`.
  - **Download Caddy** on the page gets the program and changes nothing else. Turning HTTPS on does it too.
  - **Domain check** (`domaincheck.rs`, the *Check* button; only names Rhino Serve serves, so it cannot be
    used to scan elsewhere). Looks up DNS (this server / Cloudflare / elsewhere / not found, using this
    machine's public address and Cloudflare's ranges), then makes a real HTTP and HTTPS request for
    `/.well-known/rhinoserve-check/<one-time token>`, which only this rhinoserve's proxy answers (a
    prefix compare per request, before routing). The token coming back proves the whole chain; when
    something else answers, its status and headers are turned into plain-language findings: DNS
    pointing elsewhere or missing, ports closed, certificate not ready, Cloudflare 52x errors with
    the matching fix, another web server on 443, and Cloudflare's own "Page not found" page caused by
    a Workers custom domain with Preview enabled (which we hit for real).
  - **Tests.** Unit tests for settings, email validation, the pinned release URLs and checksums, the unit file, CIDR matching, DNS classification, probe parsing,
    every diagnosis, the proxy token endpoint, the Cloudflare Caddyfile, and the enable/disable/failure/
    restart flows against a recording fake Caddy and a real listener move (including a regression test for
    the old port staying open under a multi-threaded runtime). `scripts/test-https-ui.sh` drives the real
    forms with a **real Caddy**: 38 checks including turning it on, a certificate issued on demand, the app
    seeing https and the visitor's address, no certificate for an unserved name, the dashboard over HTTPS
    with a Secure cookie, surviving a rhinoserve restart, turning it off, and a port conflict rolling
    everything back with the proxy still serving.
  - **On a real server.** `scripts/e2e/https.sh` runs the whole thing on systemd in CI: the real
    download, permissions, the control socket, turning it off with port 80 taken, and the repair of an
    older setup. Let's Encrypt itself was exercised earlier by hand on a live domain; Cloudflare mode's address handling
    is covered by unit tests and a hand-built equivalent running in production.
- **Dependency pin:** `hyper` is pinned to 1.11.0 in `Cargo.lock` because 1.12.0 would not
  resolve here.
- **Load test:** `scripts/loadtest.sh` (dev mode), or with `RHINOSERVE_MODE=system` as root on a Linux
  server (real systemd). Asserted on any machine: no request dropped or misrouted under 64
  keep-alive connections; the proxy's counters equal what was sent and bytes served; the rate limit
  admits `burst + rate x time` within 6% (measured 1199 against an expected 1200) with every
  rejection a 429 carrying `Retry-After`; a forged `X-Forwarded-For` does not evade it; unlimited
  projects are unaffected; per-client isolation (Linux, via a second loopback address); a
  zero-downtime redeploy under load (27,000 requests, none failed, old release stopped); 100
  concurrent slow requests and 800 simultaneous connections; a dead upstream gives a fast 502 while
  other projects keep serving; dashboard pages stay correct under load; memory does not grow over
  1.3 million further requests; idle CPU under 2%. Throughput is printed, not asserted.
- **Hostile traffic test:** `scripts/e2e/proxy.sh` (dev mode and real systemd) holds real sockets
  open against the real limits: slow headers and sign-ins, 2,500 idle connections, an app that never
  answers, one visitor taking more than their share, a page of 150 pictures, WebSockets that stay quiet or are abandoned,
  the sign-in cookie, unsigned webhooks, and running out of files.
- **Verification:** `cargo test --workspace` (122 unit tests); `scripts/smoke.sh` (184 end-to-end
  checks in dev mode against local git repos); and the same script with `RHINOSERVE_MODE=system`,
  which CI runs as root on a Linux machine with real systemd. Last results: 184 checks in dev mode,
  212 under real systemd, and the 43-check load test under real systemd, all passing. The script
  covers login, static and Node deploys, a redeploy under a continuous request loop (0 failures) with a 4s request in flight across
  the swap, a failed deploy keeping the old release, rollback, upgrade tunnelling, 429/404/503/400,
  untrusted-repo symlinks, signed webhooks (wrong secret, missing header, tampered body, wrong
  content type, replay), polling, a failing commit not redeploying, previews (production variable
  isolation, limit and eviction, cleanup), the audit log (no secret ever recorded), live log tailing
  and rotation, signed alert delivery with the webhook URL absent from the process list, an outage
  (freeze/thaw: exactly one firing and one resolved alert), metrics (a CPU burn is visible, the
  first CPU sample is empty not zero), resource alerts, restart relaunch or adoption (with no false
  alert), and delete. As a negative control, a drain timeout of 0 makes the in-flight check fail
  with a 502. The UI was checked in a headless browser earlier (console clean).

## Milestones

1. **Skeleton:** workspace, SQLite migrations, config, `rhinoserve init`, login/session, empty dashboard.
2. **Deploy MVP:** project CRUD, clone, detect + build (Rust/Node/Go/static), dev-mode runner, deploy log in UI.
3. **Serve (done):** proxy with host routing, health-gated swap, drain, rollback, domains, rate
   limiting, and the systemd runner.
4. **Triggers (done):** GitHub webhook + polling, branch auto-deploy, previews.
5. **Observability (done):** log streaming, metrics, uptime, alerts, audit log.
6. **TLS + hardening:** ACME, encrypted variables, rate limits, `rhinoserve install` (unit + user + dirs).
7. **Later:** multi-server agent mode, services.
