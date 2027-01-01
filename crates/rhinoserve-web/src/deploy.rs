//! The deploy pipeline: clone -> build -> start next to the old release -> health gate ->
//! promote -> stop the old release. A failure at any step leaves the previous release serving.
//!
//! Builds take turns across all projects (`build_turn`); one project's deploys, rollbacks and stops
//! take turns on its own lock. A deploy gets its build turn first and the lock second, so one that
//! waits for another project's build does not keep its own project from being stopped or rolled back.

use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use rhinoserve_core::config::{self, ProjectConfig};
use rhinoserve_core::models::{Plan, Project, status};
use rhinoserve_run::exec::{append_log, hand_over, private_dir, run_capture, run_logged};
use rhinoserve_proxy::{DASHBOARD, Upstream};
use rhinoserve_run::{BuildStep, StartSpec, StepEnd, alloc_port, health, stats};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{AcquireError, OwnedSemaphorePermit};
use tokio::task::JoinHandle;

const GIT_TIMEOUT: Duration = Duration::from_secs(300);
/// For all of a deploy's build steps together. Overridable for tests, and for a project that really
/// takes longer (up to a day).
fn build_timeout() -> Duration {
    let secs = std::env::var("RHINOSERVE_BUILD_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).filter(|s| (1..=86_400).contains(s));
    Duration::from_secs(secs.unwrap_or(30 * 60))
}
/// A deploy is not started with less free disk space than this: it would fail half way with errors
/// that do not say why, and the database and the live apps need to write too.
const MIN_FREE_MB: u64 = 256;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_PASSES: u32 = 3;
const STOP_GRACE: Duration = Duration::from_secs(15);
/// How long the old release may keep serving its in-flight requests after the route swap.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Release directories kept per project: the live one plus the newest others, as rollback targets.
const KEEP_RELEASES: usize = 3;

/// Queue a deploy of the project's configured branch and return its id immediately.
pub async fn trigger(state: &AppState, project_id: i64, source: &str) -> Result<i64> {
    let project = state
        .db
        .get_project(project_id)?
        .ok_or_else(|| anyhow!("project not found"))?;
    let deploy_id = state.db.create_deploy(project_id, &project.branch, source)?;
    spawn_deploy(state, project_id, deploy_id);
    Ok(deploy_id)
}

/// Run an already-queued deploy in the background.
pub fn spawn_deploy(state: &AppState, project_id: i64, deploy_id: i64) {
    let task_state = state.clone();
    // Asked for here rather than in the task, so that deploys are built in the order they came.
    let mut turn = Box::pin(state.build_turn.clone().acquire_owned());
    let ready = turn.as_mut().now_or_never();
    let must_wait = ready.is_none();
    let turn = async move {
        match ready {
            Some(turn) => turn,
            None => turn.await,
        }
    };
    // Spawned and registered under one lock: the task takes the same lock to deregister itself,
    // so it cannot finish before it is in the map and leave a stale entry.
    let mut tasks = state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner());
    let handle = tokio::spawn(async move { run(task_state, project_id, deploy_id, must_wait, turn).await });
    tasks.insert(deploy_id, handle);
}

fn take_task(state: &AppState, deploy_id: i64) -> Option<JoinHandle<()>> {
    state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&deploy_id)
}

/// The deploy is about to go live, which must not be interrupted half way. Returns false if it
/// was cancelled just before this.
fn commit(state: &AppState, deploy_id: i64) -> bool {
    take_task(state, deploy_id).is_some()
}

/// Abandon a deploy that is still cloning, building or starting. Whatever it started is stopped
/// and the previous release keeps serving. Once a deploy has begun going live it is too late.
pub async fn cancel_deploy(state: &AppState, project_id: i64, deploy_id: i64) -> Result<()> {
    let deploy = state
        .db
        .get_deploy(deploy_id)?
        .filter(|d| d.project_id == project_id)
        .context("deploy not found")?;
    if !status::is_active(&deploy.status) {
        bail!("only a deploy that is still in progress can be cancelled (this one is {})", deploy.status);
    }
    let Some(task) = take_task(state, deploy_id) else {
        bail!("this deploy is already going live and can no longer be cancelled");
    };
    // In a task of its own: a browser that goes away during the request must not leave this half done.
    let state = state.clone();
    tokio::spawn(async move { abandon(&state, project_id, deploy_id, task).await }).await.context("cancelling the deploy")?
}

/// Stop a deploy's task and everything it started, and delete the files it made.
async fn abandon(state: &AppState, project_id: i64, deploy_id: i64, task: JoinHandle<()>) -> Result<()> {
    // Aborting drops the task at its next await, which ends its plain child processes and lets go
    // of its build turn and the project lock. Wait for that before touching anything it might still
    // be writing. What systemd runs for it goes on until it is stopped.
    task.abort();
    let _ = task.await;
    state.runner.stop_build(deploy_id).await;
    state.runner.stop(deploy_id, STOP_GRACE).await;
    append_log(&state.paths.build_log(project_id, deploy_id), "deploy cancelled");
    state.db.cancel_deploy(deploy_id)?;
    remove_dirs(vec![state.paths.release_dir(project_id, deploy_id)]).await;
    Ok(())
}

/// rhinoserve is stopping: end every build. Deploys that were waiting stay queued and run after the
/// next start; the ones at work are reported then (see [`reconcile`]).
pub async fn stop_builds(state: &AppState) {
    let mut tasks: Vec<_> = std::mem::take(&mut *state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner())).into_iter().collect();
    // Newest first, so that ending the one at work does not let a waiting one begin.
    tasks.sort_unstable_by_key(|(id, _)| std::cmp::Reverse(*id));
    for (_, task) in &tasks {
        task.abort();
    }
    for (_, task) in tasks {
        let _ = task.await;
    }
    state.runner.stop_all_builds().await;
}

/// Delete release directories, off the async threads: they can hold a huge `node_modules`. The
/// standard library does not follow links out of them, even if something is still changing them.
async fn remove_dirs(dirs: Vec<PathBuf>) {
    let _ = tokio::task::spawn_blocking(move || {
        for dir in dirs {
            match std::fs::remove_dir_all(&dir) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!("deleting {}: {e}", dir.display()),
                _ => {}
            }
        }
    })
    .await;
}

/// The variables a project's processes get. A preview runs whatever was pushed to a branch, so
/// it gets only the project's *preview* variables unless the owner opted in to also passing
/// production's (previews' own values then win).
pub fn effective_env(state: &AppState, project: &Project) -> Result<Vec<(String, String)>> {
    let parse = |text: &str| config::parse_env(text).map_err(|e| anyhow!("project variables: {e}"));
    match project.parent_id {
        None => parse(&project.env),
        Some(parent_id) => {
            let parent = state
                .db
                .get_project(parent_id)?
                .context("this preview's parent project no longer exists")?;
            let mut env = if parent.preview_inherit_env { parse(&parent.env)? } else { Vec::new() };
            env.extend(parse(&parent.preview_env)?);
            Ok(env)
        }
    }
}

/// The variables a project's processes get: the manually entered ones with its Doppler secrets
/// on top. `allow_cache` lets a Doppler outage fall back to the last good fetch (restarts and
/// rollbacks); a new deploy passes `false` so it never ships stale secrets unnoticed.
pub async fn runtime_env(state: &AppState, project: &Project, allow_cache: bool, log: Option<&Path>) -> Result<Vec<(String, String)>> {
    let base = effective_env(state, project)?;
    crate::doppler::apply(state, project, base, allow_cache, log).await
}

async fn run(
    state: AppState,
    project_id: i64,
    deploy_id: i64,
    must_wait: bool,
    turn: impl Future<Output = Result<OwnedSemaphorePermit, AcquireError>>,
) {
    let log = state.paths.build_log(project_id, deploy_id);
    if must_wait {
        append_log(&log, &format!("waiting: only one build runs at a time, and {} is building now", building_now(&state)));
    }
    let turn = turn.await.expect("the semaphore is never closed");
    let lock = state.project_lock(project_id);
    let _guard = match lock.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            append_log(&log, "waiting for this project's previous deploy, rollback or stop to finish");
            lock.lock().await
        }
    };
    // Gone if the project was deleted meanwhile; then there is nothing to report and nowhere to log.
    if matches!(state.db.get_deploy(deploy_id), Ok(Some(_))) {
        match execute(&state, project_id, deploy_id, &log, turn).await {
            Ok(()) => crate::alerts::notify_deploy(&state, project_id, deploy_id, None),
            Err(e) => fail(&state, project_id, deploy_id, &format!("{e:#}")).await,
        }
    }
    take_task(&state, deploy_id);
}

/// Record that a deploy failed, tell people, and clean up after it.
async fn fail(state: &AppState, project_id: i64, deploy_id: i64, why: &str) {
    append_log(&state.paths.build_log(project_id, deploy_id), &format!("deploy failed: {why}"));
    if let Err(e) = state.db.fail_deploy(deploy_id, why) {
        tracing::error!("recording failed deploy {deploy_id}: {e:#}");
    }
    crate::alerts::notify_deploy(state, project_id, deploy_id, Some(why));
    state.runner.stop_build(deploy_id).await;
    state.runner.stop(deploy_id, STOP_GRACE).await;
    remove_dirs(vec![state.paths.release_dir(project_id, deploy_id)]).await;
}

/// The project whose build others are waiting for, for their logs.
fn building_now(state: &AppState) -> String {
    let deploys = state.db.unfinished_deploys().unwrap_or_default();
    let at_work = deploys.iter().find(|d| matches!(d.status.as_str(), status::CLONING | status::BUILDING));
    at_work
        .and_then(|d| Some(format!("{} (deploy {})", state.db.get_project(d.project_id).ok()??.name, d.id)))
        .unwrap_or_else(|| "another project".into())
}

pub(crate) fn git(args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // ssh does not read stdin, so a host-key or passphrase prompt would hang forever.
        // `accept-new` trusts a host on first contact and still refuses a changed key.
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new")
        // No `ext::` or other exotic transports, whatever the repo URL says.
        .env("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh");
    cmd
}

/// Why a deploy cannot start on a disk with this many bytes free, if it cannot.
fn disk_problem(free: u64, data_dir: &Path) -> Option<String> {
    let free_mb = free / (1024 * 1024);
    (free_mb < MIN_FREE_MB).then(|| {
        format!(
            "the disk is almost full: {free_mb} MB is free where {} is, and a deploy needs at least {MIN_FREE_MB} MB. Delete files you no longer need, then deploy again",
            data_dir.display()
        )
    })
}

fn check_disk(state: &AppState) -> Result<()> {
    match stats::disk_free_bytes(state.paths.root()).and_then(|free| disk_problem(free, state.paths.root())) {
        Some(problem) => bail!(problem),
        None => Ok(()),
    }
}

/// Node.js sets its own memory limit from the machine's memory, not from the build's, and is then
/// killed instead of collecting garbage. Leaves room for everything else in the build. Given to
/// every build, because many that are not detected as Node.js apps run it: a static site made by
/// Vite, a front end in a Go repo. Nothing else reads the variable.
fn node_heap_mb(env: &[(String, String)], build_memory_mb: Option<u32>) -> Option<u32> {
    let theirs = env.iter().any(|(k, _)| k == "NODE_OPTIONS");
    build_memory_mb.filter(|_| !theirs).map(|mb| (u64::from(mb) * 3 / 4) as u32)
}

/// Why a build step failed, in words. `None` if it did not.
fn build_problem(step: &str, end: StepEnd, memory_mb: Option<u32>, node_heap_mb: Option<u32>) -> Option<String> {
    const SIGABRT: i32 = 6;
    let more_memory = "To give builds more, start Rhino Serve with a higher --build-memory-mb, \
                       or build the project somewhere else, such as in GitHub Actions, and deploy the result";
    Some(match (end, memory_mb) {
        (StepEnd::Success, _) => return None,
        (StepEnd::OutOfMemory, Some(mb)) => format!("`{step}` ran out of memory: a build on this server may use {mb} MB. {more_memory}"),
        (StepEnd::OutOfMemory, None) => format!(
            "`{step}` ran out of memory: the whole server had none left. Stop something else that runs on it, or build the project somewhere else, such as in GitHub Actions, and deploy the result"
        ),
        // How Node.js ends when its heap is full, directly or through a shell (128 + the signal).
        (StepEnd::Killed(SIGABRT) | StepEnd::Exited(134), Some(mb)) if node_heap_mb.is_some() => format!(
            "`{step}` crashed (exit code 134). If it runs Node.js, it most likely ran out of memory: Node.js may use {} MB of the {mb} MB a build has on this server. {more_memory}",
            node_heap_mb.unwrap_or_default()
        ),
        (StepEnd::TimedOut, _) => format!("the build was stopped while running `{step}`: it took longer than {} seconds", build_timeout().as_secs()),
        (StepEnd::Exited(code), _) => format!("`{step}` exited with code {code}"),
        (StepEnd::Killed(signal), _) => format!("`{step}` was ended by signal {signal}"),
    })
}

/// `turn` is given up once the build is done: starting the app and waiting for it is no build.
async fn execute(state: &AppState, project_id: i64, deploy_id: i64, log: &Path, turn: OwnedSemaphorePermit) -> Result<()> {
    let db = &state.db;
    let paths = &state.paths;
    let project = db
        .get_project(project_id)?
        .context("project was deleted before the deploy started")?;
    check_disk(state)?;
    // Fetched before anything is cloned or built, so a Doppler problem stops the deploy early.
    let env = runtime_env(state, &project, false, Some(log)).await?;

    // ---- clone / fetch ----
    db.set_deploy_status(deploy_id, status::CLONING)?;
    append_log(log, &format!("deploy {deploy_id}: {} @ {}", project.repo_url, project.branch));
    let repo = paths.repo_dir(project_id);
    let repo_s = repo.to_string_lossy().into_owned();
    std::fs::create_dir_all(paths.project_dir(project_id))?;
    // Under systemd: the project's own unprivileged user. Builds must not run repo scripts as root.
    let sandbox = state.runner.prepare_project(project_id).await?;
    if repo.join("HEAD").exists() {
        run_ok(git(&["--git-dir", &repo_s, "remote", "update", "--prune"]), log, GIT_TIMEOUT, "git fetch").await?;
    } else {
        run_ok(
            git(&["clone", "--mirror", "--", &project.repo_url, &repo_s]),
            log,
            GIT_TIMEOUT,
            "git clone",
        )
        .await?;
    }
    let reference = format!("refs/heads/{}^{{commit}}", project.branch);
    let sha = run_capture(
        git(&["--git-dir", &repo_s, "rev-parse", "--verify", "--quiet", &reference]),
        log,
        GIT_TIMEOUT,
    )
    .await
    .map_err(|_| anyhow!("branch `{}` not found in the repository", project.branch))?;
    if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("unexpected commit id `{sha}`");
    }
    db.set_deploy_commit(deploy_id, &sha)?;
    append_log(log, &format!("commit {sha}"));

    let release = paths.release_dir(project_id, deploy_id);
    private_dir(&release)?;
    let mut archive = Command::new("sh");
    archive
        .args(["-c", r#"git --git-dir "$1" archive "$2" | tar -x -C "$3""#, "sh"])
        .arg(&repo)
        .arg(&sha)
        .arg(&release);
    run_ok(archive, log, GIT_TIMEOUT, "checkout").await?;

    // ---- plan + build ----
    db.set_deploy_status(deploy_id, status::BUILDING)?;
    let mut cfg = read_config(&release, log)?;
    let overrides = command_overrides(state, &project)?;
    if !overrides.is_empty() {
        cfg.apply_overrides(&overrides);
        append_log(log, &format!("using the project's own {} command(s) from its settings", overrides.set_fields().join(", ")));
    }
    let plan = rhinoserve_build::detect(&release, &cfg)?;
    db.set_deploy_plan(deploy_id, &serde_json::to_string(&plan)?)?;
    append_log(log, &format!("detected {} ({})", plan.stack, describe(&plan)));
    if let (Some(setting), Some(file)) = (settings_of(state, &project)?.memory_limit_mb, plan.memory_mb)
        && setting != file {
            append_log(log, &format!("the memory limit is {setting} MB, from the project's settings; rhinoserve.toml says {file} MB"));
        }
    // From here on the release belongs to the project's user, who may change it at any moment:
    // nothing that runs as root may read or change anything in it again.
    if let Some(sb) = &sandbox {
        hand_over(&release, sb.uid, sb.gid)?;
    }

    let mut build_env = env.clone();
    build_env.push(("CI".into(), "1".into()));
    let memory_mb = state.runner.build_memory_mb();
    let node_heap_mb = node_heap_mb(&env, memory_mb);
    if let Some(mb) = node_heap_mb {
        build_env.push(("NODE_OPTIONS".into(), format!("--max-old-space-size={mb}")));
    }
    check_disk(state)?; // the clone may have taken what was left
    let deadline = Instant::now() + build_timeout();
    for step in plan.install.iter().chain(plan.build.iter()) {
        append_log(log, &format!("$ {step}"));
        let end = state.runner.run_build_step(BuildStep {
            deploy: deploy_id,
            project: project_id,
            cwd: release.clone(),
            script: step.clone(),
            env: build_env.clone(),
            log: log.to_path_buf(),
            timeout: deadline.saturating_duration_since(Instant::now()),
        });
        let end = crate::logs::capped(log, end).await.map_err(|e| anyhow!("`{step}`: {e:#}"))?;
        if let Some(problem) = build_problem(step, end, memory_mb, node_heap_mb) {
            bail!(problem);
        }
    }
    drop(turn);

    // ---- start next to the old release, gate on health, then swap ----
    db.set_deploy_status(deploy_id, status::STARTING)?;
    let port = start_and_gate(state, &project, deploy_id, &plan, env, Some(log))
        .await
        .map_err(|e| anyhow!("{e:#}; {}", what_is_live(state, project_id)))?;
    if !commit(state, deploy_id) {
        // Cancelled a moment ago: that cancel is aborting this task and cleans up after it. Wait
        // for it rather than going on to fail the deploy over the cancelled status.
        std::future::pending::<()>().await;
    }
    go_live(state, project_id, deploy_id, port, &plan, log).await
}

/// What visitors get after a release failed to start.
fn what_is_live(state: &AppState, project_id: i64) -> &'static str {
    let current = state.db.get_project(project_id).ok().flatten().and_then(|p| p.current_deploy_id);
    match current.and_then(|id| state.db.get_deploy(id).ok().flatten()) {
        Some(d) if d.status == status::LIVE => "the previous release is still live",
        Some(_) => "the project is still stopped",
        None => "this project has no live release yet",
    }
}

/// The project whose settings apply. A branch preview runs the same code the same way, so it uses
/// its parent's.
fn settings_of(state: &AppState, project: &Project) -> Result<Project> {
    Ok(match project.parent_id {
        Some(parent) => state.db.get_project(parent)?.unwrap_or_else(|| project.clone()),
        None => project.clone(),
    })
}

/// The most memory an app may use: the project's setting, or else what its `rhinoserve.toml` said.
/// Read at every start, so a changed setting takes effect the next time the app starts.
fn memory_limit(state: &AppState, project: &Project, plan: &Plan) -> Result<Option<u32>> {
    Ok(settings_of(state, project)?.memory_limit_mb.or(plan.memory_mb))
}

/// Start a release on a fresh port and wait until it is healthy. Returns the port. On failure the
/// new instance is stopped and an error returned; whatever is live is untouched.
async fn start_and_gate(
    state: &AppState,
    project: &Project,
    deploy_id: i64,
    plan: &Plan,
    env: Vec<(String, String)>,
    log: Option<&Path>,
) -> Result<u16> {
    let reservation = alloc_port()?;
    let port = reservation.port();
    let memory_mb = memory_limit(state, project, plan)?;
    let started = state
        .runner
        .start(StartSpec {
            instance: deploy_id,
            project: project.id,
            cwd: state.paths.release_dir(project.id, deploy_id),
            port: reservation,
            env,
            kind: plan.run.clone(),
            log: state.paths.app_log(project.id, deploy_id),
            memory_mb,
        })
        .await?;
    state.db.set_deploy_process(deploy_id, port, started.pid)?;
    if let Some(log) = log {
        append_log(log, &format!("started on port {port}; waiting for it to become healthy"));
    }
    let healthy = health::wait_healthy(&*state.runner, deploy_id, port, plan.health.as_deref(), HEALTH_TIMEOUT, HEALTH_PASSES).await;
    if let Err(e) = healthy {
        // Asked before stopping it, which makes systemd forget.
        let out_of_memory = state.runner.ran_out_of_memory(deploy_id).await;
        state.runner.stop(deploy_id, Duration::from_secs(5)).await;
        bail!("the app failed its health check: {}", if out_of_memory { app_out_of_memory(memory_mb) } else { format!("{e:#}") });
    }
    Ok(port)
}

fn app_out_of_memory(memory_mb: Option<u32>) -> String {
    match memory_mb {
        Some(mb) => format!("the app ran out of memory. Its limit is {mb} MB; to raise it, change the memory limit in the project's settings, then deploy again"),
        None => "the app ran out of memory. It has no limit of its own, so the whole server had none left; stop something else that runs on it".into(),
    }
}

/// Make a healthy release the live one. The database is the source of truth and is updated
/// first; then the proxy route moves atomically; then the old release gets to finish the
/// requests it already accepted before it is stopped.
async fn go_live(
    state: &AppState,
    project_id: i64,
    deploy_id: i64,
    port: u16,
    plan: &Plan,
    log: &Path,
) -> Result<()> {
    let previous = state.db.promote_deploy(project_id, deploy_id)?;
    let old_upstream = state.proxy.set_upstream(
        project_id,
        Some(Upstream::new(deploy_id, port)),
        plan.rate_limit,
    );
    append_log(log, "healthy: new release is live");
    if let Some(old) = old_upstream {
        if old.inflight() > 0 {
            append_log(log, &format!("draining {} in-flight request(s) on the old release", old.inflight()));
        }
        if !old.wait_drained(DRAIN_TIMEOUT).await {
            append_log(
                log,
                &format!("old release still had open connections after {}s; stopping it anyway", DRAIN_TIMEOUT.as_secs()),
            );
        }
    }
    if let Some(previous) = previous {
        state.runner.stop(previous, STOP_GRACE).await;
        append_log(log, &format!("stopped previous release {previous}"));
    }
    prune(state, project_id);
    Ok(())
}

/// Bring a previously live release back: same health gate, route swap and drain as a deploy,
/// but with no rebuild. Works on the target deploy's own row and log.
pub async fn rollback(state: &AppState, project_id: i64, deploy_id: i64) -> Result<()> {
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    let project = state.db.get_project(project_id)?.context("project not found")?;
    let target = state
        .db
        .get_deploy(deploy_id)?
        .filter(|d| d.project_id == project_id)
        .context("deploy not found")?;
    if project.current_deploy_id == Some(deploy_id) {
        bail!("that release is already live");
    }
    if target.status != status::SUPERSEDED {
        bail!("only a release that was live before can be rolled back to (this one is {})", target.status);
    }
    let plan: Plan = serde_json::from_str(
        target.plan.as_deref().context("this release has no recorded plan")?,
    )?;
    if !state.paths.release_dir(project_id, deploy_id).is_dir() {
        bail!("this release's files were pruned and cannot be restored");
    }
    let log = state.paths.build_log(project_id, deploy_id);
    append_log(&log, &format!("rollback: bringing release {deploy_id} back"));
    let result = async {
        // A rollback is what you reach for during an incident: Doppler being down must not stop it.
        let env = runtime_env(state, &project, true, Some(&log)).await?;
        let port = start_and_gate(state, &project, deploy_id, &plan, env, Some(&log))
            .await
            .map_err(|e| anyhow!("{e:#}; {}", what_is_live(state, project_id)))?;
        go_live(state, project_id, deploy_id, port, &plan, &log).await
    }
    .await;
    if let Err(e) = &result {
        append_log(&log, &format!("rollback failed: {e:#}"));
    }
    result
}

async fn run_ok(cmd: Command, log: &Path, timeout: Duration, what: &str) -> Result<()> {
    let status = run_logged(cmd, log, timeout)
        .await
        .map_err(|e| anyhow!("{what}: {e}"))?;
    if !status.success() {
        bail!("{what} exited with {status}");
    }
    Ok(())
}

/// The build/start overrides set on the project page.
pub fn command_overrides(state: &AppState, project: &Project) -> Result<config::CommandOverrides> {
    let source = settings_of(state, project)?;
    Ok(config::CommandOverrides {
        install: source.install_command,
        build: source.build_commands,
        start: source.start_command,
        health: source.health_path,
    })
}

fn read_config(release: &Path, log: &Path) -> Result<ProjectConfig> {
    let path = release.join("rhinoserve.toml");
    if !path.is_file() {
        return Ok(ProjectConfig::default());
    }
    let text = rhinoserve_core::util::read_regular(&path)?;
    let (cfg, warnings) = config::parse(&text).map_err(|e| anyhow!(e))?;
    for w in warnings {
        append_log(log, &format!("warning: {w}"));
    }
    Ok(cfg)
}

fn describe(plan: &Plan) -> String {
    use rhinoserve_core::models::RunKind;
    match &plan.run {
        RunKind::Command { cmd } => format!("run `{cmd}`"),
        RunKind::Static { dir, spa } => {
            format!("serve static `{dir}`{}", if *spa { " with SPA fallback" } else { "" })
        }
    }
}

/// Delete release directories beyond what rollback needs. The live release is always kept
/// (after a rollback it may not be the newest id), plus the newest others.
fn prune(state: &AppState, project_id: i64) {
    let Ok(Some(project)) = state.db.get_project(project_id) else {
        return;
    };
    let Ok(deploys) = state.db.runnable_deploys(project_id) else {
        return;
    };
    let others = deploys.iter().filter(|d| Some(d.id) != project.current_deploy_id);
    for old in others.skip(KEEP_RELEASES - 1) {
        let dir = state.paths.release_dir(project_id, old.id);
        if dir.exists()
            && let Err(e) = std::fs::remove_dir_all(&dir) {
                tracing::warn!("pruning {}: {e}", dir.display());
            }
        // The release's output goes with it (build logs stay: they are small and are the
        // history shown on the deploy page).
        let app_log = state.paths.app_log(project_id, old.id);
        let mut rotated = app_log.clone().into_os_string();
        rotated.push(".1");
        let _ = std::fs::remove_file(&app_log);
        let _ = std::fs::remove_file(rotated);
    }
}

/// Take the project's live release down without deleting anything. The release stays the
/// project's current one, marked stopped, so it stays down across rhinoserve restarts until the
/// next deploy or rollback.
pub async fn stop_project(state: &AppState, project_id: i64) -> Result<()> {
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    let project = state.db.get_project(project_id)?.context("project not found")?;
    let current = project.current_deploy_id.context("this project has no release running")?;
    let deploy = state.db.get_deploy(current)?.context("live deploy row is missing")?;
    if deploy.status != status::LIVE {
        bail!("only a running project can be stopped (this one is {})", deploy.status);
    }
    // Stop routing to it, let accepted requests finish, then stop it. The route itself stays so
    // the project's counters and domains do; the proxy answers 503 until it is deployed again.
    if let Some(old) = state.proxy.set_upstream(project_id, None, None) {
        old.wait_drained(DRAIN_TIMEOUT).await;
    }
    state.runner.stop(current, STOP_GRACE).await;
    state.db.mark_stopped(current, None)?;
    // Uptime checks skip a project with no upstream, so nothing would ever close an outage
    // that was open when it was stopped.
    state.db.resolve_alert("down", &format!("p:{project_id}"))?;
    Ok(())
}

/// Stop the project's running release and remove everything it owns.
pub async fn delete_project(state: &AppState, project_id: i64) -> Result<()> {
    // Previews first: deleting the parent's row would cascade to theirs in the database but
    // leave their processes, users and files behind.
    for preview in state.db.previews_of(project_id)? {
        Box::pin(delete_project(state, preview.id)).await?;
    }
    // A deploy it still has in progress would only be thrown away, after waiting for its build.
    for deploy in state.db.unfinished_deploys()?.iter().filter(|d| d.project_id == project_id) {
        if let Some(task) = take_task(state, deploy.id) {
            abandon(state, project_id, deploy.id, task).await?;
        }
    }
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    // Stop routing to it before stopping it, so no request lands on a dying process.
    state.proxy.remove_project(project_id);
    let project = state.db.get_project(project_id)?;
    if let Some(current) = project.as_ref().and_then(|p| p.current_deploy_id) {
        state.runner.stop(current, STOP_GRACE).await;
    }
    state.db.delete_project(project_id)?;
    crate::ports::sync(state).await;
    let _ = state.db.delete_metrics(&format!("p:{project_id}"));
    sync_hosts(state)?;
    let _ = std::fs::remove_file(state.paths.doppler_cache(project_id));
    let dir = state.paths.project_dir(project_id);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    // The project is gone either way; someone has to know that its user is not.
    if let Err(e) = state.runner.release_project(project_id).await {
        tracing::error!("project {project_id} was deleted, but {e:#}");
        let name = project.map_or_else(|| format!("#{project_id}"), |p| p.name);
        state.audit("system", "", "project.delete", &name, &format!("deleted, but not completely: {e:#}"));
    }
    Ok(())
}

/// Rebuild the proxy's host table from the database (plus the dashboard's own hostname).
pub fn sync_hosts(state: &AppState) -> Result<()> {
    let mut hosts: HashMap<String, i64> = state.db.all_domains()?.into_iter().collect();
    if let Some(host) = &state.opts.dashboard_host {
        hosts.insert(host.clone(), DASHBOARD);
    }
    state.proxy.set_hosts(hosts);
    Ok(())
}

/// After a restart, dev-mode apps are gone. End what a crash left building and report the deploys it
/// was for, relaunch each project's live release on a fresh port, and queue the deploys that were
/// still waiting again.
pub async fn reconcile(state: &AppState) {
    if let Err(e) = sync_hosts(state) {
        tracing::error!("loading domains: {e:#}");
    }
    state.runner.stop_all_builds().await;
    let unfinished = state.db.unfinished_deploys().unwrap_or_else(|e| {
        tracing::error!("listing unfinished deploys: {e:#}");
        Vec::new()
    });
    let (queued, interrupted): (Vec<_>, Vec<_>) = unfinished.into_iter().partition(|d| d.status == status::QUEUED);
    for d in &interrupted {
        tracing::warn!("deploy {} was {} when rhinoserve stopped; marking it as failed", d.id, d.status);
        fail(state, d.project_id, d.id, &format!("Rhino Serve was restarted while this deploy was {}. Deploy again to retry", d.status)).await;
    }
    let projects = match state.db.list_projects() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("listing projects: {e:#}");
            return;
        }
    };
    // Listed before anything is deployed again, so it cannot include a release being made.
    let stale = stale_releases(state, &projects);
    tokio::spawn(remove_dirs(stale));
    // What to bring back: each project's current release, unless the user stopped it.
    let mut relaunch_these = Vec::new();
    for project in projects {
        let Some(deploy_id) = project.current_deploy_id else {
            continue;
        };
        if matches!(state.db.get_deploy(deploy_id), Ok(Some(d)) if d.stopped_on_purpose()) {
            tracing::info!("{} was stopped; leaving it down", project.name);
            continue;
        }
        relaunch_these.push((project, deploy_id));
    }
    // Units left running by a crash that nothing is going to relaunch.
    let keep: HashSet<i64> = relaunch_these.iter().map(|(_, id)| *id).collect();
    for instance in state.runner.running_instances().await {
        if !keep.contains(&instance) {
            tracing::warn!("stopping orphaned instance {instance}");
            state.runner.stop(instance, STOP_GRACE).await;
        }
    }
    for (project, deploy_id) in relaunch_these {
        // Taken before the queue starts again, so a deploy that was waiting goes live after this.
        let guard = state.project_lock(project.id).lock_owned().await;
        let state = state.clone();
        tokio::spawn(async move {
            let _guard = guard;
            match relaunch(&state, &project, deploy_id).await {
                Ok(port) => tracing::info!("relaunched {} (deploy {deploy_id}) on port {port}", project.name),
                Err(e) => {
                    tracing::error!("relaunching {}: {e:#}", project.name);
                    let _ = state.db.mark_stopped(deploy_id, Some(&format!("{e:#}")));
                }
            }
        });
    }
    for d in queued {
        append_log(&state.paths.build_log(d.project_id, d.id), "Rhino Serve was restarted; this deploy is in the queue again");
        spawn_deploy(state, d.project_id, d.id);
    }
}

/// Release directories nothing can start again: those of failed and cancelled deploys that were not
/// deleted at the time, because rhinoserve was killed or too old to do it.
fn stale_releases(state: &AppState, projects: &[Project]) -> Vec<PathBuf> {
    let mut stale = Vec::new();
    for project in projects {
        let Ok(runnable) = state.db.runnable_deploys(project.id) else {
            continue;
        };
        let keep: HashSet<i64> = runnable.iter().map(|d| d.id).chain(project.current_deploy_id).collect();
        let releases = state.paths.project_dir(project.id).join("releases");
        for entry in std::fs::read_dir(releases).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().parse().is_ok_and(|id: i64| !keep.contains(&id)) {
                stale.push(entry.path());
            }
        }
    }
    stale
}

async fn relaunch(state: &AppState, project: &Project, deploy_id: i64) -> Result<u16> {
    let deploy = state
        .db
        .get_deploy(deploy_id)?
        .context("live deploy row is missing")?;
    let plan: Plan = serde_json::from_str(deploy.plan.as_deref().context("deploy has no plan")?)?;
    let release = state.paths.release_dir(project.id, deploy_id);
    if !release.is_dir() {
        bail!("release directory {} is missing", release.display());
    }
    // Under systemd the app may have kept running while rhinoserve was down: adopt it if it still
    // answers, otherwise clear it away and start fresh.
    if state.runner.adopt(deploy_id).await {
        let healthy = match deploy.port {
            Some(port) => health::probe(port, plan.health.as_deref().unwrap_or("/"))
                .await
                .is_some_and(|code| health::is_healthy(code, plan.health.is_some())),
            None => false,
        };
        if let (true, Some(port)) = (healthy, deploy.port) {
            state
                .proxy
                .set_upstream(project.id, Some(Upstream::new(deploy_id, port)), plan.rate_limit);
            return Ok(port);
        }
        tracing::warn!("{}: running instance {deploy_id} is not answering; restarting it", project.name);
        state.runner.stop(deploy_id, Duration::from_secs(5)).await;
    }
    let env = runtime_env(state, project, true, None).await?;
    let port = start_and_gate(state, project, deploy_id, &plan, env, None).await?;
    state.db.set_deploy_status(deploy_id, status::LIVE)?;
    state
        .proxy
        .set_upstream(project.id, Some(Upstream::new(deploy_id, port)), plan.rate_limit);
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_state;

    /// A project whose release `id` is live, with the proxy pointing at it.
    fn live_project(state: &AppState, name: &str) -> (i64, i64) {
        let project = state.db.create_project(name, "/r", "main").unwrap();
        let deploy = state.db.create_deploy(project, "main", "manual").unwrap();
        state.db.promote_deploy(project, deploy).unwrap();
        state.proxy.set_upstream(project, Some(Upstream::new(deploy, 1)), None);
        (project, deploy)
    }

    #[tokio::test]
    async fn stopping_takes_the_app_offline_and_keeps_the_release() {
        let state = test_state();
        let (project, deploy) = live_project(&state, "api");
        state.db.open_alert("down", &format!("p:{project}"), Some(project), "api is down").unwrap();

        stop_project(&state, project).await.unwrap();

        assert!(state.proxy.upstream_of(project).is_none(), "traffic no longer reaches it");
        assert!(state.proxy.stats_of(project).is_some(), "but its route and counters stay");
        let row = state.db.get_deploy(deploy).unwrap().unwrap();
        assert!(row.stopped_on_purpose(), "{row:?}");
        assert_eq!(state.db.get_project(project).unwrap().unwrap().current_deploy_id, Some(deploy));
        assert!(state.db.firing_alerts().unwrap().is_empty(), "an open outage is closed");

        let again = stop_project(&state, project).await.unwrap_err();
        assert!(format!("{again:#}").contains("stopped"), "{again:#}");
    }

    #[tokio::test]
    async fn a_restart_leaves_a_stopped_project_down_but_retries_a_failed_relaunch() {
        let state = test_state();
        let (kept_down, kept_deploy) = live_project(&state, "kept-down");
        let (_, failed_deploy) = live_project(&state, "failed");
        stop_project(&state, kept_down).await.unwrap();
        // What a relaunch that could not start leaves behind.
        state.db.mark_stopped(failed_deploy, Some("boom")).unwrap();

        reconcile(&state).await;

        // The failed one is attempted again (this one has no plan to start, so it fails
        // differently); the stopped one is not touched.
        for _ in 0..100 {
            let error = state.db.get_deploy(failed_deploy).unwrap().unwrap().error;
            if error.as_deref() != Some("boom") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let retried = state.db.get_deploy(failed_deploy).unwrap().unwrap();
        assert_ne!(retried.error.as_deref(), Some("boom"), "a failed relaunch is retried");
        let untouched = state.db.get_deploy(kept_deploy).unwrap().unwrap();
        assert!(untouched.stopped_on_purpose(), "{untouched:?}");
        assert!(state.proxy.upstream_of(kept_down).is_none());
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill").args(["-0", pid]).stderr(std::process::Stdio::null()).status().unwrap().success()
    }

    /// A git repository with these files committed on `main`.
    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        for (name, body) in files {
            std::fs::write(repo.path().join(name), body).unwrap();
        }
        for args in [&["init", "-q", "-b", "main"][..], &["add", "."], &["commit", "-q", "-m", "x"]] {
            let mut git = std::process::Command::new("git");
            git.args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"]).arg(repo.path()).args(args);
            assert!(git.status().unwrap().success(), "git {args:?}");
        }
        repo
    }

    /// A static site, so it can go live in a test, that is "built" by this command.
    fn site(build: &str) -> tempfile::TempDir {
        repo(&[("index.html", "hi"), ("rhinoserve.toml", &format!("[build]\ncommands = ['{build}']\n"))])
    }

    fn project(state: &AppState, name: &str, repo: &tempfile::TempDir) -> i64 {
        state.db.create_project(name, &repo.path().to_string_lossy(), "main").unwrap()
    }

    fn deploy_row(state: &AppState, deploy: i64) -> rhinoserve_core::models::Deploy {
        state.db.get_deploy(deploy).unwrap().unwrap()
    }

    fn log_of(state: &AppState, project: i64, deploy: i64) -> String {
        std::fs::read_to_string(state.paths.build_log(project, deploy)).unwrap_or_default()
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("gave up waiting until {what}");
    }

    async fn finished(state: &AppState, deploy: i64) -> rhinoserve_core::models::Deploy {
        until("the deploy finished", || status::is_terminal(&deploy_row(state, deploy).status) && !state.deploy_tasks.lock().unwrap().contains_key(&deploy)).await;
        deploy_row(state, deploy)
    }

    #[tokio::test]
    async fn builds_take_turns_across_projects_and_say_what_they_wait_for() {
        let state = test_state();
        let gate = tempfile::tempdir().unwrap();
        let (open, order) = (gate.path().join("open"), gate.path().join("order"));
        let build = |name: &str| site(&format!("echo {name} >> {}; while [ ! -e {} ]; do sleep 0.05; done", order.display(), open.display()));
        let (ra, rb, rc) = (build("a"), build("b"), build("c"));
        let (a, b, c) = (project(&state, "a", &ra), project(&state, "b", &rb), project(&state, "c", &rc));

        let da = trigger(&state, a, "test").await.unwrap();
        until("a builds", || deploy_row(&state, da).status == status::BUILDING).await;
        let db = trigger(&state, b, "test").await.unwrap();
        let dc = trigger(&state, c, "test").await.unwrap();
        until("b says why it waits", || log_of(&state, b, db).contains(&format!("only one build runs at a time, and a (deploy {da}) is building"))).await;
        assert_eq!(deploy_row(&state, db).status, status::QUEUED);
        assert!(state.project_lock(b).try_lock().is_ok(), "b can still be stopped or rolled back while it waits");

        std::fs::write(&open, "").unwrap();
        for d in [da, db, dc] {
            assert_eq!(finished(&state, d).await.status, status::LIVE, "{:?}", deploy_row(&state, d).error);
        }
        assert_eq!(std::fs::read_to_string(&order).unwrap(), "a\nb\nc\n", "first come, first served");
    }

    #[tokio::test]
    async fn a_failed_deploy_leaves_no_files_and_says_truthfully_what_is_live() {
        let state = test_state();
        let broken = repo(&[("rhinoserve.toml", "[app]\nstart = \"exit 1\"\n")]);
        let p = project(&state, "api", &broken);
        let first = trigger(&state, p, "test").await.unwrap();
        let error = finished(&state, first).await.error.unwrap();
        assert!(error.contains("health check") && error.contains("no live release yet") && !error.contains("previous"), "{error}");
        assert!(!state.paths.release_dir(p, first).exists());
        assert!(log_of(&state, p, first).contains(&error), "the log stays");

        let live = state.db.create_deploy(p, "main", "test").unwrap();
        state.db.promote_deploy(p, live).unwrap();
        let second = trigger(&state, p, "test").await.unwrap();
        let error = finished(&state, second).await.error.unwrap();
        assert!(error.contains("the previous release is still live"), "{error}");
        state.db.mark_stopped(live, None).unwrap();
        let third = trigger(&state, p, "test").await.unwrap();
        let error = finished(&state, third).await.error.unwrap();
        assert!(error.contains("the project is still stopped"), "{error}");
    }

    #[tokio::test]
    async fn a_restart_runs_waiting_deploys_and_fails_the_one_it_interrupted() {
        let state = test_state();
        let gate = tempfile::tempdir().unwrap();
        let ok = gate.path().join("ok");
        let slow = site(&format!("echo $$ > {}; sleep 60", gate.path().join("pid").display()));
        let quick = site(&format!("touch {}", ok.display()));
        let (a, b) = (project(&state, "slow", &slow), project(&state, "quick", &quick));
        let building = trigger(&state, a, "test").await.unwrap();
        until("it builds", || gate.path().join("pid").exists() && std::fs::read_to_string(gate.path().join("pid")).unwrap().ends_with('\n')).await;
        let waiting = trigger(&state, b, "test").await.unwrap();
        let waiting_too = trigger(&state, a, "test").await.unwrap();

        stop_builds(&state).await;

        let pid = std::fs::read_to_string(gate.path().join("pid")).unwrap();
        until("the build is gone", || !alive(pid.trim())).await;
        assert!(state.deploy_tasks.lock().unwrap().is_empty());
        let statuses = [building, waiting, waiting_too].map(|d| deploy_row(&state, d).status);
        assert_eq!(statuses, [status::BUILDING, status::QUEUED, status::QUEUED], "left for the next start to sort out");
        assert!(!ok.exists());

        // The next start. What a crash left of older deploys goes too; what can be rolled back to stays.
        let rollback = state.db.create_deploy(b, "main", "test").unwrap();
        state.db.promote_deploy(b, rollback).unwrap();
        state.db.mark_stopped(rollback, None).unwrap();
        for id in [rollback, 9999] {
            std::fs::create_dir_all(state.paths.release_dir(b, id)).unwrap();
        }
        reconcile(&state).await;

        let interrupted = deploy_row(&state, building);
        assert_eq!(interrupted.status, status::FAILED);
        assert!(interrupted.error.unwrap().contains("restarted while this deploy was building. Deploy again"));
        assert!(log_of(&state, a, building).contains("deploy failed: Rhino Serve was restarted"));
        assert!(!state.paths.release_dir(a, building).exists());
        assert_eq!(finished(&state, waiting).await.status, status::LIVE, "{:?}", deploy_row(&state, waiting).error);
        assert!(ok.exists());
        until("leftovers are deleted", || !state.paths.release_dir(b, 9999).exists()).await;
        assert!(state.paths.release_dir(b, rollback).exists());
        cancel_deploy(&state, a, waiting_too).await.unwrap();
    }

    #[tokio::test]
    async fn deleting_a_project_ends_its_build_instead_of_waiting_for_it() {
        let state = test_state();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let slow = site(&format!("echo $$ > {}; sleep 60", pidfile.display()));
        let p = project(&state, "slow", &slow);
        trigger(&state, p, "test").await.unwrap();
        let queued = trigger(&state, p, "test").await.unwrap();
        until("it builds", || std::fs::read_to_string(&pidfile).is_ok_and(|t| t.ends_with('\n'))).await;

        tokio::time::timeout(Duration::from_secs(20), delete_project(&state, p)).await.expect("does not wait for the build").unwrap();

        let pid = std::fs::read_to_string(&pidfile).unwrap();
        until("the build is gone", || !alive(pid.trim())).await;
        assert!(state.db.get_deploy(queued).unwrap().is_none() && state.deploy_tasks.lock().unwrap().is_empty());
        assert!(!state.paths.project_dir(p).exists(), "and nothing writes there again");
        assert_eq!(state.build_turn.available_permits(), 1, "the next project can build");
    }

    /// A runner whose apps run out of memory and whose clean-up fails, which records what it was asked.
    #[derive(Default)]
    struct TroubledRunner {
        dev: rhinoserve_run::DevRunner,
        steps: std::sync::Mutex<Vec<BuildStep>>,
        limits: std::sync::Mutex<Vec<Option<u32>>>,
        stopped_builds: std::sync::Mutex<Vec<i64>>,
    }

    #[async_trait::async_trait]
    impl rhinoserve_run::Runner for TroubledRunner {
        async fn start(&self, spec: StartSpec) -> Result<rhinoserve_run::Started> {
            self.limits.lock().unwrap().push(spec.memory_mb);
            self.dev.start(spec).await
        }
        async fn stop(&self, instance: i64, grace: Duration) {
            self.dev.stop(instance, grace).await;
        }
        async fn is_running(&self, _: i64) -> bool {
            false
        }
        async fn stop_all(&self) {
            self.dev.stop_all().await;
        }
        async fn run_build_step(&self, step: BuildStep) -> Result<StepEnd> {
            self.steps.lock().unwrap().push(step.clone());
            self.dev.run_build_step(step).await
        }
        async fn stop_build(&self, deploy: i64) {
            self.stopped_builds.lock().unwrap().push(deploy);
        }
        fn build_memory_mb(&self) -> Option<u32> {
            Some(1000)
        }
        async fn ran_out_of_memory(&self, _: i64) -> bool {
            true
        }
        async fn release_project(&self, _: i64) -> Result<()> {
            bail!("removing the system user sv-1: userdel: user sv-1 is currently used by process 42")
        }
    }

    #[tokio::test]
    async fn memory_limits_reach_the_runner_and_running_out_is_explained() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        let state = crate::state::test_state_with_runner(runner.clone());
        let files = repo(&[
            // No start script, so this is not detected as a Node.js app. Its build still is one.
            ("package.json", r#"{"scripts":{"build":"vite build"}}"#),
            ("rhinoserve.toml", "[app]\nstart = \"node x.js\"\nmemory = \"300M\"\n[build]\ninstall = \"true\"\ncommands = [\"true\"]\n"),
        ]);
        let p = project(&state, "api", &files);
        let d = trigger(&state, p, "test").await.unwrap();
        let error = finished(&state, d).await.error.unwrap();
        assert!(error.contains("ran out of memory. Its limit is 512 MB") && error.contains("project's settings"), "{error}");
        assert!(log_of(&state, p, d).contains("the memory limit is 512 MB, from the project's settings; rhinoserve.toml says 300 MB"));
        let node_options = |step: &BuildStep| step.env.iter().filter(|(k, _)| k == "NODE_OPTIONS").map(|(_, v)| v.clone()).collect::<Vec<_>>();
        {
            let steps = runner.steps.lock().unwrap();
            assert_eq!(steps.len(), 2);
            assert!(steps.iter().all(|s| node_options(s) == ["--max-old-space-size=750"] && s.deploy == d && s.timeout <= build_timeout()));
        }

        // No setting: the file counts. The project's own NODE_OPTIONS are left alone.
        state.db.set_memory_limit(p, None).unwrap();
        state.db.update_project_settings(p, "main", "NODE_OPTIONS=--trace-warnings").unwrap();
        let d = trigger(&state, p, "test").await.unwrap();
        finished(&state, d).await;
        assert_eq!(node_options(runner.steps.lock().unwrap().last().unwrap()), ["--trace-warnings"]);
        // A preview has its parent's limit.
        let preview = state.db.create_preview(p, "api-x", &files.path().to_string_lossy(), "main").unwrap();
        state.db.set_memory_limit(p, Some(700)).unwrap();
        let d = trigger(&state, preview, "test").await.unwrap();
        finished(&state, d).await;
        assert_eq!(*runner.limits.lock().unwrap(), vec![Some(512), Some(300), Some(700)]);
    }

    #[tokio::test]
    async fn cancelling_stops_the_build_unit_and_a_left_over_user_is_reported() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        let state = crate::state::test_state_with_runner(runner.clone());
        let slow = site("sleep 60");
        let p = project(&state, "slow", &slow);
        let d = trigger(&state, p, "test").await.unwrap();
        until("it builds", || !runner.steps.lock().unwrap().is_empty()).await;
        cancel_deploy(&state, p, d).await.unwrap();
        assert_eq!(*runner.stopped_builds.lock().unwrap(), vec![d]);
        assert!(!state.paths.release_dir(p, d).exists());

        delete_project(&state, p).await.unwrap();
        let audit = state.db.recent_audit(5, None).unwrap();
        assert!(audit.iter().any(|e| e.actor == "system" && e.target == "slow" && e.detail.contains("sv-1 is currently used")), "{audit:?}");
    }

    #[test]
    fn build_failures_are_explained() {
        let why = |end, limit, heap| build_problem("npm run build", end, limit, heap).unwrap();
        assert_eq!(build_problem("x", StepEnd::Success, Some(1), None), None);
        let oom = why(StepEnd::OutOfMemory, Some(1966), Some(1474));
        assert!(oom.contains("`npm run build` ran out of memory") && oom.contains("1966 MB") && oom.contains("--build-memory-mb") && oom.contains("somewhere else"), "{oom}");
        assert!(why(StepEnd::OutOfMemory, None, None).contains("whole server"));
        for crash in [StepEnd::Exited(134), StepEnd::Killed(6)] {
            let heap = why(crash, Some(1000), Some(750));
            assert!(heap.contains("750 MB of the 1000 MB"), "{heap}");
            assert!(!why(crash, Some(1000), None).contains("memory"), "the project chose its own heap size");
        }
        assert_eq!(why(StepEnd::Exited(3), Some(1000), Some(750)), "`npm run build` exited with code 3");
        assert_eq!(why(StepEnd::Killed(11), None, None), "`npm run build` was ended by signal 11");
        assert!(why(StepEnd::TimedOut, None, None).contains("longer than 1800 seconds"));
    }

    #[test]
    fn a_nearly_full_disk_is_refused_in_words() {
        let dir = Path::new("/srv/rhinoserve");
        assert_eq!(disk_problem(256 << 20, dir), None);
        let problem = disk_problem((256 << 20) - 1, dir).unwrap();
        assert!(problem.contains("255 MB is free where /srv/rhinoserve is") && problem.contains("at least 256 MB"), "{problem}");
    }

    #[tokio::test]
    async fn cancelling_a_build_kills_it_and_leaves_the_project_free_to_deploy_again() {
        let state = test_state();
        let repo = repo(&[("rhinoserve.toml", "[app]\nstart = \"sleep 60\"\n[build]\ncommands = [\"echo $$ > building.pid; sleep 60\"]\n")]);
        let project = state.db.create_project("slow", &repo.path().to_string_lossy(), "main").unwrap();

        let deploy = trigger(&state, project, "test").await.unwrap();
        let pidfile = state.paths.release_dir(project, deploy).join("building.pid");
        let mut pid = String::new();
        for _ in 0..300 {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                pid = text.trim().to_string();
                if !pid.is_empty() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!pid.is_empty(), "the build started: {:?}", state.db.get_deploy(deploy).unwrap());
        assert!(alive(&pid));

        cancel_deploy(&state, project, deploy).await.unwrap();

        assert_eq!(state.db.get_deploy(deploy).unwrap().unwrap().status, status::CANCELLED);
        for _ in 0..100 {
            if !alive(&pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(&pid), "the build process is gone");
        assert!(!state.paths.release_dir(project, deploy).exists(), "and so are its files");
        assert!(state.project_lock(project).try_lock().is_ok(), "the project lock was released");
        assert!(state.deploy_tasks.lock().unwrap().is_empty());
        assert!(state.db.get_project(project).unwrap().unwrap().current_deploy_id.is_none());
        let again = cancel_deploy(&state, project, deploy).await.unwrap_err();
        assert!(format!("{again:#}").contains("in progress"), "{again:#}");
    }

    #[tokio::test]
    async fn a_deploy_that_has_started_going_live_cannot_be_cancelled() {
        let state = test_state();
        let project = state.db.create_project("api", "/r", "main").unwrap();
        let deploy = state.db.create_deploy(project, "main", "manual").unwrap();
        state.db.set_deploy_status(deploy, status::STARTING).unwrap();
        // No registered task: it has passed `commit` (or never had one).
        let err = cancel_deploy(&state, project, deploy).await.unwrap_err();
        assert!(format!("{err:#}").contains("going live"), "{err:#}");
        assert_eq!(state.db.get_deploy(deploy).unwrap().unwrap().status, status::STARTING);
        assert!(!commit(&state, deploy), "and nothing is left to commit");
    }
}
