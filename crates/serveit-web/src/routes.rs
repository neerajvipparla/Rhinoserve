use crate::{deploy, hooks, previews};
use crate::state::AppState;
use crate::views::{self, PreviewRow, ProjectPage, ProjectRow};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::header::{COOKIE, HOST, ORIGIN, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use futures_util::Stream;
use maud::Markup;
use serde::Deserialize;
use serveit_core::models::{Project, User, status};
use serveit_core::{auth, config, util};
use std::collections::HashSet;
use std::convert::Infallible;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path as FsPath;
use std::time::{Duration, Instant};

const COOKIE_NAME: &str = "sv_session";
const SESSION_TTL: i64 = 7 * 24 * 3600;
const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(300);

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/healthz", get(|| async { "ok" }))
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/projects/new", get(new_project_page))
        .route("/projects", post(create_project))
        .route("/projects/{id}", get(project_page))
        .route("/projects/{id}/deploy", post(trigger_deploy))
        .route("/projects/{id}/settings", post(save_settings))
        .route("/projects/{id}/domains", post(save_domains))
        .route("/projects/{id}/auto-deploy", post(save_auto_deploy))
        .route("/projects/{id}/webhook/regenerate", post(regenerate_webhook))
        .route("/projects/{id}/previews/settings", post(save_preview_settings))
        .route("/projects/{id}/previews", post(create_preview))
        .route(
            "/hooks/github/{id}",
            post(hooks::github).layer(axum::extract::DefaultBodyLimit::max(hooks::MAX_BODY)),
        )
        .route("/projects/{id}/rollback/{did}", post(rollback))
        .route("/projects/{id}/delete", post(delete_project))
        .route("/projects/{id}/deploys/{did}", get(deploy_page))
        .route("/projects/{id}/deploys/{did}/stream", get(deploy_stream))
        .route("/projects/{id}/deploys/{did}/log", get(build_log))
        .route("/projects/{id}/deploys/{did}/app-log", get(app_log))
        .route("/api/v1/projects", get(api_projects))
        .route("/api/v1/projects/{id}", get(api_project))
        .route("/api/v1/projects/{id}/deploy", post(api_trigger))
        .route("/api/v1/deploys/{id}", get(api_deploy))
        .layer(axum::middleware::from_fn(guard))
        .with_state(state)
}

// ---------- errors ----------

pub enum AppError {
    NotFound,
    TooManyRequests,
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                Html(views::error_page(None, 404, "Not found.").into_string()),
            )
                .into_response(),
            Self::TooManyRequests => (
                StatusCode::TOO_MANY_REQUESTS,
                Html(views::error_page(None, 429, "Too many failed sign-ins. Try again in a few minutes.").into_string()),
            )
                .into_response(),
            Self::Internal(e) => {
                tracing::error!("request failed: {e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html(views::error_page(None, 500, "Something went wrong. Check the server log.").into_string()),
                )
                    .into_response()
            }
        }
    }
}

type Res<T = Response> = Result<T, AppError>;

fn html(m: Markup) -> Response {
    Html(m.into_string()).into_response()
}

fn html_status(code: StatusCode, m: Markup) -> Response {
    (code, Html(m.into_string())).into_response()
}

// ---------- middleware: Origin check + security headers ----------

/// Cross-site POSTs from a browser always carry an `Origin` that differs from `Host`; reject
/// them. Requests without `Origin` (curl, the CLI) pass. With `SameSite=Lax` cookies this
/// covers CSRF without per-form tokens.
async fn guard(req: Request, next: Next) -> Response {
    let unsafe_method = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if unsafe_method {
        if let Some(origin) = req.headers().get(ORIGIN) {
            let origin_host = origin
                .to_str()
                .ok()
                .and_then(|o| o.split_once("://"))
                .map(|(_, h)| h)
                .unwrap_or("");
            let host = req.headers().get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
            if origin_host.is_empty() || origin_host != host {
                return (StatusCode::FORBIDDEN, "cross-origin request refused").into_response();
            }
        }
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    res
}

// ---------- auth ----------

pub struct AuthUser(pub User);

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(COOKIE).iter().filter_map(|v| v.to_str().ok()).find_map(|line| {
        line.split(';').find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    })
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        if let Some(token) = cookie_value(&parts.headers, COOKIE_NAME) {
            if let Ok(Some(user)) = state.db.user_for_session(&auth::sha256_hex(&token)) {
                return Ok(AuthUser(user));
            }
        }
        if parts.uri.path().starts_with("/api/") {
            Err(StatusCode::UNAUTHORIZED.into_response())
        } else {
            Err(Redirect::to("/login").into_response())
        }
    }
}

fn session_cookie(state: &AppState, value: &str, max_age: i64) -> HeaderValue {
    let secure = if state.opts.secure_cookies { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}{secure}"
    ))
    .expect("cookie is ascii")
}

async fn login_page(State(state): State<AppState>, headers: HeaderMap) -> Res {
    if let Some(token) = cookie_value(&headers, COOKIE_NAME) {
        if state.db.user_for_session(&auth::sha256_hex(&token))?.is_some() {
            return Ok(Redirect::to("/").into_response());
        }
    }
    Ok(html(views::login(None, state.db.user_count()? == 0)))
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

async fn login(State(state): State<AppState>, Form(f): Form<LoginForm>) -> Res {
    let key = f.username.trim().to_lowercase();
    {
        let mut failures = state.login_failures.lock().unwrap();
        if let Some((n, since)) = failures.get(&key).copied() {
            if since.elapsed() > FAILURE_WINDOW {
                failures.remove(&key);
            } else if n >= MAX_FAILURES {
                return Err(AppError::TooManyRequests);
            }
        }
    }

    let found = state.db.user_by_name(f.username.trim())?;
    let password = f.password;
    // Argon2 is deliberately slow; keep it off the async workers. For unknown users we still
    // hash, so response time does not reveal which usernames exist.
    let (user, ok) = tokio::task::spawn_blocking(move || match found {
        Some((user, hash)) => {
            let ok = auth::verify_password(&password, &hash);
            (Some(user), ok)
        }
        None => {
            let _ = auth::hash_password(&password);
            (None, false)
        }
    })
    .await?;

    let Some(user) = user.filter(|_| ok) else {
        let mut failures = state.login_failures.lock().unwrap();
        let entry = failures.entry(key).or_insert((0, Instant::now()));
        entry.0 += 1;
        drop(failures);
        return Ok(html_status(
            StatusCode::UNAUTHORIZED,
            views::login(Some("Wrong username or password."), false),
        ));
    };

    state.login_failures.lock().unwrap().remove(&key);
    let token = auth::new_token();
    state.db.create_session(&auth::sha256_hex(&token), user.id, SESSION_TTL)?;
    let mut res = Redirect::to("/").into_response();
    res.headers_mut().insert(SET_COOKIE, session_cookie(&state, &token, SESSION_TTL));
    Ok(res)
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Res {
    if let Some(token) = cookie_value(&headers, COOKIE_NAME) {
        state.db.delete_session(&auth::sha256_hex(&token))?;
    }
    let mut res = Redirect::to("/login").into_response();
    res.headers_mut().insert(SET_COOKIE, session_cookie(&state, "", 0));
    Ok(res)
}

// ---------- pages ----------

fn host_of(headers: &HeaderMap) -> String {
    let host = headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
    // Strip the dashboard's own port; bracketed IPv6 literals keep their brackets.
    match host.rfind(':') {
        Some(i) if !host[i..].contains(']') => host[..i].to_string(),
        _ => host.to_string(),
    }
}

async fn dashboard(State(state): State<AppState>, AuthUser(user): AuthUser, headers: HeaderMap) -> Res {
    let mut rows = Vec::new();
    for project in state.db.list_top_level_projects()? {
        let current = match project.current_deploy_id {
            Some(id) => state.db.get_deploy(id)?,
            None => None,
        };
        let latest = state.db.list_deploys(project.id, 1)?.into_iter().next();
        let domains = state.db.project_domains(project.id)?;
        let previews = state.db.previews_of(project.id)?.len();
        rows.push(ProjectRow { project, current, latest, domains, previews });
    }
    Ok(html(views::dashboard(
        &user.username,
        &rows,
        &host_of(&headers),
        state.opts.proxy_bind.map(|a| a.port()),
    )))
}

async fn new_project_page(AuthUser(user): AuthUser) -> Res {
    Ok(html(views::new_project(&user.username, None, "", "", "main")))
}

#[derive(Deserialize)]
struct NewProject {
    name: String,
    repo_url: String,
    branch: String,
}

async fn create_project(State(state): State<AppState>, AuthUser(user): AuthUser, Form(f): Form<NewProject>) -> Res {
    let (name, repo, branch) = (f.name.trim(), f.repo_url.trim(), f.branch.trim());
    let invalid = util::validate_name(name)
        .and_then(|_| util::validate_repo_url(repo))
        .and_then(|_| util::validate_branch(branch))
        .err()
        .map(str::to_string)
        .or_else(|| state.db.create_project(name, repo, branch).err().map(|e| e.to_string()));
    match invalid {
        Some(msg) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            views::new_project(&user.username, Some(&msg), name, repo, branch),
        )),
        None => {
            let id = state
                .db
                .list_projects()?
                .into_iter()
                .find(|p| p.name == name)
                .map(|p| p.id)
                .ok_or(AppError::NotFound)?;
            Ok(Redirect::to(&format!("/projects/{id}")).into_response())
        }
    }
}

/// Render a project's page, optionally with an error message and a status code.
fn render_project(
    state: &AppState,
    user: &User,
    p: &Project,
    headers: &HeaderMap,
    error: Option<&str>,
) -> Res<Markup> {
    let deploys = state.db.list_deploys(p.id, 30)?;
    let domains = state.db.project_domains(p.id)?;
    let rollbackable: HashSet<i64> = deploys
        .iter()
        .filter(|d| {
            d.status == status::SUPERSEDED
                && d.plan.is_some()
                && state.paths.release_dir(p.id, d.id).is_dir()
        })
        .map(|d| d.id)
        .collect();
    let parent = match p.parent_id {
        Some(pid) => state.db.get_project(pid)?,
        None => None,
    };
    let mut preview_rows = Vec::new();
    for preview in state.db.previews_of(p.id)? {
        let latest = state.db.list_deploys(preview.id, 1)?.into_iter().next();
        let live_port = match preview.current_deploy_id {
            Some(id) => state.db.get_deploy(id)?.filter(|d| d.status == status::LIVE).and_then(|d| d.port),
            None => None,
        };
        let domains = state.db.project_domains(preview.id)?;
        preview_rows.push(PreviewRow { project: preview, latest, live_port, domains });
    }
    let scheme = if state.opts.secure_cookies { "https" } else { "http" };
    let raw_host = headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
    let hook_url = format!("{scheme}://{raw_host}/hooks/github/{}", p.id);
    Ok(views::project(&ProjectPage {
        user: &user.username,
        project: p,
        deploys: &deploys,
        domains: &domains,
        rollbackable: &rollbackable,
        host: &host_of(headers),
        proxy_port: state.opts.proxy_bind.map(|a| a.port()),
        error,
        parent: parent.as_ref(),
        previews: &preview_rows,
        hook_url: &hook_url,
        poll_secs: state.opts.poll_interval.map(|d| d.as_secs()),
    }))
}

async fn project_page(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    Ok(html(render_project(&state, &user, &p, &headers, None)?))
}

async fn trigger_deploy(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>) -> Res {
    let did = deploy::trigger(&state, id, "manual").await.map_err(|_| AppError::NotFound)?;
    Ok(Redirect::to(&format!("/projects/{id}/deploys/{did}")).into_response())
}

#[derive(Deserialize)]
struct Settings {
    branch: String,
    env: String,
}

async fn save_settings(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<Settings>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let branch = f.branch.trim();
    // Browsers submit textareas with CRLF; keep the stored text LF-only.
    let env = f.env.replace("\r\n", "\n");
    let invalid = util::validate_branch(branch)
        .err()
        .map(str::to_string)
        .or_else(|| config::parse_env(&env).err());
    if let Some(msg) = invalid {
        return Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&msg))?,
        ));
    }
    state.db.update_project_settings(id, branch, &env)?;
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

#[derive(Deserialize)]
struct DomainsForm {
    domains: String,
}

async fn save_domains(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<DomainsForm>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let mut parsed = f
        .domains
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(util::normalize_domain)
        .collect::<Result<Vec<_>, _>>();
    if let Ok(domains) = &mut parsed {
        domains.sort();
        domains.dedup();
        if let Some(clash) = domains.iter().find(|d| Some(*d) == state.opts.dashboard_host.as_ref()) {
            parsed = Err(format!("`{clash}` is the dashboard's own hostname"));
        }
    }
    let saved = parsed.and_then(|domains| {
        state.db.set_project_domains(id, &domains).map_err(|e| e.to_string())
    });
    match saved {
        Err(msg) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&msg))?,
        )),
        Ok(()) => {
            deploy::sync_hosts(&state)?;
            Ok(Redirect::to(&format!("/projects/{id}")).into_response())
        }
    }
}

async fn rollback(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, did)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    match deploy::rollback(&state, id, did).await {
        Ok(()) => Ok(Redirect::to(&format!("/projects/{id}")).into_response()),
        Err(e) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&format!("{e:#}")))?,
        )),
    }
}

async fn delete_project(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>) -> Res {
    let parent = state.db.get_project(id)?.and_then(|p| p.parent_id);
    deploy::delete_project(&state, id).await?;
    let back = match parent {
        Some(parent_id) => format!("/projects/{parent_id}"),
        None => "/".to_string(),
    };
    Ok(Redirect::to(&back).into_response())
}

/// Auto-deploy and previews belong to production projects, not to previews.
fn parent_project(state: &AppState, id: i64) -> Res<Project> {
    state
        .db
        .get_project(id)?
        .filter(|p| p.parent_id.is_none())
        .ok_or(AppError::NotFound)
}

#[derive(Deserialize)]
struct AutoDeployForm {
    /// An unchecked checkbox sends nothing and a checked one sends "on", so this is not a bool.
    auto_deploy: Option<String>,
}

async fn save_auto_deploy(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>, Form(f): Form<AutoDeployForm>) -> Res {
    let p = parent_project(&state, id)?;
    let enabled = f.auto_deploy.is_some();
    state.db.set_auto_deploy(id, enabled)?;
    if enabled && p.webhook_secret.is_none() {
        state.db.set_webhook_secret(id, &auth::new_token())?;
    }
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

async fn regenerate_webhook(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>) -> Res {
    parent_project(&state, id)?;
    state.db.set_webhook_secret(id, &auth::new_token())?;
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

#[derive(Deserialize)]
struct PreviewSettingsForm {
    previews_enabled: Option<String>,
    preview_domain: String,
    max_previews: String,
    preview_env: String,
    preview_inherit_env: Option<String>,
}

async fn save_preview_settings(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<PreviewSettingsForm>,
) -> Res {
    let p = parent_project(&state, id)?;
    let env = f.preview_env.replace("\r\n", "\n");
    let domain = match f.preview_domain.trim() {
        "" => Ok(None),
        d => util::normalize_domain(d).map(Some),
    };
    let max = f
        .max_previews
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (1..=20).contains(n))
        .ok_or_else(|| "keep between 1 and 20 previews".to_string());
    let checked = domain
        .and_then(|d| max.map(|m| (d, m)))
        .and_then(|(d, m)| config::parse_env(&env).map(|_| (d, m)));
    match checked {
        Err(msg) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&msg))?,
        )),
        Ok((domain, max)) => {
            state.db.set_preview_settings(
                id,
                f.previews_enabled.is_some(),
                domain.as_deref(),
                max,
                &env,
                f.preview_inherit_env.is_some(),
            )?;
            Ok(Redirect::to(&format!("/projects/{id}")).into_response())
        }
    }
}

#[derive(Deserialize)]
struct BranchForm {
    branch: String,
}

/// Build any branch on demand as a preview, whether or not previews are switched on.
async fn create_preview(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<BranchForm>,
) -> Res {
    let p = parent_project(&state, id)?;
    let branch = f.branch.trim();
    let created = previews::create(&state, &p, branch);
    let (preview, evict) = match created {
        Ok(ok) => ok,
        Err(e) => {
            return Ok(html_status(
                StatusCode::BAD_REQUEST,
                render_project(&state, &user, &p, &headers, Some(&format!("{e:#}")))?,
            ))
        }
    };
    let deploy_id = deploy::trigger(&state, preview.id, "manual").await?;
    previews::spawn_delete(&state, evict);
    Ok(Redirect::to(&format!("/projects/{}/deploys/{deploy_id}", preview.id)).into_response())
}

async fn deploy_page(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, did)): Path<(i64, i64)>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let d = state.db.get_deploy(did)?.filter(|d| d.project_id == id).ok_or(AppError::NotFound)?;
    Ok(html(views::deploy_page(&user.username, &p, &d)))
}

// ---------- logs ----------

/// Read up to 64 KiB from `offset`, advancing it only past complete UTF-8 so a multi-byte
/// character split across two reads is not mangled.
fn read_chunk(path: &FsPath, offset: &mut u64) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    if f.seek(SeekFrom::Start(*offset)).is_err() {
        return String::new();
    }
    let mut buf = vec![0u8; 64 * 1024];
    let n = f.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    let keep = match std::str::from_utf8(&buf) {
        Ok(_) => n,
        Err(e) if e.error_len().is_some() => n,
        Err(e) => e.valid_up_to(),
    };
    *offset += keep as u64;
    String::from_utf8_lossy(&buf[..keep]).into_owned()
}

async fn deploy_stream(
    State(state): State<AppState>,
    _u: AuthUser,
    Path((id, did)): Path<(i64, i64)>,
) -> Res<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    state.db.get_deploy(did)?.filter(|d| d.project_id == id).ok_or(AppError::NotFound)?;
    let log = state.paths.build_log(id, did);
    let db = state.db.clone();
    let stream = async_stream::stream! {
        let mut offset = 0u64;
        let mut last_status = String::new();
        loop {
            // Read the status *before* the log: a terminal status means every log line was
            // written already, so an empty read after it really is the end.
            let current = db.get_deploy(did).ok().flatten().map(|d| d.status).unwrap_or_else(|| status::FAILED.into());
            let chunk = read_chunk(&log, &mut offset);
            if !chunk.is_empty() {
                yield Ok(Event::default().data(serde_json::to_string(&chunk).unwrap_or_default()));
            }
            if current != last_status {
                yield Ok(Event::default().event("status").data(serde_json::to_string(&current).unwrap_or_default()));
                last_status = current.clone();
            }
            if status::is_terminal(&current) && chunk.is_empty() {
                yield Ok(Event::default().event("done").data("{}"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

fn text(body: String) -> Response {
    ([("content-type", "text/plain; charset=utf-8")], body).into_response()
}

/// Last 1 MiB of a log file as plain text.
fn tail(path: &FsPath) -> String {
    const MAX: u64 = 1 << 20;
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(MAX)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

async fn build_log(State(state): State<AppState>, _u: AuthUser, Path((id, did)): Path<(i64, i64)>) -> Res {
    state.db.get_deploy(did)?.filter(|d| d.project_id == id).ok_or(AppError::NotFound)?;
    Ok(text(tail(&state.paths.build_log(id, did))))
}

async fn app_log(State(state): State<AppState>, _u: AuthUser, Path((id, did)): Path<(i64, i64)>) -> Res {
    state.db.get_deploy(did)?.filter(|d| d.project_id == id).ok_or(AppError::NotFound)?;
    Ok(text(tail(&state.paths.app_log(id, did))))
}

// ---------- JSON API ----------

async fn api_projects(State(state): State<AppState>, _u: AuthUser) -> Res<Json<Vec<serveit_core::models::Project>>> {
    Ok(Json(state.db.list_projects()?))
}

async fn api_project(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>) -> Res<Json<serde_json::Value>> {
    let project = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let deploys = state.db.list_deploys(id, 30)?;
    Ok(Json(serde_json::json!({ "project": project, "deploys": deploys })))
}

async fn api_trigger(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>) -> Res<Json<serde_json::Value>> {
    let did = deploy::trigger(&state, id, "api").await.map_err(|_| AppError::NotFound)?;
    Ok(Json(serde_json::json!({ "deploy_id": did })))
}

async fn api_deploy(State(state): State<AppState>, _u: AuthUser, Path(id): Path<i64>) -> Res<Json<serveit_core::models::Deploy>> {
    Ok(Json(state.db.get_deploy(id)?.ok_or(AppError::NotFound)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cookies() {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, HeaderValue::from_static("a=1; sv_session=abc; b=2"));
        assert_eq!(cookie_value(&h, "sv_session").as_deref(), Some("abc"));
        assert_eq!(cookie_value(&h, "missing"), None);
    }

    #[test]
    fn strips_port_from_host() {
        let mut h = HeaderMap::new();
        h.insert(HOST, HeaderValue::from_static("example.com:8080"));
        assert_eq!(host_of(&h), "example.com");
        h.insert(HOST, HeaderValue::from_static("[::1]:8080"));
        assert_eq!(host_of(&h), "[::1]");
        h.insert(HOST, HeaderValue::from_static("localhost"));
        assert_eq!(host_of(&h), "localhost");
    }

    #[test]
    fn chunks_respect_utf8_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        let bytes = "héllo".as_bytes();
        std::fs::write(&path, &bytes[..2]).unwrap(); // 'h' + first byte of 'é'
        let mut off = 0;
        assert_eq!(read_chunk(&path, &mut off), "h");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_chunk(&path, &mut off), "éllo");
    }
}
