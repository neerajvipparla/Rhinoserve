use serveit_core::db::Db;
use serveit_core::paths::Paths;
use serveit_proxy::Proxy;
use serveit_run::Runner;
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
    /// Serializes preview creation so two webhooks for one new branch make one preview.
    pub(crate) preview_lock: Mutex<()>,
    /// (window start, events) for audit entries anyone can cause without logging in.
    unauth_audit: Mutex<(Instant, u32)>,
    /// username -> (failed attempts, window start)
    pub(crate) login_failures: Mutex<HashMap<String, (u32, Instant)>>,
    /// Fixed public ports the proxy listens on for individual projects.
    pub public_ports: crate::ports::PublicPorts,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl AppState {
    pub fn new(db: Db, paths: Paths, runner: Arc<dyn Runner>, proxy: Arc<Proxy>, opts: Opts) -> Self {
        Self(Arc::new(Inner {
            db,
            paths,
            runner,
            proxy,
            opts,
            project_locks: Mutex::default(),
            deploy_tasks: Mutex::default(),
            preview_lock: Mutex::default(),
            unauth_audit: Mutex::new((Instant::now(), 0)),
            login_failures: Mutex::default(),
            public_ports: Default::default(),
        }))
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

#[cfg(test)]
fn test_state_with(proxy_bind: Option<std::net::SocketAddr>) -> AppState {
    // A directory of its own that exists, so the host sampler can measure its disk and tests
    // that write files (project ids repeat from 1) cannot see each other's.
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("serveit-test-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    AppState::new(
        Db::open_test().unwrap(),
        Paths::new(dir),
        Arc::new(serveit_run::DevRunner::new()),
        Proxy::new("http"),
        Opts {
            secure_cookies: false,
            proxy_bind,
            dashboard_host: None,
            poll_interval: None,
            monitor_interval: std::time::Duration::from_secs(60),
            log_max_bytes: 10 * 1024 * 1024,
            check_interval: None,
            repos_dir: None,
        },
    )
}

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}
