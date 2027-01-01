//! The deploy pipeline: clone -> build -> start next to the old release -> health gate ->
//! promote -> stop the old release. A failure at any step leaves the previous release serving.
//!
//! Builds take turns across all projects (`build_turn`); one project's deploys, rollbacks and stops
//! take turns on its own lock. A deploy gets its build turn first and the lock second, so one that
//! waits for another project's build does not keep its own project from being stopped or rolled back.

use crate::state::AppState;
use crate::{background, kept, sources, uploads};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use rhinoserve_core::config::{self, ProjectConfig};
use rhinoserve_core::models::{Plan, Project, status};
use rhinoserve_run::exec::{append_log, hand_over, remove_dir};
use rhinoserve_proxy::{DASHBOARD, Upstream};
use rhinoserve_run::{BuildStep, StartSpec, StepEnd, alloc_port, health, stats};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::{AcquireError, OwnedSemaphorePermit};
use tokio::task::JoinHandle;

/// For all of a deploy's build steps together. Overridable for tests, and for a project that really
/// takes longer (up to a day).
fn build_timeout() -> Duration {
    let secs = std::env::var("RHINOSERVE_BUILD_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).filter(|s| (1..=86_400).contains(s));
    Duration::from_secs(secs.unwrap_or(30 * 60))
}
/// A deploy is not started with less free disk space than this: it would fail half way with errors
/// that do not say why, and the database and the live apps need to write too.
pub(crate) const MIN_FREE_MB: u64 = 256;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_PASSES: u32 = 3;
const STOP_GRACE: Duration = Duration::from_secs(15);
/// How long the old release may keep serving its in-flight requests after the route swap.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Release directories kept per project: the live one plus the newest others, as rollback targets.
pub(crate) const KEEP_RELEASES: usize = 3;
/// Deploys whose build and app logs are kept, per project, besides those of the releases above.
pub const KEEP_LOGS: i64 = 10;
/// How often, a second apart, to try to record that a deploy failed.
const RECORD_TRIES: u32 = 30;

/// Queue a deploy of the project's configured branch and return its id immediately.
pub async fn trigger(state: &AppState, project_id: i64, source: &str) -> Result<i64> {
    let project = state
        .db
        .get_project(project_id)?
        .ok_or_else(|| anyhow!("project not found"))?;
    if !project.has_repo() {
        bail!(sources::NO_REPO);
    }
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
    let stopped = state.runner.stop_build(deploy_id).await.map_err(|e| {
        anyhow!("the deploy was cancelled, but its build could not be stopped and may still be running: {e:#}. Restarting Rhino Serve tries again")
    });
    state.runner.stop(deploy_id, STOP_GRACE).await;
    state.runner.fit_memory(project_id).await;
    let note = stopped.as_ref().map_or_else(|e| format!("{e:#}"), |()| "deploy cancelled".into());
    append_log(&state.paths.build_log(project_id, deploy_id), &note);
    record(deploy_id, || state.db.cancel_deploy(deploy_id)).await?;
    remove_dirs(sources::files_of(state, project_id, deploy_id)).await;
    stopped
}

/// rhinoserve is stopping: let no new build begin, and end the one at work. Deploys that were waiting
/// stay queued and run after the next start; the ones at work are reported then (see [`reconcile`]).
pub async fn stop_builds(state: &AppState) {
    state.build_turn.close();
    let tasks: Vec<_> = std::mem::take(&mut *state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner())).into_values().collect();
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    if let Err(e) = state.runner.stop_all_builds().await {
        tracing::error!("stopping builds: {e:#}");
    }
}

/// Delete directories or files, off the async threads: a release can hold a huge `node_modules`.
pub(crate) async fn remove_dirs(dirs: Vec<PathBuf>) {
    let _ = tokio::task::spawn_blocking(move || {
        for dir in dirs {
            if let Err(e) = remove_dir(&dir) {
                tracing::warn!("{e:#}");
            }
        }
    })
    .await;
}

/// End, delete and give back everything a project has on this machine. Goes on after a failure, and
/// reports every one of them.
async fn remove_from_machine(state: &AppState, project_id: i64) -> Result<()> {
    // First, or they could go on writing files while those are deleted.
    state.runner.end_processes(project_id).await;
    let _ = std::fs::remove_file(state.paths.doppler_cache(project_id));
    let dir = state.paths.project_dir(project_id);
    let files = tokio::task::spawn_blocking(move || {
        remove_dir(&dir).inspect_err(|_| {
            // The number of the user that owns them will be given to another project one day.
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        })
    })
    .await?;
    // Last: until its files are gone, nobody else may get the user's number.
    let user = state.runner.release_project(project_id).await;
    let problems: Vec<String> = [files, user].into_iter().filter_map(|r| r.err()).map(|e| format!("{e:#}")).collect();
    if !problems.is_empty() {
        bail!(problems.join("; "));
    }
    Ok(())
}

/// SQLite gives the number of the project deleted last to the next one. Whatever that deletion left
/// behind (it was cut short, or done by an older version) must not become part of the new project,
/// so it is cleared away before the first deploy that gets to start. Until then a project has nothing
/// of its own here, except for a few lines in the logs of deploys that did not start.
async fn clear_predecessor(state: &AppState, project_id: i64) -> Result<()> {
    // Deleting a real project's files would be far worse than keeping somebody else's, so any sign that
    // this one was deployed before counts.
    let never_ran = |status: &str| matches!(status, status::QUEUED | status::FAILED | status::CANCELLED);
    let has_started = || {
        let deploys = state.db.list_deploys(project_id, i64::MAX)?;
        Ok::<_, anyhow::Error>(deploys.iter().any(|d| d.started_at.is_some() || !never_ran(&d.status)))
    };
    if has_started()? {
        return Ok(());
    }
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    // Asked again: the lock may have been held by a deploy that has gone live since.
    if has_started()? {
        return Ok(());
    }
    remove_from_machine(state, project_id)
        .await
        .map_err(|e| anyhow!("something that belonged to a deleted project is in the way and could not be removed: {e:#}"))
}

/// The variables a project's processes get. A preview runs whatever was pushed to a branch, so
/// it gets only the project's *preview* variables unless the owner opted in to also passing
/// production's (previews' own values then win).
pub fn effective_env(state: &AppState, project: &Project) -> Result<Vec<(String, String)>> {
    project.secrets_ok()?; // never start an app without the variables it should have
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
    if let Err(e) = clear_predecessor(&state, project_id).await {
        fail(&state, project_id, deploy_id, &format!("{e:#}")).await;
        take_task(&state, deploy_id);
        return;
    }
    let log = state.paths.build_log(project_id, deploy_id);
    if must_wait {
        append_log(&log, &format!("waiting: only one build runs at a time, and {} is building now", building_now(&state)));
    }
    let Ok(turn) = turn.await else {
        // rhinoserve is stopping. This deploy stays queued and runs after the next start.
        take_task(&state, deploy_id);
        return;
    };
    let lock = state.project_lock(project_id);
    let guard = match lock.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            append_log(&log, "waiting for this project's previous deploy, rollback or stop to finish");
            lock.lock().await
        }
    };
    // SQLite gives the number of a deleted deploy to the next one. If that is being looked after by a
    // task of its own, everything under this number is its business.
    if state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner()).get(&deploy_id).is_none_or(|t| t.id() != tokio::task::id()) {
        return;
    }
    // Gone if the project was deleted meanwhile; then there is nothing to report and nowhere to log,
    // but an upload may still be there.
    // Not being able to tell is different: the deploy has to end one way or the other.
    if matches!(state.db.get_deploy(deploy_id), Ok(None)) {
        remove_dirs(sources::files_of(&state, project_id, deploy_id)).await;
    } else {
        match execute(&state, project_id, deploy_id, &log, turn).await {
            Ok(()) => crate::alerts::notify_deploy(&state, project_id, deploy_id, None),
            Err(e) => fail(&state, project_id, deploy_id, &format!("{e:#}")).await,
        }
    }
    // Over, so it can no longer be cancelled: that would let go of the project with files still being
    // deleted.
    take_task(&state, deploy_id);
    prune(&state, project_id, &guard).await;
}

/// Write down what became of a deploy that is over. One left "in progress" or "live" with nothing running
/// could not be cancelled or started again, and every later push would wait for it. So a database that is
/// away for a moment gets another chance.
async fn record<T>(deploy_id: i64, write: impl Fn() -> Result<T>) -> Result<T> {
    let mut tries = 1;
    loop {
        match write() {
            Err(e) if tries < RECORD_TRIES => tracing::error!("recording the end of deploy {deploy_id} (try {tries} of {RECORD_TRIES}): {e:#}"),
            result => return result,
        }
        tries += 1;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Record that a deploy failed, tell people, and clean up after it.
async fn fail(state: &AppState, project_id: i64, deploy_id: i64, why: &str) {
    end_failed(state, project_id, deploy_id, why).await;
    remove_dirs(sources::files_of(state, project_id, deploy_id)).await;
}

/// [`fail`], without deleting the release's files.
async fn end_failed(state: &AppState, project_id: i64, deploy_id: i64, why: &str) {
    let log = state.paths.build_log(project_id, deploy_id);
    append_log(&log, &format!("deploy failed: {why}"));
    if let Err(e) = record(deploy_id, || state.db.fail_deploy(deploy_id, why)).await {
        tracing::error!("deploy {deploy_id} failed, and that could not be recorded: {e:#}");
    }
    crate::alerts::notify_deploy(state, project_id, deploy_id, Some(why));
    if let Err(e) = state.runner.stop_build(deploy_id).await {
        tracing::error!("deploy {deploy_id} failed, but {e:#}");
        append_log(&log, &format!("its build may still be running: {e:#}"));
    }
    state.runner.stop(deploy_id, STOP_GRACE).await;
    state.runner.fit_memory(project_id).await;
}

/// The project whose build others are waiting for, for their logs.
fn building_now(state: &AppState) -> String {
    let deploys = state.db.unfinished_deploys().unwrap_or_default();
    let at_work = deploys.iter().find(|d| matches!(d.status.as_str(), status::CLONING | status::BUILDING));
    at_work
        .and_then(|d| Some(format!("{} (deploy {})", state.db.get_project(d.project_id).ok()??.name, d.id)))
        .unwrap_or_else(|| "another project".into())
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

/// How Node.js ends when its heap is full, directly or through a shell (128 + the signal).
fn node_heap_full(end: StepEnd, node_heap_mb: Option<u32>) -> bool {
    const SIGABRT: i32 = 6;
    node_heap_mb.is_some() && matches!(end, StepEnd::Killed(SIGABRT) | StepEnd::Exited(134))
}

/// Why a build step failed, in words. `None` if it did not.
fn build_problem(step: &str, end: StepEnd, memory_mb: Option<u32>, node_heap_mb: Option<u32>) -> Option<String> {
    let more_memory = "To give builds more, start Rhino Serve with a higher --build-memory-mb, \
                       or build the project somewhere else, such as in GitHub Actions, and deploy the result";
    Some(match (end, memory_mb) {
        (StepEnd::Success, _) => return None,
        // systemd reports both the same way, and the right answer to one makes the other worse.
        (StepEnd::OutOfMemory, Some(mb)) => format!(
            "`{step}` ran out of memory. Either it reached the {mb} MB a build may use on this server, or the server itself had none left. \
             If the server has memory to spare, start Rhino Serve with a higher --build-memory-mb. If not, stop something else that runs on it, \
             or build the project somewhere else, such as in GitHub Actions, and deploy the result"
        ),
        (StepEnd::OutOfMemory, None) => format!(
            "`{step}` ran out of memory: the whole server had none left. Stop something else that runs on it, or build the project somewhere else, such as in GitHub Actions, and deploy the result"
        ),
        (_, Some(mb)) if node_heap_full(end, node_heap_mb) => format!(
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

    if let Some(warning) = crate::fit::log_warning(state, &project) {
        append_log(log, &warning);
    }

    // ---- clone / fetch ----
    db.set_deploy_status(deploy_id, status::CLONING)?;
    std::fs::create_dir_all(paths.project_dir(project_id))?;
    // Under systemd: the project's own unprivileged user. Builds must not run repo scripts as root.
    let sandbox = state.runner.prepare_project(project_id).await?;
    let uploaded = db.get_deploy(deploy_id)?.is_some_and(|d| d.is_upload());
    if uploaded {
        append_log(log, &format!("deploy {deploy_id}: an upload"));
        sources::unpack(state, &project, deploy_id, log).await?;
    } else {
        append_log(log, &format!("deploy {deploy_id}: {} @ {}", rhinoserve_core::util::redact_url(&project.repo_url), project.branch));
        let (sha, message) = sources::fetch(state, &project, deploy_id, log).await?;
        db.set_deploy_commit(deploy_id, &sha)?;
        append_log(log, &format!("commit {sha}"));
        if let Some(message) = message {
            db.set_deploy_message(deploy_id, &message)?;
        }
    }
    let release = paths.release_dir(project_id, deploy_id);
    remove_dirs(vec![paths.repo_dir(project_id)]).await;

    // ---- plan + build ----
    db.set_deploy_status(deploy_id, status::BUILDING)?;
    let overrides = command_overrides(state, &project)?;
    let mut own = overrides.set_fields();
    // How long this takes is up to the repository, and the proxy runs on the async threads.
    let (st, of, dir, to) = (state.clone(), project.clone(), release.clone(), log.to_path_buf());
    let (mut stored, tools, own_install) = tokio::task::spawn_blocking(move || {
        let mut cfg = read_config(&dir, &to)?;
        cfg.apply_overrides(&overrides);
        let plan = if uploaded { uploads::plan(&dir, &cfg)? } else { rhinoserve_build::detect(&dir, &cfg)? };
        let stored = background::resolve(&st, &of, &cfg, plan, &to)?;
        // What a worker or a job runs needs its tools as well.
        let mut plan = stored.plan.clone();
        plan.build.extend(stored.background.commands().map(String::from));
        let mut tools = rhinoserve_build::wanted_tools(&dir, &plan)?;
        // A Go program that was built elsewhere needs nothing to run.
        tools.retain(|t| !uploaded || t.tool != "go" || rhinoserve_build::runs(&plan, &["go"]));
        anyhow::Ok((stored, tools, cfg.build.install.is_some()))
    })
    .await??;
    own.retain(|field| !uploaded || stored.plan.stack == "python" || !["install", "build"].contains(field));
    if !own.is_empty() {
        append_log(log, &format!("using the project's own {} command(s) from its settings", own.join(", ")));
    }
    db.set_deploy_plan(deploy_id, &serde_json::to_string(&stored)?)?;
    let plan = &stored.plan;
    append_log(log, &format!("detected {} ({})", plan.stack, describe(plan)));
    if !plan.path.is_empty() && (own_install || plan.stack != "python") {
        append_log(log, "`python3` and `pip` in this project's commands are those of the release's own environment, .venv, which does not see Python packages from apt. To use those, write /usr/bin/python3 instead");
    }
    if let (Some(setting), Some(file)) = (settings_of(state, &project)?.memory_limit_mb, plan.memory_mb)
        && setting != file {
            append_log(log, &format!("the memory limit is {setting} MB, from the project's settings; rhinoserve.toml says {file} MB"));
        }
    kept::place(state, &project, &release, &stored.background.keep, sandbox.as_ref(), log).await?;
    // From here on the release belongs to the project's user, who may change it at any moment:
    // nothing that runs as root may read or change anything in it again.
    if let Some(sb) = &sandbox {
        // Off the async threads: it can be a lot of files. If this deploy is cancelled meanwhile, the
        // release is only deleted under it.
        let (release, uid, gid) = (release.clone(), sb.uid, sb.gid);
        tokio::task::spawn_blocking(move || hand_over(&release, uid, gid)).await??;
    }

    crate::tools::provide(state, project_id, deploy_id, &mut stored, &tools, &env, log).await?;
    let plan = &stored.plan;
    let mut build_env = crate::tools::environment(state, plan, &release, env.clone())?;
    build_env.push(("CI".into(), "1".into()));
    let memory_mb = state.runner.build_memory_mb();
    let node_heap_mb = node_heap_mb(&env, memory_mb);
    if let Some(mb) = node_heap_mb {
        build_env.push(("NODE_OPTIONS".into(), format!("--max-old-space-size={mb}")));
    }
    check_disk(state)?; // the clone may have taken what was left
    let deadline = Instant::now() + build_timeout();
    let mut build_peak = 0;
    for (i, step) in plan.install.iter().chain(plan.build.iter()).enumerate() {
        append_log(log, &format!("$ {step}"));
        let end = state.runner.run_build_step(BuildStep {
            deploy: deploy_id,
            project: project_id,
            cwd: release.clone(),
            script: step.clone(),
            first: i == 0,
            env: build_env.clone(),
            log: log.to_path_buf(),
            timeout: deadline.saturating_duration_since(Instant::now()),
        });
        let end = crate::fit::watch_build(state, deploy_id, &mut build_peak, crate::logs::capped(log, end)).await.map_err(|e| anyhow!("`{step}`: {e:#}"))?;
        if end == StepEnd::OutOfMemory || node_heap_full(end, node_heap_mb) {
            crate::fit::record_build(state, project_id, build_peak, true);
        }
        if let Some(problem) = build_problem(step, end, memory_mb, node_heap_mb) {
            if let Some(hint) = crate::tools::hint(state, &tools, step) {
                append_log(log, hint);
            }
            bail!(problem);
        }
    }
    drop(turn);
    // Also if there is nothing to build any more: that is one way out of a build that had too little memory.
    if !uploaded || plan.install.is_some() || !plan.build.is_empty() {
        crate::fit::record_build(state, project_id, build_peak, false);
    }
    kept::check(state, project_id, &release, &stored.background.keep)?;

    // ---- start next to the old release, gate on health, then swap ----
    db.set_deploy_status(deploy_id, status::STARTING)?;
    let port = async {
        background::run_before(state, &project, deploy_id, &stored, env.clone(), log).await?;
        start_and_gate(state, &project, deploy_id, plan, env, Some(log)).await
    }
    .await
    .map_err(|e| anyhow!("{e:#}; {}", what_is_live(state, project_id)))?;
    if !commit(state, deploy_id) {
        // Cancelled a moment ago: that cancel is aborting this task and cleans up after it. Wait
        // for it rather than going on to fail the deploy over the cancelled status.
        std::future::pending::<()>().await;
    }
    go_live(state, project_id, deploy_id, port, plan, log).await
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
pub(crate) fn settings_of(state: &AppState, project: &Project) -> Result<Project> {
    Ok(match project.parent_id {
        Some(parent) => state.db.get_project(parent)?.unwrap_or_else(|| project.clone()),
        None => project.clone(),
    })
}

/// The most memory an app may use: the project's setting, or else what its `rhinoserve.toml` said.
/// Read at every start, so a changed setting takes effect the next time the app starts.
pub(crate) fn memory_limit(state: &AppState, project: &Project, plan: &Plan) -> Result<Option<u32>> {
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
    let deploy = state.db.get_deploy(deploy_id)?.context("deploy not found")?;
    let kept = kept::ready(state, project.id, &background::of_release(&deploy)?.keep).await?;
    let env = crate::tools::environment(state, plan, &state.paths.release_dir(project.id, deploy_id), env)?;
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
            kept,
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
        state.runner.fit_memory(project.id).await;
        bail!("the app failed its health check: {}", if out_of_memory { app_out_of_memory(memory_mb) } else { format!("{e:#}") });
    }
    Ok(port)
}

fn app_out_of_memory(memory_mb: Option<u32>) -> String {
    match memory_mb {
        Some(mb) => format!(
            "the app ran out of memory. Either it reached its limit of {mb} MB, which it shares with its workers and jobs, or the server itself had none left. If the server has memory to spare, \
             raise the limit in the project's settings, then deploy again. If not, stop something else that runs on it"
        ),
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
    background::sync_workers(state, project_id, deploy_id).await;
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
    state.runner.fit_memory(project_id).await;
    Ok(())
}

/// Bring a previously live release back: same health gate, route swap and drain as a deploy,
/// but with no rebuild. Works on the target deploy's own row and log.
pub async fn rollback(state: &AppState, project_id: i64, deploy_id: i64) -> Result<()> {
    let lock = state.project_lock(project_id);
    let guard = lock.lock().await;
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
        // It went wrong before the database made it the live one, so nothing of it may go on running.
        state.runner.stop(deploy_id, STOP_GRACE).await;
        state.runner.fit_memory(project_id).await;
    }
    prune(state, project_id, &guard).await;
    result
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
    if !release.join("rhinoserve.toml").is_file() {
        if release.join("serveit.toml").is_file() {
            append_log(log, "WARNING: this repo has a serveit.toml, which is no longer read, so its settings are NOT applied. Rename it to rhinoserve.toml and deploy again");
        }
        return Ok(ProjectConfig::default());
    }
    let text = rhinoserve_core::util::read_regular(release, "rhinoserve.toml")?;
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

/// Delete what a project no longer needs: release directories beyond what rollback needs, and old
/// logs. The live release is always kept (after a rollback it may not be the newest id), plus those
/// that were live last; logs are kept for those, the newest [`KEEP_LOGS`] deploys and any still going.
///
/// Needs the project's lock: a rollback could be starting one of the releases this deletes.
async fn prune(state: &AppState, project_id: i64, _lock: &tokio::sync::MutexGuard<'_, ()>) {
    let (state, for_tools) = (state.clone(), state.clone());
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = prune_now(&state, project_id) {
            tracing::warn!("clearing out old files of project {project_id}: {e:#}");
        }
    })
    .await;
    crate::tools::prune(&for_tools).await;
}

fn prune_now(state: &AppState, project_id: i64) -> Result<()> {
    let Some(project) = state.db.find_project(project_id)? else {
        return Ok(());
    };
    let mut runnable = state.db.runnable_deploys(project_id)?;
    // The ones that were live last, as a rollback picks them: the newest may be the bad ones.
    runnable.sort_by_key(|d| std::cmp::Reverse((d.finished_at, d.id)));
    // A job goes on in the release it was started in.
    let busy: HashSet<i64> = state.db.running_job_runs()?.iter().filter(|r| r.project_id == project_id).map(|r| r.deploy_id).collect();
    let mut others = runnable.iter().map(|d| d.id).filter(|id| Some(*id) != project.current_deploy_id && !busy.contains(id));
    let mut keep: HashSet<i64> = others.by_ref().take(KEEP_RELEASES - 1).chain(project.current_deploy_id).collect();
    for old in others {
        if let Err(e) = remove_dir(&state.paths.release_dir(project_id, old)) {
            tracing::warn!("{e:#}");
        }
    }
    keep.extend(state.db.list_deploys(project_id, KEEP_LOGS)?.iter().map(|d| d.id));
    keep.extend(state.db.unfinished_deploys()?.iter().map(|d| d.id));
    for entry in std::fs::read_dir(state.paths.logs_dir(project_id)).into_iter().flatten().flatten() {
        if log_owner(&entry.file_name().to_string_lossy()).is_some_and(|id| !keep.contains(&id)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// The deploy a log file belongs to: `build-7.log`, `app-7.log`, `worker-7-queue.log`, or a rotated
/// `app-7.log.1`. The logs of jobs go with their runs.
fn log_owner(name: &str) -> Option<i64> {
    let (kind, rest) = name.split_once('-')?;
    match kind {
        "build" | "app" => rest.split_once(".log")?.0.parse().ok(),
        "worker" => rest.split_once('-')?.0.parse().ok(),
        _ => None,
    }
}

/// Take the project's live release down without deleting anything. The release stays the
/// project's current one, marked stopped, so it stays down across rhinoserve restarts until the
/// next deploy or rollback.
pub async fn stop_project(state: &AppState, project_id: i64) -> Result<()> {
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    let project = state.db.find_project(project_id)?.context("project not found")?;
    let current = project.current_deploy_id.context("this project has no release running")?;
    let deploy = state.db.get_deploy(current)?.context("live deploy row is missing")?;
    if deploy.status != status::LIVE {
        bail!("only a running project can be stopped (this one is {})", deploy.status);
    }
    // The database first. If this is cut short, by a restart or a crash, the next start reads there that
    // the project is stopped, and ends what still runs.
    state.db.mark_stopped(current, None)?;
    // Stop routing to it, let accepted requests finish, then stop it. The route itself stays so
    // the project's counters and domains do; the proxy answers 503 until it is deployed again.
    if let Some(old) = state.proxy.set_upstream(project_id, None, None) {
        old.wait_drained(DRAIN_TIMEOUT).await;
    }
    state.runner.stop(current, STOP_GRACE).await;
    let rest = background::stop(state, project_id).await;
    // Uptime checks skip a project with no upstream, so nothing would ever close an outage
    // that was open when it was stopped.
    state.db.resolve_alert("down", &format!("p:{project_id}"))?;
    rest.context("the app was stopped, but one of its workers or jobs may still be running")
}

/// Run the current release again, without building it: to start a stopped project, or to restart one
/// that runs, for example after its variables changed. A release keeps its number and so its process
/// can only run once: a restart stops the app first and is unavailable until it is healthy again. If it
/// does not get healthy, the project is recorded as stopped. Returns false if there was nothing to do.
pub async fn start(state: &AppState, project_id: i64, restart: bool) -> Result<bool> {
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    let project = state.db.get_project(project_id)?.context("project not found")?;
    let current = project.current_deploy_id.context("nothing has been deployed yet. Deploy the project first")?;
    let deploy = state.db.get_deploy(current)?.context("live deploy row is missing")?;
    let running = deploy.status == status::LIVE;
    if running && !restart {
        return Ok(false);
    }
    if !running && deploy.status != status::STOPPED {
        bail!("the current release cannot be started (it is {})", deploy.status);
    }
    // Everything that can be found wrong without stopping the app is looked at first.
    let plan: Plan = serde_json::from_str(deploy.plan.as_deref().context("this release has no recorded plan")?)?;
    if !state.paths.release_dir(project_id, current).is_dir() {
        bail!("this release's files are missing. Deploy again");
    }
    let log = state.paths.build_log(project_id, current);
    let env = runtime_env(state, &project, true, Some(&log)).await?;
    append_log(&log, if running { "restart" } else { "start" });
    if running {
        if let Some(old) = state.proxy.set_upstream(project_id, None, None) {
            old.wait_drained(DRAIN_TIMEOUT).await;
        }
        state.runner.stop(current, STOP_GRACE).await;
    }
    let result = async {
        // Workers keep their environment until they are started again.
        background::stop_workers(state, project_id).await?;
        let port = start_and_gate(state, &project, current, &plan, env, Some(&log)).await?;
        go_live(state, project_id, current, port, &plan, &log).await
    }
    .await;
    if let Err(e) = &result {
        append_log(&log, &format!("it did not start: {e:#}"));
        state.runner.stop(current, STOP_GRACE).await;
        state.runner.fit_memory(project_id).await;
        if running {
            record(current, || state.db.mark_stopped(current, Some(&format!("{e:#}")))).await?;
        }
    }
    result.map(|()| true)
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
            // No reason to stop here: whatever the build still runs is ended with the project's user.
            if let Err(e) = abandon(state, project_id, deploy.id, task).await {
                tracing::error!("deleting project {project_id}: {e:#}");
            }
        }
    }
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    let project = state.db.find_project(project_id)?;
    let current = project.as_ref().and_then(|p| p.current_deploy_id);
    if let Some(current) = current {
        // If this is cut short, the next start must not bring back a project with half of its files.
        state.db.mark_stopped(current, None)?;
    }
    // Stop routing to it before stopping it, so no request lands on a dying process.
    state.proxy.remove_project(project_id);
    if let Some(current) = current {
        state.runner.stop(current, STOP_GRACE).await;
    }
    if let Err(e) = background::stop(state, project_id).await {
        tracing::warn!("deleting project {project_id}: {e:#}"); // the next line ends them another way
    }
    // The row goes last. If this is cut short the project is still listed, and can be deleted again.
    let removed = remove_from_machine(state, project_id).await;
    state.db.delete_project(project_id)?;
    crate::ports::sync(state).await;
    let _ = state.db.delete_metrics(&format!("p:{project_id}"));
    crate::fit::forget_builds(state, project_id);
    state.source_problems.lock().unwrap_or_else(|e| e.into_inner()).remove(&project_id);
    crate::tools::prune(state).await;
    // The project is gone either way; someone has to know that not everything of it is.
    if let Err(e) = removed {
        tracing::error!("project {project_id} was deleted, but not completely: {e:#}");
        let name = project.map_or_else(|| format!("#{project_id}"), |p| p.name);
        state.audit("system", "", "project.delete", &name, &format!("deleted, but not completely: {e:#}"));
    }
    sync_hosts(state)
}

/// Rebuild the proxy's host table from the database (plus the dashboard's own hostname).
pub fn sync_hosts(state: &AppState) -> Result<()> {
    let mut hosts: HashMap<String, i64> = state.db.all_domains()?.into_iter().collect();
    for host in crate::https::dashboard_hosts(state) {
        hosts.insert(host, DASHBOARD);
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
    if let Err(e) = state.runner.stop_all_builds().await {
        tracing::error!("stopping builds from before the restart: {e:#}");
    }
    let unfinished = state.db.unfinished_deploys().inspect_err(|e| tracing::error!("listing unfinished deploys: {e:#}"));
    let all_known = unfinished.is_ok();
    let unfinished = unfinished.unwrap_or_default();
    let (queued, interrupted): (Vec<_>, Vec<_>) = unfinished.into_iter().partition(|d| d.status == status::QUEUED);
    for d in &interrupted {
        tracing::warn!("deploy {} was {} when rhinoserve stopped; marking it as failed", d.id, d.status);
        // Its files go below, in the background: visitors of every app are waiting for this to end.
        end_failed(state, d.project_id, d.id, &format!("Rhino Serve was restarted while this deploy was {}. Deploy again to retry", d.status)).await;
    }
    let projects = match state.db.list_projects() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("listing projects: {e:#}");
            return;
        }
    };
    // Listed before anything is deployed again, so it cannot include a release being made.
    let mut stale = stale_releases(state, &projects);
    // Otherwise an upload that still waits would count as left over.
    if all_known {
        stale.extend(sources::left_over(state, &queued));
    }
    let (cleaning, ids) = (state.clone(), projects.iter().map(|p| p.id).collect::<Vec<_>>());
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
    background::stop_orphans(state, &relaunch_these).await;
    for (project, deploy_id) in relaunch_these {
        // Taken before the queue starts again, so a deploy that was waiting goes live after this.
        let guard = state.project_lock(project.id).lock_owned().await;
        let state = state.clone();
        tokio::spawn(async move {
            let _guard = guard;
            match relaunch(&state, &project, deploy_id).await {
                Ok(port) => {
                    tracing::info!("relaunched {} (deploy {deploy_id}) on port {port}", project.name);
                    background::sync_workers(&state, project.id, deploy_id).await;
                    // A deploy that was cut short may have left room for two.
                    state.runner.fit_memory(project.id).await;
                }
                Err(e) => {
                    tracing::error!("relaunching {}: {e:#}", project.name);
                    state.runner.stop(deploy_id, STOP_GRACE).await; // it may have got as far as running
                    state.runner.fit_memory(project.id).await;
                    if let Err(e) = background::stop(&state, project.id).await {
                        tracing::error!("stopping the workers and jobs of {}: {e:#}", project.name);
                    }
                    if let Err(e) = record(deploy_id, || state.db.mark_stopped(deploy_id, Some(&format!("{e:#}")))).await {
                        tracing::error!("{} could not be recorded as stopped: {e:#}", project.name);
                    }
                }
            }
        });
    }
    // Only now that every app to bring back has its project's lock: clearing out takes the same one, and
    // a big release directory would keep visitors waiting.
    tokio::spawn(async move {
        remove_dirs(stale).await;
        for id in ids {
            prune(&cleaning, id, &cleaning.project_lock(id).lock().await).await;
        }
    });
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
pub(crate) mod tests {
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

    #[test]
    fn a_repo_that_still_has_serveit_toml_is_told_to_rename_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        std::fs::write(dir.path().join("serveit.toml"), "[app]\nstart = \"./old\"\n").unwrap();
        assert!(read_config(dir.path(), &log).unwrap().app.start.is_none());
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("Rename it to rhinoserve.toml"), "{text}");

        std::fs::remove_file(&log).unwrap();
        std::fs::write(dir.path().join("rhinoserve.toml"), "[app]\nstart = \"./new\"\n").unwrap();
        assert_eq!(read_config(dir.path(), &log).unwrap().app.start.as_deref(), Some("./new"));
        assert!(!log.exists(), "nothing to say once it is there");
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

    /// Make the database refuse a kind of change to a table, such as `("OF port", "deploys", "")`, as if it
    /// were away at that moment. Until [`accept`].
    pub(crate) fn refuse(state: &AppState, of: &str, table: &str, when: &str) {
        let run = |sql: String| state.db.with(|c| Ok(c.execute(&sql, ())?)).unwrap();
        let what = if state.db.is_postgres() {
            run("CREATE OR REPLACE FUNCTION away() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''the database is away''; END'".into());
            "EXECUTE FUNCTION away()"
        } else {
            "BEGIN SELECT RAISE(ABORT, 'the database is away'); END"
        };
        run(format!("CREATE TRIGGER away BEFORE UPDATE {of} ON {table} FOR EACH ROW {when} {what}"));
    }

    pub(crate) fn accept(state: &AppState, table: &str) {
        let on = if state.db.is_postgres() { format!(" ON {table}") } else { String::new() };
        state.db.with(|c| Ok(c.execute(&format!("DROP TRIGGER away{on}"), ())?)).unwrap();
    }

    #[tokio::test]
    async fn what_was_asked_for_is_done_to_its_end_when_the_browser_goes_away() {
        let state = crate::auth_tests::with_admin();
        let owner = crate::auth_tests::Client::new(&state, "203.0.113.5").signed_in().await;
        let ((stopped, d), (deleted, _)) = (live_project(&state, "stopped"), live_project(&state, "deleted"));
        let files = repo(&[("index.html", "hi")]);
        let back = project(&state, "back", &files);
        let first = trigger(&state, back, "test").await.unwrap();
        finished(&state, first).await;
        let second = trigger(&state, back, "test").await.unwrap();
        finished(&state, second).await;
        for (project, path) in [(stopped, "stop".to_string()), (deleted, "delete".into()), (back, format!("rollback/{first}"))] {
            let lock = state.project_lock(project);
            let guard = lock.lock().await;
            // The request is at work, and the connection is closed.
            let path = format!("/projects/{project}/{path}");
            assert!(tokio::time::timeout(Duration::from_millis(200), owner.post(&path, "")).await.is_err(), "{path} waits for the project");
            drop(guard);
        }
        until("it is stopped", || deploy_row(&state, d).stopped_on_purpose() && state.proxy.upstream_of(stopped).is_none()).await;
        until("it is deleted", || state.db.get_project(deleted).unwrap().is_none()).await;
        until("the old version is back", || state.proxy.upstream_of(back).is_some_and(|u| u.instance == first)).await;
        let _done = state.project_lock(back).lock_owned().await;
        assert!(!state.runner.is_running(second).await && state.runner.is_running(first).await, "only one version runs");
        state.runner.stop_all().await;
    }

    #[tokio::test]
    async fn nothing_is_stopped_or_deleted_that_the_database_would_still_call_live() {
        let state = test_state();
        let (project, deploy) = live_project(&state, "api");
        std::fs::create_dir_all(state.paths.release_dir(project, deploy)).unwrap();
        refuse(&state, "", "deploys", "");
        assert!(format!("{:#}", stop_project(&state, project).await.unwrap_err()).contains("the database is away"));
        assert!(delete_project(&state, project).await.is_err());
        assert!(state.proxy.upstream_of(project).is_some() && state.paths.release_dir(project, deploy).exists());
        accept(&state, "deploys");
        stop_project(&state, project).await.unwrap();
    }

    #[tokio::test]
    async fn a_release_that_could_not_be_made_live_does_not_go_on_running() {
        use rhinoserve_run::Runner;
        let runner = std::sync::Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        let state = crate::state::test_state_with_runner(runner.clone());
        let files = repo(&[("index.html", "hi")]);
        let p = project(&state, "api", &files);
        let mut ids = Vec::new();
        for _ in 0..2 {
            ids.push(trigger(&state, p, "test").await.unwrap());
            assert_eq!(finished(&state, ids[ids.len() - 1]).await.status, status::LIVE);
        }
        runner.fitted.lock().unwrap().clear();
        refuse(&state, "OF current_deploy_id", "projects", "");
        assert!(rollback(&state, p, ids[0]).await.is_err());
        assert_eq!(runner.limits.lock().unwrap().len(), 3, "it was started");
        assert!(!runner.is_running(ids[0]).await && runner.is_running(ids[1]).await);
        assert_eq!(*runner.fitted.lock().unwrap(), [p], "the limit is for one version again");
        accept(&state, "projects");

        // The same when the live version is started again after a restart.
        runner.stop(ids[1], Duration::ZERO).await;
        refuse(&state, "", "deploys", "WHEN (NEW.port IS NOT NULL)");
        reconcile(&state).await;
        until("the failed start is recorded", || deploy_row(&state, ids[1]).status == status::STOPPED).await;
        assert_eq!(runner.limits.lock().unwrap().len(), 4, "it was started");
        assert!(!runner.is_running(ids[1]).await);
        runner.stop_all().await;
    }

    #[tokio::test]
    async fn a_cancel_is_recorded_even_if_the_database_is_away_for_a_moment() {
        let state = test_state();
        let slow = site("sleep 60");
        let p = project(&state, "slow", &slow);
        let d = trigger(&state, p, "test").await.unwrap();
        until("it builds", || deploy_row(&state, d).status == status::BUILDING).await;
        refuse(&state, "", "deploys", "WHEN (NEW.status = 'cancelled')");
        let back = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            accept(&state, "deploys");
        };
        let (cancelled, ()) = tokio::join!(cancel_deploy(&state, p, d), back);
        cancelled.unwrap();
        assert_eq!(deploy_row(&state, d).status, status::CANCELLED);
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
    pub(crate) fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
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

    pub(crate) fn project(state: &AppState, name: &str, repo: &tempfile::TempDir) -> i64 {
        state.db.create_project(name, &repo.path().to_string_lossy(), "main").unwrap()
    }

    pub(crate) fn deploy_row(state: &AppState, deploy: i64) -> rhinoserve_core::models::Deploy {
        state.db.get_deploy(deploy).unwrap().unwrap()
    }

    pub(crate) fn log_of(state: &AppState, project: i64, deploy: i64) -> String {
        std::fs::read_to_string(state.paths.build_log(project, deploy)).unwrap_or_default()
    }

    pub(crate) async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("gave up waiting until {what}");
    }

    pub(crate) async fn finished(state: &AppState, deploy: i64) -> rhinoserve_core::models::Deploy {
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
        // One that comes in while the last connections are being closed waits for the next start too.
        let late = trigger(&state, b, "test").await.unwrap();
        until("it is put aside", || state.deploy_tasks.lock().unwrap().is_empty()).await;
        assert_eq!(deploy_row(&state, late).status, status::QUEUED);
        assert!(!ok.exists());
        let state = crate::state::test_state_after_restart(&state);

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
        until("its files are deleted", || !state.paths.release_dir(a, building).exists()).await;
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
        assert!(!state.paths.project_dir(p).exists(), "and nothing writes there again: {:?}", state.db.recent_audit(1, None));
        assert_eq!(state.build_turn.available_permits(), 1, "the next project can build");
    }

    #[tokio::test]
    async fn a_build_gets_the_version_the_repo_asks_for() {
        let fake = crate::tools::tests::FakeMise::new();
        let state = crate::state::test_state_with_runner(fake.clone());
        let files = repo(&[("rhinoserve.toml", "[build]\ncommands = [\"node > version\"]\n"), ("index.html", "x"), (".nvmrc", "1.1.0")]);
        let p = project(&state, "web", &files);
        let d = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, d).await.status, status::LIVE, "{}", log_of(&state, p, d));
        assert_eq!(std::fs::read_to_string(state.paths.release_dir(p, d).join("version")).unwrap(), "fake 1.1.0\n");
        let bin = fake.base().join("node-1.1.0/tool/bin");
        assert!(deploy_row(&state, d).plan.unwrap().contains(&*bin.to_string_lossy()), "kept with the release, for its next start");

        // So does what runs besides the app, also if nothing else of the release needs it.
        let config = "[deploy]\nbefore = \"node > before\"\n[workers]\nqueue = \"node > worker; exec sleep 600\"\n[cron.hourly]\nschedule = \"0 * * * *\"\nrun = \"node > job\"\n";
        let files = repo(&[("rhinoserve.toml", config), ("index.html", "x"), (".nvmrc", "1.1.0")]);
        let p = project(&state, "besides", &files);
        let d = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, d).await.status, status::LIVE, "{}", log_of(&state, p, d));
        let what = background::of_release(&deploy_row(&state, d)).unwrap();
        assert!(what.workers.len() == 1 && what.jobs.len() == 1, "installing tools did not make it forget them");
        crate::jobs::run_now(&state, p, "hourly").await.unwrap();
        for file in ["before", "worker", "job"] {
            let path = state.paths.release_dir(p, d).join(file);
            for _ in 0..100 {
                if std::fs::read_to_string(&path).is_ok_and(|s| !s.is_empty()) { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "fake 1.1.0\n", "{file}");
        }
        background::stop(&state, p).await.unwrap();
    }

    #[tokio::test]
    async fn packages_that_do_not_install_lead_to_a_hint_when_nothing_asks_for_a_python_version() {
        let state = crate::state::test_state_with_runner(crate::tools::tests::FakeMise::new());
        let config = ("rhinoserve.toml", "[build]\ninstall = \"echo install; exit 3\"\n[app]\nstart = \"gunicorn app:app\"\n");
        let files = repo(&[config, ("requirements.txt", "numpy==1.26.4\n")]);
        let p = project(&state, "api", &files);
        let d = trigger(&state, p, "test").await.unwrap();
        assert!(finished(&state, d).await.error.unwrap().contains("exited with code 3"));
        let log = log_of(&state, p, d);
        assert!(log.contains("To use those, write /usr/bin/python3"), "{log}");
        assert!(log.contains("write 3.12 in a file named .python-version"), "{log}");

        let files = repo(&[config, ("requirements.txt", "numpy==1.26.4\n"), (".python-version", "1.1.0")]);
        let p = project(&state, "named", &files);
        let d = trigger(&state, p, "test").await.unwrap();
        finished(&state, d).await;
        let log = log_of(&state, p, d);
        assert!(log.contains("Python 1.1.0 (.python-version asks for 1.1.0)") && !log.contains("write 3.12"), "{log}");
    }

    /// A runner whose apps run out of memory and whose clean-up fails, which records what it was asked.
    #[derive(Default)]
    pub(crate) struct TroubledRunner {
        dev: rhinoserve_run::DevRunner,
        steps: std::sync::Mutex<Vec<BuildStep>>,
        limits: std::sync::Mutex<Vec<Option<u32>>>,
        stopped_builds: std::sync::Mutex<Vec<i64>>,
        builds_go_on: std::sync::Mutex<bool>,
        user_stays: std::sync::Mutex<bool>,
        watched: std::sync::Mutex<PathBuf>,
        /// Whether `watched` existed when an app was started.
        there_at_start: std::sync::Mutex<Option<bool>>,
        /// Workers and jobs started and stopped, in order.
        pub processes: std::sync::Mutex<Vec<String>>,
        pub processes_stay: std::sync::Mutex<bool>,
        pub apps_are_fine: std::sync::Mutex<bool>,
        /// Projects whose memory limit was worked out again.
        pub fitted: std::sync::Mutex<Vec<i64>>,
        pub machine: std::sync::Mutex<Option<rhinoserve_run::MachineMemory>>,
        /// What a project, and a build, needs.
        pub project: std::sync::Mutex<Option<rhinoserve_run::ProjectMemory>>,
        pub build: std::sync::Mutex<Option<u64>>,
    }

    #[async_trait::async_trait]
    impl rhinoserve_run::Runner for TroubledRunner {
        async fn start(&self, spec: StartSpec) -> Result<rhinoserve_run::Started> {
            self.limits.lock().unwrap().push(spec.memory_mb);
            *self.there_at_start.lock().unwrap() = Some(self.watched.lock().unwrap().exists());
            self.dev.start(spec).await
        }
        async fn stop(&self, instance: i64, grace: Duration) {
            self.dev.stop(instance, grace).await;
        }
        async fn is_running(&self, instance: i64) -> bool {
            *self.apps_are_fine.lock().unwrap() && self.dev.is_running(instance).await
        }
        async fn running_instances(&self) -> Vec<i64> {
            tokio::time::sleep(Duration::from_millis(300)).await; // systemd has a lot to do after a restart
            Vec::new()
        }
        async fn stop_all(&self) {
            self.dev.stop_all().await;
        }
        async fn run_build_step(&self, step: BuildStep) -> Result<StepEnd> {
            self.steps.lock().unwrap().push(step.clone());
            self.dev.run_build_step(step).await
        }
        async fn run_before_deploy(&self, step: BuildStep, kept: Vec<PathBuf>, memory_mb: Option<u32>) -> Result<StepEnd> {
            self.limits.lock().unwrap().push(memory_mb);
            self.dev.run_before_deploy(step, kept, memory_mb).await
        }
        async fn start_process(&self, spec: rhinoserve_run::ProcessSpec) -> Result<()> {
            self.processes.lock().unwrap().push(format!("start {}", spec.name));
            self.dev.start_process(spec).await
        }
        async fn processes(&self, prefix: &str) -> Result<Vec<rhinoserve_run::ProcessStatus>> {
            self.dev.processes(prefix).await
        }
        async fn stop_processes(&self, names: &[String]) -> Result<()> {
            if *self.processes_stay.lock().unwrap() {
                bail!("systemd did not stop {}", names.join(", "));
            }
            self.processes.lock().unwrap().extend(names.iter().map(|n| format!("stop {n}")));
            self.dev.stop_processes(names).await
        }
        async fn fit_memory(&self, project: i64) {
            self.fitted.lock().unwrap().push(project);
        }
        async fn stop_other_processes(&self, keep: &[String]) -> Result<()> {
            self.processes.lock().unwrap().push(format!("keep {}", keep.join(" ")));
            Ok(())
        }
        async fn stop_build(&self, deploy: i64) -> Result<()> {
            self.stopped_builds.lock().unwrap().push(deploy);
            if *self.builds_go_on.lock().unwrap() {
                bail!("systemd did not stop rhinoserve-build-{deploy}.service: Connection timed out");
            }
            Ok(())
        }
        fn build_memory_mb(&self) -> Option<u32> {
            Some(1000)
        }
        fn machine_memory(&self) -> Option<rhinoserve_run::MachineMemory> {
            *self.machine.lock().unwrap()
        }
        fn project_memory(&self, _: i64) -> Option<rhinoserve_run::ProjectMemory> {
            *self.project.lock().unwrap()
        }
        fn build_memory(&self, _: i64) -> Option<u64> {
            *self.build.lock().unwrap()
        }
        async fn stats(&self, _: i64) -> Option<rhinoserve_run::InstanceStats> {
            self.project.lock().unwrap().map(|_| rhinoserve_run::InstanceStats { cpu_percent: None, mem_bytes: 1 })
        }
        async fn ran_out_of_memory(&self, _: i64) -> bool {
            true
        }
        async fn release_project(&self, _: i64) -> Result<()> {
            if *self.user_stays.lock().unwrap() {
                bail!("removing the system user sv-1: userdel: user sv-1 is currently used by process 42")
            }
            Ok(())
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
        assert!(error.contains("ran out of memory. Either it reached its limit of 512 MB, which it shares with its workers and jobs, or the server itself had none left") && error.contains("project's settings"), "{error}");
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

        // Neither a file that cannot be deleted nor a user that cannot be removed stops the rest.
        use std::os::unix::fs::PermissionsExt;
        let (dir, locked) = (state.paths.project_dir(p), state.paths.project_dir(p).join("home/locked"));
        let mode = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file"), "x").unwrap();
        mode(&locked, 0o500);
        *runner.user_stays.lock().unwrap() = true;
        delete_project(&state, p).await.unwrap();
        assert!(state.db.get_project(p).unwrap().is_none());
        let audit = state.db.recent_audit(5, None).unwrap();
        let note = audit.iter().find(|e| e.actor == "system" && e.target == "slow").unwrap();
        assert!(note.detail.contains("not completely: deleting ") && note.detail.contains("sv-1 is currently used"), "{}", note.detail);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "what is left is closed to everyone");
        mode(&locked, 0o700);
    }

    #[tokio::test]
    async fn a_build_that_goes_on_after_a_cancel_is_not_passed_off_as_stopped() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        let state = crate::state::test_state_with_runner(runner.clone());
        let slow = site("sleep 60");
        let p = project(&state, "slow", &slow);
        let d = trigger(&state, p, "test").await.unwrap();
        until("it builds", || !runner.steps.lock().unwrap().is_empty()).await;
        *runner.builds_go_on.lock().unwrap() = true;
        let error = format!("{:#}", cancel_deploy(&state, p, d).await.unwrap_err());
        assert!(error.contains("could not be stopped and may still be running") && error.contains("timed out"), "{error}");
        assert!(log_of(&state, p, d).contains(&error));
        assert_eq!(deploy_row(&state, d).status, status::CANCELLED, "it will not go live");

        // Deleting the project goes through all the same: that ends whatever its user still runs.
        trigger(&state, p, "test").await.unwrap();
        until("it builds again", || runner.steps.lock().unwrap().len() == 2).await;
        delete_project(&state, p).await.unwrap();
        assert!(state.db.get_project(p).unwrap().is_none() && !state.paths.project_dir(p).exists());
    }

    #[tokio::test]
    async fn a_new_project_starts_without_what_a_deleted_one_left_under_its_number() {
        use std::os::unix::fs::PermissionsExt;
        let state = test_state();
        let quick = site("echo built");
        let p = project(&state, "next", &quick);
        let (home, logs) = (state.paths.project_dir(p).join("home"), state.paths.logs_dir(p));
        let mode = |mode| std::fs::set_permissions(&home, std::fs::Permissions::from_mode(mode)).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(home.join(".npmrc"), "token").unwrap();
        std::fs::write(state.paths.build_log(p, 1), "of somebody else\n").unwrap();

        // While it cannot be removed nothing is deployed on top of it, however often one tries.
        mode(0o500);
        for _ in 0..2 {
            let d = trigger(&state, p, "test").await.unwrap();
            let error = finished(&state, d).await.error.unwrap();
            assert!(error.contains("belonged to a deleted project is in the way"), "{error}");
        }
        mode(0o700);
        let (first, second) = (trigger(&state, p, "test").await.unwrap(), trigger(&state, p, "test").await.unwrap());
        for d in [first, second] {
            assert_ne!(finished(&state, d).await.status, status::FAILED, "{:?}", deploy_row(&state, d).error);
        }
        assert!(!home.exists());
        for d in state.db.list_deploys(p, 9).unwrap() {
            assert!(!log_of(&state, p, d.id).contains("somebody else"));
        }
        assert!(state.paths.release_dir(p, first).exists() && state.paths.release_dir(p, second).exists(), "its own files stay");

        // One that waits for the project's first deploy must not take that one's files for somebody else's.
        let q = project(&state, "busy", &quick);
        let lock = state.project_lock(q);
        let guard = lock.lock().await;
        let d = trigger(&state, q, "test").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let live = state.db.create_deploy(q, "main", "test").unwrap();
        state.db.promote_deploy(q, live).unwrap();
        std::fs::create_dir_all(state.paths.release_dir(q, live)).unwrap();
        drop(guard);
        finished(&state, d).await;
        assert!(state.paths.release_dir(q, live).exists());
    }

    #[tokio::test]
    async fn a_database_that_is_away_for_a_moment_does_not_leave_a_deploy_waiting_for_good() {
        let state = test_state();
        let quick = site("echo built");
        let p = project(&state, "api", &quick);
        let turn = state.build_turn.clone().acquire_owned().await.unwrap();
        let d = trigger(&state, p, "test").await.unwrap();
        until("it waits", || log_of(&state, p, d).contains("only one build runs at a time")).await;

        let rename = |from: &str, to: &str| state.db.with(|c| Ok(c.execute(&format!("ALTER TABLE {from} RENAME TO {to}"), ())?)).unwrap();
        rename("deploys", "away");
        drop(turn);
        tokio::time::sleep(Duration::from_millis(500)).await;
        rename("away", "deploys");
        let row = finished(&state, d).await;
        assert_eq!(row.status, status::FAILED, "{row:?}");
    }

    #[tokio::test]
    async fn a_restart_does_not_wait_for_files_to_be_deleted() {
        let state = test_state();
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let d = state.db.create_deploy(p, "main", "test").unwrap();
        state.db.set_deploy_status(d, status::BUILDING).unwrap();
        let release = state.paths.release_dir(p, d);
        std::fs::create_dir_all(&release).unwrap();
        for i in 0..5000 {
            std::fs::write(release.join(i.to_string()), "").unwrap();
        }
        reconcile(&state).await;
        assert_eq!(deploy_row(&state, d).status, status::FAILED);
        assert!(release.exists(), "the proxy starts only after this, and apps are down until then");
        until("they are gone", || !release.exists()).await;
    }

    #[tokio::test]
    async fn after_a_restart_apps_come_first_and_clearing_out_waits() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        let state = crate::state::test_state_with_runner(runner.clone());
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let plan = r#"{"stack":"static","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null}"#;
        // One release more than is kept: a power cut came between going live and clearing out.
        let releases: Vec<PathBuf> = (0..=KEEP_RELEASES)
            .map(|_| {
                let d = state.db.create_deploy(p, "main", "test").unwrap();
                state.db.set_deploy_plan(d, plan).unwrap();
                state.db.promote_deploy(p, d).unwrap();
                std::fs::create_dir_all(state.paths.release_dir(p, d)).unwrap();
                state.paths.release_dir(p, d)
            })
            .collect();
        *runner.watched.lock().unwrap() = releases[0].clone();
        reconcile(&state).await;
        until("the app was started", || runner.there_at_start.lock().unwrap().is_some()).await;
        assert_eq!(*runner.there_at_start.lock().unwrap(), Some(true), "clearing out holds the project's lock, so the app would have waited for it");
        until("it is cleared out", || !releases[0].exists()).await;
    }

    #[tokio::test]
    async fn every_deploy_clears_out_what_older_ones_left() {
        let state = test_state();
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken");
        let repo = site(&format!("test ! -e {}", broken.display()));
        let p = project(&state, "api", &repo);
        let count = |dir: PathBuf, prefix: &str| {
            std::fs::read_dir(dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with(prefix)).count()
        };
        // A deploy is over when it lets go of the project.
        let kept = async || {
            drop(state.project_lock(p).lock().await);
            (count(state.paths.project_dir(p).join("releases"), ""), count(state.paths.logs_dir(p), "build-"))
        };
        let (most_releases, most_logs) = (KEEP_RELEASES, KEEP_LOGS as usize);

        let mut live = 0;
        for n in 1..=12 {
            let fails = n == 3 || n > 6; // going live takes a second, failing does not
            if fails { std::fs::write(&broken, "").unwrap() } else { let _ = std::fs::remove_file(&broken); }
            let d = trigger(&state, p, "test").await.unwrap();
            assert_eq!(finished(&state, d).await.status, if fails { status::FAILED } else { status::LIVE }, "deploy {n}");
            live += usize::from(!fails);
            assert_eq!(kept().await, (live.min(most_releases), n.min(most_logs)), "after deploy {n}");
        }

        // One that is cancelled while it waits for the project leaves the next one to go on as usual.
        std::fs::remove_file(&broken).unwrap();
        let waits = |d| log_of(&state, p, d).contains("waiting for this project's previous deploy");
        let lock = state.project_lock(p);
        let guard = lock.lock().await;
        let (cancelled, next) = (trigger(&state, p, "test").await.unwrap(), trigger(&state, p, "test").await.unwrap());
        until("the first waits", || waits(cancelled)).await;
        cancel_deploy(&state, p, cancelled).await.unwrap();
        until("the second waits", || waits(next)).await;
        drop(guard);
        assert_eq!(finished(&state, next).await.status, status::LIVE);
        assert_eq!(deploy_row(&state, cancelled).status, status::CANCELLED);
        assert_eq!(kept().await, (most_releases, most_logs));

        // Nor does one that waits bring anything back when the project is deleted.
        let guard = lock.lock().await;
        let last = trigger(&state, p, "test").await.unwrap();
        until("it waits", || waits(last)).await;
        let (deleted, ()) = tokio::join!(delete_project(&state, p), async { drop(guard) });
        deleted.unwrap();
        assert!(state.db.get_deploy(last).unwrap().is_none() && state.deploy_tasks.lock().unwrap().is_empty());
        assert!(!state.paths.project_dir(p).exists());
    }

    #[tokio::test]
    async fn logs_of_old_deploys_are_deleted() {
        let state = test_state();
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let ids: Vec<i64> = (0..16).map(|_| state.db.create_deploy(p, "main", "test").unwrap()).collect();
        for id in &ids[2..] {
            state.db.fail_deploy(*id, "x").unwrap();
        }
        state.db.promote_deploy(p, ids[1]).unwrap(); // live; the one before it is still queued
        std::fs::create_dir_all(state.paths.logs_dir(p)).unwrap();
        let rotated = |id| state.paths.logs_dir(p).join(format!("app-{id}.log.1"));
        for id in &ids {
            for path in [state.paths.build_log(p, *id), state.paths.app_log(p, *id), rotated(*id)] {
                std::fs::write(path, "x").unwrap();
            }
        }
        let unrelated = state.paths.logs_dir(p).join("notes.txt");
        std::fs::write(&unrelated, "x").unwrap();

        prune(&state, p, &state.project_lock(p).lock().await).await;

        let kept = |id: &i64| [state.paths.build_log(p, *id), state.paths.app_log(p, *id), rotated(*id)].map(|f| f.exists());
        for (i, id) in ids.iter().enumerate() {
            let keep = i < 2 || i >= ids.len() - KEEP_LOGS as usize;
            assert_eq!(kept(id), [keep; 3], "deploy {} of {}", i + 1, ids.len());
        }
        assert!(unrelated.exists());
    }

    #[test]
    fn build_failures_are_explained() {
        let why = |end, limit, heap| build_problem("npm run build", end, limit, heap).unwrap();
        assert_eq!(build_problem("x", StepEnd::Success, Some(1), None), None);
        let oom = why(StepEnd::OutOfMemory, Some(1966), Some(1474));
        assert!(oom.contains("`npm run build` ran out of memory. Either it reached the 1966 MB") && oom.contains("or the server itself had none left") && oom.contains("--build-memory-mb") && oom.contains("somewhere else"), "{oom}");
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
