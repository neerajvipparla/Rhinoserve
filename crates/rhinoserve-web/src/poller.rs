//! Polling fallback for auto-deploy: for repositories where a webhook cannot be set up (a
//! local path, a private network), check each auto-deploy project's remote on a timer.

use crate::{deploy, sources};
use crate::state::AppState;
use anyhow::Result;
use rhinoserve_core::store::AutoTrigger;
use std::time::Duration;
use tokio::sync::watch;

pub async fn run(state: AppState, interval: Duration, mut stop: watch::Receiver<bool>) {
    tracing::info!("polling auto-deploy projects every {}s", interval.as_secs_f64());
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        // Ended half way too: it would start the next fetch while Rhino Serve is stopping.
        tokio::select! {
            done = poll_once(&state) => if let Err(e) = done {
                tracing::error!("poll failed: {e:#}");
            },
            _ = stop.wait_for(|s| *s) => return,
        }
    }
}

pub async fn poll_once(state: &AppState) -> Result<()> {
    for project in state.db.list_auto_deploy_projects()? {
        let found = sources::look(state, &project).await.map(|look| look.commit);
        // That took a while. What was found must not be used on, or delete, another project.
        if sources::still_there(state, &project)?.is_none() {
            continue;
        }
        // Said once, and on the project page for as long as it lasts: nobody reads a log to find out why
        // a push was not deployed.
        let problem = match &found {
            Err(e) => Some(format!("{e:#}")),
            // For a preview it is no problem; see below.
            Ok(None) if project.parent_id.is_none() => Some(format!("the repository has no branch `{}`", project.branch)),
            Ok(_) => None,
        };
        let before = {
            let mut problems = state.source_problems.lock().unwrap_or_else(|e| e.into_inner());
            match &problem {
                Some(problem) => problems.insert(project.id, problem.clone()),
                None => problems.remove(&project.id),
            }
        };
        if let Some(problem) = problem.filter(|p| before.as_ref() != Some(p)) {
            tracing::warn!("{}: looking for new commits: {problem}", project.name);
        }
        match found {
            Ok(Some(sha)) => {
                // The poller never starts a project's first deploy (`allow_first = false`).
                let outcome = state.db.create_auto_deploy(project.id, &project.branch, &sha, "poll", false)?;
                if let AutoTrigger::Created(id) = outcome {
                    tracing::info!("{}: new commit {} on {}, deploy {id}", project.name, &sha[..8], project.branch);
                    state.audit("poller", "", "deploy.trigger", &project.name, &format!("deploy {id}, {} @ {}", project.branch, &sha[..8]));
                    deploy::spawn_deploy(state, project.id, id);
                }
            }
            Ok(None) if project.parent_id.is_some() => {
                // The remote answered and the branch is gone: its preview has nothing to follow.
                tracing::info!("{}: branch {} was deleted; removing the preview", project.name, project.branch);
                state.audit("poller", "", "preview.delete", &project.name, &format!("branch {} no longer exists", project.branch));
                crate::previews::spawn_delete(state, vec![project.id]);
            }
            Ok(None) | Err(_) => {}
        }
    }
    Ok(())
}
