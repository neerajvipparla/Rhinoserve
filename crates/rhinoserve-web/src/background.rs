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
        env: crate::tools::environment(state, &stored.plan, &state.paths.release_dir(project.id, deploy_id), env)?,
        log: log.to_path_buf(),
        timeout: before_timeout(),
    };
    let run = state.runner.run_before_deploy(step, kept, memory_limit(state, project, &stored.plan)?);
    // Without the command: an error is also sent to the alert webhook, and the command can hold a token. It
    // is in the log, right above this.
    let end = logs::capped(log, run).await.context("the command before the deploy")?;
    match problem(end) {
        Some(problem) => bail!("the command before the deploy {problem}"),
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
    let env = crate::tools::environment(state, &stored.plan, &state.paths.release_dir(project.id, deploy_id), env).context("its workers were not started")?;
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
    stop_workers(state, project).await.and(jobs)
}

/// The workers only. Jobs that are running go on.
pub async fn stop_workers(state: &AppState, project: i64) -> Result<()> {
    let workers: Vec<String> = state.runner.processes(&worker_prefix(project)).await?.into_iter().map(|p| p.name).collect();
    state.runner.stop_processes(&workers).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::tests::{TroubledRunner, finished, log_of, project, repo, until};
    use crate::deploy::{self, rollback, stop_project, trigger};
    use crate::state::{test_state, test_state_with_runner};
    use rhinoserve_core::background::{BackgroundSettings, Job};
    use rhinoserve_core::models::status;
    use rhinoserve_run::{ProcessState, Runner};
    use std::sync::Arc;

    /// Replace the repository's `rhinoserve.toml`.
    fn push(repo: &tempfile::TempDir, toml: &str) {
        std::fs::write(repo.path().join("rhinoserve.toml"), toml).unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "x", "--allow-empty"];
        assert!(std::process::Command::new("git").arg("-C").arg(repo.path()).args(commit).status().unwrap().success());
    }

    async fn deployed(state: &AppState, project: i64) -> Deploy {
        finished(state, trigger(state, project, "test").await.unwrap()).await
    }

    fn kept_file(state: &AppState, project: i64, name: &str) -> String {
        std::fs::read_to_string(state.paths.project_dir(project).join("keep/data").join(name)).unwrap_or_default()
    }

    #[tokio::test]
    async fn the_command_before_a_deploy_runs_once_and_a_failing_one_keeps_the_old_version() {
        let state = test_state();
        let toml = |before: &str| format!("[storage]\nkeep = ['data']\n[deploy]\nbefore = '{before}'\n");
        let files = repo(&[("index.html", "hi"), ("version", "one"), ("rhinoserve.toml", &toml("echo \"$WHO $(cat version)\" >>data/ran; echo migrated"))]);
        let p = project(&state, "api", &files);
        state.db.update_project_settings(p, "main", "WHO=me").unwrap();
        let first = deployed(&state, p).await;
        assert_eq!((first.status.as_str(), kept_file(&state, p, "ran").as_str()), (status::LIVE, "me one\n"), "{:?}", first.error);
        assert!(log_of(&state, p, first.id).contains("migrated"));

        push(&files, &toml("echo no such table; exit 3"));
        let second = deployed(&state, p).await;
        assert_eq!(second.status, status::FAILED);
        let error = second.error.unwrap();
        assert!(error.contains("the command before the deploy exited with code 3") && error.contains("the previous release is still live"), "{error}");
        assert!(!error.contains("no such table"), "a command can hold a token, and errors are sent to the alert webhook: {error}");
        assert!(log_of(&state, p, second.id).contains("no such table"));
        assert_eq!(state.proxy.upstream_of(p).unwrap().instance, first.id);

        // Coming back does not run it again: the database has moved on.
        push(&files, "[storage]\nkeep = ['data']\n");
        assert_eq!(deployed(&state, p).await.status, status::LIVE);
        rollback(&state, p, first.id).await.unwrap();
        assert_eq!(kept_file(&state, p, "ran"), "me one\n");
    }

    #[tokio::test]
    async fn workers_are_replaced_without_an_overlap_and_follow_the_app() {
        let runner = Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        let state = test_state_with_runner(runner.clone());
        let toml = |worker: &str| format!("[storage]\nkeep = ['data']\n[workers]\n{worker} = 'echo {worker} >>data/who; exec sleep 600'\nidle = 'exec sleep 600'\n");
        let files = repo(&[("index.html", "hi"), ("rhinoserve.toml", &toml("old"))]);
        let p = project(&state, "api", &files);
        let events = || std::mem::take(&mut *runner.processes.lock().unwrap());
        let running = async || {
            let mut names: Vec<String> = state.runner.processes("").await.unwrap().into_iter().filter(|w| w.state == ProcessState::Running).map(|w| w.name).collect();
            names.sort();
            names
        };
        let first = deployed(&state, p).await.id;
        let of_first = [format!("worker-{p}-{first}-idle"), format!("worker-{p}-{first}-old")];
        assert_eq!(running().await, of_first);
        until("it works", || kept_file(&state, p, "who") == "old\n").await;
        events();

        push(&files, &toml("new"));
        let second = deployed(&state, p).await.id;
        let of_second = [format!("worker-{p}-{second}-idle"), format!("worker-{p}-{second}-new")];
        assert_eq!(running().await, of_second);
        let order = events();
        assert!(order.len() == 4 && order[..2].iter().all(|e| e.starts_with("stop ")) && order[2..].iter().all(|e| e.starts_with("start ")), "{order:?}");
        let log = log_of(&state, p, second);
        assert!(log.find("new release is live").unwrap() < log.find("stopped 2 worker(s) of the previous release").unwrap(), "{log}");
        assert!(log.contains("started worker `new`"));

        // Nothing to do for those that are there, such as after a restart.
        sync_workers(&state, p, second).await;
        assert!(events().is_empty());

        rollback(&state, p, first).await.unwrap();
        assert_eq!(running().await, of_first);
        stop_project(&state, p).await.unwrap();
        assert!(running().await.is_empty());
    }

    #[tokio::test]
    async fn new_workers_wait_for_old_ones_that_do_not_stop() {
        let runner = Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        let state = test_state_with_runner(runner.clone());
        let files = repo(&[("index.html", "hi"), ("rhinoserve.toml", "[workers]\nqueue = 'exec sleep 600'\n")]);
        let p = project(&state, "api", &files);
        deployed(&state, p).await;
        *runner.processes_stay.lock().unwrap() = true;
        let second = deployed(&state, p).await;
        assert_eq!(second.status, status::LIVE, "the app itself is fine");
        assert!(log_of(&state, p, second.id).contains("the app is live, but workers of another release did not stop, so the new ones were not started"));
        assert_eq!(state.runner.processes(&worker_prefix(p)).await.unwrap().len(), 1);
        *runner.processes_stay.lock().unwrap() = false;
        runner.stop_all().await;
    }

    #[tokio::test]
    async fn a_restart_ends_what_nobody_is_going_to_look_after() {
        let runner = Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        let state = test_state_with_runner(runner.clone());
        let plan = r#"{"stack":"static","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null,"background":{"workers":{"queue":"sleep 600"}}}"#;
        let live = |name: &str| {
            let p = state.db.create_project(name, "/r", "main").unwrap();
            let d = state.db.create_deploy(p, "main", "test").unwrap();
            state.db.set_deploy_plan(d, plan).unwrap();
            state.db.promote_deploy(p, d).unwrap();
            std::fs::create_dir_all(state.paths.release_dir(p, d)).unwrap();
            (p, d, state.db.start_job_run(p, d, "nightly", None).unwrap().unwrap())
        };
        let ((a, d, run), (stopped, e, _)) = (live("a"), live("b"));
        state.db.mark_stopped(e, None).unwrap();
        deploy::reconcile(&state).await;
        assert_eq!(runner.processes.lock().unwrap()[0], format!("keep job-{a}-{run}-nightly worker-{a}-{d}-queue"));
        until("its worker runs", || runner.processes.lock().unwrap().contains(&format!("start worker-{a}-{d}-queue"))).await;
        assert!(!runner.processes.lock().unwrap().iter().any(|e| e.contains(&format!("start worker-{stopped}"))));
        until("a limit from a deploy that was cut short is put right", || *runner.fitted.lock().unwrap() == [a]).await;
        runner.stop_all().await;
    }

    #[test]
    fn the_page_beats_the_file_and_previews_run_less() {
        let state = test_state();
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let preview = state.db.create_preview(p, "api-x", "/r", "x").unwrap();
        let (cfg, _) = rhinoserve_core::config::parse(
            "[storage]\nkeep = ['data']\n[deploy]\nbefore = 'migrate'\n[workers]\nqueue = 'w'\n[cron.nightly]\nschedule = '0 3 * * *'\nrun = 'n'\n",
        )
        .unwrap();
        let plan: Plan = serde_json::from_str(r#"{"stack":"x","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null}"#).unwrap();
        let log = state.paths.build_log(p, 1);
        let release = |id: i64| resolve(&state, &state.db.get_project(id).unwrap().unwrap(), &cfg, plan.clone(), &log).unwrap();
        let logged = || std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(release(p).background, cfg.background().unwrap());
        assert_eq!(logged(), "");

        let mut settings = BackgroundSettings::default();
        settings.set.keep = vec!["uploads".into()];
        settings.set.jobs = [("hourly".to_string(), Job { schedule: "0 * * * *".into(), timezone: "UTC".into(), run: "h".into(), timeout_minutes: 5 })].into();
        state.db.set_background(p, &settings).unwrap();
        let both = release(p);
        assert_eq!((both.background.keep[0].as_str(), both.background.jobs.contains_key("nightly")), ("uploads", false), "a list of the page replaces the file's");
        assert_eq!((both.background.before.as_deref(), both.background.workers.len()), (Some("migrate"), 1), "the rest is still the file's");
        assert!(both.background_file.jobs.contains_key("nightly"));
        assert!(logged().contains("using the project's own kept folders, scheduled jobs from its settings"));

        // What is stored can be read again, as itself and as the plan alone.
        let text = serde_json::to_string(&both).unwrap();
        assert_eq!(serde_json::from_str::<Stored>(&text).unwrap().background, both.background);
        assert_eq!(serde_json::from_str::<Plan>(&text).unwrap().stack, "x");

        let b = release(preview).background;
        assert_eq!((b.keep.len(), b.before.is_some(), b.workers.len(), b.jobs.len()), (1, true, 0, 0));
        assert!(logged().contains("workers and scheduled jobs are off"));
        state.db.set_background(p, &BackgroundSettings { previews: true, ..settings }).unwrap();
        state.db.set_preview_settings(p, true, None, 5, "", true).unwrap();
        let b = release(preview).background;
        assert_eq!((b.before.is_some(), b.workers.len(), b.jobs.len()), (false, 1, 1));
        assert!(logged().contains("could change production's database"));
    }
}
