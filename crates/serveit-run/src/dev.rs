//! Dev-mode runner: plain child processes in their own process groups.
//!
//! Apps do not outlive serveit. On startup the deploy layer re-launches whatever was live.

use crate::exec::{append_log, kill_group};
use crate::{Runner, StartSpec, Started};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serveit_core::models::RunKind;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

enum Instance {
    Process { child: Child, pgid: i32 },
    /// Static sites are served in-process, so every release is "an upstream on a port".
    Static(JoinHandle<()>),
}

#[derive(Default)]
pub struct DevRunner {
    instances: Mutex<HashMap<i64, Instance>>,
}

impl DevRunner {
    pub fn new() -> Self {
        Self::default()
    }

    fn take(&self, instance: i64) -> Option<Instance> {
        self.instances.lock().unwrap().remove(&instance)
    }
}

#[async_trait]
impl Runner for DevRunner {
    async fn start(&self, spec: StartSpec) -> Result<Started> {
        if self.instances.lock().unwrap().contains_key(&spec.instance) {
            bail!("instance {} is already running", spec.instance);
        }
        match &spec.kind {
            RunKind::Command { cmd } => {
                if let Some(parent) = spec.log.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let log = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&spec.log)
                    .with_context(|| format!("opening {}", spec.log.display()))?;
                let port = spec.port.release();
                append_log(&spec.log, &format!("starting on port {port}: {cmd}"));
                let child = Command::new("sh")
                    .arg("-c")
                    .arg(cmd)
                    .current_dir(&spec.cwd)
                    .envs(spec.env.iter().cloned())
                    .env("PORT", port.to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log.try_clone()?))
                    .stderr(Stdio::from(log))
                    .process_group(0)
                    .spawn()
                    .with_context(|| format!("spawning `{cmd}`"))?;
                let pid = child.id();
                let pgid = pid.context("child exited immediately")? as i32;
                self.instances
                    .lock()
                    .unwrap()
                    .insert(spec.instance, Instance::Process { child, pgid });
                Ok(Started { pid })
            }
            RunKind::Static { dir, spa } => {
                let root = spec.cwd.join(dir);
                let port = spec.port.port();
                let listener = spec
                    .port
                    .into_tokio()
                    .with_context(|| format!("serving on port {port}"))?;
                let app = crate::staticsite::router(&root, *spa);
                append_log(&spec.log, &format!("serving {} on port {port}", root.display()));
                let handle = tokio::spawn(async move {
                    let _ = axum::serve(listener, app).await;
                });
                self.instances
                    .lock()
                    .unwrap()
                    .insert(spec.instance, Instance::Static(handle));
                Ok(Started { pid: None })
            }
        }
    }

    async fn stop(&self, instance: i64, grace: Duration) {
        match self.take(instance) {
            None => {}
            Some(Instance::Static(handle)) => {
                handle.abort();
                let _ = handle.await;
            }
            Some(Instance::Process { mut child, pgid }) => {
                kill_group(pgid, libc::SIGTERM);
                let deadline = Instant::now() + grace;
                loop {
                    // Reap the leader: a zombie keeps the group "alive" for killpg(.., 0).
                    let _ = child.try_wait();
                    if !kill_group(pgid, 0) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        kill_group(pgid, libc::SIGKILL);
                        let _ = child.wait().await;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    async fn is_running(&self, instance: i64) -> bool {
        let mut map = self.instances.lock().unwrap();
        match map.get_mut(&instance) {
            Some(Instance::Process { child, .. }) => matches!(child.try_wait(), Ok(None)),
            Some(Instance::Static(handle)) => !handle.is_finished(),
            None => false,
        }
    }

    async fn stop_all(&self) {
        let ids: Vec<i64> = self.instances.lock().unwrap().keys().copied().collect();
        for id in ids {
            self.stop(id, Duration::from_secs(5)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{alloc_port, health};

    fn spec(dir: &std::path::Path, instance: i64, kind: RunKind) -> StartSpec {
        StartSpec {
            instance,
            project: 1,
            cwd: dir.to_path_buf(),
            port: alloc_port().unwrap(),
            env: vec![],
            kind,
            log: dir.join("app.log"),
        }
    }

    #[tokio::test]
    async fn serves_static_files_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<h1>hello</h1>").unwrap();
        let runner = DevRunner::new();
        let s = spec(dir.path(), 1, RunKind::Static { dir: ".".into(), spa: false });
        let port = s.port.port();
        runner.start(s).await.unwrap();
        health::wait_healthy(&runner, 1, port, Some("/"), Duration::from_secs(5), 2)
            .await
            .unwrap();
        assert!(runner.is_running(1).await);
        runner.stop(1, Duration::from_secs(1)).await;
        assert!(!runner.is_running(1).await);
        assert_eq!(health::probe(port, "/").await, None, "port is released");
    }

    #[tokio::test]
    async fn stop_kills_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let runner = DevRunner::new();
        // The shell spawns a child sleep; killing only the shell would orphan it.
        let s = spec(dir.path(), 2, RunKind::Command { cmd: "sleep 60 & wait".into() });
        let started = runner.start(s).await.unwrap();
        let pgid = started.pid.unwrap() as i32;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(kill_group(pgid, 0), "group is alive");
        runner.stop(2, Duration::from_secs(2)).await;
        assert!(!kill_group(pgid, 0), "whole group is gone");
    }

    #[tokio::test]
    async fn health_gate_notices_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let runner = DevRunner::new();
        let s = spec(dir.path(), 3, RunKind::Command { cmd: "exit 1".into() });
        let port = s.port.port();
        runner.start(s).await.unwrap();
        let err = health::wait_healthy(&runner, 3, port, None, Duration::from_secs(5), 2)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exited"), "{err}");
    }
}
