use rhinoserve_core::auth::{PasswordGate, Throttle, new_token};
use rhinoserve_core::db::Db;
use rhinoserve_core::paths::Paths;
use rhinoserve_proxy::Proxy;
use rhinoserve_run::Runner;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct Opts {
    /// Add `Secure` to the session cookie. Only turn on when serving over HTTPS: browsers
    /// (Safari in particular) drop Secure cookies on plain-http localhost.
    pub secure_cookies: bool,
    /// Where the proxy listens, if enabled. Used to show public URLs on project pages.
    pub proxy_bind: Option<std::net::SocketAddr>,
    /// Where the dashboard listens (`--bind`): Caddy's permission check is sent to its port.
    pub dashboard_bind: std::net::SocketAddr,
    /// `--trust-local-proxy`: believe forwarding headers from this machine even without managed HTTPS.
    pub trust_local_proxy: bool,
    /// `--dev`: Caddy runs as a child process on high ports instead of a systemd service.
    pub dev_mode: bool,
    /// Serve the dashboard itself on this hostname through the proxy (normalized).
    pub dashboard_host: Option<String>,
    /// How often to check auto-deploy projects' remotes for new commits. `None` disables polling.
    pub poll_interval: Option<std::time::Duration>,
    /// Seconds between housekeeping passes (log rotation, pruning) and, later, metrics samples.
    pub monitor_interval: std::time::Duration,
    /// An app log is rotated once it grows past this many bytes.
    pub log_max_bytes: u64,
    /// How often to check that each live app answers. `None` turns uptime checks off.
    pub check_interval: Option<std::time::Duration>,
    /// A directory whose git repositories are offered as suggestions on the new-project form.
    pub repos_dir: Option<std::path::PathBuf>,
}

pub struct Inner {
    pub db: Db,
    pub paths: Paths,
    pub runner: Arc<dyn Runner>,
    pub proxy: Arc<Proxy>,
    pub opts: Opts,
    /// One deploy (or delete/restart) at a time per project.
    project_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    /// The running task of each deploy that can still be cancelled, by deploy id. An entry goes
    /// when the deploy finishes, or at the point it starts going live.
    pub(crate) deploy_tasks: Mutex<HashMap<i64, tokio::task::JoinHandle<()>>>,
    /// One build at a time on the whole machine: two at once are what runs a small server out of
    /// memory. First come, first served.
    pub(crate) build_turn: Arc<tokio::sync::Semaphore>,
    /// Uploads being received: project, user and token. Each can take a good
    /// part of a small disk, so there are few places; see `uploads::Place`.
    pub(crate) uploads: Mutex<Vec<(i64, i64, Option<i64>)>>,
    /// Why the last look for new commits failed, by project.
    pub(crate) source_problems: Mutex<HashMap<i64, String>>,
    /// Held while tools are installed or cleared out, so neither happens twice or to the other.
    pub(crate) tools_lock: tokio::sync::Mutex<()>,
    /// Serializes preview creation so two webhooks for one new branch make one preview.
    pub(crate) preview_lock: Mutex<()>,
    /// (window start, events) for audit entries anyone can cause without logging in.
    unauth_audit: Mutex<(Instant, u32)>,
    /// Every password check and every hashing of a new password goes through this.
    pub(crate) passwords: PasswordGate,
    /// Wrong passwords and two-factor codes, per name and address.
    pub(crate) throttle: Throttle,
    /// Signs what a browser holds between the password and the two-factor code.
    pub(crate) sign_in_key: String,
    /// Fixed public ports the proxy listens on for individual projects.
    pub public_ports: crate::ports::PublicPorts,
    /// rhinoserve's own proxy listener, which can be moved (HTTPS) while running.
    pub proxy_ctl: crate::https::ProxyControl,
    /// HTTPS through a Caddy that rhinoserve installs and runs.
    pub https: crate::https::Https,
    pub(crate) jobs: crate::jobs::Jobs,
    /// How big each project's folders were when they were last measured.
    pub(crate) folders: crate::fit::Folders,
    /// The most memory that each app and its builds used.
    pub(crate) peaks: crate::fit::Peaks,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl AppState {
    pub fn new(db: Db, paths: Paths, runner: Arc<dyn Runner>, proxy: Arc<Proxy>, opts: Opts) -> Self {
        let host = crate::https::Host::for_mode(opts.dev_mode, paths.root());
        // The loopback port rhinoserve's proxy uses while Caddy is in front. Overridable for tests and
        // for the rare machine where it is taken; keep it below 1024 there (see `internal_port`).
        let internal = std::env::var("RHINOSERVE_HTTPS_INTERNAL_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| crate::https::internal_port(opts.dev_mode));
        Self::new_with_host(db, paths, runner, proxy, opts, host, internal)
    }

    /// Like [`new`](Self::new), choosing where Caddy runs and the port rhinoserve's proxy uses while
    /// Caddy is in front (tests use a fake host and port 0).
    pub fn new_with_host(
        db: Db,
        paths: Paths,
        runner: Arc<dyn Runner>,
        proxy: Arc<Proxy>,
        opts: Opts,
        host: crate::https::Host,
        internal_port: u16,
    ) -> Self {
        let https = crate::https::Https::new(host, paths.root(), internal_port);
        Self(Arc::new(Inner {
            db,
            paths,
            runner,
            proxy,
            opts,
            project_locks: Mutex::default(),
            deploy_tasks: Mutex::default(),
            build_turn: Arc::new(tokio::sync::Semaphore::new(1)),
            uploads: Mutex::default(),
            source_problems: Mutex::default(),
            tools_lock: Default::default(),
            preview_lock: Mutex::default(),
            unauth_audit: Mutex::new((Instant::now(), 0)),
            passwords: Default::default(),
            throttle: Default::default(),
            sign_in_key: new_token(),
            public_ports: Default::default(),
            proxy_ctl: Default::default(),
            https,
            jobs: Default::default(),
            folders: Default::default(),
            peaks: Default::default(),
        }))
    }

    /// How visitors reach the apps: through Caddy over HTTPS when that is on, otherwise straight to
    /// the proxy on `--proxy-bind`. `None` when the proxy is off.
    pub fn public_addr(&self) -> Option<crate::views::PublicAddr> {
        if self.https.active() {
            Some(crate::views::PublicAddr { port: self.https.host.ports().1, https: true })
        } else {
            self.opts.proxy_bind.map(|a| crate::views::PublicAddr { port: a.port(), https: false })
        }
    }

    /// Record who did what. Never pass variable values, secrets or webhook URLs as `detail`.
    pub fn audit(&self, actor: &str, ip: &str, action: &str, target: &str, detail: &str) {
        if let Err(e) = self.db.audit(actor, ip, action, target, detail) {
            tracing::error!("writing audit entry `{action}`: {e:#}");
        }
    }

    /// For events a stranger can trigger (failed logins): at most 30 a minute are recorded, so
    /// they cannot be used to fill the table.
    pub fn audit_unauth(&self, actor: &str, ip: &str, action: &str, target: &str, detail: &str) {
        {
            let mut window = self.unauth_audit.lock().unwrap_or_else(|e| e.into_inner());
            if window.0.elapsed() > std::time::Duration::from_secs(60) {
                *window = (Instant::now(), 0);
            }
            if window.1 >= 30 {
                return;
            }
            window.1 += 1;
        }
        self.audit(actor, ip, action, target, detail);
    }

    pub fn project_lock(&self, project: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.project_locks
            .lock()
            .unwrap()
            .entry(project)
            .or_default()
            .clone()
    }
}

/// A state backed by an in-memory database, for unit tests.
#[cfg(test)]
pub fn test_state() -> AppState {
    test_state_with(None)
}

/// Like [`test_state`], with the proxy "enabled" on this address (public ports bind on its IP).
#[cfg(test)]
pub fn test_state_with_proxy(addr: std::net::SocketAddr) -> AppState {
    test_state_with(Some(addr))
}

/// Like [`test_state`], with a specific Caddy host (a fake) and an ephemeral internal proxy port.
#[cfg(test)]
pub fn test_state_with_host(host: crate::https::Host) -> AppState {
    build_test_state(None, host, 0)
}

/// A loopback port nothing listens on. Counted from a range the system does not hand out by itself,
/// and checked by connecting: binding port 0 and dropping it is unreliable, because a child process
/// started by a parallel test can briefly keep a copy of the dropped socket.
#[cfg(test)]
pub fn test_port() -> u16 {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    loop {
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let port = 20_000 + u16::try_from((std::process::id().wrapping_mul(97).wrapping_add(n)) % 10_000).unwrap();
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            return port;
        }
    }
}

/// Whether `port` stops accepting connections within two seconds (see [`test_port`] for why it may
/// take a moment).
#[cfg(test)]
pub async fn closes(port: u16) -> bool {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// Like [`test_state`], with a runner of the test's own.
#[cfg(test)]
pub fn test_state_with_runner(runner: Arc<dyn Runner>) -> AppState {
    build_test_state_on(None, crate::https::Host::Fake(Default::default()), 0, runner)
}

/// What the next start of rhinoserve sees: the same database and files, and nothing running.
#[cfg(test)]
pub fn test_state_after_restart(before: &AppState) -> AppState {
    test_state_restarted_with(before, before.opts.clone())
}

#[cfg(test)]
pub fn test_state_restarted_with(before: &AppState, opts: Opts) -> AppState {
    AppState::new_with_host(
        before.db.clone(),
        before.paths.clone(),
        Arc::new(rhinoserve_run::DevRunner::new()),
        Proxy::new("http"),
        opts,
        crate::https::Host::Fake(Default::default()),
        0,
    )
}

#[cfg(test)]
fn test_state_with(proxy_bind: Option<std::net::SocketAddr>) -> AppState {
    build_test_state(proxy_bind, crate::https::Host::Fake(Default::default()), 0)
}

#[cfg(test)]
pub fn build_test_state(proxy_bind: Option<std::net::SocketAddr>, host: crate::https::Host, internal_port: u16) -> AppState {
    build_test_state_on(proxy_bind, host, internal_port, Arc::new(rhinoserve_run::DevRunner::new()))
}

#[cfg(test)]
fn build_test_state_on(proxy_bind: Option<std::net::SocketAddr>, host: crate::https::Host, internal_port: u16, runner: Arc<dyn Runner>) -> AppState {
    // A directory of its own that exists, so the host sampler can measure its disk and tests
    // that write files (project ids repeat from 1) cannot see each other's.
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("rhinoserve-test-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    AppState::new_with_host(
        Db::open_test().unwrap(),
        Paths::new(dir),
        runner,
        Proxy::new("http"),
        Opts {
            secure_cookies: false,
            proxy_bind,
            dashboard_bind: "127.0.0.1:18080".parse().unwrap(),
            trust_local_proxy: false,
            dev_mode: true,
            dashboard_host: None,
            poll_interval: None,
            monitor_interval: std::time::Duration::from_secs(60),
            log_max_bytes: 10 * 1024 * 1024,
            check_interval: None,
            repos_dir: None,
        },
        host,
        internal_port,
    )
}

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}
