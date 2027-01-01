//! Polling fallback for auto-deploy: for repositories where a webhook cannot be set up (a
//! local path, a private network), check each auto-deploy project's remote on a timer.

use crate::deploy::{self, git};
use crate::state::AppState;
use anyhow::{Result, anyhow, bail};
use rhinoserve_core::models::Project;
use rhinoserve_core::store::AutoTrigger;
use std::process::Stdio;
use std::time::Duration;
use tokio::sync::watch;

const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn run(state: AppState, interval: Duration, mut stop: watch::Receiver<bool>) {
    tracing::info!("polling auto-deploy projects every {}s", interval.as_secs_f64());
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        if let Err(e) = poll_once(&state).await {
            tracing::error!("poll failed: {e:#}");
        }
    }
}

pub async fn poll_once(state: &AppState) -> Result<()> {
    for project in state.db.list_auto_deploy_projects()? {
        match ls_remote(&project).await {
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
            Ok(None) => tracing::warn!("{}: branch {} not found on the remote", project.name, project.branch),
            Err(e) => tracing::debug!("{}: ls-remote failed: {e:#}", project.name),
        }
    }
    Ok(())
}

/// The commit `branch` points at on the remote, `None` if the remote has no such branch.
pub(crate) async fn ls_remote(project: &Project) -> Result<Option<String>> {
    let pattern = format!("refs/heads/{}", project.branch);
    let mut cmd = git(&["ls-remote", "--heads", &project.repo_url, &pattern]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let out = tokio::time::timeout(LS_REMOTE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("timed out after {}s", LS_REMOTE_TIMEOUT.as_secs()))??;
    if !out.status.success() {
        // Git quotes the address, which may have a token in it.
        bail!("{}", rhinoserve_core::util::redact_urls(String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(parse_ls_remote(&String::from_utf8_lossy(&out.stdout), &pattern))
}

fn parse_ls_remote(output: &str, reference: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == reference && sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| sha.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ls_remote_output() {
        let sha = "a".repeat(40);
        let other = "b".repeat(40);
        let out = format!("{other}\trefs/heads/main-old\n{sha}\trefs/heads/main\n");
        assert_eq!(parse_ls_remote(&out, "refs/heads/main"), Some(sha));
        assert_eq!(parse_ls_remote(&out, "refs/heads/nope"), None);
        assert_eq!(parse_ls_remote("", "refs/heads/main"), None);
        assert_eq!(parse_ls_remote("not-a-sha\trefs/heads/main\n", "refs/heads/main"), None);
    }
}
