//! Branch previews. A preview is a child project (`parent_id`) that follows one branch, so
//! deploys, the proxy, rollback, deletion and the sandbox user are all reused unchanged.

use crate::deploy;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use rhinoserve_core::models::Project;
use rhinoserve_core::util::{normalize_domain, validate_branch, validate_name};

const MAX_NAME: usize = 40;
const MAX_LABEL: usize = 63;

/// `feature/Login_Page` -> `feature-login-page`
pub fn slug(branch: &str) -> String {
    let mut out = String::new();
    let mut after_dash = true;
    for c in branch.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            after_dash = false;
        } else if !after_dash {
            out.push('-');
            after_dash = true;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "branch".into() } else { out }
}

/// Six hex characters identifying a branch, to keep truncated or colliding names distinct.
pub fn short_hash(s: &str) -> String {
    rhinoserve_core::auth::sha256_hex(s)[..6].to_string()
}

fn collapse_hyphens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    out.trim_matches('-').to_string()
}

/// Shorten `base` to `max` characters, ending in `-<hash>`, when it is too long or `salted`.
fn fit(base: &str, max: usize, salted: bool, branch: &str) -> String {
    if !salted && base.len() <= max {
        return base.to_string();
    }
    let hash = short_hash(branch);
    let keep = max - hash.len() - 1;
    let head = &base[..base.len().min(keep)];
    format!("{}-{hash}", head.trim_end_matches('-'))
}

/// Project name for a preview, within `validate_name`'s limits.
pub fn preview_name(parent: &str, branch: &str, salted: bool) -> String {
    fit(&format!("{parent}-{}", slug(branch)), MAX_NAME, salted, branch)
}

/// The single DNS label a preview is served on. It never contains `--`: Let's Encrypt rejects
/// labels with hyphens in the third and fourth position (reserved for `xn--`).
pub fn preview_label(parent: &str, branch: &str, salted: bool) -> String {
    let label = collapse_hyphens(&format!("{}-{parent}", slug(branch)));
    collapse_hyphens(&fit(&label, MAX_LABEL, salted, branch))
}

pub fn preview_host(parent: &str, branch: &str, base: &str, salted: bool) -> Result<String, String> {
    normalize_domain(&format!("{}.{base}", preview_label(parent, branch, salted)))
}

/// Find or create the preview project for `branch`. Database work only, so it is quick enough
/// for a webhook handler; the caller spawns the deploy and any evictions it returns.
pub fn create(state: &AppState, parent: &Project, branch: &str) -> Result<(Project, Vec<i64>)> {
    if parent.parent_id.is_some() {
        bail!("a preview cannot have previews of its own");
    }
    if !parent.has_repo() {
        bail!(crate::sources::NO_REPO);
    }
    validate_branch(branch).map_err(anyhow::Error::msg)?;
    let _guard = state.preview_lock.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(existing) = state.db.preview_for_branch(parent.id, branch)? {
        return Ok((existing, Vec::new()));
    }
    // A hand-made project may already own the natural name; then add the branch hash.
    let mut name = preview_name(&parent.name, branch, false);
    let mut salted = false;
    if state.db.list_projects()?.iter().any(|p| p.name == name) {
        name = preview_name(&parent.name, branch, true);
        salted = true;
    }
    validate_name(&name).map_err(anyhow::Error::msg)?;
    let id = state
        .db
        .create_preview(parent.id, &name, &parent.repo_url, branch)
        .with_context(|| format!("creating preview `{name}`"))?;

    if let Some(base) = parent.preview_domain.as_deref() {
        // Two branches can slug to the same hostname (`a/b` and `a-b`): retry with the hash.
        let mut assigned = false;
        for salt in [salted, true] {
            let Ok(host) = preview_host(&parent.name, branch, base, salt) else { break };
            if state.db.set_project_domains(id, std::slice::from_ref(&host)).is_ok() {
                assigned = true;
                break;
            }
        }
        if !assigned {
            tracing::warn!("preview {name}: no free hostname under {base}");
        }
        deploy::sync_hosts(state)?;
    }

    // Over the cap: evict the least recently active previews (never the new one).
    let all = state.db.previews_of(parent.id)?;
    let excess = all.len().saturating_sub(parent.max_previews.max(1) as usize);
    let evict: Vec<i64> = all.iter().filter(|p| p.id != id).take(excess).map(|p| p.id).collect();
    let project = state.db.get_project(id)?.context("preview vanished")?;
    Ok((project, evict))
}

/// Remove previews that fell over the limit, recording each as a `system` action.
pub fn spawn_evict(state: &AppState, ids: Vec<i64>, limit: u32) {
    for id in &ids {
        let name = state.db.get_project(*id).ok().flatten().map_or_else(|| format!("#{id}"), |p| p.name);
        state.audit("system", "", "preview.evict", &name, &format!("over the limit of {limit} previews"));
    }
    spawn_delete(state, ids);
}

/// Delete previews in the background, cancelling whatever they are still deploying.
pub fn spawn_delete(state: &AppState, ids: Vec<i64>) {
    for id in ids {
        let state = state.clone();
        tokio::spawn(async move {
            match deploy::delete_project(&state, id).await {
                Ok(()) => tracing::info!("removed preview project {id}"),
                Err(e) => tracing::error!("removing preview project {id}: {e:#}"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_dns_safe() {
        assert_eq!(slug("feature/Login_Page"), "feature-login-page");
        assert_eq!(slug("fix//a..b"), "fix-a-b");
        assert_eq!(slug("-x-"), "x");
        assert_eq!(slug("///"), "branch");
        assert_eq!(slug("v1.2.3"), "v1-2-3");
    }

    #[test]
    fn names_fit_validation_and_stay_distinct() {
        assert_eq!(preview_name("shop", "feature/a", false), "shop-feature-a");
        let long = preview_name("shop", &"very-long-branch-name/".repeat(5), false);
        assert!(long.len() <= MAX_NAME && validate_name(&long).is_ok(), "{long}");
        // Two long branches sharing a prefix still get different names.
        let b1 = format!("{}one", "x".repeat(60));
        let b2 = format!("{}two", "x".repeat(60));
        assert_ne!(preview_name("shop", &b1, false), preview_name("shop", &b2, false));
        // The salted form differs from the plain one.
        assert_ne!(preview_name("shop", "a/b", false), preview_name("shop", "a/b", true));
        assert!(validate_name(&preview_name("shop", "a/b", true)).is_ok());
    }

    #[test]
    fn hostnames_are_valid_and_never_contain_double_hyphens() {
        for (parent, branch) in [("shop", "feature/a"), ("my--app", "x"), ("shop", "a--b"), ("s", "")] {
            let host = preview_host(parent, branch, "pv.example.com", false).unwrap();
            let label = host.split('.').next().unwrap();
            assert!(!label.contains("--"), "{host}");
            assert!(label.len() <= MAX_LABEL, "{host}");
            assert!(host.ends_with(".pv.example.com"), "{host}");
        }
        assert_eq!(preview_host("shop", "feature/a", "pv.example.com", false).unwrap(), "feature-a-shop.pv.example.com");
        let long = preview_host("shop", &"y".repeat(200), "pv.example.com", false).unwrap();
        assert!(long.split('.').next().unwrap().len() <= MAX_LABEL, "{long}");
        // Two branches that slug alike get distinct hosts once salted.
        assert_ne!(
            preview_host("shop", "a/b", "pv.example.com", false).unwrap(),
            preview_host("shop", "a/b", "pv.example.com", true).unwrap()
        );
        assert!(preview_host("shop", "a", "not a domain", false).is_err());
    }
}
