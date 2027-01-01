//! Process execution and supervision.
//!
//! [`Runner`] is the seam between the deploy pipeline and whatever keeps an app alive.
//! Milestone 2 ships only [`DevRunner`] (plain child processes, works on macOS). A systemd
//! implementation arrives in milestone 3 behind the same trait.

pub mod dev;
pub mod exec;
pub mod health;
pub mod stats;
pub mod staticsite;
pub mod systemd;

use anyhow::Result;
use async_trait::async_trait;
use rhinoserve_core::models::RunKind;
use std::path::PathBuf;
use std::time::Duration;

pub use dev::DevRunner;
pub use stats::{HostSample, InstanceStats};
pub use systemd::SystemdRunner;

/// Everything needed to start one instance of a release.
#[derive(Debug)]
pub struct StartSpec {
    /// Unique per running instance. The deploy id is used.
    pub instance: i64,
    pub project: i64,
    /// The release directory.
    pub cwd: PathBuf,
    pub port: PortReservation,
    pub env: Vec<(String, String)>,
    pub kind: RunKind,
    /// Where the app's stdout/stderr go.
    pub log: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Started {
    /// `None` for in-process instances such as static sites.
    pub pid: Option<u32>,
}

/// The unprivileged identity a project's builds and app run as.
#[derive(Clone, Debug)]
pub struct Sandbox {
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    /// Writable home for package caches; also where `TMPDIR` points.
    pub home: PathBuf,
}

#[async_trait]
pub trait Runner: Send + Sync {
    async fn start(&self, spec: StartSpec) -> Result<Started>;
    /// SIGTERM, wait up to `grace`, then SIGKILL. Stopping an unknown instance is a no-op.
    async fn stop(&self, instance: i64, grace: Duration);
    async fn is_running(&self, instance: i64) -> bool;
    async fn stop_all(&self);

    /// Do apps keep running when rhinoserve exits? (True when systemd owns them.)
    fn survives_restart(&self) -> bool {
        false
    }

    /// After rhinoserve restarts: is this instance still running and fine to keep as it is?
    async fn adopt(&self, _instance: i64) -> bool {
        false
    }

    /// Every instance this runner currently has running, to sweep orphans after a crash.
    async fn running_instances(&self) -> Vec<i64> {
        Vec::new()
    }

    /// Create the project's unprivileged user and directories. Builds run as it. `None` means
    /// builds run as rhinoserve's own user (dev mode).
    async fn prepare_project(&self, _project: i64) -> Result<Option<Sandbox>> {
        Ok(None)
    }

    /// What a running instance is using right now. CPU needs two samples to compute, so the
    /// first call for an instance reports memory only. `None` if it is not running or cannot
    /// be measured.
    async fn stats(&self, _instance: i64) -> Option<InstanceStats> {
        None
    }

    /// The project was deleted: release whatever `prepare_project` created for it.
    async fn release_project(&self, _project: i64) {}
}

/// A loopback port that stays bound by us until the runner takes it. Holding the socket (rather
/// than closing it and hoping) means two concurrent deploys can never be handed the same port,
/// and a static site can serve on this very socket with no gap at all.
#[derive(Debug)]
pub struct PortReservation {
    listener: std::net::TcpListener,
    port: u16,
}

impl PortReservation {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Give the port back to the OS right before spawning an external process that will bind it.
    pub fn release(self) -> u16 {
        self.port
    }

    /// Serve on the reserved socket itself.
    pub fn into_tokio(self) -> std::io::Result<tokio::net::TcpListener> {
        self.listener.set_nonblocking(true)?;
        tokio::net::TcpListener::from_std(self.listener)
    }
}

/// Reserve a free loopback port. For external processes there is still a small window between
/// `release()` and the app binding it; the health gate catches a lost race.
pub fn alloc_port() -> Result<PortReservation> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    Ok(PortReservation { listener, port })
}

#[cfg(test)]
mod tests {
    #[test]
    fn concurrent_reservations_are_distinct() {
        let handles: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| (0..50).map(|_| super::alloc_port().unwrap()).collect::<Vec<_>>()))
            .collect();
        // Hold every reservation until the end, as concurrent deploys would.
        let held: Vec<_> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        let mut ports: Vec<u16> = held.iter().map(|r| r.port()).collect();
        let total = ports.len();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), total);
    }
}
