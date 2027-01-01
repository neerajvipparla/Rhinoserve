use crate::logs::Follower;
use crate::alerts::{self, AlertSettings};
use crate::{account, deploy, hooks, previews, setup, ui};
use crate::state::AppState;
use crate::tokens::{self, ApiAuth};
use crate::views::{self, AlertsPage, DashboardPage, PreviewRow, ProjectPage, ProjectRow, ResourceView, Summary, SystemPage, UptimeView};
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Query, Request, State};
use axum::http::header::{COOKIE, HOST, ORIGIN, RETRY_AFTER, SET_COOKIE};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use futures_util::Stream;
use maud::Markup;
use serde::Deserialize;
use rhinoserve_core::models::{Project, RequestTotals, User, status};
use rhinoserve_core::auth::{self, Limit};
use rhinoserve_core::sql::SqlError;
use rhinoserve_core::store::CredentialsChanged;
use rhinoserve_core::{config, util};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path as FsPath;
use std::time::{Duration, Instant};

use rhinoserve_proxy::SESSION_COOKIE as COOKIE_NAME;
const SESSION_TTL: i64 = 7 * 24 * 3600;

/// Wrong passwords allowed in a period, for one user name from one address...
const MAX_FAILURES: u32 = 5;
/// ...and for one address whatever the names.
const MAX_FAILURES_PER_ADDRESS: u32 = 60;
const FAILURE_WINDOW: Duration = Duration::from_secs(300);
/// Wrong two-factor codes allowed for one user, from anywhere: trying them takes the password, so
/// nobody else can use these up.
const MAX_CODES: u32 = 10;
const CODE_WINDOW: Duration = Duration::from_secs(3600);
/// How long after the password the two-factor code may be entered.
const CODE_TTL: i64 = 300;
/// Sign-in forms are small, and anyone can send them.
const SIGN_IN_BODY: usize = 16 * 1024;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/v1/caddy/ask", get(crate::caddy::ask))
        .route("/setup", get(setup::page_get).post(setup::create_owner).layer(DefaultBodyLimit::max(SIGN_IN_BODY)))
        .route("/setup/skip", get(setup::back).post(setup::skip))
        .route("/setup/finish", get(setup::back).post(setup::finish))
        .route("/setup/domain", get(setup::back).post(setup::domain))
        .route("/setup/key", get(setup::back).post(setup::show_key))
        .route("/setup/key/saved", get(setup::back).post(setup::key_saved))
        .route("/setup/project", get(setup::back).post(setup::project))
        .route("/setup/address", get(setup::back).post(setup::address))
        .route("/setup/database", get(setup::back).post(setup::database))
        .route("/setup/deploy", get(setup::back).post(setup::deploy))
        .route("/login", get(login_page).post(login).layer(DefaultBodyLimit::max(SIGN_IN_BODY)))
        .route("/login/code", post(login_code).layer(DefaultBodyLimit::max(SIGN_IN_BODY)))
        .route("/logout", post(logout))
        .route("/projects/new", get(new_project_page))
        .route("/projects", post(create_project))
        .route("/projects/{id}", get(project_page))
        .route("/projects/{id}/deploy", post(trigger_deploy))
        .route("/projects/{id}/settings", post(save_settings))
        .route("/projects/{id}/source", post(crate::source_ui::save))
        .route("/projects/{id}/doppler", post(save_doppler))
        .route("/projects/{id}/commands", post(save_commands))
        .route("/projects/{id}/background", get(crate::background_ui::page_get).post(crate::background_ui::save))
        .route("/projects/{id}/folders/delete", post(crate::background_ui::delete_folder))
        .route("/projects/{id}/jobs/run", post(crate::background_ui::run_job))
        .route("/projects/{id}/public-port", post(save_public_port))
        .route("/projects/{id}/domains", post(save_domains))
        .route("/projects/{id}/auto-deploy", post(save_auto_deploy))
        .route("/projects/{id}/webhook/regenerate", post(regenerate_webhook))
        .route("/projects/{id}/previews/settings", post(save_preview_settings))
        .route("/projects/{id}/previews", post(create_preview))
        .route(
            "/hooks/github/{id}",
            post(hooks::github).layer(DefaultBodyLimit::max(hooks::MAX_BODY)),
        )
        .route("/projects/{id}/rollback/{did}", post(rollback))
        .route("/projects/{id}/stop", post(stop_project))
        .route("/projects/{id}/delete", post(delete_project))
        .route("/projects/{id}/deploys/{did}", get(deploy_page))
        .route("/projects/{id}/deploys/{did}/cancel", post(cancel_deploy))
        .route("/projects/{id}/deploys/{did}/stream", get(deploy_stream))
        .route("/projects/{id}/deploys/{did}/log", get(build_log))
        .route("/projects/{id}/deploys/{did}/app-log", get(app_log))
        .route("/api/v1/projects", get(api_projects))
        .route("/api/v1/projects/{id}", get(api_project))
        .route("/api/v1/projects/{id}/deploy", post(api_trigger))
        // It counts for itself, and never holds more than a piece in memory.
        .route("/api/v1/projects/{id}/upload", post(crate::uploads::upload).layer(DefaultBodyLimit::disable()))
        .route("/api/v1/deploys/{id}", get(api_deploy))
        .route("/api/v1/deploys/{id}/log", get(crate::api::build_log))
        .route("/api/v1/projects/{id}/logs", get(crate::api::app_log))
        .route("/api/v1/projects/{id}/env", get(crate::api::env_list).post(crate::api::env_change))
        .route("/api/v1/projects/{id}/rollback", post(crate::api::rollback))
        .route("/api/v1/projects/{id}/stop", post(crate::api::stop))
        .route("/api/v1/projects/{id}/start", post(crate::api::start))
        .route("/api/v1/projects/{id}/restart", post(crate::api::restart))
        .route("/projects/{id}/logs", get(app_log_page))
        .route("/projects/{id}/logs/stream", get(app_log_stream))
        .route("/static/app.css", get(async || static_file("text/css; charset=utf-8", crate::ui::CSS)))
        .route("/static/logo.svg", get(async || static_file("image/svg+xml", crate::ui::LOGO)))
        .route("/api/v1/proxy/stats", get(api_proxy_stats))
        .route("/system", get(system_page))
        .route("/api/v1/system/metrics", get(api_system_metrics))
        .route("/api/v1/server", get(crate::fit::api))
        .route("/api/v1/projects/{id}/metrics", get(api_project_metrics))
        .route("/api/v1/projects/{id}/routes", get(api_project_routes))
        .route("/alerts", get(alerts_page))
        .route("/https", get(crate::https_ui::page_get))
        .route("/https/install", post(crate::https_ui::install))
        .route("/https/enable", post(crate::https_ui::enable))
        .route("/https/disable", post(crate::https_ui::disable))
        .route("/https/dashboard", post(crate::https_ui::dashboard))
        .route("/https/check", post(crate::https_ui::check))
        .route("/api/v1/https", get(crate::https_ui::api_status))
        .route("/alerts/settings", post(save_alert_settings))
        .route("/alerts/test", post(send_test_alert))
        .route("/alerts/secret", post(regenerate_alert_secret))
        .route("/alerts/webhook/remove", post(remove_alert_webhook))
        .route("/api/v1/alerts", get(api_alerts))
        .route("/api/v1/projects/{id}/uptime", get(api_uptime))
        .route("/account", get(account::page_get))
        .route("/account/password", post(account::change_password))
        .route("/account/two-factor/start", post(account::start_two_factor))
        .route("/account/two-factor/confirm", post(account::confirm_two_factor))
        .route("/account/two-factor/disable", post(account::disable_two_factor))
        .route("/account/two-factor/recovery-codes", post(account::new_recovery_codes))
        .route("/account/tokens", post(account::create_token))
        .route("/account/tokens/{id}/revoke", post(account::revoke_token))
        .route("/audit", get(audit_page))
        .route("/api/v1/audit", get(api_audit))
        .layer(axum::middleware::from_fn_with_state(state.clone(), guard))
        // Outside the guard, so that what it refuses under /api/ is JSON as well.
        .layer(axum::middleware::from_fn(crate::api::json_errors))
        .with_state(state)
}

// ---------- errors ----------

pub enum AppError {
    NotFound,
    TooManyRequests,
    /// The queue of password checks is full.
    Busy,
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

impl AppError {
    /// What went wrong, for the API. The dashboard shows a page that says it.
    fn message(&self) -> String {
        match self {
            Self::NotFound => "there is nothing at this address. It may have been deleted".into(),
            Self::TooManyRequests => "too many failed sign-ins. Try again in a few minutes".into(),
            Self::Busy => "too many people are signing in right now. Try again in a few seconds".into(),
            Self::Internal(e) => match e.downcast_ref() {
                Some(SqlError::Unreadable(why)) => format!("something stored here is damaged: {why}"),
                _ => "something went wrong. Try again. If it happens again, run journalctl -u rhinoserve on the server".into(),
            },
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let message = crate::api::Message(self.message());
        let mut response = match self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                Html(views::error_page(None, 404, "There is nothing at this address. It may have been deleted.").into_string()),
            )
                .into_response(),
            Self::TooManyRequests => (
                StatusCode::TOO_MANY_REQUESTS,
                Html(views::error_page(None, 429, "Too many failed sign-ins. Try again in a few minutes.").into_string()),
            )
                .into_response(),
            Self::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [(RETRY_AFTER, "5")],
                Html(views::error_page(None, 503, "Too many people are signing in right now. Try again in a few seconds.").into_string()),
            )
                .into_response(),
            Self::Internal(e) if e.is::<CredentialsChanged>() => html_status(
                StatusCode::UNAUTHORIZED,
                views::login(Some("Your password or two-factor sign-in was changed in the meantime. Sign in again."), false),
            ),
            Self::Internal(e) => {
                tracing::error!("request failed: {e:#}");
                // Names the secret and says what to do. Only people who are signed in, or have just
                // given the right password, get to load one.
                if let Some(SqlError::Unreadable(why)) = e.downcast_ref() {
                    html_status(StatusCode::INTERNAL_SERVER_ERROR, views::error_page(None, 500, &format!("Something stored here is damaged: {why}.")))
                } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html(views::error_page(None, 500, "Something went wrong. Try again. If it happens again, the reason is in the server's log: run journalctl -u rhinoserve on the server.").into_string()),
                )
                    .into_response()
                }
            }
        };
        response.extensions_mut().insert(message);
        response
    }
}

pub(crate) type Res<T = Response> = Result<T, AppError>;

pub(crate) fn html(m: Markup) -> Response {
    Html(m.into_string()).into_response()
}

pub(crate) fn html_status(code: StatusCode, m: Markup) -> Response {
    (code, Html(m.into_string())).into_response()
}

// ---------- middleware: Origin check + security headers ----------

/// Cross-site POSTs from a browser always carry an `Origin` that differs from `Host`; reject
/// them. Requests without `Origin` (curl, the CLI) pass. With `SameSite=Lax` cookies this
/// covers CSRF without per-form tokens.
///
/// An API request with a token is let through: [`ApiAuth`] then looks only at the token, which a
/// browser never adds to another site's request.
async fn guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let unsafe_method = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let with_token = req.uri().path().starts_with("/api/") && tokens::bearer(req.headers()).is_some();
    if unsafe_method
        && !with_token
        && let Some(origin) = req.headers().get(ORIGIN) {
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
    // `--secure-cookies` says that a proxy in front does the HTTPS. That cannot be when the browser came
    // straight to a public port, so there the request has to say so itself. Anyone could, but then only
    // their own page lacks the warning.
    let by_proxy = state.opts.secure_cookies && (state.opts.dashboard_bind.ip().is_loopback() || says_https(req.headers()));
    let link = if by_proxy || came_over_https(req.extensions(), req.headers()) { ui::Link::Https } else if is_local(&host_of(req.headers())) { ui::Link::Local } else { ui::Link::Open(state.opts.dashboard_bind) };
    // A browser that goes away takes its request with it, wherever that is at the moment: an app would be
    // stopped and its worker not, or a new version started and the old one left running. So whatever
    // changes something is done in a task of its own, to its end. Not signing in: a password check that
    // waits for its turn is not worth doing for someone who left.
    let to_its_end = unsafe_method && !req.uri().path().starts_with("/login");
    let response = ui::LINK.scope(link, next.run(req));
    let mut res = if to_its_end {
        tokio::spawn(response).await.unwrap_or_else(|e| AppError::from(e).into_response())
    } else {
        response.await
    };
    let h = res.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    res
}

// ---------- auth ----------

/// Someone signed in to the dashboard, for its pages and forms. API routes take
/// [`ApiAuth`](crate::tokens::ApiAuth), and this refuses everything under `/api/` so that a new one
/// cannot forget it.
pub struct AuthUser(pub User);

/// Every value of a cookie: an app on a neighbouring subdomain can set one with the same name, and
/// it must not hide ours.
fn cookie_values<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|line| line.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(move |(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// Who the session cookie belongs to, and the hash the session is stored under.
pub(crate) fn session_of(state: &AppState, headers: &HeaderMap) -> anyhow::Result<Option<(User, String)>> {
    // More than a few cookies of this name are not an accident.
    for token in cookie_values(headers, COOKIE_NAME).take(4) {
        let hash = auth::sha256_hex(token);
        if let Some(user) = state.db.user_for_session(&hash)? {
            return Ok(Some((user, hash)));
        }
    }
    Ok(None)
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        if parts.uri.path().starts_with("/api/") {
            return Err(StatusCode::UNAUTHORIZED.into_response());
        }
        match session_of(state, &parts.headers) {
            Ok(Some((user, _))) => Ok(AuthUser(user)),
            Ok(None) => Err(Redirect::to("/login").into_response()),
            Err(e) => Err(AppError::Internal(e).into_response()),
        }
    }
}

/// Whether the session cookie gets `Secure`: always with `--secure-cookies`, and otherwise when
/// this request came over HTTPS. As with [`ClientIp`], the header that says so is believed only
/// from this machine, where our own proxy (or the TLS proxy in front of it) sets it. Going by
/// whether HTTPS is switched on would lock out an owner who signs in over plain HTTP to fix it.
pub struct SecureCookie(pub bool);

impl FromRequestParts<AppState> for SecureCookie {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Infallible> {
        Ok(SecureCookie(state.opts.secure_cookies || came_over_https(&parts.extensions, &parts.headers)))
    }
}

fn says_https(headers: &HeaderMap) -> bool {
    headers.get("x-forwarded-proto").is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"https"))
}

fn came_over_https(extensions: &Extensions, headers: &HeaderMap) -> bool {
    let local = extensions.get::<ConnectInfo<SocketAddr>>().is_some_and(|c| c.0.ip().to_canonical().is_loopback());
    local && says_https(headers)
}

/// Whether the browser asked for its own machine, as it does through an SSH tunnel.
pub(crate) fn is_local(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || host.ends_with(".localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// The address of this dashboard for other machines, as far as it has one: its name if it was given
/// one, and otherwise where the browser found it.
pub(crate) fn dashboard_url(state: &AppState, headers: &HeaderMap) -> String {
    let asked = headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
    let https = ui::link() == ui::Link::Https && !is_local(&host_of(headers));
    match (crate::https::dashboard_hosts(state).first(), state.public_addr()) {
        // Someone else's proxy may do the HTTPS, and then only the request tells.
        (Some(name), Some(addr)) if addr.https || !https => views::public_url(name, addr),
        _ => format!("{}://{asked}", if https { "https" } else { "http" }),
    }
}

/// The address a request came from, for the audit log. `X-Forwarded-For` is believed only when
/// the TCP peer is loopback: that is our own proxy forwarding the dashboard hostname, and
/// anyone else could put anything in that header.
pub struct ClientIp(pub String);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &AppState) -> Result<Self, Infallible> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_canonical());
        let ip = match (peer, rhinoserve_proxy::forwarded_for(&parts.headers)) {
            (Some(p), Some(f)) if p.is_loopback() => f.to_string(),
            (Some(p), _) => p.to_string(),
            (None, _) => String::new(),
        };
        Ok(ClientIp(ip))
    }
}

/// `+added -removed ~changed` variable *names*; values are never recorded.
pub(crate) fn env_key_changes(old: &str, new: &str) -> String {
    let parse = |t: &str| config::parse_env(t).unwrap_or_default().into_iter().collect::<BTreeMap<_, _>>();
    let (a, b) = (parse(old), parse(new));
    let list = |keys: Vec<&String>| keys.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(",");
    let added: Vec<_> = b.keys().filter(|k| !a.contains_key(*k)).collect();
    let removed: Vec<_> = a.keys().filter(|k| !b.contains_key(*k)).collect();
    let changed: Vec<_> = b.iter().filter(|(k, v)| a.get(*k).is_some_and(|o| o != *v)).map(|(k, _)| k).collect();
    if added.is_empty() && removed.is_empty() && changed.is_empty() {
        return "variables unchanged".into();
    }
    format!("variables +[{}] -[{}] ~[{}]", list(added), list(removed), list(changed))
}

fn session_cookie(secure: bool, value: &str, max_age: i64) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE_NAME}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}{secure}"
    ))
    .expect("cookie is ascii")
}

async fn login_page(State(state): State<AppState>, headers: HeaderMap) -> Res {
    if session_of(&state, &headers)?.is_some() {
        return Ok(Redirect::to("/").into_response());
    }
    Ok(html(views::login(None, state.db.user_count()? == 0)))
}

/// A user name as it is counted and logged. The caller chooses it, so its length is limited.
fn name_key(username: &str) -> String {
    username.trim().to_lowercase().chars().take(64).collect()
}

/// Guesses are counted per name *and* address, so that someone guessing a password locks out
/// themselves and not its owner, and per address, for someone trying many names.
pub(crate) fn password_limits(username: &str, ip: &str) -> [Limit; 2] {
    let address = auth::address_key(ip);
    [
        Limit { key: format!("name {} {address}", name_key(username)), max: MAX_FAILURES, period: FAILURE_WINDOW },
        Limit { key: format!("address {address}"), max: MAX_FAILURES_PER_ADDRESS, period: FAILURE_WINDOW },
    ]
}

/// Check a user's password, within the limits on guesses and on checks at once. Every place that
/// asks for a password must go through here. Returns the user and their password hash, or `None` if
/// the name or the password is wrong, which take equally long to find out.
pub(crate) async fn check_password(state: &AppState, ip: &str, username: &str, password: String) -> Res<Option<(User, String)>> {
    let limits = password_limits(username, ip);
    if state.throttle.attempt(&limits).is_err() {
        state.audit_unauth("anonymous", ip, "login.locked", &name_key(username), "too many failed attempts");
        return Err(AppError::TooManyRequests);
    }
    let found = state.db.user_by_name(username.trim())?;
    let hash = found.as_ref().map(|(_, hash)| hash.clone());
    let ok = state.passwords.verify(ip, password, hash).await;
    // Busy, or right: not a wrong guess.
    if ok != Ok(false) {
        state.throttle.give_back(&limits);
    }
    let ok = ok.map_err(|auth::Busy| AppError::Busy)?;
    Ok(found.filter(|_| ok))
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

async fn login(State(state): State<AppState>, ClientIp(ip): ClientIp, SecureCookie(secure): SecureCookie, Form(f): Form<LoginForm>) -> Res {
    let Some((user, hash)) = check_password(&state, &ip, &f.username, f.password).await? else {
        state.audit_unauth("anonymous", &ip, "login.failed", &name_key(&f.username), "");
        return Ok(html_status(
            StatusCode::UNAUTHORIZED,
            views::login(Some("Wrong username or password."), false),
        ));
    };
    if state.db.two_factor(user.id)?.is_some() {
        // The failure count stays until the code is right as well.
        return Ok(account::private(html(account::code_page(&pending_sign_in(&state, user.id, &hash), None))));
    }
    start_session(&state, &user, &hash, None, &ip, secure)
}

/// Sign the user in, once everything asked of them was right: the password, checked against `hash`,
/// and how they gave the second factor, if they have one.
pub(crate) fn start_session(state: &AppState, user: &User, hash: &str, second: Option<&str>, ip: &str, secure: bool) -> Res {
    let token = auth::new_token();
    state.db.sign_in(&auth::sha256_hex(&token), user.id, SESSION_TTL, hash, second.is_some())?;
    state.throttle.clear(&password_limits(&user.username, ip)[0].key);
    state.audit(&user.username, ip, "login", &user.username, second.unwrap_or(""));
    let mut res = Redirect::to("/").into_response();
    res.headers_mut().insert(SET_COOKIE, session_cookie(secure, &token, SESSION_TTL));
    Ok(res)
}

/// What the browser brings back with the two-factor code to show that the password was right:
/// `user.expires.signature`. The signature covers the password hash, so a changed password ends it,
/// and its key is this process's own, so a restart does.
fn pending_sign_in(state: &AppState, user_id: i64, password_hash: &str) -> String {
    let claim = format!("{user_id}.{}", util::now() + CODE_TTL);
    let signature = auth::sign_webhook(&state.sign_in_key, format!("{claim}.{password_hash}").as_bytes());
    format!("{claim}.{signature}")
}

/// The user, and the password hash that the claim covers.
fn user_of_pending(state: &AppState, pending: &str) -> anyhow::Result<Option<(User, String)>> {
    let Some((claim, signature)) = pending.rsplit_once('.') else { return Ok(None) };
    let Some((Ok(id), Ok(expires))) = claim.split_once('.').map(|(id, t)| (id.parse::<i64>(), t.parse::<i64>())) else { return Ok(None) };
    let Some((user, hash)) = state.db.user_by_id(id)? else { return Ok(None) };
    let good = auth::verify_webhook(&state.sign_in_key, format!("{claim}.{hash}").as_bytes(), signature);
    Ok((good && expires > util::now()).then_some((user, hash)))
}

#[derive(Deserialize)]
struct CodeForm {
    pending: String,
    code: String,
}

/// The second step: a code from the authenticator app, or a recovery code.
async fn login_code(State(state): State<AppState>, ClientIp(ip): ClientIp, SecureCookie(secure): SecureCookie, Form(f): Form<CodeForm>) -> Res {
    let user = user_of_pending(&state, &f.pending)?;
    let two_factor = match &user {
        Some((user, _)) => state.db.two_factor(user.id)?,
        None => None,
    };
    let (Some((user, password_hash)), Some(two_factor)) = (user, two_factor) else {
        return Ok(html_status(StatusCode::UNAUTHORIZED, views::login(Some("That took too long, or something changed since. Sign in again."), false)));
    };
    let again = |status: StatusCode, message: &str| Ok(account::private(html_status(status, account::code_page(&f.pending, Some(message)))));
    let locked = |wait: Duration, whose: &str, instead: &str| {
        state.audit_unauth("anonymous", &ip, "login.locked", &user.username, "too many wrong two-factor codes");
        again(StatusCode::TOO_MANY_REQUESTS, &format!("Too many wrong {whose}. Wait {} minute(s){instead}.", wait.as_secs() / 60 + 1))
    };

    let recovery = auth::recovery_code_hash(&f.code);
    let [_, address] = password_limits(&user.username, &ip).map(|limit| [limit]);
    let codes = [Limit { key: format!("codes {}", user.id), max: MAX_CODES, period: CODE_WINDOW }];
    // This one holds up recovery codes too, so do not suggest one.
    if let Err(wait) = state.throttle.attempt(&address) {
        return locked(wait, "passwords and codes from your network address", " and try again");
    }
    // Recovery codes are far too long to guess, so they are not held up by someone who has the
    // password and keeps trying codes. That is the owner's way in meanwhile.
    if recovery.is_none() && let Err(wait) = state.throttle.attempt(&codes) {
        state.throttle.give_back(&address);
        return locked(wait, "codes", ", or use a recovery code");
    }
    let how = if let Some(hash) = recovery {
        state.db.use_recovery_code(user.id, &hash)?.then(|| format!("with a recovery code, {} left", two_factor.codes_left - 1))
    } else {
        match auth::check_totp(&two_factor.secret, &f.code, util::now()) {
            Some(step) => state.db.use_totp_step(user.id, step)?.then(|| "with a two-factor code".to_string()),
            None => None,
        }
    };
    let Some(how) = how else {
        state.audit_unauth("anonymous", &ip, "login.failed", &user.username, "wrong two-factor code");
        return again(StatusCode::UNAUTHORIZED, "That code is wrong or was used before. Wait for the next one and try again.");
    };
    state.throttle.give_back(&address);
    state.throttle.clear(&codes[0].key);
    start_session(&state, &user, &password_hash, Some(&how), &ip, secure)
}

async fn logout(State(state): State<AppState>, ClientIp(ip): ClientIp, SecureCookie(secure): SecureCookie, headers: HeaderMap) -> Res {
    if let Some((user, hash)) = session_of(&state, &headers)? {
        state.audit(&user.username, &ip, "logout", &user.username, "");
        state.db.delete_session(&hash)?;
    }
    let mut res = Redirect::to("/login").into_response();
    res.headers_mut().insert(SET_COOKIE, session_cookie(secure, "", 0));
    Ok(res)
}

// ---------- pages ----------

pub(crate) fn host_of(headers: &HeaderMap) -> String {
    let host = headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
    // Strip the dashboard's own port; bracketed IPv6 literals keep their brackets.
    match host.rfind(':') {
        Some(i) if !host[i..].contains(']') => host[..i].to_string(),
        _ => host.to_string(),
    }
}

async fn dashboard(State(state): State<AppState>, AuthUser(user): AuthUser, headers: HeaderMap) -> Res {
    let since = util::now() - CHART_WINDOW_SECS;
    // A fixed number of queries however many projects there are (no per-project round trips).
    let projects = state.db.list_top_level_projects()?;
    let mut latest = state.db.latest_deploy_per_project()?;
    let current_ids: Vec<i64> = projects.iter().filter_map(|p| p.current_deploy_id).collect();
    let mut current = state.db.deploys_by_ids(&current_ids)?;
    let mut domains = state.db.domains_by_project()?;
    let preview_counts = state.db.preview_counts()?;
    let mut checks = state.db.last_checks()?;
    let mut totals: HashMap<String, RequestTotals> =
        state.db.request_totals(since)?.into_iter().map(|t| (t.scope.clone(), t)).collect();

    // Headline numbers cover every project, previews included.
    let mut summary = Summary::default();
    for t in totals.values() {
        summary.req += t.req;
        summary.s5xx += t.s5xx;
        summary.limited += t.limited;
        summary.bytes_out += t.bytes_out;
        summary.span_s = summary.span_s.max(t.span_s);
    }
    let mut rows = Vec::with_capacity(projects.len());
    for project in projects {
        let current = project.current_deploy_id.and_then(|id| current.remove(&id));
        let last_check = checks.remove(&project.id);
        if current.as_ref().is_some_and(|d| d.status == status::LIVE) {
            summary.apps_total += 1;
            match &last_check {
                Some(c) if c.ok => summary.apps_up += 1,
                Some(_) => summary.apps_down += 1,
                None => {}
            }
        }
        rows.push(ProjectRow {
            current,
            latest: latest.remove(&project.id),
            domains: domains.remove(&project.id).unwrap_or_default(),
            previews: preview_counts.get(&project.id).copied().unwrap_or(0),
            last_check,
            totals: totals.remove(&format!("p:{}", project.id)),
            open_port: project.public_port.filter(|port| state.public_ports.is_open(*port, project.id)),
            project,
        });
    }
    let traffic = state.db.traffic_series(since)?;
    Ok(html(views::dashboard(&DashboardPage {
        setup_open: setup::is_open(&state)?,
        user: &user.username,
        rows: &rows,
        host: &host_of(&headers),
        proxy_port: state.public_addr(),
        summary: &summary,
        traffic: &traffic,
        window: (since, util::now()),
        gap_secs: chart_gap(&state),
        room: crate::fit::tile(&state),
    })))
}

async fn new_project_page(State(state): State<AppState>, AuthUser(user): AuthUser) -> Res {
    let repos = local_repos(&state).await;
    Ok(html(views::new_project(&user.username, None, "", "", "main", &repos, crate::fit::for_new_app(&state))))
}

/// Most folders offered on the new-project form.
const MAX_LOCAL_REPOS: usize = 500;

/// The git repositories directly inside `--repos-dir`, as absolute paths, sorted by name.
async fn local_repos(state: &AppState) -> Vec<String> {
    let Some(dir) = state.opts.repos_dir.clone() else { return Vec::new() };
    tokio::task::spawn_blocking(move || scan_repos(&dir)).await.unwrap_or_default()
}

/// How many folder levels below the root are searched (1 = only its direct children).
const REPO_SCAN_DEPTH: usize = 2;

fn scan_repos(dir: &FsPath) -> Vec<String> {
    let mut found = Vec::new();
    collect_repos(dir, REPO_SCAN_DEPTH, &mut found);
    // Anything the form would refuse anyway (e.g. a space in the path) is not worth offering.
    found.retain(|p| util::validate_repo_url(p).is_ok());
    found.sort_unstable();
    found.truncate(MAX_LOCAL_REPOS);
    found
}

/// Gathers git repositories under `dir`, not looking inside a repository or a hidden folder.
fn collect_repos(dir: &FsPath, depth: usize, out: &mut Vec<String>) {
    if depth == 0 || out.len() >= MAX_LOCAL_REPOS {
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "Library" || name == "node_modules" || !path.is_dir() {
            continue;
        }
        if path.join(".git").exists() {
            out.extend(path.to_str().map(str::to_string));
        } else {
            collect_repos(&path, depth - 1, out);
        }
    }
}

#[derive(Deserialize)]
struct NewProject {
    name: String,
    repo_url: String,
    branch: String,
}

async fn create_project(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<NewProject>) -> Res {
    let (name, repo, branch) = (f.name.trim(), f.repo_url.trim(), f.branch.trim());
    match add_project(&state, &user, &ip, name, repo, branch) {
        Err(msg) => {
            let repo = safe_to_repeat(repo);
            Ok(html_status(
                StatusCode::BAD_REQUEST,
                views::new_project(&user.username, Some(&msg), name, repo, branch, &local_repos(&state).await, crate::fit::for_new_app(&state)),
            ))
        }
        Ok(id) => Ok(Redirect::to(&format!("/projects/{id}")).into_response()),
    }
}

/// Never send a password back, whatever the address was refused for.
pub(crate) fn safe_to_repeat(repo: &str) -> &str {
    if util::redact_url(repo) == repo { repo } else { "" }
}

/// Create a project, or say what is wrong with what was typed. Without a repository it takes uploads.
pub(crate) fn add_project(state: &AppState, user: &User, ip: &str, name: &str, repo: &str, branch: &str) -> Result<i64, String> {
    util::validate_name(name).and_then(|_| if repo.is_empty() { Ok(()) } else { util::validate_repo_url(repo) }).and_then(|_| util::validate_branch(branch))?;
    let id = state.db.create_project(name, repo, branch).map_err(|e| e.to_string())?;
    state.audit(&user.username, ip, "project.create", name, &if repo.is_empty() { "uploads only".to_string() } else { format!("{} @ {branch}", util::redact_url(repo)) });
    Ok(id)
}

/// Render a project's page, optionally with an error message and a status code.
fn render_project(
    state: &AppState,
    user: &User,
    p: &Project,
    headers: &HeaderMap,
    error: Option<&str>,
) -> Res<Markup> {
    render_project_in(state, user, p, headers, error, None, 24)
}

/// Like [`render_project`], with the window (in hours) the routes table covers.
pub(crate) fn render_project_in(
    state: &AppState,
    user: &User,
    p: &Project,
    headers: &HeaderMap,
    error: Option<&str>,
    note: Option<&str>,
    route_hours: i64,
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
    let day_ago = util::now() - 24 * 3600;
    let (total, ok) = state.db.uptime_counts(p.id, day_ago)?;
    let mut recent = state.db.recent_checks(p.id, 60)?;
    let last = recent.first().cloned();
    recent.reverse();
    let uptime = UptimeView {
        total,
        ok,
        last,
        strip: recent.iter().map(|c| c.ok).collect(),
        down_alert: state.db.firing_alerts()?.iter().any(|a| a.kind == "down" && a.project_id == Some(p.id)),
    };
    let (start, end) = (util::now() - CHART_WINDOW_SECS, util::now());
    let samples = state.db.metrics_since(&format!("p:{}", p.id), start)?;
    // Per-minute rates use the interval each sample covers, so 1- and 15-minute rows agree.
    let rate = |count: fn(&rhinoserve_core::models::MetricPoint) -> Option<i64>| -> Vec<(i64, f64)> {
        samples
            .iter()
            .filter_map(|m| {
                let span = m.span_s.filter(|s| *s > 0.0)?;
                Some((m.ts, count(m)? as f64 / span * 60.0))
            })
            .collect()
    };
    let resources = ResourceView {
        cpu: samples.iter().filter_map(|m| Some((m.ts, m.cpu?))).collect(),
        mem_mb: samples.iter().filter_map(|m| Some((m.ts, m.mem_bytes? as f64 / 1_048_576.0))).collect(),
        rpm: rate(|m| m.req),
        err_rpm: rate(|m| m.s5xx),
        limited_rpm: rate(|m| m.limited),
        p50_ms: samples.iter().filter_map(|m| Some((m.ts, m.p50_ms?))).collect(),
        p95_ms: samples.iter().filter_map(|m| Some((m.ts, m.p95_ms?))).collect(),
        kbps: samples
            .iter()
            .filter_map(|m| {
                let span = m.span_s.filter(|s| *s > 0.0)?;
                Some((m.ts, m.bytes_out? as f64 / span / 1024.0))
            })
            .collect(),
        window: (start, end),
        gap_secs: chart_gap(state),
    };
    let totals = state.db.request_totals_of(&format!("p:{}", p.id), start)?;
    let routes = state.db.route_totals(p.id, util::now() - route_hours * 3600, ROUTES_SHOWN)?;
    let rate_limit = p
        .current_deploy_id
        .and_then(|id| state.db.get_deploy(id).ok().flatten())
        .and_then(|d| d.plan)
        .and_then(|plan| serde_json::from_str::<rhinoserve_core::models::Plan>(&plan).ok())
        .and_then(|plan| plan.rate_limit);
    let base_url = dashboard_url(state, headers);
    let hook_url = format!("{base_url}/hooks/github/{}", p.id);
    Ok(views::project(&ProjectPage {
        user: &user.username,
        project: p,
        deploys: &deploys,
        domains: &domains,
        rollbackable: &rollbackable,
        host: &host_of(headers),
        proxy_port: state.public_addr(),
        error,
        parent: parent.as_ref(),
        previews: &preview_rows,
        hook_url: &hook_url,
        base_url: &base_url,
        source_problem: state.source_problems.lock().unwrap_or_else(|e| e.into_inner()).get(&p.id).filter(|_| p.auto_deploy).cloned(),
        hook_is_local: is_local(&host_of(headers)) && hook_url.contains(headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost")),
        poll_secs: state.opts.poll_interval.map(|d| d.as_secs()),
        uptime: &uptime,
        resources: &resources,
        totals: totals.as_ref(),
        rate_limit,
        routes: &routes,
        route_hours,
        note,
        public_port: state.public_ports.status(state, p.id),
        background: crate::background_ui::summary_card(state, p),
        // Not while a deploy runs: the numbers then include that deploy.
        room: if deploys.iter().any(|d| status::is_active(&d.status)) { maud::html! {} } else { crate::fit::for_project(state, p.id) },
    }))
}

/// How many routes the project page lists (the API can return more).
const ROUTES_SHOWN: i64 = 25;
/// Windows the routes table can show, in hours.
const ROUTE_WINDOWS: [i64; 3] = [1, 6, 24];

#[derive(Deserialize)]
struct RoutesQuery {
    routes: Option<i64>,
}

async fn project_page(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<i64>,
    Query(q): Query<RoutesQuery>,
    headers: HeaderMap,
) -> Res {
    let p = state.db.find_project(id)?.ok_or(AppError::NotFound)?;
    if let Some(why) = &p.unreadable {
        return Ok(html_status(StatusCode::INTERNAL_SERVER_ERROR, views::damaged_project(&user.username, &p, state.proxy.upstream_of(id).is_some(), why)));
    }
    let hours = q.routes.filter(|h| ROUTE_WINDOWS.contains(h)).unwrap_or(24);
    Ok(html(render_project_in(&state, &user, &p, &headers, None, None, hours)?))
}

#[derive(Deserialize)]
struct PublicPortForm {
    /// Empty removes the public port.
    #[serde(default)]
    port: String,
}

/// Give the project a fixed public port (or remove it). The listener is started before the
/// setting is kept: a port that cannot be opened is reported and nothing changes.
async fn save_public_port(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<PublicPortForm>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if p.parent_id.is_some() {
        return Err(AppError::NotFound); // previews are reached by hostname
    }
    let refuse = |msg: String| -> Res {
        let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
        Ok(html_status(StatusCode::BAD_REQUEST, render_project(&state, &user, &p, &headers, Some(&msg))?))
    };
    let raw = f.port.trim();
    let wanted: Option<u16> = if raw.is_empty() {
        None
    } else {
        match raw.parse::<u16>() {
            Ok(port) if port >= 1 => Some(port),
            _ => return refuse("the port must be a number from 1 to 65535".into()),
        }
    };
    if wanted.is_some() && state.opts.proxy_bind.is_none() {
        return refuse("the proxy is off, and public ports need it. Start Rhino Serve with --proxy-bind, for example --proxy-bind 0.0.0.0:80".into());
    }
    if let Err(why) = crate::ports::change(&state, id, wanted).await {
        return refuse(why);
    }
    state.audit(
        &user.username,
        &ip,
        "project.public_port",
        &p.name,
        &match wanted {
            Some(port) => format!("port {port}"),
            None => "removed".to_string(),
        },
    );
    let note = match wanted {
        Some(port) => format!("Listening on port {port}. Open it in your firewall or cloud security rules to reach this project directly."),
        None => "Public port removed.".to_string(),
    };
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    Ok(html(render_project_in(&state, &user, &p, &headers, None, Some(&note), 24)?))
}

#[derive(Deserialize)]
struct CommandsForm {
    #[serde(default)]
    install: String,
    #[serde(default)]
    build: String,
    #[serde(default)]
    start: String,
    #[serde(default)]
    health: String,
}

/// Set (or clear) the project's own install/build/start/health commands.
async fn save_commands(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<CommandsForm>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if p.parent_id.is_some() {
        return Err(AppError::NotFound); // a preview uses its parent's commands
    }
    let build = f.build.replace("\r\n", "\n");
    let overrides = match config::CommandOverrides::validate(&f.install, &build, &f.start, &f.health) {
        Ok(o) => o,
        Err(msg) => {
            return Ok(html_status(StatusCode::BAD_REQUEST, render_project(&state, &user, &p, &headers, Some(&msg))?));
        }
    };
    state.db.set_commands(id, &overrides)?;
    // Which fields are set, never what they say: a command line can carry a token.
    let detail = match overrides.set_fields().as_slice() {
        [] => "all cleared (auto-detected)".to_string(),
        set => format!("custom: {}", set.join(", ")),
    };
    state.audit(&user.username, &ip, "project.commands", &p.name, &detail);
    let note = if overrides.is_empty() {
        "Back to the detected commands. They apply from the next deploy."
    } else {
        "Saved. Your commands apply from the next deploy."
    };
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    Ok(html(render_project_in(&state, &user, &p, &headers, None, Some(note), 24)?))
}

#[derive(Deserialize)]
struct DopplerForm {
    /// `save`, `remove` or `test`.
    action: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    preview_token: String,
    /// For `remove`: `production` or `preview`.
    #[serde(default)]
    which: String,
}

/// Connect a project to Doppler, disconnect it, or check the connection. A token is verified
/// against Doppler before it is saved, and is never shown again (only a masked form).
async fn save_doppler(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<DopplerForm>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if p.parent_id.is_some() {
        return Err(AppError::NotFound); // a preview uses its parent's settings
    }
    let page = |status: StatusCode, error: Option<&str>, note: Option<&str>| -> Res {
        let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
        Ok(html_status(status, render_project_in(&state, &user, &p, &headers, error, note, 24)?))
    };
    let fail = |msg: String| page(StatusCode::BAD_REQUEST, Some(&msg), None);
    match f.action.as_str() {
        "save" => {
            let (prod, preview) = (f.token.trim(), f.preview_token.trim());
            if prod.is_empty() && preview.is_empty() {
                return fail("nothing was saved: paste a Doppler service token first".into());
            }
            let mut counts = Vec::new();
            for (label, token) in [("production", prod), ("preview", preview)] {
                if token.is_empty() {
                    continue;
                }
                if let Err(e) = crate::doppler::check_token(token) {
                    return fail(format!("{label} token: {e}"));
                }
                match crate::doppler::fetch(state.paths.root(), token).await {
                    Ok(fetched) => counts.push(format!("{label}: {} variable(s)", fetched.vars.len())),
                    Err(e) => return fail(format!("{label} token: {e:#}")),
                }
            }
            state.db.set_doppler_tokens(id, (!prod.is_empty()).then_some(prod), (!preview.is_empty()).then_some(preview))?;
            state.audit(
                &user.username,
                &ip,
                "doppler.connect",
                &p.name,
                &format!("{} token set", [(!prod.is_empty()).then_some("production"), (!preview.is_empty()).then_some("preview")].into_iter().flatten().collect::<Vec<_>>().join(" and ")),
            );
            page(StatusCode::OK, None, Some(&format!("Connected to Doppler ({}). Variables are fetched on the next deploy.", counts.join(", "))))
        }
        "remove" => {
            let (prod, preview) = match f.which.as_str() {
                "production" => (Some(""), None),
                "preview" => (None, Some("")),
                _ => return fail("unknown token".into()),
            };
            state.db.set_doppler_tokens(id, prod, preview)?;
            if f.which == "production" {
                let _ = std::fs::remove_file(state.paths.doppler_cache(id));
            }
            state.audit(&user.username, &ip, "doppler.disconnect", &p.name, &format!("{} token removed", f.which));
            page(StatusCode::OK, None, Some("Disconnected. The running app keeps the variables it has; the next deploy will not fetch them."))
        }
        "test" => {
            let mut parts = Vec::new();
            for (label, token) in [("production", &p.doppler_token), ("preview", &p.doppler_preview_token)] {
                let Some(token) = token else { continue };
                match crate::doppler::fetch(state.paths.root(), token).await {
                    Ok(fetched) => {
                        let names: Vec<&str> = fetched.vars.iter().map(|(k, _)| k.as_str()).take(40).collect();
                        let more = fetched.vars.len().saturating_sub(names.len());
                        parts.push(format!(
                            "{label}: {} variable(s): {}{}",
                            fetched.vars.len(),
                            names.join(", "),
                            if more > 0 { format!(" and {more} more") } else { String::new() }
                        ));
                    }
                    Err(e) => return fail(format!("{label} token: {e:#}")),
                }
            }
            if parts.is_empty() {
                return fail("this project is not connected to Doppler yet. Save a service token first".into());
            }
            page(StatusCode::OK, None, Some(&format!("Doppler is reachable. {}", parts.join(" · "))))
        }
        _ => fail("unknown action".into()),
    }
}

async fn trigger_deploy(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>, headers: HeaderMap) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    if !p.has_repo() {
        return Ok(html_status(StatusCode::BAD_REQUEST, render_project(&state, &user, &p, &headers, Some(crate::sources::NO_REPO))?));
    }
    let did = deploy::trigger(&state, id, "manual").await?;
    state.audit(&user.username, &ip, "deploy.trigger", &project_name(&state, id), &format!("deploy {did}, manual"));
    Ok(Redirect::to(&format!("/projects/{id}/deploys/{did}")).into_response())
}

#[derive(Deserialize)]
struct Settings {
    branch: String,
    env: String,
    /// Blank: no limit here. Missing (a script that does not know the field): leave it as it is.
    memory: Option<String>,
}

async fn save_settings(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<Settings>,
) -> Res {
    let p = parent_project(&state, id)?; // a preview's branch and variables are not its own
    let branch = f.branch.trim();
    // Browsers submit textareas with CRLF; keep the stored text LF-only.
    let env = f.env.replace("\r\n", "\n");
    let memory = match f.memory.as_deref().map(str::trim) {
        None => Ok(p.memory_limit_mb),
        Some("") => Ok(None),
        Some(text) => config::parse_memory_mb(text).map(Some).map_err(|e| format!("the memory limit {e}")),
    };
    let invalid = util::validate_branch(branch)
        .err()
        .map(str::to_string)
        .or_else(|| config::parse_env(&env).err())
        .or_else(|| memory.clone().err());
    if let Some(msg) = invalid {
        return Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&msg))?,
        ));
    }
    state.db.update_project_settings(id, branch, &env)?;
    let memory = memory.unwrap_or(p.memory_limit_mb);
    let mut note = if branch == p.branch { String::new() } else { format!("branch {} -> {branch}; ", p.branch) };
    if memory != p.memory_limit_mb {
        state.db.set_memory_limit(id, memory)?;
        let show = |mb: Option<u32>| mb.map_or_else(|| "none".to_string(), |mb| format!("{mb} MB"));
        note.push_str(&format!("memory limit {} -> {}; ", show(p.memory_limit_mb), show(memory)));
    }
    state.audit(&user.username, &ip, "project.settings", &p.name, &format!("{note}{}", env_key_changes(&p.env, &env)));
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

#[derive(Deserialize)]
struct DomainsForm {
    domains: String,
}

async fn save_domains(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(f): Form<DomainsForm>,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    match set_domains(&state, &user, &ip, &p, &f.domains) {
        Err(msg) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&msg))?,
        )),
        Ok(()) => Ok(Redirect::to(&format!("/projects/{id}")).into_response()),
    }
}

/// Serve a project on these domains, one per line, or say what is wrong with them.
pub(crate) fn set_domains(state: &AppState, user: &User, ip: &str, p: &Project, text: &str) -> Result<(), String> {
    let mut domains = text.lines().map(str::trim).filter(|l| !l.is_empty()).map(util::normalize_domain).collect::<Result<Vec<_>, _>>()?;
    domains.sort();
    domains.dedup();
    let own = crate::https::dashboard_hosts(state);
    if let Some(clash) = domains.iter().find(|d| own.contains(d)) {
        return Err(format!("`{clash}` is the address of this dashboard. Pick another name for the project."));
    }
    state.db.set_project_domains(p.id, &domains).and_then(|()| deploy::sync_hosts(state)).map_err(|e| e.to_string())?;
    state.audit(&user.username, ip, "project.domains", &p.name, &domains.join(", "));
    Ok(())
}

async fn rollback(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path((id, did)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    match deploy::rollback(&state, id, did).await {
        Ok(()) => {
            state.audit(&user.username, &ip, "deploy.rollback", &p.name, &format!("back to deploy {did}"));
            Ok(Redirect::to(&format!("/projects/{id}")).into_response())
        }
        Err(e) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&format!("{e:#}")))?,
        )),
    }
}

async fn cancel_deploy(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path((id, did)): Path<(i64, i64)>,
    headers: HeaderMap,
) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    match deploy::cancel_deploy(&state, id, did).await {
        Ok(()) => {
            state.audit(&user.username, &ip, "deploy.cancel", &p.name, &format!("deploy {did}"));
            Ok(Redirect::to(&format!("/projects/{id}")).into_response())
        }
        Err(e) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&format!("{e:#}")))?,
        )),
    }
}

async fn stop_project(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Res {
    let p = state.db.find_project(id)?.ok_or(AppError::NotFound)?;
    match deploy::stop_project(&state, id).await {
        Ok(()) => {
            let kind = if p.parent_id.is_some() { "preview.stop" } else { "project.stop" };
            state.audit(&user.username, &ip, kind, &p.name, "");
            Ok(Redirect::to(&format!("/projects/{id}")).into_response())
        }
        Err(e) if p.unreadable.is_some() => Ok(html_status(StatusCode::BAD_REQUEST, views::error_page(Some(&user.username), 400, &format!("{e:#}.")))),
        Err(e) => Ok(html_status(
            StatusCode::BAD_REQUEST,
            render_project(&state, &user, &p, &headers, Some(&format!("{e:#}")))?,
        )),
    }
}

async fn delete_project(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    let p = state.db.find_project(id)?.ok_or(AppError::NotFound)?;
    deploy::delete_project(&state, id).await?;
    let kind = if p.parent_id.is_some() { "preview.delete" } else { "project.delete" };
    state.audit(&user.username, &ip, kind, &p.name, "");
    let back = match p.parent_id {
        Some(parent_id) => format!("/projects/{parent_id}"),
        None => "/".to_string(),
    };
    Ok(Redirect::to(&back).into_response())
}

#[derive(Deserialize)]
pub struct LogQuery {
    pub(crate) deploy: Option<i64>,
    /// Instead of the app's output, that of this worker of the release.
    pub(crate) worker: Option<String>,
    /// Or that of this run of a scheduled job.
    pub(crate) run: Option<i64>,
}

/// A log that can be followed: whose it is, and where it is.
pub struct LogOf {
    pub deploy: rhinoserve_core::models::Deploy,
    /// `None`: the app's.
    pub title: Option<String>,
    /// What to ask for to get the same of another release. `None` if there is no such thing.
    pub query: Option<String>,
    pub path: std::path::PathBuf,
}

/// Every name in a path comes from the database here, not from the request.
pub(crate) fn log_of(state: &AppState, project: &Project, q: &LogQuery) -> Res<Option<LogOf>> {
    if let Some(run) = q.run {
        let Some(run) = state.db.get_job_run(run)?.filter(|r| r.project_id == project.id) else { return Ok(None) };
        let Some(deploy) = state.db.get_deploy(run.deploy_id)? else { return Ok(None) };
        let (path, title) = (crate::jobs::log_path(state, &run), Some(format!("Job {}, run {}", run.job, run.id)));
        return Ok(Some(LogOf { deploy, title, query: None, path }));
    }
    let Some(deploy) = log_deploy(state, project, q.deploy)? else { return Ok(None) };
    let Some(worker) = &q.worker else {
        let path = state.paths.app_log(project.id, deploy.id);
        return Ok(Some(LogOf { deploy, title: None, query: Some(String::new()), path }));
    };
    if !crate::background::of_release(&deploy)?.workers.contains_key(worker) {
        return Ok(None);
    }
    let path = crate::background::worker_log(state, project.id, deploy.id, worker);
    Ok(Some(LogOf { deploy, title: Some(format!("Worker {worker}")), query: Some(format!("&worker={worker}")), path }))
}

/// The release whose output to show: the one asked for, else the live one, else the newest.
fn log_deploy(state: &AppState, project: &Project, wanted: Option<i64>) -> Res<Option<rhinoserve_core::models::Deploy>> {
    let deploys = state.db.list_deploys(project.id, 30)?;
    Ok(match wanted {
        Some(id) => deploys.into_iter().find(|d| d.id == id),
        None => {
            let current = project.current_deploy_id;
            let live = deploys.iter().find(|d| Some(d.id) == current).cloned();
            live.or_else(|| deploys.into_iter().next())
        }
    })
}

async fn app_log_page(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<i64>, Query(q): Query<LogQuery>) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let Some(log) = log_of(&state, &p, &q)? else {
        let why = if q.worker.is_some() || q.run.is_some() { "There is no such log." } else { "This project has no deploys yet, so there is no output to show." };
        return Ok(html(views::error_page(Some(&user.username), 404, why)));
    };
    let stream = match q.run {
        Some(run) => format!("run={run}"),
        None => format!("deploy={}{}", log.deploy.id, log.query.as_deref().unwrap_or_default()),
    };
    let choices = state.db.list_deploys(id, 30)?;
    Ok(html(views::app_logs(&user.username, &p, &log, &stream, &choices)))
}

/// How often an open log stream checks that its session still exists.
const SESSION_RECHECK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// Follow an app's stdout/stderr. Starts with the last few KiB, then streams new lines until the
/// client goes away or is signed out; a rotated file is announced and followed from its start.
async fn app_log_stream(
    State(state): State<AppState>,
    _u: AuthUser,
    Path(id): Path<i64>,
    Query(q): Query<LogQuery>,
    headers: HeaderMap,
) -> Res<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let path = log_of(&state, &p, &q)?.ok_or(AppError::NotFound)?.path;
    let stream = async_stream::stream! {
        let mut log = Follower::new(&path, 16 * 1024);
        let mut checked = Instant::now();
        loop {
            // This can stay open for days: a session that was ended must not keep reading.
            if checked.elapsed() > SESSION_RECHECK {
                checked = Instant::now();
                if matches!(session_of(&state, &headers), Ok(None)) {
                    break;
                }
            }
            let chunk = log.read();
            if !chunk.is_empty() {
                yield Ok(Event::default().data(serde_json::to_string(&chunk).unwrap_or_default()));
                // More may be waiting; do not sleep between full chunks.
                continue;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

const CHART_WINDOW_SECS: i64 = 24 * 3600;

/// The stylesheet or the logo: public, and cached for a year (the URL carries a content hash).
fn static_file(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (axum::http::header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

/// Live request counters straight from the proxy's memory (not the sampled history), so a test
/// or an operator can compare them with what was actually sent.
async fn api_proxy_stats(State(state): State<AppState>, _auth: ApiAuth) -> Res<Json<serde_json::Value>> {
    let names: HashMap<i64, String> = state.db.list_projects()?.into_iter().map(|p| (p.id, p.name)).collect();
    let projects: Vec<_> = state
        .proxy
        .snapshots()
        .into_iter()
        .map(|(id, s)| {
            serde_json::json!({
                "project_id": id, "name": names.get(&id),
                "requests": s.requests, "s2xx": s.s2xx, "s3xx": s.s3xx, "s4xx": s.s4xx, "s5xx": s.s5xx,
                "limited": s.limited, "upstream_errors": s.upstream_errors, "bytes_out": s.bytes_out,
                "p50_ms": s.quantile_ms(0.50), "p95_ms": s.quantile_ms(0.95), "p99_ms": s.quantile_ms(0.99),
                "inflight": state.proxy.upstream_of(id).map(|u| u.inflight()),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "unrouted": state.proxy.unrouted(), "projects": projects })))
}

/// A hole longer than this between samples breaks a chart line: three sampling intervals, but
/// never less than the 15-minute spacing of rolled-up history.
fn chart_gap(state: &AppState) -> i64 {
    (3 * state.opts.monitor_interval.as_secs() as i64).max(1000)
}

async fn system_page(State(state): State<AppState>, AuthUser(user): AuthUser) -> Res {
    let (start, end) = (util::now() - CHART_WINDOW_SECS, util::now());
    let host = state.db.metrics_since("host", start)?;
    let own = state.db.metrics_since("rhinoserve", start)?;
    let firing = with_names(&state, state.db.firing_alerts()?.into_iter().filter(|a| a.scope == "host").collect());
    Ok(html(views::system(&SystemPage {
        user: &user.username,
        load: host.iter().filter_map(|m| Some((m.ts, m.load_pct?))).collect(),
        mem: host.iter().filter_map(|m| Some((m.ts, m.mem_pct?))).collect(),
        disk: host.iter().filter_map(|m| Some((m.ts, m.disk_pct?))).collect(),
        own_mem_mb: own.iter().filter_map(|m| Some((m.ts, m.mem_bytes? as f64 / 1_048_576.0))).collect(),
        own_cpu: own.iter().filter_map(|m| Some((m.ts, m.cpu?))).collect(),
        window: (start, end),
        gap_secs: chart_gap(&state),
        firing: &firing,
        unrouted: state.proxy.unrouted(),
        database: &state.db.describe(),
        room: crate::fit::system_card(&state),
    })))
}

#[derive(Deserialize)]
struct MetricsQuery {
    hours: Option<i64>,
}

async fn api_project_metrics(State(state): State<AppState>, _auth: ApiAuth, Path(id): Path<i64>, Query(q): Query<MetricsQuery>) -> Res<Json<serde_json::Value>> {
    state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let hours = q.hours.unwrap_or(24).clamp(1, 720);
    Ok(Json(serde_json::json!({
        "hours": hours,
        "points": state.db.metrics_since(&format!("p:{id}"), util::now() - hours * 3600)?,
    })))
}

/// Per-route request totals: how many requests each endpoint served and how many it did not.
async fn api_project_routes(State(state): State<AppState>, _auth: ApiAuth, Path(id): Path<i64>, Query(q): Query<MetricsQuery>) -> Res<Json<serde_json::Value>> {
    state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let hours = q.hours.unwrap_or(24).clamp(1, 24); // samples are kept for 24 hours
    let routes = state.db.route_totals(id, util::now() - hours * 3600, 200)?;
    Ok(Json(serde_json::json!({ "hours": hours, "routes": routes })))
}

async fn api_system_metrics(State(state): State<AppState>, _auth: ApiAuth, Query(q): Query<MetricsQuery>) -> Res<Json<serde_json::Value>> {
    let hours = q.hours.unwrap_or(24).clamp(1, 720);
    Ok(Json(serde_json::json!({
        "hours": hours,
        "points": state.db.metrics_since("host", util::now() - hours * 3600)?,
    })))
}

/// Pair each alert with the project it concerns, for display.
fn with_names(state: &AppState, alerts: Vec<rhinoserve_core::models::Alert>) -> Vec<(rhinoserve_core::models::Alert, String)> {
    alerts
        .into_iter()
        .map(|a| {
            let who = match a.project_id {
                Some(id) => project_name(state, id),
                None => "this server".to_string(),
            };
            (a, who)
        })
        .collect()
}

fn render_alerts(state: &AppState, user: &User, notice: Option<(bool, String)>) -> Res<Markup> {
    let settings = AlertSettings::load(&state.db)?;
    let firing = with_names(state, state.db.firing_alerts()?);
    let recent = with_names(state, state.db.recent_alerts(50)?);
    Ok(views::alerts(&AlertsPage { user: &user.username, settings: &settings, firing: &firing, recent: &recent, notice }))
}

async fn alerts_page(State(state): State<AppState>, AuthUser(user): AuthUser) -> Res {
    Ok(html(render_alerts(&state, &user, None)?))
}

#[derive(Deserialize)]
struct AlertSettingsForm {
    webhook_url: String,
    cpu_pct: String,
    mem_pct: String,
    disk_pct: String,
    down_checks: String,
    notify_live: Option<String>,
}

fn percent(label: &str, raw: &str) -> Result<f64, String> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| (1.0..=100.0).contains(v))
        .ok_or_else(|| format!("{label} must be a number from 1 to 100"))
}

async fn save_alert_settings(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Form(f): Form<AlertSettingsForm>,
) -> Res {
    let parsed = (|| -> Result<_, String> {
        let url = match f.webhook_url.trim() {
            "" => None,
            u => Some(alerts::validate_url(u)?),
        };
        let down = f
            .down_checks
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=20).contains(n))
            .ok_or("\"Down after\" must be a whole number from 1 to 20")?;
        Ok((url, percent("CPU", &f.cpu_pct)?, percent("Memory", &f.mem_pct)?, percent("Disk", &f.disk_pct)?, down))
    })();
    let (url, cpu, mem, disk, down) = match parsed {
        Ok(ok) => ok,
        Err(msg) => {
            return Ok(html_status(StatusCode::BAD_REQUEST, render_alerts(&state, &user, Some((false, msg)))?));
        }
    };
    let before = AlertSettings::load(&state.db)?;
    let mut webhook_note = "webhook unchanged";
    if let Some(url) = url {
        webhook_note = if before.url.is_some() { "webhook replaced" } else { "webhook set" };
        // The key first: if it is damaged, this refuses, and no address is saved without one.
        if before.secret.is_empty() {
            state.db.set_setting(alerts::K_SECRET, &auth::new_token())?;
        }
        state.db.set_setting(alerts::K_URL, &url)?;
    }
    state.db.set_setting(alerts::K_CPU, &cpu.to_string())?;
    state.db.set_setting(alerts::K_MEM, &mem.to_string())?;
    state.db.set_setting(alerts::K_DISK, &disk.to_string())?;
    state.db.set_setting(alerts::K_DOWN_CHECKS, &down.to_string())?;
    state.db.set_setting(alerts::K_NOTIFY_LIVE, if f.notify_live.is_some() { "1" } else { "0" })?;
    state.audit(
        &user.username,
        &ip,
        "alerts.settings",
        "alerts",
        &format!("{webhook_note}; cpu {cpu}% mem {mem}% disk {disk}%; down after {down}; notify on live {}", f.notify_live.is_some()),
    );
    Ok(Redirect::to("/alerts").into_response())
}

async fn send_test_alert(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp) -> Res {
    let result = alerts::send_test(&state).await;
    state.audit(&user.username, &ip, "alerts.test", "alerts", if result.is_ok() { "delivered" } else { "failed" });
    Ok(match result {
        Ok(()) => html(render_alerts(&state, &user, Some((true, "Test notification delivered.".into())))?),
        Err(e) => html_status(
            StatusCode::BAD_GATEWAY,
            render_alerts(&state, &user, Some((false, format!("Delivery failed: {e:#}"))))?,
        ),
    })
}

async fn regenerate_alert_secret(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp) -> Res {
    state.db.set_setting(alerts::K_SECRET, &auth::new_token())?;
    state.audit(&user.username, &ip, "alerts.secret", "alerts", "regenerated");
    Ok(Redirect::to("/alerts").into_response())
}

async fn remove_alert_webhook(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp) -> Res {
    state.db.delete_setting(alerts::K_URL)?;
    state.audit(&user.username, &ip, "alerts.settings", "alerts", "webhook removed");
    Ok(Redirect::to("/alerts").into_response())
}

/// Alerts as JSON. The webhook URL and signing secret are never included.
async fn api_alerts(State(state): State<AppState>, _auth: ApiAuth) -> Res<Json<serde_json::Value>> {
    let settings = AlertSettings::load(&state.db)?;
    Ok(Json(serde_json::json!({
        "webhook_configured": settings.url.is_some() || settings.unreadable.is_some(),
        "firing": state.db.firing_alerts()?,
        "recent": state.db.recent_alerts(50)?,
    })))
}

async fn api_uptime(State(state): State<AppState>, _auth: ApiAuth, Path(id): Path<i64>) -> Res<Json<serde_json::Value>> {
    state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let (total, ok) = state.db.uptime_counts(id, util::now() - 24 * 3600)?;
    let recent = state.db.recent_checks(id, 60)?;
    Ok(Json(serde_json::json!({
        "window_hours": 24,
        "checks": total,
        "ok": ok,
        "up_pct": (total > 0).then_some(100.0 * ok as f64 / total as f64),
        "last": recent.first(),
        "down_alert": state.db.firing_alerts()?.iter().any(|a| a.kind == "down" && a.project_id == Some(id)),
    })))
}

fn project_name(state: &AppState, id: i64) -> String {
    state.db.get_project(id).ok().flatten().map(|p| p.name).unwrap_or_else(|| format!("#{id}"))
}

#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<i64>,
    before: Option<i64>,
}

async fn audit_page(State(state): State<AppState>, AuthUser(user): AuthUser, Query(q): Query<AuditQuery>) -> Res {
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let entries = state.db.recent_audit(limit, q.before)?;
    let next = (entries.len() as i64 == limit).then(|| entries.last().map(|e| e.id)).flatten();
    Ok(html(views::audit(&user.username, &entries, next)))
}

async fn api_audit(State(state): State<AppState>, _auth: ApiAuth, Query(q): Query<AuditQuery>) -> Res<Json<Vec<rhinoserve_core::models::AuditEntry>>> {
    Ok(Json(state.db.recent_audit(q.limit.unwrap_or(100), q.before)?))
}

/// Auto-deploy and previews belong to production projects, not to previews.
pub(crate) fn parent_project(state: &AppState, id: i64) -> Res<Project> {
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

async fn save_auto_deploy(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>, Form(f): Form<AutoDeployForm>) -> Res {
    let p = parent_project(&state, id)?;
    let enabled = f.auto_deploy.is_some();
    state.db.set_auto_deploy(id, enabled)?;
    state.audit(&user.username, &ip, "project.auto_deploy", &p.name, if enabled { "on" } else { "off" });
    if enabled && p.webhook_secret.is_none() {
        state.db.set_webhook_secret(id, &auth::new_token())?;
    }
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

async fn regenerate_webhook(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    let p = parent_project(&state, id)?;
    state.db.set_webhook_secret(id, &auth::new_token())?;
    state.audit(&user.username, &ip, "project.webhook_secret", &p.name, "regenerated");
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
    ClientIp(ip): ClientIp,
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
            state.audit(
                &user.username,
                &ip,
                "project.previews",
                &p.name,
                &format!(
                    "{}; base domain {}; max {max}; inherit production variables {}; {}",
                    if f.previews_enabled.is_some() { "on" } else { "off" },
                    domain.as_deref().unwrap_or("-"),
                    if f.preview_inherit_env.is_some() { "ON" } else { "off" },
                    env_key_changes(&p.preview_env, &env)
                ),
            );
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
    ClientIp(ip): ClientIp,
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
    state.audit(&user.username, &ip, "preview.create", &preview.name, &format!("branch {branch}, deploy {deploy_id}"));
    previews::spawn_evict(&state, evict, p.max_previews);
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

async fn deploy_stream(
    State(state): State<AppState>,
    _u: AuthUser,
    Path((id, did)): Path<(i64, i64)>,
) -> Res<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    state.db.get_deploy(did)?.filter(|d| d.project_id == id).ok_or(AppError::NotFound)?;
    let log = state.paths.build_log(id, did);
    let db = state.db.clone();
    let stream = async_stream::stream! {
        let mut lines = Follower::new(&log, u64::MAX);
        let mut last_status = String::new();
        if let Some(note) = log_was_deleted(&log, &db, did) {
            yield Ok(Event::default().data(serde_json::to_string(&note).unwrap_or_default()));
        }
        loop {
            // Read the status *before* the log: a terminal status means every log line was
            // written already, so an empty read after it really is the end.
            let current = db.get_deploy(did).ok().flatten().map(|d| d.status).unwrap_or_else(|| status::FAILED.into());
            let chunk = lines.read();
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

/// What to show in place of a build log that was cleared out. Every deploy that ended had one.
pub(crate) fn log_was_deleted(path: &FsPath, db: &rhinoserve_core::db::Db, deploy: i64) -> Option<String> {
    let ended = || db.get_deploy(deploy).ok().flatten().is_some_and(|d| status::is_terminal(&d.status));
    (!path.exists() && ended()).then(|| {
        format!("[rhinoserve] this log was deleted to save space: logs are kept for the newest {} deploys of a project\n", deploy::KEEP_LOGS)
    })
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
    let log = state.paths.build_log(id, did);
    Ok(text(log_was_deleted(&log, &state.db, did).unwrap_or_else(|| tail(&log))))
}

async fn app_log(State(state): State<AppState>, _u: AuthUser, Path((id, did)): Path<(i64, i64)>) -> Res {
    state.db.get_deploy(did)?.filter(|d| d.project_id == id).ok_or(AppError::NotFound)?;
    Ok(text(tail(&state.paths.app_log(id, did))))
}

// ---------- JSON API ----------

/// A project as the API shows it: the stored fields, where it is served and how its release is doing.
fn api_view(state: &AppState, project: &rhinoserve_core::models::Project, domains: Vec<String>) -> Res<serde_json::Value> {
    let current = match project.current_deploy_id {
        Some(id) => state.db.get_deploy(id)?,
        None => None,
    };
    let mut view = serde_json::to_value(project)?;
    view["domains"] = domains.into();
    view["status"] = current.map(|d| d.status).into();
    Ok(view)
}

async fn api_projects(State(state): State<AppState>, auth: ApiAuth) -> Res<Json<Vec<serde_json::Value>>> {
    let mut domains = state.db.domains_by_project()?;
    let mut projects = state.db.list_projects()?;
    projects.retain(|p| auth.may_see(p));
    let views = projects.iter().map(|p| api_view(&state, p, domains.remove(&p.id).unwrap_or_default()));
    Ok(Json(views.collect::<Res<_>>()?))
}

async fn api_project(State(state): State<AppState>, _auth: ApiAuth, Path(id): Path<i64>) -> Res<Json<serde_json::Value>> {
    let project = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let deploys = state.db.list_deploys(id, 30)?;
    let view = api_view(&state, &project, state.db.project_domains(id)?)?;
    Ok(Json(serde_json::json!({ "project": view, "deploys": deploys })))
}

async fn api_trigger(State(state): State<AppState>, auth: ApiAuth, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    if !state.db.get_project(id)?.ok_or(AppError::NotFound)?.has_repo() {
        return Ok((StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": crate::sources::NO_REPO, "code": "no_repository" }))).into_response());
    }
    let did = deploy::trigger(&state, id, "api").await?;
    state.audit(&auth.actor(), &ip, "deploy.trigger", &project_name(&state, id), &format!("deploy {did}, api"));
    Ok(Json(serde_json::json!({ "deploy_id": did })).into_response())
}

async fn api_deploy(State(state): State<AppState>, _auth: ApiAuth, Path(id): Path<i64>) -> Res<Json<rhinoserve_core::models::Deploy>> {
    Ok(Json(state.db.get_deploy(id)?.ok_or(AppError::NotFound)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cookies() {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, HeaderValue::from_static("a=1; rhinoserve_session=abc; b=2; rhinoserve_session=def"));
        assert_eq!(cookie_values(&h, "rhinoserve_session").collect::<Vec<_>>(), ["abc", "def"]);
        assert_eq!(cookie_values(&h, "missing").next(), None);
    }

    #[test]
    fn env_changes_name_keys_but_never_values() {
        let old = "A=1\nB=secret-old\nC=3";
        let new = "A=1\nB=secret-new\nD=4";
        let note = env_key_changes(old, new);
        assert_eq!(note, "variables +[D] -[C] ~[B]");
        assert!(!note.contains("secret"));
        assert_eq!(env_key_changes(old, old), "variables unchanged");
    }

    #[tokio::test]
    async fn client_ip_trusts_forwarding_only_from_loopback() {
        use axum::http::Request as HttpRequest;
        let state = crate::state::test_state();
        let ip = |peer: &str, xff: Option<&str>| {
            let mut b = HttpRequest::builder().uri("/");
            for header in xff.iter().flat_map(|x| x.split('|')) {
                b = b.header("x-forwarded-for", header);
            }
            let mut req = b.body(()).unwrap();
            req.extensions_mut().insert(ConnectInfo::<SocketAddr>(format!("{peer}:1234").parse().unwrap()));
            let (mut parts, _) = req.into_parts();
            let state = state.clone();
            async move { ClientIp::from_request_parts(&mut parts, &state).await.unwrap().0 }
        };
        assert_eq!(ip("127.0.0.1", Some("203.0.113.9")).await, "203.0.113.9", "our own proxy is believed");
        assert_eq!(ip("127.0.0.1", Some("1.2.3.4|5.6.7.8, 203.0.113.9")).await, "203.0.113.9", "a proxy may add a header of its own");
        assert_eq!(ip("198.51.100.4", Some("1.2.3.4")).await, "198.51.100.4", "a stranger's header is not");
        assert_eq!(ip("127.0.0.1", Some("not-an-ip")).await, "127.0.0.1");
        assert_eq!(ip("198.51.100.4", None).await, "198.51.100.4");
    }

    #[tokio::test]
    async fn the_project_page_and_api_show_requests_per_route() {
        let state = crate::state::test_state();
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let sample = |route: &str, req, served, client, limited, s5xx| rhinoserve_core::models::RouteSample {
            route: route.into(), ts: util::now() - 30, span_s: 60.0, req, s2xx: served, s3xx: 0,
            s4xx: client + limited, s5xx, limited, upstream_errors: 0, bytes_out: 0, p50_ms: Some(3.0), p95_ms: Some(40.0),
        };
        state.db.record_route_metrics(&[
            (p, sample("GET /orders/:id", 100, 80, 10, 6, 4)),
            (p, sample("POST /login", 20, 20, 0, 0, 0)),
        ]).unwrap();

        let page = |hours| render_project_in(&state, &user, &state.db.get_project(p).unwrap().unwrap(), &HeaderMap::new(), None, None, hours).ok().unwrap().into_string();
        let html = page(24);
        for needle in ["Routes", "/orders/:id", "/login", "Rate limited", "Server errors", "(80.0%)", "?routes=6", "(other)"] {
            assert!(html.contains(needle), "page is missing {needle}");
        }
        assert!(page(1).contains("/orders/:id"));

        let Json(api) = api_project_routes(State(state.clone()), ApiAuth { user: user.clone(), token: None }, Path(p), Query(MetricsQuery { hours: Some(24) })).await.ok().unwrap();
        let first = &api["routes"][0];
        assert_eq!(first["route"], "GET /orders/:id");
        assert_eq!((first["req"].as_i64(), first["served"].as_i64(), first["limited"].as_i64(), first["s5xx"].as_i64(), first["client_errors"].as_i64()), (Some(100), Some(80), Some(6), Some(4), Some(10)));
        assert_eq!(api["routes"].as_array().unwrap().len(), 2);

        // Another project with no traffic gets the empty state, not an empty table.
        let q = state.db.create_project("quiet", "/r", "main").unwrap();
        let empty = render_project_in(&state, &user, &state.db.get_project(q).unwrap().unwrap(), &HeaderMap::new(), None, None, 24).ok().unwrap().into_string();
        assert!(empty.contains("No requests in the last 24 hours"));
    }

    #[tokio::test]
    async fn connecting_doppler_verifies_the_token_hides_it_and_never_audits_it() {
        use axum::routing::get;
        let _serial = crate::doppler::API_LOCK.lock().await;
        // A fake Doppler that accepts exactly one token.
        let app = axum::Router::new().route(
            "/v3/configs/config/secrets/download",
            get(|h: HeaderMap| async move {
                if h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer dp.st.prd.GOODTOKEN1234567890") {
                    (StatusCode::OK, "{\"DATABASE_URL\":\"postgres://x\",\"STRIPE_KEY\":\"sk_live_hunter2\"}")
                } else {
                    (StatusCode::UNAUTHORIZED, "{\"messages\":[\"Invalid Auth token\"]}")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        unsafe { std::env::set_var("RHINOSERVE_DOPPLER_API", &url) };

        let state = crate::state::test_state();
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        let call = |action: &str, token: &str, which: &str| {
            let state = state.clone();
            let user = user.clone();
            let form = DopplerForm { action: action.into(), token: token.into(), preview_token: String::new(), which: which.into() };
            async move {
                save_doppler(State(state), AuthUser(user), ClientIp("127.0.0.1".into()), Path(id), HeaderMap::new(), Form(form))
                    .await
                    .ok()
                    .unwrap()
            }
        };
        let body = |r: Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };

        // A wrong kind of token and a token Doppler rejects are both refused, and nothing is stored.
        let r = call("save", "not-a-token", "").await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("service token"));
        let r = call("save", "dp.st.prd.WRONGTOKEN1234567890", "").await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let page = body(r).await;
        assert!(page.contains("rejected the token") && !page.contains("WRONGTOKEN"), "an error never echoes the token");
        assert_eq!(state.db.get_project(id).unwrap().unwrap().doppler_token, None);

        // The right token is verified, stored, and shown only masked.
        let r = call("save", "dp.st.prd.GOODTOKEN1234567890", "").await;
        assert_eq!(r.status(), StatusCode::OK);
        let page = body(r).await;
        assert!(page.contains("Connected to Doppler") && page.contains("2 variable(s)"), "{page}");
        assert!(page.contains("dp.st.prd.…7890") && !page.contains("GOODTOKEN"), "the saved token is masked");
        assert_eq!(state.db.get_project(id).unwrap().unwrap().doppler_token.as_deref(), Some("dp.st.prd.GOODTOKEN1234567890"));

        // Testing lists variable names, never values.
        let page = body(call("test", "", "").await).await;
        assert!(page.contains("DATABASE_URL") && page.contains("STRIPE_KEY"), "{page}");
        assert!(!page.contains("hunter2") && !page.contains("postgres://x"), "values are never shown");

        // The audit log records that a token was set, not the token.
        let audit = state.db.recent_audit(50, None).unwrap();
        assert!(audit.iter().any(|e| e.action == "doppler.connect" && e.detail == "production token set"));
        assert!(audit.iter().all(|e| !e.detail.contains("GOODTOKEN") && !e.target.contains("GOODTOKEN")));

        // Removing disconnects.
        let page = body(call("remove", "", "production").await).await;
        assert!(page.contains("Disconnected") && page.contains("not connected"));
        assert_eq!(state.db.get_project(id).unwrap().unwrap().doppler_token, None);
        assert_eq!(call("test", "", "").await.status(), StatusCode::BAD_REQUEST, "nothing to test once disconnected");
    }

    #[tokio::test]
    async fn custom_commands_are_validated_saved_shown_and_audited_without_their_content() {
        let state = crate::state::test_state();
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        let call = |install: &str, build: &str, start: &str, health: &str| {
            let (state, user) = (state.clone(), user.clone());
            let form = CommandsForm { install: install.into(), build: build.into(), start: start.into(), health: health.into() };
            async move {
                save_commands(State(state), AuthUser(user), ClientIp("127.0.0.1".into()), Path(id), HeaderMap::new(), Form(form))
                    .await
                    .ok()
                    .unwrap()
            }
        };
        let body = |r: Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };

        let r = call("", "", "./app\nrm -rf /", "").await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("single line"));
        assert_eq!(state.db.get_project(id).unwrap().unwrap().start_command, None, "a refused form saves nothing");

        let r = call("true", "go build -o app .\r\nchmod +x app", "./app --port $PORT", "/healthz").await;
        assert_eq!(r.status(), StatusCode::OK);
        let page = body(r).await;
        assert!(page.contains("Your commands apply from the next deploy"), "{page}");
        for shown in ["go build -o app .", "chmod +x app", "./app --port $PORT", "/healthz"] {
            assert!(page.contains(shown), "the form shows {shown}");
        }
        let p = state.db.get_project(id).unwrap().unwrap();
        assert_eq!(p.build_commands.as_deref(), Some("go build -o app .\nchmod +x app"), "CRLF from the browser is stored as LF");
        assert_eq!(crate::deploy::command_overrides(&state, &p).unwrap().start.as_deref(), Some("./app --port $PORT"));

        let audit = state.db.recent_audit(20, None).unwrap();
        let entry = audit.iter().find(|e| e.action == "project.commands").expect("audited");
        assert_eq!(entry.detail, "custom: install, build, start, health");
        assert!(audit.iter().all(|e| !e.detail.contains("chmod") && !e.detail.contains("PORT")), "commands may carry tokens, so only names are recorded");

        // A preview uses its parent's commands.
        let preview = state.db.create_preview(id, "api-x", "/r", "x").unwrap();
        let pv = state.db.get_project(preview).unwrap().unwrap();
        assert_eq!(crate::deploy::command_overrides(&state, &pv).unwrap().start.as_deref(), Some("./app --port $PORT"));

        // Blank everything and it is back to detection.
        let page = body(call("", "", "", "").await).await;
        assert!(page.contains("Back to the detected commands"));
        assert!(crate::deploy::command_overrides(&state, &state.db.get_project(id).unwrap().unwrap()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_memory_limit_is_shown_validated_saved_and_audited() {
        let state = crate::state::test_state();
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        let save = |memory: Option<&str>| {
            let (state, user) = (state.clone(), user.clone());
            let form = Settings { branch: "main".into(), env: "A=1".into(), memory: memory.map(str::to_string) };
            async move {
                save_settings(State(state), AuthUser(user), ClientIp("127.0.0.1".into()), Path(id), HeaderMap::new(), Form(form)).await.ok().unwrap()
            }
        };
        let body = |r: Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };
        let limit = || state.db.get_project(id).unwrap().unwrap().memory_limit_mb;

        for bad in ["lots", "0", "-1", "1.5", "99999999"] {
            let r = save(Some(bad)).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
            let page = body(r).await;
            assert!(page.contains("The memory limit must be a whole number of MB"), "{page}");
            assert!(page.contains(r#"name="memory" value="512""#), "the page shows the limit in force");
            assert_eq!(limit(), Some(512));
            assert_eq!(state.db.get_project(id).unwrap().unwrap().env, "", "a refused form saves nothing");
        }
        assert_eq!(save(None).await.status(), StatusCode::SEE_OTHER);
        assert_eq!(limit(), Some(512), "a form without the field leaves it alone");
        save(Some(" 1024 ")).await;
        assert_eq!(limit(), Some(1024));
        save(Some("")).await;
        assert_eq!(limit(), None);
        let audit = state.db.recent_audit(20, None).unwrap();
        for change in ["memory limit 512 MB -> 1024 MB", "memory limit 1024 MB -> none"] {
            assert!(audit.iter().any(|e| e.action == "project.settings" && e.detail.contains(change)), "{audit:?}");
        }
    }

    #[test]
    fn scan_repos_lists_only_git_folders() {
        let root = std::env::temp_dir().join(format!("rhinoserve-repos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "b-app/.git",
            "a-app/.git",
            "plain",
            "has space/.git",
            "group/c-app/.git",
            "group/deep/d-app/.git",
            ".hidden/e-app/.git",
            "a-app/inner/f-app/.git",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("file.txt"), "").unwrap();
        let found = scan_repos(&root);
        let names: Vec<_> = found.iter().map(|p| p.strip_prefix(root.to_str().unwrap()).unwrap()).collect();
        // Direct children and one level down; not too deep, hidden, inside a repo, or space-y.
        assert_eq!(names, ["/a-app", "/b-app", "/group/c-app"]);
        assert!(scan_repos(&root.join("missing")).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn the_public_port_form_validates_opens_the_port_and_reverts_on_failure() {
        let state = crate::state::test_state_with_proxy("127.0.0.1:0".parse().unwrap());
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        let free = crate::state::test_port;
        let call = |port: String| {
            let (state, user) = (state.clone(), user.clone());
            async move {
                save_public_port(State(state), AuthUser(user), ClientIp("127.0.0.1".into()), Path(id), HeaderMap::new(), Form(PublicPortForm { port }))
                    .await
                    .ok()
                    .unwrap()
            }
        };
        let body = |r: Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };

        for bad in ["abc", "0", "70000", "-5", "80 80"] {
            let r = call(bad.to_string()).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
            assert!(body(r).await.contains("1 to 65535"));
        }
        assert_eq!(state.db.get_project(id).unwrap().unwrap().public_port, None);

        let port = free();
        let r = call(port.to_string()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let page = body(r).await;
        assert!(page.contains(&format!("Listening on port {port}")) && page.contains("listening"), "{page}");
        assert!(page.contains(&format!(":{port}")), "the page links to it");
        assert_eq!(state.public_ports.open(), vec![port]);

        // A port something else holds is refused and the saved value is unchanged.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = held.local_addr().unwrap().port();
        let r = call(busy.to_string()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("already in use"));
        assert_eq!(state.db.get_project(id).unwrap().unwrap().public_port, Some(port), "the old port is kept");
        assert_eq!(state.public_ports.open(), vec![port], "and still open");

        // Another project cannot take the same port.
        let other = state.db.create_project("web", "/r", "main").unwrap();
        let other_port = free();
        state.db.set_public_port(other, Some(other_port)).unwrap();
        let err = state.db.set_public_port(other, Some(port)).unwrap_err().to_string();
        assert!(err.contains("already the public port of project `api`"));

        // The audit log records the port (it is not a secret) and removal.
        let audit = state.db.recent_audit(20, None).unwrap();
        assert!(audit.iter().any(|e| e.action == "project.public_port" && e.detail == format!("port {port}")));
        let page = body(call(String::new()).await).await;
        assert!(page.contains("Public port removed"));
        assert_eq!(state.public_ports.open(), vec![other_port], "only api's port closed; web's stays open");
        assert!(crate::state::closes(port).await);
        assert!(state.db.recent_audit(20, None).unwrap().iter().any(|e| e.action == "project.public_port" && e.detail == "removed"));
        drop(held);
    }

    #[tokio::test]
    async fn pages_link_to_where_visitors_reach_the_app_and_never_to_its_internal_port() {
        let state = crate::state::test_state_with_proxy("127.0.0.1:8000".parse().unwrap());
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        let deploy = state.db.create_deploy(id, "main", "manual").unwrap();
        state.db.set_deploy_process(deploy, 41234, None).unwrap();
        state.db.promote_deploy(id, deploy).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static("dash.example.com:8080"));
        let body = |r: Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };
        let pages = || async {
            let page = project_page(State(state.clone()), AuthUser(user.clone()), Path(id), Query(RoutesQuery { routes: None }), headers.clone()).await;
            let list = dashboard(State(state.clone()), AuthUser(user.clone()), headers.clone()).await;
            let pages = (body(page.ok().unwrap()).await, body(list.ok().unwrap()).await);
            assert!(!pages.0.contains(":41234\"") && !pages.1.contains(":41234"), "no link to the internal port");
            pages
        };

        let (page, list) = pages().await;
        assert!(page.contains("no domain is set and no public port is open") && !page.contains("Live at"), "{page}");
        assert!(list.contains("no domain yet"));

        // A port that is saved but could not be opened leads nowhere.
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.db.set_public_port(id, Some(taken.local_addr().unwrap().port())).unwrap();
        assert_eq!(crate::ports::sync(&state).await.len(), 1);
        let (page, list) = pages().await;
        assert!(!page.contains("Live at") && list.contains("no domain yet"), "{list}");

        let port = crate::state::test_port();
        crate::ports::change(&state, id, Some(port)).await.unwrap();
        let (page, list) = pages().await;
        assert!(page.contains(&format!("Live at <a href=\"http://dash.example.com:{port}\"")), "{page}");
        assert!(list.contains(&format!("href=\"http://dash.example.com:{port}\"")));

        // A domain comes first; everything else is listed after it.
        state.db.set_project_domains(id, &["api.example.com".into(), "www.example.com".into()]).unwrap();
        let (page, list) = pages().await;
        assert!(page.contains("Live at <a href=\"http://api.example.com:8000\""), "{page}");
        assert!(page.contains("Also at <a href=\"http://www.example.com:8000\"") && page.contains(&format!("Also at <a href=\"http://dash.example.com:{port}\"")));
        assert!(list.contains("href=\"http://api.example.com:8000\""));
    }

    #[tokio::test]
    async fn the_public_port_form_needs_the_proxy() {
        let state = crate::state::test_state(); // proxy off
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        let user = state.db.user_for_session("tok").unwrap().unwrap();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        let r = save_public_port(State(state.clone()), AuthUser(user), ClientIp("127.0.0.1".into()), Path(id), HeaderMap::new(), Form(PublicPortForm { port: "9090".into() }))
            .await
            .ok()
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap().contains("--proxy-bind"));
        assert_eq!(state.db.get_project(id).unwrap().unwrap().public_port, None);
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

}
