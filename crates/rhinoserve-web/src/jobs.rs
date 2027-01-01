//! Scheduled jobs.
//!
//! Rhino Serve keeps the clock itself instead of writing systemd timers. It has to be there anyway to
//! record how each run ended and to raise an alert, it knows time zones on every systemd version, "Run
//! now" and a schedule go through the same check that a job does not run twice, dev mode works the
//! same, and no timer can be left behind. The price: nothing starts while Rhino Serve is down, so a
//! time that was missed by less than [`LOOK_BACK`] is made up for, once.
//!
//! The run itself does not depend on Rhino Serve. Under systemd it is a unit that goes on through a
//! restart and keeps its result until it was read.

use crate::alerts::{self, Event};
use crate::background::{self, of_release, problem};
use crate::deploy::{memory_limit, runtime_env};
use crate::kept;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use rhinoserve_core::background::Job;
use rhinoserve_core::models::{Alert, JobRun, Project};
use rhinoserve_core::util::now;
use rhinoserve_run::exec::append_log;
use rhinoserve_run::{ProcessSpec, ProcessState};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::watch;

/// A job whose time came while Rhino Serve was off, or the project was between two releases, still
/// runs if that was not longer ago than this.
const LOOK_BACK: i64 = 3600;
/// Runs remembered per job, with their logs.
const KEEP_RUNS: i64 = 20;
/// How often running jobs are looked at.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const ALERT: &str = "job_failed";

#[derive(Default)]
pub struct Jobs {
    /// Held while jobs are started, stopped or looked at, so that none is started for a project that was
    /// just stopped, and none is taken for lost while it is being started.
    turn: tokio::sync::Mutex<()>,
    /// A job was started, so the clock has something to look at.
    started: tokio::sync::Notify,
}

fn prefix(project: i64) -> String {
    format!("job-{project}-")
}

pub fn process_name(run: &JobRun) -> String {
    format!("{}{}-{}", prefix(run.project_id), run.id, run.job)
}

pub fn log_path(state: &AppState, run: &JobRun) -> PathBuf {
    state.paths.logs_dir(run.project_id).join(format!("job-{}-{}.log", run.id, run.job))
}

fn scope(project: i64, job: &str) -> String {
    format!("job:{project}:{job}")
}

pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    let mut minute = 0;
    loop {
        let time = now();
        if time / 60 != minute {
            minute = time / 60;
            start_due(&state, time).await;
            resolve_old_alerts(&state);
        }
        let wait = if look(&state).await { LOOK_EVERY } else { Duration::from_secs((60 - now() % 60) as u64) };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = state.jobs.started.notified() => {}
            _ = stop.wait_for(|stop| *stop) => return,
        }
    }
}

/// Start what is due in every project that is live.
async fn start_due(state: &AppState, now: i64) {
    let projects = state.db.list_projects().unwrap_or_else(|e| {
        tracing::error!("looking for jobs that are due: {e:#}");
        Vec::new()
    });
    for project in projects.iter().filter(|p| p.unreadable.is_none()) {
        if let Err(e) = start_due_in(state, project, now).await {
            tracing::error!("starting the jobs of {}: {e:#}", project.name);
        }
    }
}

async fn start_due_in(state: &AppState, project: &Project, now: i64) -> Result<()> {
    let Some(live) = state.proxy.upstream_of(project.id) else {
        return Ok(());
    };
    let deploy = state.db.get_deploy(live.instance)?.context("its deploy is missing")?;
    // Not for a time before this version was live: it may not have had the job then.
    let since = deploy.finished_at.unwrap_or(now).max(now - LOOK_BACK);
    for (name, job) in &of_release(&deploy)?.jobs {
        let schedule = job.schedule().map_err(|e| anyhow::anyhow!("the schedule of `{name}` {e}"))?;
        let Some(due) = schedule.last_between(since, now) else { continue };
        if !state.db.job_was_handled(project.id, name, due, now)? {
            start(state, project, live.instance, name, job, Some(due)).await?;
        }
    }
    Ok(())
}

/// Start a job of the live release. Returns false if it is still running from before.
async fn start(state: &AppState, project: &Project, deploy_id: i64, name: &str, job: &Job, due: Option<i64>) -> Result<bool> {
    let deploy = state.db.get_deploy(deploy_id)?.context("its deploy is missing")?;
    let stored = background::stored(&deploy)?.context("its deploy has no plan")?;
    let env = runtime_env(state, project, true, None).await; // can wait for the network, so not in the turn below
    let _turn = state.jobs.turn.lock().await;
    if state.proxy.upstream_of(project.id).is_none_or(|live| live.instance != deploy_id) {
        bail!("the project was stopped or replaced just now");
    }
    let Some(run) = state.db.start_job_run(project.id, deploy_id, name, due)? else {
        if let Some(due) = due {
            state.db.skip_job_run(project.id, name, due)?;
            tracing::warn!("{}: job {name} is due but still running, so it is not started again", project.name);
        }
        return Ok(false);
    };
    let run = state.db.get_job_run(run)?.context("its run is missing")?;
    append_log(&log_path(state, &run), &format!("$ {}", job.run));
    let started = async {
        let spec = ProcessSpec {
            name: process_name(&run),
            project: project.id,
            cwd: state.paths.release_dir(project.id, deploy_id),
            script: job.run.clone(),
            env: crate::tools::environment(state, &stored.plan, &state.paths.release_dir(project.id, deploy_id), env?)?,
            kept: kept::ready(state, project.id, &stored.background.keep).await?,
            log: log_path(state, &run),
            memory_mb: memory_limit(state, project, &stored.plan)?,
            timeout: Some(Duration::from_secs(u64::from(job.timeout_minutes) * 60)),
        };
        state.runner.start_process(spec).await
    };
    if let Err(e) = started.await {
        finish(state, &run, Some(format!("could not be started: {e:#}")), true)?;
    }
    state.jobs.started.notify_one();
    Ok(true)
}

/// "Run now".
pub async fn run_now(state: &AppState, project_id: i64, name: &str) -> Result<()> {
    let project = state.db.get_project(project_id)?.context("project not found")?;
    let live = state.proxy.upstream_of(project_id).context("the project is not running, and jobs only run while it is")?;
    let deploy = state.db.get_deploy(live.instance)?.context("its deploy is missing")?;
    let jobs = of_release(&deploy)?.jobs;
    let job = jobs.get(name).context("the live release has no such job. If you just added it, deploy first")?;
    if !start(state, &project, live.instance, name, job, None).await? {
        bail!("`{name}` is still running");
    }
    Ok(())
}

/// See how the running jobs are doing. Returns whether there are any.
async fn look(state: &AppState) -> bool {
    let _turn = state.jobs.turn.lock().await;
    let runs = state.db.running_job_runs().unwrap_or_else(|e| {
        tracing::error!("listing running jobs: {e:#}");
        Vec::new()
    });
    if runs.is_empty() {
        return false;
    }
    let found = match state.runner.processes("job-").await {
        Ok(found) => found,
        Err(e) => {
            tracing::error!("looking at the running jobs: {e:#}");
            return true;
        }
    };
    let mut running = false;
    for run in runs {
        let name = process_name(&run);
        let problem = match found.iter().find(|p| p.name == name).map(|p| p.state) {
            Some(ProcessState::Running | ProcessState::Restarting) => {
                running = true;
                continue;
            }
            Some(ProcessState::Ended(end)) => problem(end),
            Some(ProcessState::NotStarted) => Some("could not be started. The server's own log (`journalctl`) says why".into()),
            None => Some("went away without a result, most likely because the server was restarted".into()),
        };
        // Recorded first: if this is cut short, the rest is cleared away at the next start. And if it could
        // not be recorded, the unit stays as it is, because it is the only one that knows the result.
        if let Err(e) = finish(state, &run, problem, true) {
            tracing::error!("recording the end of {name}, which is tried again: {e:#}");
            running = true;
            continue;
        }
        if let Err(e) = state.runner.stop_processes(&[name]).await {
            tracing::error!("clearing away a finished job: {e:#}");
        }
    }
    running
}

/// Record how a run ended, and tell people if that is news. An error means that it was not recorded.
fn finish(state: &AppState, run: &JobRun, problem: Option<String>, tell: bool) -> Result<()> {
    state.db.finish_job_run(run.id, problem.as_deref())?;
    let log = log_path(state, run);
    append_log(&log, &problem.as_ref().map_or_else(|| "finished".into(), |p| format!("failed: the job {p}")));
    let report = || {
        for old in state.db.prune_job_runs(run.project_id, &run.job, KEEP_RUNS)? {
            let log = log_path(state, &JobRun { id: old, ..run.clone() });
            let _ = std::fs::remove_file(log.with_extension("log.1"));
            let _ = std::fs::remove_file(log);
        }
        let Some(project) = state.db.find_project(run.project_id)?.filter(|p| tell && p.parent_id.is_none()) else {
            return Ok(()); // previews never page anyone
        };
        let scope = scope(run.project_id, &run.job);
        match &problem {
            Some(problem) => {
                let message = format!("{}: the scheduled job {} {problem}", project.name, run.job);
                if let Some(alert) = state.db.open_alert(ALERT, &scope, Some(project.id), &message)? {
                    tracing::warn!("{message}");
                    state.audit("system", "", "alert.firing", &project.name, ALERT);
                    alerts::notify(state, Event::Firing(&alert));
                }
            }
            None => {
                if let Some(alert) = state.db.resolve_alert(ALERT, &scope)? {
                    let message = format!("{}: the scheduled job {} succeeded again", project.name, run.job);
                    state.audit("system", "", "alert.resolved", &project.name, ALERT);
                    alerts::notify(state, Event::Resolved(&Alert { message, ..alert }));
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    if let Err(e) = report() {
        tracing::error!("after the end of job {} of project {}: {e:#}", run.job, run.project_id);
    }
    Ok(())
}

/// A job that is gone, or whose project was stopped, will never succeed and end its alert that way.
fn resolve_old_alerts(state: &AppState) {
    let resolve = || {
        let alerts: Vec<Alert> = state.db.firing_alerts()?.into_iter().filter(|a| a.kind == ALERT).collect();
        if alerts.is_empty() {
            return Ok(());
        }
        let mut have = HashSet::new();
        for project in state.db.list_projects()? {
            let Some(deploy) = project.current_deploy_id.map(|id| state.db.get_deploy(id)).transpose()?.flatten() else { continue };
            if !deploy.stopped_on_purpose() {
                have.extend(of_release(&deploy)?.jobs.keys().map(|job| scope(project.id, job)));
            }
        }
        for alert in alerts.iter().filter(|a| !have.contains(&a.scope)) {
            state.db.resolve_alert(ALERT, &alert.scope)?;
        }
        Ok::<_, anyhow::Error>(())
    };
    if let Err(e) = resolve() {
        tracing::error!("ending alerts of jobs that are gone: {e:#}");
    }
}

/// Stop a project's running jobs. Its route must be gone, so that no other is started after this.
pub async fn stop(state: &AppState, project: i64) -> Result<()> {
    let _turn = state.jobs.turn.lock().await;
    let names: Vec<String> = state.runner.processes(&prefix(project)).await?.into_iter().map(|p| p.name).collect();
    state.runner.stop_processes(&names).await?;
    for run in state.db.running_job_runs()?.iter().filter(|r| r.project_id == project) {
        finish(state, run, Some("was stopped together with the project".into()), false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::{self, tests::{accept, refuse, until}};
    use crate::state::test_state;
    use rhinoserve_proxy::Upstream;

    /// A project that went live at `since`, with one job.
    fn live(state: &AppState, run: &str, since: i64) -> (Project, i64) {
        let p = state.db.create_project("api", "/r", "main").unwrap();
        (release(state, p, run, since), p)
    }

    fn release(state: &AppState, p: i64, run: &str, since: i64) -> Project {
        let d = state.db.create_deploy(p, "main", "test").unwrap();
        let plan = serde_json::json!({
            "stack": "x", "install": null, "build": [], "run": {"kind": "static", "dir": ".", "spa": false}, "health": null,
            "background": {"jobs": {"tidy": {"schedule": "*/10 * * * *", "run": run}}},
        });
        state.db.set_deploy_plan(d, &plan.to_string()).unwrap();
        state.db.promote_deploy(p, d).unwrap();
        state.db.with(|c| Ok(c.execute("UPDATE deploys SET finished_at = ?2 WHERE id = ?1", [d, since])?)).unwrap();
        std::fs::create_dir_all(state.paths.release_dir(p, d)).unwrap();
        state.proxy.set_upstream(p, Some(Upstream::new(d, 1)), None);
        state.db.get_project(p).unwrap().unwrap()
    }

    fn runs(state: &AppState, project: i64) -> Vec<JobRun> {
        state.db.job_runs(project, 100).unwrap()
    }

    /// Look until nothing runs any more.
    async fn all_over(state: &AppState) {
        for _ in 0..200 {
            if !look(state).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("jobs are still running");
    }

    /// 1 January 2027, 10:00 UTC.
    const TEN: i64 = 1_798_797_600;

    #[tokio::test]
    async fn a_job_starts_when_it_is_due_once_and_makes_up_for_a_short_absence() {
        let state = test_state();
        let (project, p) = live(&state, "true", TEN + 60);
        let due = async |time: i64| {
            start_due_in(&state, &project, time).await.unwrap();
            all_over(&state).await;
            runs(&state, p).iter().filter_map(|r| r.due).map(|d| d - TEN).collect::<Vec<_>>()
        };
        assert_eq!(due(TEN + 120).await, [0; 0], "10:00 was before this release was live");
        assert_eq!(due(TEN + 599).await, [0; 0]);
        assert_eq!(due(TEN + 600).await, [600]);
        assert_eq!(due(TEN + 600).await, [600], "not twice");
        assert_eq!(due(TEN + 660).await, [600]);
        // Away from 10:11 to 10:45: of the three times missed, the last is made up for.
        assert_eq!(due(TEN + 2700).await, [2400, 600]);
        // Away for the whole day: only what was due in the last hour counts, and that once.
        assert_eq!(due(TEN + 86_400 + 60).await, [86_400, 2400, 600]);
        // The clock was wrong and is set back. Times to come are not taken for done.
        assert_eq!(due(TEN + 3000).await, [3000, 86_400, 2400, 600]);
    }

    #[tokio::test]
    async fn a_job_that_still_runs_is_not_started_again() {
        let state = test_state();
        let (project, p) = live(&state, "exec sleep 600", TEN);
        for time in [600, 1200, 1260, 1800] {
            start_due_in(&state, &project, TEN + time).await.unwrap();
        }
        let all = runs(&state, p);
        assert_eq!((all.len(), all[0].skipped, all[0].due), (1, 2, Some(TEN + 1800)));
        assert_eq!(state.runner.processes(&prefix(p)).await.unwrap().len(), 1);
        assert!(run_now(&state, p, "tidy").await.unwrap_err().to_string().contains("still running"));
        // A new version does not change that, and its predecessor's files stay as long as they are needed.
        let old = all[0].deploy_id;
        let next = release(&state, p, "true", TEN + 1801);
        start_due_in(&state, &next, TEN + 2400).await.unwrap();
        assert_eq!((runs(&state, p).len(), runs(&state, p)[0].deploy_id), (1, old));

        deploy::stop_project(&state, p).await.unwrap();
        let all = runs(&state, p);
        assert_eq!((all[0].ok, all[0].detail.as_deref()), (Some(false), Some("was stopped together with the project")));
        assert!(state.runner.processes("").await.unwrap().is_empty() && state.db.firing_alerts().unwrap().is_empty());
        assert!(run_now(&state, p, "tidy").await.unwrap_err().to_string().contains("not running"));
        start_due_in(&state, &next, TEN + 3000).await.unwrap();
        assert_eq!(runs(&state, p).len(), 1, "nothing starts in a project that is stopped");
    }

    #[tokio::test]
    async fn a_failed_job_raises_an_alert_until_it_succeeds_or_is_gone() {
        let state = test_state();
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok");
        let (_, p) = live(&state, &format!("echo hello; test -e {} || exit 3", ok.display()), TEN);
        let once = async || {
            run_now(&state, p, "tidy").await.unwrap();
            all_over(&state).await;
            runs(&state, p).remove(0)
        };
        let failed = once().await;
        assert_eq!((failed.due, failed.ok, failed.detail.as_deref()), (None, Some(false), Some("exited with code 3")));
        let log = std::fs::read_to_string(log_path(&state, &failed)).unwrap();
        assert!(log.contains("hello") && log.contains("failed: the job exited with code 3"), "{log}");
        once().await;
        let alerts = state.db.recent_alerts(10).unwrap();
        assert_eq!((alerts.len(), alerts[0].message.as_str()), (1, "api: the scheduled job tidy exited with code 3"));

        std::fs::write(&ok, "").unwrap();
        assert_eq!(once().await.ok, Some(true));
        assert!(state.db.firing_alerts().unwrap().is_empty());
        assert!(state.runner.processes("").await.unwrap().is_empty(), "a job that is over is cleared away");

        // One that was lost counts as failed. Its alert ends when the job is taken out.
        let lost = state.db.start_job_run(p, failed.deploy_id, "tidy", None).unwrap().unwrap();
        all_over(&state).await;
        assert!(state.db.get_job_run(lost).unwrap().unwrap().detail.unwrap().contains("went away without a result"));
        resolve_old_alerts(&state);
        assert_eq!(state.db.firing_alerts().unwrap().len(), 1);
        state.db.mark_stopped(failed.deploy_id, None).unwrap();
        resolve_old_alerts(&state);
        assert!(state.db.firing_alerts().unwrap().is_empty());
        assert!(run_now(&state, p, "nope").await.unwrap_err().to_string().contains("no such job"));
    }

    #[tokio::test]
    async fn only_the_last_runs_and_their_logs_are_kept() {
        let state = test_state();
        let (_, p) = live(&state, "true", TEN);
        for _ in 0..=KEEP_RUNS {
            run_now(&state, p, "tidy").await.unwrap();
            all_over(&state).await;
        }
        let logs = std::fs::read_dir(state.paths.logs_dir(p)).unwrap().count() as i64;
        assert_eq!((runs(&state, p).len() as i64, logs), (KEEP_RUNS, KEEP_RUNS));
    }

    #[tokio::test]
    async fn many_runs_by_hand_do_not_make_a_scheduled_one_run_again() {
        let state = test_state();
        let (project, p) = live(&state, "true", TEN);
        start_due_in(&state, &project, TEN + 600).await.unwrap();
        for _ in 0..=KEEP_RUNS {
            all_over(&state).await;
            run_now(&state, p, "tidy").await.unwrap();
        }
        all_over(&state).await;
        let count = runs(&state, p).len();
        start_due_in(&state, &project, TEN + 660).await.unwrap();
        assert_eq!(runs(&state, p).len(), count, "10:10 was done");
        assert_eq!(runs(&state, p).iter().filter(|r| r.due.is_some()).count(), 1);
    }

    #[tokio::test]
    async fn a_result_waits_for_the_database_instead_of_being_lost() {
        let state = test_state();
        let (_, p) = live(&state, "true", TEN);
        run_now(&state, p, "tidy").await.unwrap();
        let name = process_name(&runs(&state, p)[0]);
        let ended = async || state.runner.processes(&name).await.unwrap().iter().any(|p| matches!(p.state, ProcessState::Ended(_)));
        while !ended().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        refuse(&state, "", "job_runs", "");
        assert!(look(&state).await, "it is looked at again soon");
        assert!(ended().await && runs(&state, p)[0].ok.is_none(), "its result is still there");
        accept(&state, "job_runs");
        assert!(!look(&state).await);
        assert_eq!(runs(&state, p)[0].ok, Some(true));
        assert!(state.db.firing_alerts().unwrap().is_empty() && state.runner.processes(&name).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_clock_sees_to_a_job_from_its_start_to_its_end() {
        let state = test_state();
        let (_, p) = live(&state, "true", now() - 1);
        let (stop, stopped) = watch::channel(false);
        let clock = tokio::spawn(run(state.clone(), stopped));
        tokio::time::sleep(Duration::from_millis(200)).await;
        run_now(&state, p, "tidy").await.unwrap();
        until("it is over", || runs(&state, p).iter().any(|r| r.ok == Some(true))).await;
        stop.send(true).unwrap();
        clock.await.unwrap();
    }
}
