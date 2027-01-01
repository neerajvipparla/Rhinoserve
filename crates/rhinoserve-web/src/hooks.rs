//! `POST /hooks/github/{project id}`: deploy when GitHub (or any GitHub-compatible host such as
//! Gitea) reports a push.
//!
//! Authentication is the HMAC of the exact request bytes with the project's secret, checked
//! before the body is parsed. Anyone can send requests here, so a body is only read for a request
//! that carries a well-formed signature, only a few are read at once, and every refusal is the
//! same: a stranger cannot learn which projects exist or have webhooks. The handler only decides
//! and queues work, then answers: GitHub gives up on a delivery after about ten seconds, and the
//! reason we return is shown in its delivery log.

use crate::routes::ClientIp;
use crate::state::AppState;
use crate::{deploy, previews};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use rhinoserve_core::auth::verify_webhook;
use rhinoserve_core::models::Project;
use rhinoserve_core::store::AutoTrigger;
use rhinoserve_core::util::validate_branch;
use rhinoserve_proxy::{Share, Shares};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::timeout;

/// Largest delivery accepted. GitHub's push payloads are far smaller in practice.
pub const MAX_BODY: usize = 5 * 1024 * 1024;
/// How long a whole body may take to arrive. GitHub would have given up by then.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// Bodies being read at once, so they never need more than 40 MB of memory, half of them from one
/// address, and how long a delivery waits for its turn. One that is turned away is not lost for a
/// project or preview that exists, if polling is on. For a new branch it is: polling makes no previews.
const BODIES: usize = 8;
static READING: Semaphore = Semaphore::const_new(BODIES);
static READERS: LazyLock<Arc<Shares>> = LazyLock::new(Arc::default);
const TURN_TIMEOUT: Duration = Duration::from_secs(3);

/// Wait for a turn to read a body. First in line for the address, then for everybody, so that
/// those who have to wait behind their own do not hold up others.
async fn turn(ip: &str) -> Option<(Share, SemaphorePermit<'static>)> {
    let ip = ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    timeout(TURN_TIMEOUT, async {
        let share = loop {
            match READERS.take(ip, BODIES / 2) {
                Some(share) => break share,
                None => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        Some((share, READING.acquire().await.ok()?))
    })
    .await
    .ok()?
}

fn reply(code: StatusCode, body: Value) -> Response {
    (code, Json(body)).into_response()
}

fn ignored(reason: &str) -> Response {
    reply(StatusCode::OK, json!({ "status": "ignored", "reason": reason }))
}

/// The one answer to an unknown project, a project without webhooks and a wrong signature.
fn refused() -> Response {
    reply(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "no webhook here, or a missing or wrong X-Hub-Signature-256; check the webhook's URL and secret against the project page" }),
    )
}

/// `sha256=` and 64 hex digits, as GitHub and Gitea send it.
fn is_signature(s: &str) -> bool {
    s.trim().strip_prefix("sha256=").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub async fn github(State(state): State<AppState>, ClientIp(ip): ClientIp, Path(id): Path<i64>, req: Request) -> Response {
    let headers = req.headers().clone();
    let signature = headers.get("x-hub-signature-256").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !is_signature(signature) {
        return refused();
    }
    // A preview has no webhook of its own (hooks belong to the parent), and an empty secret is no
    // secret: anyone can sign with it. Nor is one that cannot be read; that other secrets of the
    // project cannot be is only said once the signature is right.
    let project = match state.db.find_project(id) {
        Ok(p) => p.filter(|p| p.parent_id.is_none() && p.webhook_secret.as_deref().is_some_and(|s| !s.is_empty())),
        Err(e) => {
            tracing::error!("webhook lookup: {e:#}");
            return reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "internal error" }));
        }
    };

    // Without a project the answer is already known, but giving it before the body has arrived
    // would tell a stranger so. The body is read, and its signature computed, all the same.
    let body = {
        let Some(_turn) = turn(&ip).await else {
            let mut res = reply(StatusCode::SERVICE_UNAVAILABLE, json!({ "error": "too many deliveries at once; try again in a moment" }));
            res.headers_mut().insert(RETRY_AFTER, 5.into());
            return res;
        };
        // The route's body limit (MAX_BODY) applies here.
        match timeout(BODY_TIMEOUT, Bytes::from_request(req, &state)).await {
            Ok(Ok(body)) => body,
            Ok(Err(too_large_or_broken)) => return too_large_or_broken.into_response(),
            Err(_) => return reply(StatusCode::REQUEST_TIMEOUT, json!({ "error": "the body took too long to arrive" })),
        }
    };
    let secret = project.as_ref().and_then(|p| p.webhook_secret.as_deref());
    let signed = verify_webhook(secret.unwrap_or("none"), &body, signature);
    let Some(project) = project.filter(|_| signed) else { return refused() };
    if let Err(e) = project.secrets_ok() {
        tracing::error!("{}: webhook: {e}", project.name);
        return reply(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "something stored for this project is damaged; see the project page" }));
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use rhinoserve_core::auth::sign_webhook;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Tests that fill or need the shared reading slots take turns.
    static SLOTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn post(state: &AppState, id: i64, signature: Option<&str>, body: Body) -> (u16, String) {
        post_from("203.0.113.9", state, id, signature, body).await
    }

    async fn post_from(ip: &str, state: &AppState, id: i64, signature: Option<&str>, body: Body) -> (u16, String) {
        let mut req = Request::builder().method("POST").header("content-type", "application/json").header("x-github-event", "ping");
        if let Some(s) = signature {
            req = req.header("x-hub-signature-256", s);
        }
        let res = github(State(state.clone()), ClientIp(ip.into()), Path(id), req.body(body).unwrap()).await;
        let code = res.status().as_u16();
        (code, String::from_utf8(to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap())
    }

    /// A body that never comes, and whether anyone tried to read it.
    fn endless() -> (Body, Arc<AtomicBool>) {
        let read = Arc::new(AtomicBool::new(false));
        let flag = read.clone();
        let stream = futures_util::stream::poll_fn(move |_| {
            flag.store(true, Ordering::Relaxed);
            std::task::Poll::<Option<Result<Bytes, std::io::Error>>>::Pending
        });
        (Body::from_stream(stream), read)
    }

    async fn until_free(slots: usize) {
        for _ in 0..1_000 {
            if READING.available_permits() == slots {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{} reading slots are free, not {slots}", READING.available_permits());
    }

    #[tokio::test]
    async fn every_refusal_looks_the_same_and_an_empty_secret_accepts_nothing() {
        let _turn = SLOTS.lock().await;
        let state = crate::state::test_state();
        let new = |name: &str, secret: Option<&str>| {
            let id = state.db.create_project(name, "/r", "main").unwrap();
            if let Some(s) = secret {
                state.db.set_webhook_secret(id, s).unwrap();
            }
            id
        };
        let (good, off, empty, unknown) = (new("good", Some("s3cret")), new("off", None), new("empty", Some("")), 999);
        let body = b"{}";
        let (right, wrong) = (sign_webhook("s3cret", body), sign_webhook("other", body));
        assert_eq!(post(&state, good, Some(&right), Body::from(&body[..])).await.0, 200, "a signed delivery works");

        let refusal = post(&state, good, Some(&wrong), Body::from(&body[..])).await;
        assert_eq!(refusal.0, 401);
        for id in [off, empty, unknown] {
            for signature in [&right, &wrong, &sign_webhook("", body), &sign_webhook("none", body)] {
                assert_eq!(post(&state, id, Some(signature), Body::from(&body[..])).await, refusal, "project {id}");
            }
        }
        for id in [good, off, empty, unknown] {
            for malformed in [None, Some(""), Some("sha256="), Some("sha256=abc"), Some(&right.replace("sha256=", "sha1=")), Some(&right.replace("sha256=", "")), Some(&format!("{right}00")), Some(&format!("sha256={}", "z".repeat(64)))] {
                assert_eq!(post(&state, id, malformed, Body::from(&body[..])).await, refusal, "{malformed:?}");
            }
        }
        // A secret that cannot be read is nobody's business either. Who knows the webhook's own is told.
        let (no_secret, no_env) = (new("no-secret", Some("s3cret")), new("no-env", Some("s3cret")));
        for (id, column) in [(no_secret, "webhook_secret"), (no_env, "env")] {
            state.db.with(|c| Ok(c.execute(&format!("UPDATE projects SET {column} = 'rhs:v1:00' WHERE id = ?1"), [id])?)).unwrap();
            assert_eq!(post(&state, id, Some(&wrong), Body::from(&body[..])).await, refusal, "{column}");
        }
        assert_eq!(post(&state, no_secret, Some(&right), Body::from(&body[..])).await, refusal);
        assert_eq!(post(&state, no_env, Some(&right), Body::from(&body[..])).await.0, 500);

        // Over the size limit, too.
        for id in [good, unknown] {
            let big = Body::from(vec![b' '; MAX_BODY + 1]);
            assert_ne!(post(&state, id, Some(&right), big).await.0, 200);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_is_only_read_for_a_well_formed_signature_and_not_for_long() {
        let _turn = SLOTS.lock().await;
        let state = crate::state::test_state();
        let good = state.db.create_project("good", "/r", "main").unwrap();
        state.db.set_webhook_secret(good, "s3cret").unwrap();
        let signature = sign_webhook("s3cret", b"{}");

        let (body, read) = endless();
        assert_eq!(post(&state, good, None, body).await.0, 401);
        assert!(!read.load(Ordering::Relaxed), "refused without looking at the body");

        // A known and an unknown project take the same time to give up on a body that never comes.
        for id in [good, 999] {
            let started = tokio::time::Instant::now();
            let (body, read) = endless();
            assert_eq!(post(&state, id, Some(&signature), body).await.0, 408);
            assert!(read.load(Ordering::Relaxed));
            assert_eq!(started.elapsed().as_secs(), BODY_TIMEOUT.as_secs(), "project {id}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_few_bodies_are_read_at_once() {
        let _turn = SLOTS.lock().await;
        let state = crate::state::test_state();
        let signature = sign_webhook("x", b"{}");
        let slow_ones = |ip: &'static str| {
            (0..BODIES / 2).map(|_| {
                let (state, signature, (body, _)) = (state.clone(), signature.clone(), endless());
                tokio::spawn(async move { post_from(ip, &state, 1, Some(&signature), body).await.0 })
            }).collect::<Vec<_>>()
        };

        // One address can only have half of them, and waits for its own before it is refused.
        let mut slow = slow_ones("198.51.100.1");
        until_free(BODIES / 2).await;
        let (body, read) = endless();
        let started = tokio::time::Instant::now();
        assert_eq!(post_from("198.51.100.1", &state, 1, Some(&signature), body).await.0, 503);
        assert!(started.elapsed() >= TURN_TIMEOUT && !read.load(Ordering::Relaxed), "after waiting for a turn");
        let started = tokio::time::Instant::now();
        assert_eq!(post(&state, 1, Some(&signature), Body::from("{}")).await.0, 401, "others are read as usual");
        assert!(started.elapsed() < Duration::from_millis(100));

        slow.extend(slow_ones("198.51.100.2"));
        until_free(0).await;
        let (body, read) = endless();
        let (code, why) = post(&state, 1, Some(&signature), body).await;
        assert_eq!(code, 503, "{why}");
        assert!(!read.load(Ordering::Relaxed), "its body was never read");
        for s in slow {
            assert_eq!(s.await.unwrap(), 408);
        }
        assert_eq!(READING.available_permits(), BODIES, "every turn is given back");
        let again = (0..BODIES / 2).map(|_| READERS.take("198.51.100.1".parse().unwrap(), BODIES / 2)).collect::<Vec<_>>();
        assert!(again.iter().all(Option::is_some), "and so is every share");
    }
}
