//! The deploy pipeline: clone -> build -> start next to the old release -> health gate ->
//! promote -> stop the old release. A failure at any step leaves the previous release serving.

use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_core::config::{self, ProjectConfig};
use rhinoserve_core::models::{Plan, Project, status};
use rhinoserve_run::exec::{append_log, chown_tree, run_capture, run_logged, run_shell_as};
use rhinoserve_proxy::{DASHBOARD, Upstream};
use rhinoserve_run::{StartSpec, alloc_port, health};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

const GIT_TIMEOUT: Duration = Duration::from_secs(300);
const BUILD_TIMEOUT: Duration = Duration::from_secs(1800);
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
    // Spawned and registered under one lock: the task takes the same lock to deregister itself,
    // so it cannot finish before it is in the map and leave a stale entry.
    let mut tasks = state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner());
    let handle = tokio::spawn(async move { run(task_state, project_id, deploy_id).await });
    tasks.insert(deploy_id, handle);
}

/// The deploy is about to go live, which must not be interrupted half way. Returns false if it
/// was cancelled just before this.
fn commit(state: &AppState, deploy_id: i64) -> bool {
    state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&deploy_id).is_some()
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
    let handle = state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&deploy_id);
    let Some(handle) = handle else {
        bail!("this deploy is already going live and can no longer be cancelled");
    };
    // Aborting drops the task at its next await: its build processes are killed and it lets go
    // of the project lock. Wait for that before touching anything it might still be writing.
    handle.abort();
    let _ = handle.await;
    state.runner.stop(deploy_id, STOP_GRACE).await;
    state.db.cancel_deploy(deploy_id)?;
    append_log(&state.paths.build_log(project_id, deploy_id), "deploy cancelled");
    Ok(())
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

async fn run(state: AppState, project_id: i64, deploy_id: i64) {
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    let log = state.paths.build_log(project_id, deploy_id);
    match execute(&state, project_id, deploy_id, &log).await {
        Ok(()) => crate::alerts::notify_deploy(&state, project_id, deploy_id, None),
        Err(e) => {
            let msg = format!("{e:#}");
            append_log(&log, &format!("deploy failed: {msg}"));
            if let Err(db_err) = state.db.fail_deploy(deploy_id, &msg) {
                tracing::error!("recording failed deploy {deploy_id}: {db_err:#}");
            }
            crate::alerts::notify_deploy(&state, project_id, deploy_id, Some(&msg));
        }
    }
    state.deploy_tasks.lock().unwrap_or_else(|e| e.into_inner()).remove(&deploy_id);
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

async fn execute(state: &AppState, project_id: i64, deploy_id: i64, log: &Path) -> Result<()> {
    let db = &state.db;
    let paths = &state.paths;
    let project = db
        .get_project(project_id)?
        .context("project was deleted before the deploy started")?;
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
    std::fs::create_dir_all(&release)?;
    let mut archive = Command::new("sh");
    archive
        .args(["-c", r#"git --git-dir "$1" archive "$2" | tar -x -C "$3""#, "sh"])
        .arg(&repo)
        .arg(&sha)
        .arg(&release);
    run_ok(archive, log, GIT_TIMEOUT, "checkout").await?;
    if let Some(sb) = &sandbox {
        chown_tree(&release, sb.uid, sb.gid)?;
    }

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

    let mut build_env = env.clone();
    build_env.push(("CI".into(), "1".into()));
    for step in plan.install.iter().chain(plan.build.iter()) {
        append_log(log, &format!("$ {step}"));
        let status = run_shell_as(step, &release, &build_env, log, BUILD_TIMEOUT, sandbox.as_ref())
            .await
            .map_err(|e| anyhow!("`{step}`: {e}"))?;
        if !status.success() {
            bail!("`{step}` exited with {status}");
        }
    }

    // ---- start next to the old release, gate on health, then swap ----
    db.set_deploy_status(deploy_id, status::STARTING)?;
    let (port, _) = start_and_gate(state, &project, deploy_id, &plan, env, log).await?;
    if !commit(state, deploy_id) {
        // Cancelled a moment ago: that cancel is aborting this task and cleans up after it. Wait
        // for it rather than going on to fail the deploy over the cancelled status.
        std::future::pending::<()>().await;
    }
    go_live(state, project_id, deploy_id, port, &plan, log).await
}

/// Start a release on a fresh port and wait until it is healthy. On failure the new instance is
/// stopped and an error returned; whatever is live is untouched.
async fn start_and_gate(
    state: &AppState,
    project: &Project,
    deploy_id: i64,
    plan: &Plan,
    env: Vec<(String, String)>,
    log: &Path,
) -> Result<(u16, Option<u32>)> {
    let reservation = alloc_port()?;
    let port = reservation.port();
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
        })
        .await?;
    state.db.set_deploy_process(deploy_id, port, started.pid)?;
    append_log(log, &format!("started on port {port}; waiting for it to become healthy"));
    if let Err(e) = health::wait_healthy(
        &*state.runner,
        deploy_id,
        port,
        plan.health.as_deref(),
        HEALTH_TIMEOUT,
        HEALTH_PASSES,
    )
    .await
    {
        state.runner.stop(deploy_id, Duration::from_secs(5)).await;
        bail!("new release failed its health check: {e}; the previous release is still live");
    }
    Ok((port, started.pid))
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
        let (port, _) = start_and_gate(state, &project, deploy_id, &plan, env, &log).await?;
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

/// The build/start overrides set on the project page. A branch preview runs the same code the
/// same way, so it uses its parent's.
pub fn command_overrides(state: &AppState, project: &Project) -> Result<config::CommandOverrides> {
    let source = match project.parent_id {
        Some(parent) => state.db.get_project(parent)?.unwrap_or_else(|| project.clone()),
        None => project.clone(),
    };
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
        if release.join("serveit.toml").is_file() {
            append_log(log, "WARNING: this repo has a serveit.toml, which is no longer read, so its settings are NOT applied. Rename it to rhinoserve.toml and deploy again");
        }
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
    let lock = state.project_lock(project_id);
    let _guard = lock.lock().await;
    // Stop routing to it before stopping it, so no request lands on a dying process.
    state.proxy.remove_project(project_id);
    if let Some(project) = state.db.get_project(project_id)?
        && let Some(current) = project.current_deploy_id {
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
    state.runner.release_project(project_id).await;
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

/// After a restart, dev-mode apps are gone. Fail deploys that were mid-flight and relaunch
/// each project's live release on a fresh port.
pub async fn reconcile(state: &AppState) {
    if let Err(e) = sync_hosts(state) {
        tracing::error!("loading domains: {e:#}");
    }
    match state.db.fail_interrupted() {
        Ok(0) => {}
        Ok(n) => tracing::warn!("marked {n} interrupted deploy(s) as failed"),
        Err(e) => tracing::error!("failing interrupted deploys: {e:#}"),
    }
    let projects = match state.db.list_projects() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("listing projects: {e:#}");
            return;
        }
    };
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
    let keep: std::collections::HashSet<i64> = relaunch_these.iter().map(|(_, id)| *id).collect();
    for instance in state.runner.running_instances().await {
        if !keep.contains(&instance) {
            tracing::warn!("stopping orphaned instance {instance}");
            state.runner.stop(instance, STOP_GRACE).await;
        }
    }
    for (project, deploy_id) in relaunch_these {
        let state = state.clone();
        tokio::spawn(async move {
            let lock = state.project_lock(project.id);
            let _guard = lock.lock().await;
            match relaunch(&state, &project, deploy_id).await {
                Ok(port) => tracing::info!("relaunched {} (deploy {deploy_id}) on port {port}", project.name),
                Err(e) => {
                    tracing::error!("relaunching {}: {e:#}", project.name);
                    let _ = state.db.mark_stopped(deploy_id, Some(&format!("{e:#}")));
                }
            }
        });
    }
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
    let reservation = alloc_port()?;
    let port = reservation.port();
    let started = state
        .runner
        .start(StartSpec {
            instance: deploy_id,
            project: project.id,
            cwd: release,
            port: reservation,
            env,
            kind: plan.run.clone(),
            log: state.paths.app_log(project.id, deploy_id),
        })
        .await?;
    if let Err(e) = health::wait_healthy(
        &*state.runner,
        deploy_id,
        port,
        plan.health.as_deref(),
        HEALTH_TIMEOUT,
        HEALTH_PASSES,
    )
    .await
    {
        state.runner.stop(deploy_id, Duration::from_secs(5)).await;
        return Err(e);
    }
    state.db.set_deploy_process(deploy_id, port, started.pid)?;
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

    #[tokio::test]
    async fn cancelling_a_build_kills_it_and_leaves_the_project_free_to_deploy_again() {
        let state = test_state();
        let repo = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(repo.path())
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(
            repo.path().join("rhinoserve.toml"),
            "[app]\nstart = \"sleep 60\"\n[build]\ncommands = [\"echo $$ > building.pid; sleep 60\"]\n",
        )
        .unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "x"]);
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
