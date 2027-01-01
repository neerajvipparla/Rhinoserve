//! `POST /hooks/github/{project id}`: deploy when GitHub (or any GitHub-compatible host such as
//! Gitea) reports a push.
//!
//! Authentication is the HMAC of the exact request bytes with the project's secret, checked
//! before the body is parsed. The handler only decides and queues work, then answers: GitHub
//! gives up on a delivery after about ten seconds, and the reason we return is shown in its
//! delivery log.

use crate::routes::ClientIp;
use crate::state::AppState;
use crate::{deploy, previews};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use rhinoserve_core::auth::verify_webhook;
use rhinoserve_core::models::Project;
use rhinoserve_core::store::AutoTrigger;
use rhinoserve_core::util::validate_branch;

/// Largest delivery accepted. GitHub's push payloads are far smaller in practice.
pub const MAX_BODY: usize = 5 * 1024 * 1024;

fn reply(code: StatusCode, body: Value) -> Response {
    (code, Json(body)).into_response()
}

fn ignored(reason: &str) -> Response {
    reply(StatusCode::OK, json!({ "status": "ignored", "reason": reason }))
}

pub async fn github(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Unknown project, a preview (hooks belong to the parent), or no secret: all look the same.
    let project = match state.db.get_project(id) {
        Ok(Some(p)) if p.parent_id.is_none() && p.webhook_secret.is_some() => p,
        Ok(_) => return reply(StatusCode::NOT_FOUND, json!({ "error": "no such webhook" })),
        Err(e) => {
            tracing::error!("webhook lookup: {e:#}");
            return reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "internal error" }));
        }
    };
    let secret = project.webhook_secret.as_deref().unwrap_or_default();
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_webhook(secret, &body, signature) {
        return reply(StatusCode::UNAUTHORIZED, json!({ "error": "missing or invalid X-Hub-Signature-256" }));
    }

    let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !content_type.starts_with("application/json") {
        return reply(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({ "error": "set the webhook's content type to application/json" }),
        );
    }

    match headers.get("x-github-event").and_then(|v| v.to_str().ok()).unwrap_or("") {
        "ping" => reply(StatusCode::OK, json!({ "status": "pong" })),
        "push" => match serde_json::from_slice::<Value>(&body) {
            Ok(payload) => push(&state, &project, &payload, &ip),
            Err(_) => reply(StatusCode::BAD_REQUEST, json!({ "error": "body is not valid JSON" })),
        },
        other => ignored(&format!("event `{other}` is not used; send only push events")),
    }
}

fn is_commit_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn push(state: &AppState, project: &Project, payload: &Value, ip: &str) -> Response {
    let Some(branch) = payload["ref"].as_str().and_then(|r| r.strip_prefix("refs/heads/")) else {
        return ignored("not a branch push (a tag, perhaps)");
    };
    if validate_branch(branch).is_err() {
        return ignored("unsupported branch name");
    }
    let after = payload["after"].as_str().unwrap_or("");
    let deleted = payload["deleted"].as_bool().unwrap_or(false)
        || (!after.is_empty() && after.bytes().all(|b| b == b'0'));

    let result = if deleted {
        branch_deleted(state, project, branch, ip)
    } else if !is_commit_id(after) {
        Ok(ignored("the push has no valid commit id"))
    } else {
        branch_pushed(state, project, branch, after, ip)
    };
    result.unwrap_or_else(|e| {
        tracing::error!("{}: webhook for {branch}: {e:#}", project.name);
        reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "internal error" }))
    })
}

fn branch_deleted(state: &AppState, project: &Project, branch: &str, ip: &str) -> anyhow::Result<Response> {
    match state.db.preview_for_branch(project.id, branch)? {
        Some(preview) => {
            state.audit("webhook", ip, "preview.delete", &preview.name, &format!("branch {branch} was deleted"));
            previews::spawn_delete(state, vec![preview.id]);
            Ok(reply(StatusCode::ACCEPTED, json!({ "status": "removing-preview", "project": preview.name })))
        }
        None => Ok(ignored("branch deleted; it had no preview")),
    }
}

fn branch_pushed(state: &AppState, project: &Project, branch: &str, sha: &str, ip: &str) -> anyhow::Result<Response> {
    if !project.has_repo() {
        return Ok(ignored("this project has no repository address, so there is nothing to fetch"));
    }
    // Which project does this branch belong to: production, an existing preview, or a new one?
    let (target, evict) = if branch == project.branch {
        if !project.auto_deploy {
            return Ok(ignored("auto-deploy is off for this project"));
        }
        (project.clone(), Vec::new())
    } else if let Some(preview) = state.db.preview_for_branch(project.id, branch)? {
        if !preview.auto_deploy {
            return Ok(ignored("auto-deploy is off for this preview"));
        }
        (preview, Vec::new())
    } else if project.previews_enabled {
        previews::create(state, project, branch)?
    } else {
        return Ok(ignored("branch previews are off for this project"));
    };

    let outcome = state.db.create_auto_deploy(target.id, branch, sha, "webhook", true)?;
    previews::spawn_evict(state, evict, project.max_previews);
    Ok(match outcome {
        AutoTrigger::Created(deploy_id) => {
            state.audit("webhook", ip, "deploy.trigger", &target.name, &format!("deploy {deploy_id}, {branch} @ {}", &sha[..8]));
            deploy::spawn_deploy(state, target.id, deploy_id);
            reply(
                StatusCode::ACCEPTED,
                json!({ "status": "deploying", "deploy_id": deploy_id, "project": target.name, "branch": branch }),
            )
        }
        AutoTrigger::Skipped(reason) => ignored(reason),
    })
}
