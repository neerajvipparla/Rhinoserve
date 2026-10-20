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
}

pub struct Inner {
    pub db: Db,
    pub paths: Paths,
    pub runner: Arc<dyn Runner>,
    pub proxy: Arc<Proxy>,
    pub opts: Opts,
    /// One deploy (or delete/restart) at a time per project.
    project_locks: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
    /// Serializes preview creation so two webhooks for one new branch make one preview.
    pub(crate) preview_lock: Mutex<()>,
    /// username -> (failed attempts, window start)
    pub(crate) login_failures: Mutex<HashMap<String, (u32, Instant)>>,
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
            preview_lock: Mutex::default(),
            login_failures: Mutex::default(),
        }))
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

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}
