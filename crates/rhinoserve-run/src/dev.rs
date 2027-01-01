//! Dev-mode runner: plain child processes in their own process groups.
//!
//! Apps do not outlive rhinoserve. On startup the deploy layer re-launches whatever was live.

use crate::exec::{append_log, kill_group, run_shell};
use crate::{BuildStep, ProcessSpec, ProcessState, ProcessStatus, Runner, StartSpec, Started, StepEnd};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rhinoserve_core::models::RunKind;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

enum Instance {
    Process { child: Child, pgid: i32 },
    /// Static sites are served in-process, so every release is "an upstream on a port".
    Static(JoinHandle<()>),
}

/// A worker or job: the task that runs it, and what it reports.
struct Process {
    task: JoinHandle<()>,
    status: Arc<Mutex<(ProcessState, u32)>>,
}

const WORKER_RESTART_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct DevRunner {
    instances: Mutex<HashMap<i64, Instance>>,
    processes: Mutex<HashMap<String, Process>>,
    /// Previous (time, cumulative CPU seconds) per instance, to turn readings into rates.
    last_cpu: Mutex<HashMap<i64, (Instant, f64)>>,
}

impl DevRunner {
    pub fn new() -> Self {
        Self::default()
    }

    fn take(&self, instance: i64) -> Option<Instance> {
        self.last_cpu.lock().unwrap().remove(&instance);
        self.instances.lock().unwrap().remove(&instance)
    }
}

async fn run_to_end(script: &str, cwd: &Path, env: &[(String, String)], log: &Path, timeout: Duration) -> Result<StepEnd> {
    use std::os::unix::process::ExitStatusExt;
    // Our own timer, so running out of time is not just another error. Dropping the command
    // kills its process group; `run_shell`'s later limit never comes into play.
    let run = run_shell(script, cwd, env, log, timeout.saturating_mul(2));
    let Ok(status) = tokio::time::timeout(timeout, run).await else {
        return Ok(StepEnd::TimedOut);
    };
    let status = status?;
    Ok(match status.code() {
        Some(0) => StepEnd::Success,
        Some(code) => StepEnd::Exited(code),
        None => StepEnd::Killed(status.signal().unwrap_or_default()),
    })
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

    async fn stats(&self, instance: i64) -> Option<crate::InstanceStats> {
        let pgid = match self.instances.lock().unwrap().get(&instance)? {
            Instance::Process { pgid, .. } => *pgid,
            // Static sites run inside rhinoserve itself; there is nothing separate to measure.
            Instance::Static(_) => return None,
        };
        let out = Command::new("ps")
            .args(["-axo", "pgid=,rss=,time="])
            .stdin(Stdio::null())
            .output()
            .await
            .ok()?;
        let (cpu_secs, mem_bytes) = crate::stats::sum_group(&String::from_utf8_lossy(&out.stdout), pgid)?;
        let now = Instant::now();
        let previous = self.last_cpu.lock().unwrap().insert(instance, (now, cpu_secs));
        let cpu_percent = previous
            .and_then(|(then, prev_cpu)| crate::stats::cpu_percent(prev_cpu, cpu_secs, now.duration_since(then).as_secs_f64()));
        Some(crate::InstanceStats { cpu_percent, mem_bytes })
    }

    async fn is_running(&self, instance: i64) -> bool {
        let mut map = self.instances.lock().unwrap();
        match map.get_mut(&instance) {
            Some(Instance::Process { child, .. }) => matches!(child.try_wait(), Ok(None)),
            Some(Instance::Static(handle)) => !handle.is_finished(),
            None => false,
        }
    }

    async fn run_build_step(&self, step: BuildStep) -> Result<StepEnd> {
        run_to_end(&step.script, &step.cwd, &step.env, &step.log, step.timeout).await
    }

    async fn run_before_deploy(&self, step: BuildStep, _kept: Vec<PathBuf>, _memory_mb: Option<u32>) -> Result<StepEnd> {
        self.run_build_step(step).await
    }

    async fn start_process(&self, spec: ProcessSpec) -> Result<()> {
        let mut processes = self.processes.lock().unwrap();
        if processes.contains_key(&spec.name) {
            bail!("{} is already running", spec.name);
        }
        let name = spec.name.clone();
        let status = Arc::new(Mutex::new((ProcessState::Running, 0)));
        let report = status.clone();
        let task = tokio::spawn(async move {
            loop {
                let end = run_to_end(&spec.script, &spec.cwd, &spec.env, &spec.log, spec.timeout.unwrap_or(Duration::MAX)).await;
                if spec.timeout.is_some() {
                    report.lock().unwrap().0 = end.map_or(ProcessState::NotStarted, ProcessState::Ended);
                    return;
                }
                report.lock().unwrap().0 = ProcessState::Restarting;
                tokio::time::sleep(WORKER_RESTART_DELAY).await;
                let mut status = report.lock().unwrap();
                *status = (ProcessState::Running, status.1 + 1);
            }
        });
        processes.insert(name, Process { task, status });
        Ok(())
    }

    async fn processes(&self, prefix: &str) -> Result<Vec<ProcessStatus>> {
        let processes = self.processes.lock().unwrap();
        let listed = processes.iter().filter(|(name, _)| name.starts_with(prefix)).map(|(name, p)| {
            let (state, restarts) = *p.status.lock().unwrap();
            ProcessStatus { name: name.clone(), state, restarts }
        });
        Ok(listed.collect())
    }

    async fn stop_processes(&self, names: &[String]) -> Result<()> {
        for name in names {
            let process = self.processes.lock().unwrap().remove(name);
            if let Some(process) = process {
                // ponytail: this kills at once, where systemd first asks politely. Enough for dev mode.
                process.task.abort();
                let _ = process.task.await;
            }
        }
        Ok(())
    }

    async fn stop_all(&self) {
        let names: Vec<String> = self.processes.lock().unwrap().keys().cloned().collect();
        let _ = self.stop_processes(&names).await;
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
            memory_mb: None,
            kept: vec![],
        }
    }

    #[tokio::test]
    async fn a_worker_runs_until_it_is_stopped_and_a_job_tells_how_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        let runner = DevRunner::new();
        let start = |name: &str, script: &str, timeout: Option<u64>| {
            runner.start_process(ProcessSpec {
                name: name.into(),
                project: 1,
                cwd: dir.path().into(),
                script: script.into(),
                env: vec![("WHO".into(), name.into())],
                kept: vec![],
                log: dir.path().join(format!("{name}.log")),
                memory_mb: None,
                timeout: timeout.map(Duration::from_millis),
            })
        };
        let state = async |name: &str| runner.processes(name).await.unwrap().first().map(|p| p.state);
        let becomes = async |name: &str, want: ProcessState| {
            for _ in 0..100 {
                if state(name).await == Some(want) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("{name} is {:?}, not {want:?}", state(name).await);
        };
        start("worker-1-1-a", "echo $$ >pid; exec sleep 600", None).await.unwrap();
        start("worker-1-1-b", "exit 3", None).await.unwrap();
        start("job-1-1-a", "echo \"$WHO\"", Some(5000)).await.unwrap();
        start("job-1-2-b", "exit 3", Some(5000)).await.unwrap();
        start("job-1-3-c", "sleep 600", Some(200)).await.unwrap();
        assert!(start("worker-1-1-a", "true", None).await.is_err(), "never two of the same");
        becomes("worker-1-1-b", ProcessState::Restarting).await;
        becomes("job-1-1-a", ProcessState::Ended(StepEnd::Success)).await;
        becomes("job-1-2-b", ProcessState::Ended(StepEnd::Exited(3))).await;
        becomes("job-1-3-c", ProcessState::Ended(StepEnd::TimedOut)).await;
        assert!(std::fs::read_to_string(dir.path().join("job-1-1-a.log")).unwrap().contains("job-1-1-a"));
        assert_eq!(state("worker-1-1-a").await, Some(ProcessState::Running));
        assert_eq!(runner.processes("job-1-").await.unwrap().len(), 3);

        let pid: i32 = std::fs::read_to_string(dir.path().join("pid")).unwrap().trim().parse().unwrap();
        runner.stop_processes(&["worker-1-1-a".into(), "no-such".into()]).await.unwrap();
        assert!(state("worker-1-1-a").await.is_none());
        for _ in 0..100 {
            if !kill_group(pid, 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!kill_group(pid, 0), "its process is gone");
        runner.stop_all().await;
        assert!(runner.processes("").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_build_step_reports_how_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        let runner = DevRunner::new();
        let run = |script: &str, timeout_ms: u64| {
            runner.run_build_step(BuildStep {
                deploy: 1,
                project: 1,
                cwd: dir.path().to_path_buf(),
                script: script.to_string(),
                first: true,
                env: vec![("WHO".into(), "a b".into())],
                log: dir.path().join("build.log"),
                timeout: Duration::from_millis(timeout_ms),
            })
        };
        assert_eq!(run("echo \"hi $WHO\"", 5000).await.unwrap(), StepEnd::Success);
        assert!(std::fs::read_to_string(dir.path().join("build.log")).unwrap().contains("hi a b"));
        assert_eq!(run("exit 3", 5000).await.unwrap(), StepEnd::Exited(3));
        assert_eq!(run("kill -9 $$", 5000).await.unwrap(), StepEnd::Killed(9));
        assert_eq!(run("sleep 30", 100).await.unwrap(), StepEnd::TimedOut);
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
    async fn stats_report_memory_first_and_cpu_from_the_second_sample() {
        let dir = tempfile::tempdir().unwrap();
        let runner = DevRunner::new();
        // A shell spinning for a while, plus a child: both belong to the instance's group.
        let s = spec(dir.path(), 4, RunKind::Command { cmd: "while :; do :; done".into() });
        runner.start(s).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let first = runner.stats(4).await.expect("a running process group can be measured");
        assert!(first.mem_bytes > 0);
        assert_eq!(first.cpu_percent, None, "no previous sample: no CPU figure, not a fake 0");

        tokio::time::sleep(Duration::from_millis(1500)).await;
        let second = runner.stats(4).await.unwrap();
        let cpu = second.cpu_percent.expect("the second sample has a rate");
        assert!(cpu > 30.0, "a busy loop should use a good share of a core, got {cpu}");

        runner.stop(4, Duration::from_secs(2)).await;
        assert!(runner.stats(4).await.is_none(), "a stopped instance has no stats");
        assert!(runner.stats(999).await.is_none(), "neither does an unknown one");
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
