<img src="crates/rhinoserve-web/src/logo.svg" width="96" alt="Rhino Serve logo">

# Rhino Serve

**Docker-free deploys and a dashboard for your backends, in one Rust binary.**

Point Rhino Serve at a git repo, push, and the app is built on your server, health-checked, and swapped
in with zero downtime. No containers, no Kubernetes, no external services: just `git`, systemd and
a SQLite file (or your own PostgreSQL).

- **Push to deploy.** GitHub (or Gitea) webhooks, with a polling fallback for repos that cannot send them.
- **Zero-downtime swaps.** The new release must pass a health gate before the proxy switches to it. The old one drains, then stops. A failed build leaves the live release untouched.
- **Private repositories.** Each project can have its own read-only SSH key, made on the server and shown with the steps for GitHub, GitLab and others. Builds and apps cannot read it.
- **Upload a finished build.** Build in GitHub Actions or anywhere else and send a `.tar.gz` with an API token. Recommended for Rust, and for servers with 1 GB of memory. Only the packages of a Python app are still installed on the server. The project page has ready examples.
- **Branch previews.** Any other branch gets its own URL, with its own variables, and is cleaned up when the branch is deleted.
- **More than a web process.** Workers, scheduled jobs, a command before each deploy (migrations), and folders that survive deploys.
- **Built-in reverse proxy.** Host routing, WebSocket tunnelling, per-project rate limiting and fixed public ports.
- **Observability included.** Live logs, CPU/memory and request charts, per-route latency, uptime checks, alerts and an audit log.
- **Sandboxed apps.** Under systemd, each project runs as its own unprivileged user in a hardened unit.
- **Small.** Idle, it measured about 5 MB of memory and 0% CPU with two apps deployed (laptop, release build, [`scripts/bench.sh`](scripts/bench.sh)).

> **Status: pre-1.0, milestones 1 to 5 of [the roadmap](#roadmap) are done.** Read this before exposing it to the internet:
>
> - **No TLS yet.** The proxy and dashboard speak plain HTTP. Terminate TLS in front of Rhino Serve, and add `--secure-cookies` so that the session cookie is never sent over plain HTTP. You can leave that out only if the TLS proxy runs on this machine and sends `X-Forwarded-Proto: https`; if it reaches the dashboard through `--proxy-bind`, that also takes `--trust-local-proxy`.
> - **Keep a copy of the secret key.** Variables, webhook secrets and tokens are encrypted in the database with the key in `/etc/rhinoserve/secret.key`. Without it they are gone: run `rhinoserve key export` and keep what it prints somewhere else.
> - **Apps may bind `0.0.0.0`**, so block their ports at your firewall; only the proxy's ports need to be public.

## How a deploy works

```mermaid
flowchart LR
    A[git push] --> B[webhook or poll]
    B --> C[clone + build<br/>as the project's user]
    C --> D[start new release<br/>on a fresh port]
    D --> E{health gate:<br/>3 passes in 60s}
    E -- pass --> F[atomic route swap]
    F --> G[drain old release<br/>up to 30s, then stop]
    E -- fail --> H[stop new release<br/>old one keeps serving]
```

Deploys move through `queued → cloning → building → starting → live | failed`. The live release plus
the two newest others are kept on disk, and **rollback** to a kept release is the same health-gated
swap with no rebuild.

Builds run one at a time on the whole server, in the order they were asked for. The others stay
`queued`, and their log says what they wait for. Cancelling a deploy, or restarting Rhino Serve, ends its
build with everything it started; deploys that were still queued run after the restart. A build may
take 30 minutes.

Logs are kept for the newest 10 deploys of a project and for every release still on disk. Older ones
are deleted.

## Requirements

| | |
|---|---|
| To build | Rust 1.85+ |
| To run | `git`, and `curl` (alert and Doppler delivery shell out to it) |
| Dev mode (`--dev`) | macOS or Linux. Apps run as plain child processes. |
| Production mode | Linux with systemd, running as root. Without `--dev`, `serve` refuses to start otherwise. Builds also need the D-Bus system bus (on Debian and Ubuntu: the `dbus` package); without it, live apps keep running and deploys fail with a message that says so. |
| Your apps | Nothing to install for Node.js, Python and Go: see [Versions](#nodejs-python-and-go-versions). Rust apps are best built elsewhere; to build one here, install `cargo` for all users. In dev mode, apps use what your computer has |

## Quickstart (local, dev mode)

```sh
git clone https://github.com/neerajvipparla/rhinoserve.git
cd rhinoserve
cargo build --release

# Run the dashboard on :8080 and the app proxy on :8081. Data lives in ./.rhinoserve in dev mode.
target/release/rhinoserve --dev serve --bind 127.0.0.1:8080 --proxy-bind 127.0.0.1:8081

# In another terminal: a private link that makes your account and sets up the rest in the browser
target/release/rhinoserve --dev setup-link
```

Open the `http://localhost:8080/setup#…` link it prints (on your own computer, skip the SSH step). The
setup can be closed at any time. For more projects, choose **New project** on the dashboard. Give it a repo URL or a local git
folder (the form suggests repos found under your home directory) and a production branch. Rhino Serve
detects the stack, builds, and routes the project's hostname through the proxy.

Without a browser, `rhinoserve init --username admin` makes the account and asks for a password. `curl 127.0.0.1:8080/healthz` answers `ok`.

## Running on a server

On a server with systemd and D-Bus (Ubuntu 24.04 and 26.04, Debian 12 and 13), as root:

```sh
sudo target/release/rhinoserve install   # from a build for Linux; asks about swap if the server has none
```

`install` puts the program in `/usr/local/bin`, sets up a systemd service that starts with the server,
and prints a private link that makes your account and sets up the rest in the browser. It works once,
for an hour; `sudo rhinoserve setup-link` prints a new one. Run `install` again at any time: it repairs
what is missing and leaves your data, your settings and a healthy service alone. Once there is a published release, this does the same
without building anything:

```sh
curl -fsSL https://github.com/neerajvipparla/rhinoserve/releases/latest/download/install.sh | sudo sh
```

- The dashboard listens on `127.0.0.1:8080`, which only the server itself can reach. Open it through `ssh -L 8080:127.0.0.1:8080 <server>`, or serve it on a domain with `install --dashboard-host rhinoserve.example.com`. Apps are on port 80.
- Settings are in `/etc/rhinoserve/rhinoserve.env` (see [Configuration](#configuration)). After a change, run `systemctl restart rhinoserve`. Apps run in units of their own, so they keep running.
- Data goes in `/srv/rhinoserve` unless you give `rhinoserve --data-dir <folder> install`. The path must not contain whitespace or sit under `/tmp`, `/home` or `/run`. Databases that Rhino Serve took out of use, and that may have something the current one does not, are kept in its folder `set-aside`; only you delete those.
- For previews, point a wildcard DNS record at the server. Add each project's domains in the dashboard.
- For HTTPS, use the dashboard's *HTTPS* page instead of putting anything in front of Rhino Serve yourself (see Features). It moves Rhino Serve's proxy off ports 80 and 443 on its own.

| To | Run as root |
|---|---|
| Update to the newest release | `rhinoserve update` (`--check` only looks). If the new version does not start, the old one comes back with its database. |
| Go back to the version before | `rhinoserve update --rollback`. If that version needs the database from before, it asks first, and keeps the one in use now. |
| Remove Rhino Serve and keep the data | `rhinoserve uninstall`. Installing it again picks up where you left off. |
| Remove the data as well | `rhinoserve uninstall --delete-data` |
| Move a server from serveit, the old name | `rhinoserve install --from-serveit`, with the new program. Apps are down for a short while. If it does not work, serveit comes back. |

## Deploying an app

Rhino Serve picks the first match, in this order:

| Found in repo | Stack | Default build | Default start |
|---|---|---|---|
| `Cargo.toml` | Rust | `cargo build --release` | `./target/release/<package name>` |
| `go.mod` | Go | `go build -o app .`, or `./cmd/<name>` instead of `.` if that is the only program | `./app` |
| `package.json` | Node | `pnpm`, `yarn` or `npm ci` by lockfile (else `npm install`), then the `build` script if there is one | the `start` script, else `main`, else `index.js` |
| `uv.lock`, `poetry.lock`, `requirements.txt`, `pyproject.toml` | Python | uv, Poetry or pip, into a `.venv` of each release | the `web:` line of a `Procfile`, else a Django, FastAPI or Flask app in the usual files. Without `gunicorn` or `uvicorn` in your list, Rhino Serve adds the one it needs |
| `index.html` | Static site | none | served by Rhino Serve |

Your app must listen on **`$PORT`**. Rhino Serve assigns a fresh port per release, so a redeploy never
changes what the proxy exposes.

Nothing detected, or the guess is wrong? Either add a `rhinoserve.toml` to the repo, or fill in the
**Build and start commands** card on the project page (dashboard values replace anything from
`rhinoserve.toml` or detection; blank fields leave detection in charge).

### Node.js, Python and Go versions

In production mode Rhino Serve downloads the version your repo asks for and keeps it for as long as a
release uses it. The build log says which one it picked and why. The first file that names one counts:

| | Looks in | Otherwise |
|---|---|---|
| Node.js | `.nvmrc`, `.node-version`, `engines.node` in `package.json`, `.tool-versions` | 24 |
| Python | `.python-version`, `runtime.txt`, `requires-python` in `pyproject.toml`, `.tool-versions` | 3.13 |
| Go | `toolchain` and then `go` in `go.mod`, `.tool-versions` | the newest |
| pnpm, Yarn | `packageManager` in `package.json`, then the format of the lock file | |

Ranges work (`>=20 <23`, `>=3.11,<3.14`). A Node.js or Go that you installed on the server for all users is
used instead when its version fits. The downloads go to `/opt/rhinoserve/tools`, which apps can read but not
change, and need about 600 MB of free disk space.

```toml
[app]
start  = "./target/release/api"   # default: detected
health = "/healthz"               # must answer 2xx/3xx. Default: any answer to GET / except 502-504
memory = "512M"                   # used when the project's settings have no memory limit

[app.rate_limit]
requests_per_second = 50          # per client IP, per project
burst               = 100         # default: 2x requests_per_second

[build]
install  = "npm ci"               # default: detected from the lockfile
commands = ["npm run build"]

[static]
dir = "dist"                      # serve a static site from this directory
spa = true                        # fall back to index.html for unknown paths

[storage]
keep = ["uploads", "data"]        # folders that survive every deploy and rollback

[deploy]
before = "npm run migrate"        # runs once in the new version before it goes live

[workers]                         # processes without a port that run next to the app
queue = "node worker.js"

[cron.nightly]
schedule = "0 3 * * *"            # minute, hour, day of the month, month, day of the week
timezone = "Europe/Berlin"        # default: UTC
run      = "node report.js"
timeout_minutes = 30              # default: 60, at most 1440
```

These are the only supported keys. Unknown or not-yet-built keys log a warning in the build log.
Domains are managed in the dashboard, not in `rhinoserve.toml`.

## Command line

The same program, on your laptop or in a coding agent, works with your server from elsewhere. Make an
API token on the Account page, then:

```sh
rhinoserve login https://deploy.example.com          # asks for the token
rhinoserve deploy my-api --wait                      # from its repository
rhinoserve deploy my-site --upload ./dist --wait     # or a folder that is built already
rhinoserve logs my-api --follow
printf %s "$KEY" | rhinoserve env set my-api API_KEY && rhinoserve restart my-api
rhinoserve rollback my-api
```

Every command takes `--json`, and `rhinoserve help --agents` is a one-page guide for AI agents.
Details, exit codes and where the token is kept: [docs/API.md](docs/API.md). There are ready downloads
for Linux; on a Mac, build it with `cargo build --release -p rhinoserve`.

## Files, migrations, workers and jobs

All four are set in `rhinoserve.toml` (above) or on the project page under *Workers, jobs and files*.
What is set on the page is used instead of the same list in the file. A change applies from the next
deploy, and a rollback brings back what that version had. All of it runs as the project's own
user, with its variables and the sandbox of the app, and together with the app it stays under the
project's **memory limit**. During a deploy, when the old and the new version run side by side, each
has the full limit. If memory runs short, a job or a worker is stopped before the app, even a small
one. Among those it is usually the one that uses most.

**Kept folders.** Everything else an app writes into its own directory is gone after the next
deploy. A kept folder is outside the versions, and each version has a link to it in the same place.

- The first time, it starts with the files the repository has there. After the app has run once, the
  kept files win: later changes to them in the repository are not copied, and the deploy's log says so.
- **Does the app store files there already?** They are not copied: the kept folder starts as above, and
  the old files stay in the version that wrote them. They are deleted with it, once 3 newer versions
  have gone live. The page and the deploy's log give the full path. Copy what you need, with the
  project stopped if it is a database.
- A build can read it but not write to it. If the build deletes or replaces it, the deploy fails.
- To move a file into it from elsewhere in the project, copy it. A plain rename fails (`EXDEV`),
  because it is a place of its own.
- Take a folder off the list, and its files stay until you delete them on the page.
- Going back to a version from before the folder was kept shows that version its own old files.
- A preview has its own, which start the same way. They never contain production's files.
- Deleting the project deletes them. There is no backup of them yet.

**SQLite in a kept folder** works, with two things to know. For some seconds of every deploy the old and
the new version have the database open at the same time. SQLite allows that, but only one of them can
write at a time: turn on WAL mode and set a busy timeout (`PRAGMA journal_mode=WAL; PRAGMA
busy_timeout=5000;`), or one of them gets `database is locked`. And keep the whole folder, not the
file alone, because SQLite puts two more files next to it.

**The command before a deploy** is for database migrations. It runs once per deploy, after the build
and before the new version starts, for 10 minutes at most (`RHINOSERVE_BEFORE_DEPLOY_TIMEOUT_SECS`
changes that). If it fails, the deploy fails and the old version stays live. That version is still
serving visitors meanwhile, so a migration must leave a database that both can work with: add a
column in one deploy, and remove the old one in a later one. A rollback does not run it and does not
undo it. A preview runs it too, unless previews get production's variables: then it could change
production's database, so it is skipped and the log says so.

**Workers** start when the new version is live, after all workers of the old one have ended. They get
SIGTERM and 30 seconds to finish. A worker that ends, for whatever reason, is started again after
5 seconds. They keep running while Rhino Serve restarts, and stop with the project. Previews have none
unless you turn that on.

**Scheduled jobs** run while the project is live.

- A job that is still running is not started again. Its entry says how often it came due meanwhile.
- If the server or Rhino Serve was off when a job was due, it runs once when they are back, if that was less
  than an hour ago. Earlier times are skipped. Several missed times make one run.
- When the clocks change, a job with a fixed hour still runs exactly once that day.
- A job goes on through a deploy, in the version it was started in, and through a restart of Rhino Serve.
  Stopping the project stops it.
- A run that fails or takes longer than its time limit raises an alert, which ends with the next run
  that succeeds. The last 20 runs of each job are kept with their logs.

## Features

**Auto-deploy.** Add `POST /hooks/github/<project id>` as a webhook with the secret shown on the
project page (JSON content type, `push` events). The `X-Hub-Signature-256` HMAC is verified in
constant time before the body is parsed. Polling (`--poll-interval`) covers repos that cannot send
webhooks, and a webhook plus a poll for the same push make one deploy.

**Branch previews.** With previews on, a push to any other branch creates a child project served at
`<branch-slug>-<project>.<base-domain>`; you can also create one by hand. Previews get only the
project's *preview variables* unless you opt in to inheriting production's. The limit is 3 by
default (max 20) and the least recently active one is evicted. A preview is deleted when its branch is.

**Proxy.** Routes by `Host`, streams request and response bodies, tunnels WebSockets, sets
`X-Forwarded-*` from the TCP peer (never from client headers), and answers 404 (unknown host), 503
(no live release, or over 200 requests in flight), 502/504 (upstream failed) and 429 (rate limited,
or over 100 requests in flight from one address, with `Retry-After`). Requests wait up to 5 seconds
for their turn before they are refused for having too many in flight. Slow clients are dropped, at
most 2,000 connections are open at once, one address gets at most half of each limit, and apps never
see the dashboard's sign-in cookie. If you run your own reverse proxy on the same machine, start
Rhino Serve with `--trust-local-proxy`; otherwise all its visitors count as one. A load balancer on
another machine always counts as one visitor, so a busy site behind one gets half of each limit.

**Public ports.** A project can claim a fixed port on the proxy (project page > *Public port*), so
a cloud security group can name one stable port and the app is reachable by IP. The port is bound
before the setting is saved, so a busy port is refused and the old one stays open. It is plain HTTP.

**HTTPS, from the dashboard.** The *HTTPS* page installs and runs Caddy for you, so nobody has to
SSH in: pick how visitors reach the server (straight to it, behind Cloudflare, or a private CA for
testing), click *Turn on HTTPS*, and Rhino Serve downloads Caddy (checked against the
SHA-512 built into Rhino Serve), moves its own proxy to `127.0.0.1:480`, starts Caddy on ports 80 and 443 as its own
systemd service, and gets a certificate the first time each domain is visited, but only for names
Rhino Serve serves. If anything fails it puts everything back and says why; the choice survives
restarts. It needs a Linux server with systemd and Rhino Serve running as root, and ports 80 and 443
free. A *Check* button per domain looks up its DNS, makes a real request to it and explains what
it found, for example a Cloudflare setting that answers before the request reaches your server.
Already run your own Caddy? `rhinoserve caddy-config [--cloudflare]` prints a ready-to-use Caddyfile.

**Doppler.** Paste a Doppler service token on the project page and Rhino Serve fetches that config's
secrets on every deploy. If Doppler is down, a *new deploy fails* rather than shipping stale
secrets, while restarts and rollbacks fall back to the last good copy.

**Logs, metrics and uptime.** App logs stream live over SSE and rotate by size. Under systemd, CPU
and memory come from the app's cgroup. The proxy counts requests, errors, bytes and p50/p95 latency
per project and per route pattern (`GET /orders/:id`) without locking. Uptime is checked every
minute through the same path the proxy uses.

**Alerts.** Down, high CPU, high memory, high disk and failed deploys, delivered as an
HMAC-SHA256-signed JSON POST (`X-Rhinoserve-Signature-256`) whose body works for both Slack and
Discord. There is no email yet.

**Audit log.** Logins, deploys, rollbacks, settings and automatic actions are recorded with who and
from where. Secrets and variable values never are.

**Stop and Cancel.** Stop a running project, or cancel a deploy in progress, from the dashboard.

**JSON API.** Projects, deploys, logs, variables, rollback, stop and start, and the measurements,
under `/api/v1`. Create a token on the Account page, for everything or for one project, and send it as
`Authorization: Bearer <token>`. Every route and error is in [docs/API.md](docs/API.md).

## Configuration

Global options go before or after the subcommand. Every one can be set with an environment variable.

| Flag | Environment variable | Default | What it does |
|---|---|---|---|
| `--dev` | | off | Plain child processes instead of systemd; data in `./.rhinoserve` |
| `--data-dir` | `RHINOSERVE_DATA_DIR` | `./.rhinoserve` with `--dev`, else `/srv/rhinoserve` | Database, repos, releases, logs |
| `--database-url` | `RHINOSERVE_DATABASE_URL` | SQLite file | Keep Rhino Serve's data in PostgreSQL |
| `--database-url-file` | `RHINOSERVE_DATABASE_URL_FILE` | | Read the URL from the first line of a file |
| `--secret-key-file` | `RHINOSERVE_SECRET_KEY_FILE` | `<data dir>/secret.key` with `--dev`, else `/etc/rhinoserve/secret.key` | The key that encrypts the secrets in the database; created at the first start |

`rhinoserve serve` also takes:

| Flag | Environment variable | Default | What it does |
|---|---|---|---|
| `--bind` | `RHINOSERVE_BIND` | `127.0.0.1:8080` | Dashboard address |
| `--proxy-bind` | `RHINOSERVE_PROXY_BIND` | off | Run the app proxy here, e.g. `0.0.0.0:80` |
| `--dashboard-host` | `RHINOSERVE_DASHBOARD_HOST` | | Also serve the dashboard through the proxy on this host (needs `--proxy-bind`) |
| `--secure-cookies` | | off | Always mark the session cookie `Secure`. Without it, that happens for sign-ins that came over HTTPS according to a proxy on this machine |
| `--poll-interval` | `RHINOSERVE_POLL_INTERVAL` | `60` | Seconds between `git ls-remote` checks of auto-deploy projects (0 = never) |
| `--check-interval` | `RHINOSERVE_CHECK_INTERVAL` | `60` | Seconds between uptime checks (0 = never) |
| `--monitor-interval` | `RHINOSERVE_MONITOR_INTERVAL` | `60` | Seconds between housekeeping and metric samples |
| `--build-memory-mb` | `RHINOSERVE_BUILD_MEMORY_MB` | half of the machine's | The most memory one build may use |
| `--log-max-mb` | `RHINOSERVE_LOG_MAX_MB` | `10` | Rotate an app's log past this size |
| `--repos-dir` | `RHINOSERVE_REPOS_DIR` | your home directory | Where the new-project form looks for git repos |
| `--no-repos-dir` | | off | Don't suggest local repos |

`RHINOSERVE_DOPPLER_API` overrides the Doppler API URL (for tests and gateways).

## Database

Rhino Serve keeps its own state (users, projects, deploys, metrics, audit) in **SQLite** by default.
Repositories, releases and logs always stay on the server's disk. To use **PostgreSQL** (Supabase,
Neon, RDS, or your own), set the URL:

```sh
printf 'postgresql://user:password@host:5432/postgres\n' > /etc/rhinoserve/db-url && chmod 600 /etc/rhinoserve/db-url
rhinoserve --database-url-file /etc/rhinoserve/db-url db check
rhinoserve --database-url-file /etc/rhinoserve/db-url db import-sqlite   # copy an existing SQLite database in
```

- Prefer the file or the environment variable over `--database-url`: arguments are visible in `ps`.
- Remote hosts default to `sslmode=require` (encrypted, certificate not verified; with `channel_binding=require`, as in Neon's addresses, it is verified). For a verified connection use `?sslmode=verify-full`, plus `&sslrootcert=/path/ca.crt` for a private CA.
- **Supabase:** use the direct connection or the session pooler (port 5432). The transaction pooler (6543) does not work, because Rhino Serve relies on prepared statements and a session-level lock.
- One Rhino Serve per database (or per schema). A second `serve` refuses to start.
- Keep Rhino Serve and the database in the same region: every dashboard page runs queries.
- `db import-sqlite` needs an empty destination, runs in one transaction and leaves the SQLite file untouched. Secrets are copied encrypted: the same secret key file must be used afterwards.

Schema changes are numbered SQL files applied automatically at startup. See
[`crates/rhinoserve-core/migrations/README.md`](crates/rhinoserve-core/migrations/README.md).

## Security model

Under systemd, Rhino Serve creates one system user per project (`sv-<project id>`). Builds and the app
both run as it, from a cleared environment, in a transient unit with `NoNewPrivileges`,
`ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `PrivateDevices`, kernel and cgroup
protections, a syscall filter, `TasksMax`, and the cloud metadata address (`169.254.169.254`)
blocked. Variables reach the app through a root-owned `0600` env file, never a command line.
Repository files like `rhinoserve.toml` are read without following symlinks. These users cannot log in, and
cannot reach the system's D-Bus, so no other service runs anything for them outside the unit.

**Memory.** A new project's app may use 512 MB; change that in the project's settings, or clear it
there and set `app.memory` in `rhinoserve.toml` (the setting wins if both are set). An app that goes
over is stopped and started again, and its log says so. A build gets half of the machine's memory
(`--build-memory-mb`), and is what the kernel ends first if the server runs out.

**Will it fit?** The dashboard says whether there is room for another app, a project's page whether its
next deploy fits, and the System page shows the numbers: what each app uses, the most it used in 7 days,
what it may use, what its builds need, and what is left of memory and disk. What was never measured is a
guess, and says so. After a build that ran out of memory, the next one is not expected to fit. If a
deploy probably does not fit, its page and its log say why and what helps. It is never stopped for that.
In the terminal: `rhinoserve fit`. As JSON: `GET /api/v1/server`.

The dashboard uses argon2id passwords, optional two-factor sign-in, `HttpOnly; SameSite=Lax`
sessions (only a hash is stored) and an `Origin` check on every non-GET request. Five wrong
passwords for a user lock out the address they came from for five minutes, not the user.

Secrets are encrypted in the database with a key kept outside it. If the key file is missing or
wrong, Rhino Serve does not start and changes nothing; `rhinoserve key import` puts it back from the
recovery key. Running apps still get their variables from a root-only file on the server.
Stop Rhino Serve before you restore a backup of its database, and if it comes from another server,
import that server's recovery key before you start again.
A single damaged value does not stop the server: only what needs it fails, and says so. A project with
one can still be deleted. To list such values, or to start over if the key and its copy are both lost,
run `rhinoserve key clear-unreadable`. It removes nothing unless you add `--delete`. Copy the database
before you do: another recovery key may still read what this one cannot.

Locked out? As root on the server: `rhinoserve user reset-password --username <name>`, and
`rhinoserve user disable-two-factor --username <name>` if the phone is gone.

Not done yet: TLS, per-app CPU limits, and opening the
OS firewall. Dev mode has none of the isolation: apps run as you.

## Development

| Crate | Job |
|---|---|
| [`rhinoserve`](crates/rhinoserve) | The binary: CLI and server entry point |
| [`rhinoserve-core`](crates/rhinoserve-core) | Config, models, the store (SQLite and PostgreSQL), migrations |
| [`rhinoserve-build`](crates/rhinoserve-build) | Stack detection and build plans |
| [`rhinoserve-run`](crates/rhinoserve-run) | The systemd runner, the dev supervisor, health checks, static sites |
| [`rhinoserve-proxy`](crates/rhinoserve-proxy) | Host router, rate limiting, request metrics |
| [`rhinoserve-web`](crates/rhinoserve-web) | Dashboard, JSON API, webhooks, deploy engine, monitor, alerts |
| [`rhinoserve-bench`](crates/rhinoserve-bench) | HTTP load generator and stand-in app used by the benchmark scripts |

```sh
cargo test --workspace           # unit tests; runs on SQLite
scripts/smoke.sh                 # end to end in dev mode (needs git, curl, node, npm, python3, lsof)
scripts/loadtest.sh              # proxy, rate limit and resource behaviour under load
scripts/bench.sh [label]         # throughput and resource numbers
scripts/test-postgres-tls.sh     # the database tests that need TLS, with this machine's own PostgreSQL
```

The same smoke test against real systemd, and the whole suite against PostgreSQL, run on GitHub's
Linux machines: see [CONTRIBUTING.md](CONTRIBUTING.md). Nothing here uses Docker.

The dashboard is server-rendered ([maud](https://maud.lambda.xyz)) with one embedded stylesheet and
no JavaScript beyond the live log streams, so there is no Node build step.

For the full design, trade-offs and measured numbers, read [`docs/DESIGN.md`](docs/DESIGN.md).
Its "As built" section records where the code differs from the original design.

## Roadmap

1. ✅ Skeleton: workspace, migrations, `init`, login, dashboard
2. ✅ Deploy MVP: projects, clone, detect and build, dev runner
3. ✅ Serve: proxy, health-gated swap, drain, rollback, domains, rate limiting, systemd runner
4. ✅ Triggers: webhooks, polling, auto-deploy, branch previews
5. ✅ Observability: logs, metrics, uptime, alerts, audit log
6. **Next:** TLS (ACME). Done: encrypted secrets, API tokens, two-factor sign-in, `rhinoserve install`
7. Later: workers and cron, multi-server agent mode, managed services

Rhino Serve is modeled on [Ox](https://deploywithox.com) and Coolify.
