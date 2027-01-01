//! The parts of the JSON API that only programs use, and the shape of its errors. Every route is listed
//! in `docs/API.md`, and `routes.rs` says which handler has it.

use crate::routes::{AppError, ClientIp, LogQuery, Res, env_key_changes, log_of, log_was_deleted};
use crate::state::AppState;
use crate::tokens::ApiAuth;
use crate::{deploy, logs::Follower};
use axum::Json;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rhinoserve_core::config;
use rhinoserve_core::models::{Project, status};
use rhinoserve_core::sql::SqlError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

// ---------- errors ----------

/// What an [`AppError`] says, carried beside its HTML page.
#[derive(Clone)]
pub struct Message(pub String);

fn code_for(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        405 => "method_not_allowed",
        408 => "timeout",
        409 => "conflict",
        413 => "too_large",
        429 => "rate_limited",
        503 => "unavailable",
        507 => "no_space",
        s if s >= 500 => "server_error",
        _ => "bad_request",
    }
}

/// Every error under `/api/` is `{"error": "...", "code": "..."}`, whatever made it: a handler, an
/// extractor, the router or the guard.
pub async fn json_errors(req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    let res = next.run(req).await;
    let status = res.status();
    if !api || !(status.is_client_error() || status.is_server_error()) {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let text = to_bytes(body, 64 << 10).await.unwrap_or_default();
    let mut error = serde_json::from_slice::<Value>(&text).ok().filter(|v| v["error"].is_string()).unwrap_or_else(|| {
        let plain = parts.headers.get(header::CONTENT_TYPE).is_some_and(|t| t.as_bytes().starts_with(b"text/plain"));
        let message = match parts.extensions.get::<Message>() {
            Some(Message(message)) => message.clone(),
            None if plain && !text.is_empty() => String::from_utf8_lossy(&text).into_owned(),
            None => status.canonical_reason().unwrap_or("the request failed").to_lowercase(),
        };
        json!({ "error": message })
    });
    if error["code"].is_null() {
        error["code"] = code_for(status).into();
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
    Response::from_parts(parts, Body::from(error.to_string()))
}

fn refuse(status: StatusCode, code: &str, message: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": message.to_string(), "code": code }))).into_response()
}

// ---------- logs ----------

#[derive(Deserialize)]
pub struct Cursor {
    cursor: Option<String>,
}

/// What was written since `cursor`, at most 64 KB, and the cursor to ask with next.
fn page(path: &std::path::Path, cursor: Option<&str>, first: u64, hide: bool) -> (String, String) {
    let (mut log, moved) = match cursor.filter(|c| !c.is_empty()) {
        Some(cursor) => Follower::resume(path, cursor, hide),
        // The start of the newest part, or the whole log.
        None if first == u64::MAX => Follower::resume(path, "", hide),
        None => (Follower::new(path, first), false),
    };
    let note = if moved && cursor.is_some_and(|c| !c.is_empty()) { crate::logs::ROTATED_MARKER } else { "" };
    let data = format!("{note}{}", log.read());
    (data, log.cursor())
}

/// `GET /api/v1/deploys/{id}/log`: the build log, from `cursor` on.
pub async fn build_log(State(state): State<AppState>, auth: ApiAuth, Path(id): Path<i64>, Query(q): Query<Cursor>) -> Res {
    // The status first: if it says the deploy is over, then every line of it is in the log already.
    let deploy = state.db.get_deploy(id)?.ok_or(AppError::NotFound)?;
    let path = state.paths.build_log(deploy.project_id, id);
    let hide = auth.token.as_ref().is_some_and(|t| t.project_id.is_some());
    let (mut data, cursor) = page(&path, q.cursor.as_deref(), u64::MAX, hide);
    if q.cursor.as_deref().is_none_or(str::is_empty)
        && let Some(note) = log_was_deleted(&path, &state.db, id)
    {
        data = note;
    }
    let done = status::is_terminal(&deploy.status) && (data.is_empty() || cursor.is_empty());
    Ok(Json(json!({ "deploy_id": id, "status": deploy.status, "data": data, "cursor": cursor, "done": done })).into_response())
}

/// `GET /api/v1/projects/{id}/logs`: what the app wrote, from `cursor` on. Without `deploy=` it is the
/// release that is live, so `deploy_id` changes when another one goes live: then ask without a cursor.
pub async fn app_log(State(state): State<AppState>, _auth: ApiAuth, Path(id): Path<i64>, Query(q): Query<LogQuery>, Query(c): Query<Cursor>) -> Res {
    let project = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let Some(log) = log_of(&state, &project, &q)? else {
        // Something was asked for that is not there, as opposed to a project without any deploy.
        if q.deploy.is_some() || q.worker.is_some() || q.run.is_some() {
            return Err(AppError::NotFound);
        }
        return Ok(Json(json!({ "deploy_id": null, "data": "", "cursor": "" })).into_response());
    };
    let (data, cursor) = page(&log.path, c.cursor.as_deref(), 64 << 10, false);
    Ok(Json(json!({ "deploy_id": log.deploy.id, "data": data, "cursor": cursor })).into_response())
}

// ---------- variables ----------

/// The project whose variables a request is about. A preview has none of its own.
fn with_variables(state: &AppState, id: i64) -> Res<Result<Project, Response>> {
    let project = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if project.parent_id.is_some() {
        return Ok(Err(refuse(StatusCode::BAD_REQUEST, "preview", "a preview has no variables of its own. Use the project it belongs to")));
    }
    project.secrets_ok()?;
    Ok(Ok(project))
}

#[derive(Deserialize)]
pub struct EnvQuery {
    #[serde(default)]
    values: bool,
}

/// `GET /api/v1/projects/{id}/env`: the names, and with `?values=true` the values too.
pub async fn env_list(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>, Query(q): Query<EnvQuery>) -> Res {
    let project = match with_variables(&state, id)? {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    let variables: BTreeMap<String, String> = config::parse_env(&project.env).map_err(anyhow::Error::msg)?.into_iter().collect();
    if q.values {
        state.audit(&auth.actor(), &ip, "project.env.read", &project.name, "values");
    }
    let variables: Vec<Value> = variables.into_iter().map(|(name, value)| if q.values { json!({ "name": name, "value": value }) } else { json!({ "name": name }) }).collect();
    Ok(Json(json!({ "variables": variables })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvChange {
    #[serde(default)]
    set: BTreeMap<String, String>,
    #[serde(default)]
    unset: Vec<String>,
}

/// The line that stores one variable, in the form [`config::parse_env`] reads back unchanged.
fn env_line(name: &str, value: &str) -> Result<String, String> {
    let valid = !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        // Not echoed: a value sent as a name must not end up in a message or a log.
        return Err("a variable's name is letters, digits and _, and does not start with a digit".into());
    }
    if value.contains(['\n', '\r', '\0']) {
        return Err(format!("the value of {name} has a line break in it, which a variable here cannot hold. Encode it, for example with base64"));
    }
    let plain = format!("{name}={value}");
    let same = config::parse_env(&plain).is_ok_and(|read| read == [(name.to_string(), value.to_string())]);
    // Spaces at an end, or quotes around it, survive inside one more pair of quotes.
    Ok(if same { plain } else { format!("{name}=\"{value}\"") })
}

/// The stored text with some variables set and others removed. Comments and the order stay.
fn edit_env(text: &str, change: &EnvChange) -> Result<String, String> {
    let mut new: BTreeMap<&str, String> = change.set.iter().map(|(k, v)| Ok((k.as_str(), env_line(k, v)?))).collect::<Result<_, String>>()?;
    let mut lines = Vec::new();
    for line in text.lines() {
        let name = line.trim().split_once('=').map(|(name, _)| name.trim()).filter(|_| !line.trim().starts_with('#'));
        match name {
            Some(name) if change.unset.iter().any(|u| u == name) => {}
            Some(name) if change.set.contains_key(name) => lines.extend(new.remove(name)),
            _ => lines.push(line.to_string()),
        }
    }
    lines.extend(new.into_values());
    Ok(lines.join("\n"))
}

/// `POST /api/v1/projects/{id}/env`. The app sees it from its next start.
pub async fn env_change(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>, Json(change): Json<EnvChange>) -> Res {
    // Reading and writing must not be split by another change. Nothing here waits.
    // ponytail: one lock for all projects; a change takes milliseconds.
    static CHANGING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    let project = match with_variables(&state, id)? {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    if change.unset.iter().any(|name| change.set.contains_key(name)) {
        return Ok(refuse(StatusCode::BAD_REQUEST, "bad_request", "a variable cannot be set and removed at the same time"));
    }
    let env = match edit_env(&project.env, &change).and_then(|env| config::parse_env(&env).map(|_| env)) {
        Ok(env) => env,
        Err(why) => return Ok(refuse(StatusCode::BAD_REQUEST, "bad_request", why)),
    };
    let parse = |text: &str| config::parse_env(text).unwrap_or_default().into_iter().collect::<BTreeMap<_, _>>();
    let (before, after) = (parse(&project.env), parse(&env));
    let added: Vec<_> = after.keys().filter(|k| !before.contains_key(*k)).collect();
    let changed: Vec<_> = after.iter().filter(|(k, v)| before.get(*k).is_some_and(|old| old != *v)).map(|(k, _)| k).collect();
    let removed: Vec<_> = before.keys().filter(|k| !after.contains_key(*k)).collect();
    if !(added.is_empty() && changed.is_empty() && removed.is_empty()) {
        state.db.update_project_settings(id, &project.branch, &env)?;
        state.audit(&auth.actor(), &ip, "project.settings", &project.name, &env_key_changes(&project.env, &env));
    }
    Ok(Json(json!({ "added": added, "changed": changed, "removed": removed })).into_response())
}

// ---------- rollback, stop, start ----------

/// What can be done to a project's release, if nothing else is being done to it. A deploy holds the
/// project while it builds, which can take many minutes: better to say so than to leave a caller waiting.
fn ready(state: &AppState, id: i64) -> Res<Result<Project, Response>> {
    let project = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if state.project_lock(id).try_lock().is_err() {
        return Ok(Err(refuse(StatusCode::CONFLICT, "busy", "a deploy, rollback or stop of this project is at work. Try again when it has ended")));
    }
    Ok(Ok(project))
}

/// Why it was not done. Trouble with the database is the server's own, and answered as such.
fn not_possible(why: anyhow::Error) -> Res {
    if why.chain().any(|cause| matches!(cause.downcast_ref(), Some(e) if !matches!(e, SqlError::Unreadable(_)))) {
        return Err(why.into());
    }
    Ok(refuse(StatusCode::CONFLICT, "not_possible", format!("{why:#}")))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Rollback {
    /// Without it, the release that was live before this one.
    deploy_id: Option<i64>,
}

/// `POST /api/v1/projects/{id}/rollback`. Answers once the old release is live again.
pub async fn rollback(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>, body: Bytes) -> Res {
    let wanted: Rollback = match serde_json::from_slice(if body.is_empty() { b"{}" } else { &body }) {
        Ok(wanted) => wanted,
        Err(e) => return Ok(refuse(StatusCode::BAD_REQUEST, "bad_request", format!("the body must be {{}} or {{\"deploy_id\": 7}}: {e}"))),
    };
    let project = match ready(&state, id)? {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    let before = |d: i64| project.current_deploy_id.is_none_or(|current| d < current);
    let previous = || {
        let releases = state.db.runnable_deploys(id)?;
        let kept = releases.iter().filter(|d| d.status == status::SUPERSEDED && before(d.id) && state.paths.release_dir(id, d.id).is_dir());
        // The one that was live last, and not the newest: that one may have been rolled back from.
        anyhow::Ok(kept.max_by_key(|d| (d.finished_at, d.id)).map(|d| d.id))
    };
    let target = match wanted.deploy_id {
        Some(target) => target,
        None => match previous()? {
            Some(target) => target,
            None => return Ok(refuse(StatusCode::CONFLICT, "not_possible", "there is no earlier release to go back to")),
        },
    };
    if let Err(e) = deploy::rollback(&state, id, target).await {
        return not_possible(e);
    }
    state.audit(&auth.actor(), &ip, "deploy.rollback", &project.name, &format!("back to deploy {target}"));
    Ok(Json(json!({ "deploy_id": target, "status": status::LIVE })).into_response())
}

/// `POST /api/v1/projects/{id}/stop`. Stopping what is stopped is not an error.
pub async fn stop(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    let project = match ready(&state, id)? {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    let current = match project.current_deploy_id {
        Some(current) => state.db.get_deploy(current)?,
        None => None,
    };
    let Some(current) = current else {
        return Ok(refuse(StatusCode::CONFLICT, "not_possible", "nothing has been deployed yet, so there is nothing to stop"));
    };
    let already = current.status == status::STOPPED;
    if already {
        // One that stopped because it failed would be tried again after a restart.
        state.db.mark_stopped(current.id, None)?;
    } else if let Err(e) = deploy::stop_project(&state, id).await {
        return not_possible(e);
    }
    if !already {
        let kind = if project.parent_id.is_some() { "preview.stop" } else { "project.stop" };
        state.audit(&auth.actor(), &ip, kind, &project.name, "");
    }
    Ok(Json(json!({ "deploy_id": current.id, "status": status::STOPPED, "already": already })).into_response())
}

async fn run_again(state: AppState, auth: ApiAuth, ip: String, id: i64, restart: bool) -> Res {
    let project = match ready(&state, id)? {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    let is = |wanted: &str| match project.current_deploy_id {
        Some(current) => anyhow::Ok(state.db.get_deploy(current)?.is_some_and(|d| d.status == wanted)),
        None => Ok(false),
    };
    let was_live = is(status::LIVE)?;
    let started = match deploy::start(&state, id, restart).await {
        Ok(started) => started,
        // Not a refusal: the app ran before this, and does not now.
        Err(e) if was_live && is(status::STOPPED)? => {
            state.audit(&auth.actor(), &ip, "project.restart", &project.name, "it did not start again, so it is stopped");
            let next = format!("See `rhinoserve logs {0}`. Then put right what is wrong and run `rhinoserve start {0}`, or go back with `rhinoserve rollback {0}`", project.name);
            return Ok(refuse(StatusCode::CONFLICT, "stopped", format!("{} is stopped now, because it did not start again: {e:#}. {next}", project.name)));
        }
        Err(e) => return not_possible(e),
    };
    if started {
        let kind = if restart { "project.restart" } else { "project.start" };
        state.audit(&auth.actor(), &ip, kind, &project.name, "");
    }
    Ok(Json(json!({ "deploy_id": project.current_deploy_id, "status": status::LIVE, "already": !started })).into_response())
}

/// `POST /api/v1/projects/{id}/start`.
pub async fn start(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    run_again(state, auth, ip, id, false).await
}

/// `POST /api/v1/projects/{id}/restart`.
pub async fn restart(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    run_again(state, auth, ip, id, true).await
}
