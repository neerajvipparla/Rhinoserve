<img src="crates/rhinoserve-web/src/logo.svg" width="96" alt="Rhino Serve logo">

# Rhino Serve

**Deploy your backends from Git to one small Linux server, with a dashboard and without Docker.**

[Why](#why-this-exists) · [Setup](#setup) · [Deploy your first app](#deploy-your-first-app) · [Guide](docs/GUIDE.md) · [API and command line](docs/API.md) · [Security](SECURITY.md)

![The Rhino Serve dashboard with four running projects, with demo data](docs/images/dashboard.png)

Give Rhino Serve a repository. It builds your app on the server, checks that it answers, and only then
sends visitors to it. It is one program written in Rust, for people who run a few APIs, workers and web
apps on a server with 1 or 2 GB of memory.

> **Not released yet.** There is no release to download, so the one-command install below does not work
> yet. Until the first release, [build from source](#try-it-on-your-computer).

## Why this exists

A cheap server with 1 or 2 GB of memory can run several small backends. What it often cannot do is run
them next to a heavy deploy tool, and build them as well. The tool takes its share of the memory all day.
Then a build needs a lot at once, the server runs out, and the apps your visitors are using go down.

[Coolify](https://coolify.io/docs/get-started/installation) and
[Dokploy](https://docs.dokploy.com/docs/core/installation) are good tools, built on Docker, and a better
choice on a bigger server. Both ask for at least 2 GB of memory to start with, and both warn about
[builds that stop a small server from responding](https://coolify.io/docs/troubleshoot/server/crash-during-build).

Rhino Serve is for the other case: you pay for a small server and want your apps to get most of it. So
it is one small program, your apps are ordinary Linux processes managed by systemd, and a build has a
memory limit, so that it cannot use everything. There are no images and no containers.

## What it solves

| Problem | What Rhino Serve does |
|---|---|
| The deploy tool itself needs a lot of memory | One process. In our measurement it used [15.5 MB when idle](#how-much-memory-it-uses) |
| A build takes the whole server down | Builds run one at a time, and each gets at most half of the memory by default |
| One greedy app starves the others | Each new project's app has a 512 MB limit, which you can change |
| The server is too small to build at all | Build in GitHub Actions or on your computer, and upload the result |
| A bad deploy breaks the live app | The new version must pass a health check first. If it fails, the old one keeps serving |
| HTTPS is one more thing to set up | Turn it on in the dashboard. Rhino Serve sets up Caddy and certificates for you |

## Features

- **Deploys:** on `git push` (webhook or polling), by upload, or by command. Rollback without a rebuild. A preview of any other branch at its own address.
- **Apps:** Node.js, Python, Go, Rust and static sites. Workers, scheduled jobs, a command before each deploy (for migrations), and folders that survive deploys.
- **Traffic:** built-in proxy with your domains, HTTPS, WebSockets, rate limits and optional fixed ports.
- **Watching:** live logs, memory, CPU and request charts, uptime checks, alerts to Slack or Discord, an audit log, and a "will it fit?" check for your next app.
- **Security:** each project runs as its own user in a locked-down systemd unit. Encrypted secrets, two-factor sign-in, private repositories with read-only keys.
- **Automation:** a JSON API and a command line with `--json` output, for CI and AI agents.

## Setup

### On a server

| You need | |
|---|---|
| System | Ubuntu 24.04 or 26.04, or Debian 12 or 13, on x86-64 or ARM64. Root access |
| Memory | 2 GB to build on the server. With 1 GB, [build elsewhere and upload](docs/GUIDE.md#upload-a-finished-build) |
| Installed | `git`, `curl`, systemd and D-Bus (package `dbus`) |
| Ports | 80 and 443 free, and open in your firewall |

```sh
curl -fsSL https://github.com/neerajvipparla/rhinoserve/releases/latest/download/install.sh | sudo sh
```

The installer sets up a service that starts with the server. If the server has no swap, it offers to add
some. At the end it prints a private link that creates your account. The link works once, for one hour.
`sudo rhinoserve setup-link` prints a new one. To build and install from source instead:

```sh
git clone https://github.com/neerajvipparla/rhinoserve.git && cd rhinoserve
cargo build --release          # needs Rust 1.89 or newer and a C compiler
sudo target/release/rhinoserve install
```

[Updating, rolling back and removing](docs/GUIDE.md#install-update-and-remove) are one command each.

### Try it on your computer

Works on macOS and Linux. You need Rust 1.89 or newer, a C compiler, `git`, `curl`, and what your own
app needs, such as Node.js. This is development mode: apps run as you, with no isolation.

```sh
git clone https://github.com/neerajvipparla/rhinoserve.git && cd rhinoserve
cargo build --release
target/release/rhinoserve --dev serve --bind 127.0.0.1:8080 --proxy-bind 127.0.0.1:8081
```

In a second terminal, in the same folder:

```sh
target/release/rhinoserve --dev setup-link
```

Open the `http://localhost:8080/setup#…` link it prints. You are on your own computer, so skip the SSH
step, the domain step and the database step. In the project step, give the address of a Git repository (or
the full path of a local folder that is one), and the domain `myapp.localhost`. After the deploy, open
`http://myapp.localhost:8081`. Data stays in `./.rhinoserve`.

## Deploy your first app

This takes you from a new server to an app with HTTPS and a hosted database.

1. **Point your domains at the server.** At your DNS provider, make `A` records, for example
   `deploy.example.com` (dashboard) and `api.example.com` (your app), with the server's IP address.
2. **Make your app listen on `$PORT`.** Rhino Serve gives each release its own port in this variable:

   ```js
   app.listen(process.env.PORT, "127.0.0.1");
   ```

3. **Install Rhino Serve** with the [command above](#on-a-server), and open the link it prints. Follow
   the SSH step it shows, so that your password is not sent unencrypted.
4. **Follow the setup in the browser:**
   - *Domain:* enter `deploy.example.com`. HTTPS is turned on, and you can sign in there from now on.
   - *Recovery key:* save it in your password manager. Without it, a copy of the database cannot be read.
   - *Project:* the repository address, a name, the branch, and `api.example.com`. For a private
     repository use the `git@…` address, then add the key Rhino Serve makes to your Git host.
   - *Database:* paste the connection string from a hosted database such as [Supabase](https://supabase.com)
     or [Neon](https://neon.com). Your app gets it as `DATABASE_URL`.
   - *Deploy:* watch the build. When it passes the health check, it is live.
5. **Open `https://api.example.com`.** The first visit gets the certificate.
6. **Deploy on every push.** On the project page, turn on *Auto-deploy* and add the webhook it shows to
   your repository.

If Rhino Serve guesses your build or start command wrong, change it on the project page, or add a
[`rhinoserve.toml`](docs/GUIDE.md#the-settings-file-rhinoservetoml) to your repository:

```toml
[app]
start  = "node server.js"
health = "/healthz"

[deploy]
before = "npm run migrate"
```

![A project page with uptime, memory and request charts, and latency per route, with demo data](docs/images/project.png)

## How a deploy works

```mermaid
flowchart LR
    A[git push] --> B[webhook or poll]
    B --> C[clone + build<br/>as the project's user]
    C --> D[start new release<br/>on a fresh port]
    D --> E{health check:<br/>3 passes in 60s}
    E -- pass --> F[switch traffic]
    F --> G[old release gets<br/>up to 30s, then stops]
    E -- fail --> H[stop new release<br/>old one keeps serving]
```

Builds run one at a time on the whole server. The live release and the two newest others are kept, so
rollback needs no rebuild. [More details](docs/GUIDE.md#how-deploys-run).

## How much memory it uses

Rhino Serve used 15.5 MB of memory (RSS) and 0.02% CPU when idle with two apps deployed, and up to 28 MB
while the benchmark sent it traffic. This was measured once with [`scripts/bench.sh`](scripts/bench.sh),
a release build on an Apple M1 Pro with macOS. It does not include your apps, and it has not been
measured on a Linux server yet. The System page of your dashboard shows what it uses on yours.

## When not to use it

Choose another tool, such as Coolify, if you:

- deploy Docker images or Compose files (Rhino Serve never uses Docker),
- have more than one server, or need replicas,
- need team roles or single sign-on,
- want the tool to run your databases for you,
- need PHP, Ruby or Java,
- want to run code from people you do not trust.

## Status and known limits

Rhino Serve is early (version 0.1.0). Outsiders have not run it on their servers, and nobody outside the
project has reviewed its security. Start with something you can afford to lose.

- **There are no backups yet.** Kept folders, SQLite files of your apps and Rhino Serve's own data are yours to back up.
- **Keep a copy of the secret key** (`sudo rhinoserve key export`). Without it, the stored variables, webhook secrets and tokens are lost.
- Apps can listen on any port above 1023. Keep a firewall that opens only the ports you need.
- An app on the same server can fake a visitor's address in some setups. Do not rely on that address to protect something between your own projects.
- A build has fewer limits than a running app. Only add repositories you trust.
- There are no CPU limits per app, and Rhino Serve does not change your firewall.
- Alerts go to a webhook. There is no email.

## Security

Rhino Serve runs as root so that it can give every project its own user. The dashboard is only reachable
from the server itself until you give it a domain. Read [what an app can and cannot do](SECURITY.md#what-an-app-on-the-server-can-and-cannot-do)
and the [security model](docs/GUIDE.md#security-model). Please report problems privately, as
[SECURITY.md](SECURITY.md) explains.

## Documentation

- [Guide](docs/GUIDE.md): settings file, language versions, workers and jobs, configuration, database, operations
- [API and command line](docs/API.md)
- [Design](docs/DESIGN.md): how it works inside, and the trade-offs

## Contributing

Bug reports from real servers help the most. [CONTRIBUTING.md](CONTRIBUTING.md) says how to build and
test. There is no Docker there either.

## License

[Apache License 2.0](LICENSE)
