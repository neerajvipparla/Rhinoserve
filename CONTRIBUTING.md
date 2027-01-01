# Contributing to Rhino Serve

Thank you for helping. For anything bigger than a small fix, open an issue first, so nobody writes
something that cannot be merged. Security problems go through [SECURITY.md](SECURITY.md), not an issue.

## Build and run

You need Rust 1.89 or newer, a C compiler, and `git` and `curl`. macOS works for development.

```sh
cargo build
printf 'password123' | target/debug/rhinoserve --dev init --username admin --password-stdin
target/debug/rhinoserve --dev serve --proxy-bind 127.0.0.1:8081     # dashboard on http://127.0.0.1:8080
```

`--dev` keeps its data in `./.rhinoserve` and runs apps as plain processes, without users or sandbox.

## Layout

| Crate | Job |
|---|---|
| [`rhinoserve`](crates/rhinoserve) | The binary: CLI and server entry point |
| [`rhinoserve-core`](crates/rhinoserve-core) | Config, models, the store (SQLite and PostgreSQL), migrations |
| [`rhinoserve-build`](crates/rhinoserve-build) | Stack detection and build plans |
| [`rhinoserve-run`](crates/rhinoserve-run) | The systemd runner, the dev supervisor, health checks, static sites |
| [`rhinoserve-proxy`](crates/rhinoserve-proxy) | Host router, rate limiting, request metrics |
| [`rhinoserve-web`](crates/rhinoserve-web) | Dashboard, JSON API, webhooks, deploy engine, monitor, alerts |
| [`rhinoserve-bench`](crates/rhinoserve-bench) | HTTP load generator and stand-in app used by the benchmark scripts |

The dashboard is server-rendered ([maud](https://maud.lambda.xyz)) with one embedded stylesheet and very
little JavaScript, so there is no Node build step. The design is in [docs/DESIGN.md](docs/DESIGN.md).

## Test

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
scripts/smoke.sh                 # end to end in dev mode; needs node, npm, python3 and lsof
scripts/loadtest.sh              # proxy, rate limit and resource behaviour under load
scripts/bench.sh [label]         # throughput and resource numbers
```

- The same tests run on PostgreSQL if `RHINOSERVE_TEST_DATABASE_URL` names one, for example
  `postgresql://postgres:pw@127.0.0.1/test?sslmode=disable`. Each test makes its own schema and drops it.
  `scripts/test-postgres-tls.sh` starts a server of its own for the tests that need TLS.
- Tests that need root and systemd are the scripts in `scripts/e2e/`, and `scripts/smoke.sh` with
  `RHINOSERVE_MODE=system`. They add users and services and install to `/usr/local/bin`, so run them
  only on a machine you can throw away. CI does.
- A change in behaviour comes with a test that fails without it. Test names are sentences.

Please do not run `cargo fmt` on the whole repo: the code is not formatted with it, and the real change
would drown.

## CI

A push to a `feat/...` branch runs the unit tests and the end-to-end tests on real systemd. A pull
request also runs the oldest supported Rust, PostgreSQL, dev mode, and a check for known-vulnerable
dependencies. All of it has to pass.

A new dependency needs a reason in the pull request. There is no Docker anywhere, tests included.

## Database changes

Add a new numbered file to **both** `migrations/sqlite/` and `migrations/postgres/`, and **never edit one
that exists**: servers out there have already run it. A checksum test enforces this. Details:
[`crates/rhinoserve-core/migrations/README.md`](crates/rhinoserve-core/migrations/README.md).

## License

Rhino Serve is under the [Apache License 2.0](LICENSE). What you contribute is, too.
