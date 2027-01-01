# The JSON API and the command line

## Signing requests

Make a token on the dashboard's Account page, for everything or for one project, and send it as
`Authorization: Bearer rhs_...`. The dashboard's session cookie works too; then requests that change
something must come from the dashboard's own origin.

A token for one project reaches `/api/v1/projects/{id}` and below, `/api/v1/deploys/{id}` and below
for that project's deploys, and `GET /api/v1/projects`. Its previews count as the project. Everything
else answers `403`.

## Errors

Every error under `/api/` is `{"error": "what happened and what to do", "code": "..."}`.

| Status | `code` |
|---|---|
| 400, 415, 422 | `bad_request`, `no_repository` (the project only takes uploads), `preview` (a preview has no variables of its own) |
| 401 | `unauthorized` |
| 403 | `forbidden` |
| 404 | `not_found` |
| 405 | `method_not_allowed` |
| 408 | `timeout` |
| 409 | `busy` (a deploy, rollback or stop is at work: try later), `not_possible` (the message says why), `stopped` (a restart failed, and the app is down) |
| 413 | `too_large` |
| 429 | `rate_limited` |
| 500 | `server_error` |
| 503 | `unavailable` (with `Retry-After`) |
| 507 | `no_space` |

Fields may be added to any answer. Existing ones stay.

## Routes

### Projects and deploys

| Route | Answer |
|---|---|
| `GET /api/v1/projects` | Array of projects. Each has `id`, `name`, `repo_url` (`""`: uploads only), `branch`, `parent_id`, `current_deploy_id`, `public_port`, `domains`, `status` (of the current release, or `null`) and its settings. Never variables or secrets. |
| `GET /api/v1/projects/{id}` | `{"project": ..., "deploys": [...]}`: the newest 30 deploys. |
| `GET /api/v1/deploys/{id}` | A deploy: `id`, `project_id`, `branch`, `commit_sha`, `commit_message`, `status` (`queued`, `cloning`, `building`, `starting`, `live`, `superseded`, `failed`, `cancelled`, `stopped`), `error`, `source`, `port`, `pid`, `created_at`, `started_at`, `finished_at`. |
| `POST /api/v1/projects/{id}/deploy` | Deploys the configured branch. `{"deploy_id": n}`. |
| `POST /api/v1/projects/{id}/upload` | The body is a `.tar.gz` of the files to run, at most 512 MB. Optional headers `X-SHA256`, `X-Commit`, `X-Commit-Message`. `202 {"deploy_id": n, "sha256": "..."}`. |

### Logs

Ask again with the `cursor` of the last answer to get what was written since. At most 64 KB come at a
time. If the log was rotated or cut meanwhile, `data` starts with a line that says so.

| Route | Answer |
|---|---|
| `GET /api/v1/deploys/{id}/log?cursor=` | The build log: `{"deploy_id", "status", "data", "cursor", "done"}`. `done`: the deploy is over and everything was read. To a token for one project, other projects' names are shown as `*`. |
| `GET /api/v1/projects/{id}/logs?cursor=&deploy=&worker=&run=` | What the app (or a worker, or a job's run) wrote, starting with the last 64 KB: `{"deploy_id", "data", "cursor"}`. Without `deploy` it is the live release, so `deploy_id` changes when another goes live: ask again without a cursor. |

### Variables and the release

| Route | Answer |
|---|---|
| `GET /api/v1/projects/{id}/env` | `{"variables": [{"name"}]}`; with `?values=true` also `value`, and the audit log records it. |
| `POST /api/v1/projects/{id}/env` | Body `{"set": {"NAME": "value"}, "unset": ["NAME"]}`. A value cannot hold a line break. `{"added", "changed", "removed"}`. The app sees it from its next start. |
| `POST /api/v1/projects/{id}/rollback` | Body empty or `{"deploy_id": n}`; without it, the release that was live before this one. Answers when it is healthy: `{"deploy_id", "status": "live"}`. |
| `POST /api/v1/projects/{id}/stop` | `{"deploy_id", "status": "stopped", "already"}`. |
| `POST /api/v1/projects/{id}/start` | `{"deploy_id", "status": "live", "already"}`. |
| `POST /api/v1/projects/{id}/restart` | As `start`. The app is unavailable until it is healthy again. If it does not get healthy, it stays stopped: `409` with the code `stopped`. |

### Measurements and the server

| Route | Answer |
|---|---|
| `GET /api/v1/projects/{id}/metrics?hours=` | `{"hours", "points"}`. |
| `GET /api/v1/projects/{id}/routes?hours=` | `{"hours", "routes"}`: requests per route. |
| `GET /api/v1/projects/{id}/uptime` | `{"window_hours", "checks", "ok", "up_pct", "last", "down_alert"}`. |
| `GET /api/v1/server` | Will it fit? `{"new_app", "memory", "disk", "projects", "notes"}`. `new_app` and each project's `deploy` are `{"fits": "yes", "tight", "no" or "unknown", "about": "build", "memory" or "disk", "why", "guess", "advice"}`. Sizes are in bytes, `null` is "not known". |
| `GET /api/v1/system/metrics?hours=` | `{"hours", "points"}`. |
| `GET /api/v1/proxy/stats` | `{"unrouted", "projects"}`. |
| `GET /api/v1/alerts` | `{"webhook_configured", "firing", "recent"}`. |
| `GET /api/v1/audit?limit=&before=` | Array of `{"id", "ts", "actor", "ip", "action", "target", "detail"}`. |
| `GET /api/v1/https` | `{"enabled", "active", "mode", "email", "caddy", "ports", "proxy", "job", "log"}`. |
| `GET /api/v1/caddy/ask?domain=` | For Caddy on the same machine, without a token: may it get a certificate for this name? |

## The command line

The `rhinoserve` program is also the client. `rhinoserve <command> --help` describes each command, and
`rhinoserve help --agents` is a short page for AI agents.

### Where the token is

`rhinoserve login <address>` reads the token from standard input, `--token-file`, or a prompt. It saves
it with the address in `~/.config/rhinoserve/cli.json` (`$XDG_CONFIG_HOME`, or the file in
`RHINOSERVE_CONFIG`), readable by its owner only. `RHINOSERVE_URL` and `RHINOSERVE_TOKEN` override it; a
saved token is only sent to the address it was saved with. Redirects are not followed.

Plain HTTP works to the same computer (so also through an SSH tunnel). To another machine it needs
`login --allow-http`, or `RHINOSERVE_ALLOW_HTTP=1`. For a private certificate authority, such as
Caddy's own, set `RHINOSERVE_CA_FILE`. `HTTPS_PROXY` is not used.

### `--json`

One JSON value on one line of standard output. Errors: `{"error", "code"}`, with the codes above or
`usage`, `unreachable`, `deploy_failed`, `replaced`, `unknown_outcome`, `interrupted`. Progress and
notes go to standard error. A command line that cannot be read at all (an unknown option, say) gets
plain text on standard error and exit code 2.

| Command | Output |
|---|---|
| `login` | `{"url", "projects": count, "config_file"}` |
| `logout` | `{"logged_out": true}` |
| `projects` | `{"projects": [...]}` |
| `status` | `{"project": ..., "deploys": [at most 10]}` |
| `fit` | As `GET /api/v1/server` |
| `deploy` | `{"project", "deploy_id"}` |
| `deploy --wait` | `{"project", "deploy_id", "status": "live", "deploy": ...}`; the build log goes to standard error |
| `logs` | `{"deploy_id", "log"}` |
| `logs --follow` | A line `{"deploy_id", "data"}` for each piece |
| `env list` | As the API |
| `env set`, `env unset` | `{"added", "changed", "removed"}` |
| `rollback`, `stop`, `start`, `restart` | As the API |

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Done. With `deploy --wait`: the deploy is live. |
| 1 | Refused; the message says why. |
| 2 | Wrong arguments, or a token given as one. |
| 3 | No token, or it was refused. |
| 4 | The server cannot be reached. |
| 5 | The deploy failed, or a restart left the app stopped. |
| 6 | The deploy was cancelled, or replaced by a newer one. |
| 7 | The outcome is unknown: the connection was lost, or `--timeout` passed. Check `status` before repeating. |
| 130 | Ctrl-C while waiting for a deploy. The deploy goes on. |

A command that watches keeps trying for two minutes when the server cannot be reached.
