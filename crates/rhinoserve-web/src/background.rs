//! What runs of a release besides its app: the command before it goes live, and its workers. (The
//! scheduled jobs are in [`crate::jobs`], the kept folders in [`crate::kept`].)
//!
//! A release keeps the list it was deployed with, next to its plan. So a changed setting applies from
//! the next deploy on, and a rollback brings the old workers and jobs back with the old code.

use crate::deploy::{memory_limit, runtime_env, settings_of};
use crate::state::AppState;
use crate::{jobs, kept, logs};
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_core::background::Background;
use rhinoserve_core::config::ProjectConfig;
use rhinoserve_core::models::{Deploy, Plan, Project};
use rhinoserve_run::exec::append_log;
use rhinoserve_run::{BuildStep, ProcessSpec, StepEnd};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// For the command before a deploy. Overridable for tests, and for a large database (up to a day).
fn before_timeout() -> Duration {
    let secs = std::env::var("RHINOSERVE_BEFORE_DEPLOY_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).filter(|s| (1..=86_400).contains(s));
    Duration::from_secs(secs.unwrap_or(10 * 60))
}

/// What is stored with a deploy.
#[derive(Serialize, Deserialize)]
pub struct Stored {
    #[serde(flatten)]
    pub plan: Plan,
    /// What the release runs.
    #[serde(default)]
    pub background: Background,
    /// What its `rhinoserve.toml` said, for the page where it can be changed.
    #[serde(default)]
    pub background_file: Background,
}

/// What a release runs besides its app, as stored with its deploy.
pub fn of_release(deploy: &Deploy) -> Result<Background> {
    Ok(stored(deploy)?.map(|s| s.background).unwrap_or_default())
}

pub fn stored(deploy: &Deploy) -> Result<Option<Stored>> {
    deploy.plan.as_deref().map(serde_json::from_str).transpose().with_context(|| format!("reading the plan of deploy {}", deploy.id))
}

/// Put together what a new release will run: what the project page says, or else `rhinoserve.toml`.
pub fn resolve(state: &AppState, project: &Project, cfg: &ProjectConfig, plan: Plan, log: &Path) -> Result<Stored> {
    let file = cfg.background().map_err(|e| anyhow!(e))?;
    let source = settings_of(state, project)?;
    let (mut all, page) = (file.clone(), source.background.set.clone());
    let mut from_page = Vec::new();
    if !page.keep.is_empty() {
        all.keep = page.keep;
        from_page.push("kept folders");
    }
    if page.before.is_some() {
        all.before = page.before;
        from_page.push("command before a deploy");
    }
    if !page.workers.is_empty() {
        all.workers = page.workers;
        from_page.push("workers");
    }
    if !page.jobs.is_empty() {
        all.jobs = page.jobs;
        from_page.push("scheduled jobs");
    }
    if !from_page.is_empty() {
        append_log(log, &format!("using the project's own {} from its settings", from_page.join(", ")));
    }
    if project.parent_id.is_some() {
        if !source.background.previews && !(all.workers.is_empty() && all.jobs.is_empty()) {
            (all.workers, all.jobs) = Default::default();
            append_log(log, "this is a preview, so workers and scheduled jobs are off; that can be changed on the project's page");
        }
        if source.preview_inherit_env && all.before.take().is_some() {
            append_log(log, "the command before a deploy is skipped: this preview has production's variables, so it could change production's database");
        }
    }
    Ok(Stored { plan, background: all, background_file: file })
}

/// How a command ended that should have succeeded, as the rest of a sentence. `None` if it did.
pub fn problem(end: StepEnd) -> Option<String> {
    Some(match end {
        StepEnd::Success => return None,
        StepEnd::Exited(code) => format!("exited with code {code}"),
        StepEnd::Killed(signal) => format!("was ended by signal {signal}"),
        StepEnd::TimedOut => "took longer than its time limit and was stopped".into(),
        StepEnd::OutOfMemory => "ran out of memory. Either the project reached its memory limit, which the app, its workers and its jobs share, \
                                 or the server itself had none left"
            .into(),
    })
}

/// Run the command a release has for the time before it goes live. Once: if anything goes wrong the
/// deploy fails, and whatever is live stays.
pub async fn run_before(state: &AppState, project: &Project, deploy_id: i64, stored: &Stored, env: Vec<(String, String)>, log: &Path) -> Result<()> {
    let Some(command) = &stored.background.before else {
        return Ok(());
    };
    append_log(log, &format!("running the command before the deploy: $ {command}"));
    let kept = kept::ready(state, project.id, &stored.background.keep).await?;
    let step = BuildStep {
        deploy: deploy_id,
        project: project.id,
        cwd: state.paths.release_dir(project.id, deploy_id),
        script: command.clone(),
        first: false,
        env,
        log: log.to_path_buf(),
        timeout: before_timeout(),
    };
    let run = state.runner.run_before_deploy(step, kept, memory_limit(state, project, &stored.plan)?);
    let end = logs::capped(log, run).await.map_err(|e| anyhow!("the command before the deploy, `{command}`: {e:#}"))?;
    match problem(end) {
        Some(problem) => bail!("the command before the deploy, `{command}`, {problem}"),
        None => Ok(()),
    }
}

pub fn worker_prefix(project: i64) -> String {
    format!("worker-{project}-")
}

pub fn worker_name(project: i64, deploy: i64, worker: &str) -> String {
    format!("{}{deploy}-{worker}", worker_prefix(project))
}

pub fn worker_log(state: &AppState, project: i64, deploy: i64, worker: &str) -> PathBuf {
    state.paths.logs_dir(project).join(format!("worker-{deploy}-{worker}.log"))
}

/// Make the workers of this release, which is live, the only ones the project has. Those of another
/// release are gone before the first new one starts: old code and new code must not take the same
/// piece of work, and nobody can say what old code makes of new data.
///
/// The app is live already and stays so if this fails. The deploy's log says what went wrong.
pub async fn sync_workers(state: &AppState, project: i64, deploy_id: i64) {
    let log = state.paths.build_log(project, deploy_id);
    if let Err(e) = try_sync_workers(state, project, deploy_id, &log).await {
        tracing::error!("project {project}: {e:#}");
        append_log(&log, &format!("the app is live, but {e:#}"));
    }
}

async fn try_sync_workers(state: &AppState, project: i64, deploy_id: i64, log: &Path) -> Result<()> {
    let deploy = state.db.get_deploy(deploy_id)?.context("its deploy is missing")?;
    let stored = stored(&deploy)?.context("its deploy has no plan")?;
    let wanted: Vec<(String, &String, &String)> =
        stored.background.workers.iter().map(|(worker, command)| (worker_name(project, deploy_id, worker), worker, command)).collect();
    let there: Vec<String> = state.runner.processes(&worker_prefix(project)).await.context("its workers are unknown")?.into_iter().map(|p| p.name).collect();
    let old: Vec<String> = there.iter().filter(|name| !wanted.iter().any(|(w, ..)| w == *name)).cloned().collect();
    if !old.is_empty() {
        state.runner.stop_processes(&old).await.context("workers of another release did not stop, so the new ones were not started")?;
        append_log(log, &format!("stopped {} worker(s) of the previous release", old.len()));
    }
    let missing: Vec<_> = wanted.iter().filter(|(name, ..)| !there.contains(name)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let project = state.db.get_project(project)?.context("its project is missing")?;
    let env = runtime_env(state, &project, true, Some(log)).await.context("its workers were not started")?;
    let kept = kept::ready(state, project.id, &stored.background.keep).await.context("its workers were not started")?;
    let memory_mb = memory_limit(state, &project, &stored.plan)?;
    let mut problems = Vec::new();
    for (name, worker, command) in missing {
        let spec = ProcessSpec {
            name: name.clone(),
            project: project.id,
            cwd: state.paths.release_dir(project.id, deploy_id),
            script: command.to_string(),
            env: env.clone(),
            kept: kept.clone(),
            log: worker_log(state, project.id, deploy_id, worker),
            memory_mb,
            timeout: None,
        };
        match state.runner.start_process(spec).await {
            Ok(()) => append_log(log, &format!("started worker `{worker}`")),
            Err(e) => problems.push(format!("worker `{worker}` did not start: {e:#}")),
        }
    }
    if !problems.is_empty() {
        bail!(problems.join("; "));
    }
    Ok(())
}

/// Stop a project's workers and jobs. Its route must be gone: no job starts after this, then.
pub async fn stop(state: &AppState, project: i64) -> Result<()> {
    let jobs = jobs::stop(state, project).await;
    let workers = async {
        let workers: Vec<String> = state.runner.processes(&worker_prefix(project)).await?.into_iter().map(|p| p.name).collect();
        state.runner.stop_processes(&workers).await
    };
    workers.await.and(jobs)
}

/// At the start: end the workers and jobs that a crash left, apart from those of the releases that are
/// about to be live again.
pub async fn stop_orphans(state: &AppState, live: &[(Project, i64)]) {
    let keep = || {
        let mut keep: Vec<String> = state.db.running_job_runs()?.iter().filter(|r| live.iter().any(|(p, _)| p.id == r.project_id)).map(jobs::process_name).collect();
        for (project, deploy_id) in live {
            let Some(deploy) = state.db.get_deploy(*deploy_id)? else { continue };
            keep.extend(of_release(&deploy)?.workers.keys().map(|w| worker_name(project.id, *deploy_id, w)));
        }
        Ok::<_, anyhow::Error>(keep)
    };
    let result = match keep() {
        Ok(keep) => state.runner.stop_other_processes(&keep).await,
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        tracing::error!("looking for workers and jobs from before the restart: {e:#}");
    }
}
