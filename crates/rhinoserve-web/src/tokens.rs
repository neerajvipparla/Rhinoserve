//! Who may use the JSON API: someone signed in to the dashboard, or a program with an API token.
//!
//! [`ApiAuth`] is the only way into `/api/` ([`AuthUser`](crate::routes::AuthUser) refuses those
//! paths), so the rules are in one place:
//!
//! - `Authorization: Bearer <token>` means a token and nothing else. A bad one is refused; the
//!   session cookie sent along with it is not tried.
//! - Without that header it is the session cookie, and the cross-site check in `routes::guard`
//!   applies. A token needs no such check, because no browser adds one by itself.
//! - A token for one project reaches that project and its previews. Which project a request is
//!   about is read from the route, so a new route is closed to such tokens until it is one of the
//!   forms `in_scope` knows.

use crate::routes::{AppError, session_of};
use crate::state::AppState;
use axum::Json;
use axum::extract::{FromRequestParts, MatchedPath, Path};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rhinoserve_core::auth;
use rhinoserve_core::models::{ApiToken, Project, User};
use std::collections::HashMap;

/// What every token starts with, so that secret scanners and people can recognise one.
const PREFIX: &str = "rhs_";
/// Longest token name. Short enough for the audit log to always show all of it.
pub const MAX_NAME: usize = 40;

/// The user behind an API request, and the token if it came with one.
pub struct ApiAuth {
    pub user: User,
    pub token: Option<ApiToken>,
}

impl ApiAuth {
    /// Who acted, for the audit log.
    pub fn actor(&self) -> String {
        match &self.token {
            Some(t) => format!("token {} #{} ({})", t.name, t.id, self.user.username),
            None => self.user.username.clone(),
        }
    }

    /// Whether this request may see a project. The extractor has already checked the project in the
    /// path; this is for handlers that list projects or find them in another way.
    pub fn may_see(&self, project: &Project) -> bool {
        self.token.as_ref().and_then(|t| t.project_id).is_none_or(|only| project.id == only || project.parent_id == Some(only))
    }
}

/// The token in the `Authorization` header: `Some` whenever the header says `Bearer`, even if what
/// follows is nonsense.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.as_bytes();
    let scheme = value.get(..6)?;
    (scheme.eq_ignore_ascii_case(b"bearer") && value.get(6).is_none_or(|c| *c == b' '))
        .then(|| std::str::from_utf8(&value[6..]).unwrap_or("").trim())
}

/// A new token, and the hash to store.
pub fn new_token() -> (String, String) {
    let token = format!("{PREFIX}{}", auth::new_token());
    let hash = auth::sha256_hex(&token);
    (token, hash)
}

fn refuse(status: StatusCode, message: &str) -> Response {
    let mut res = (status, Json(serde_json::json!({ "error": message }))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        res.headers_mut().insert(WWW_AUTHENTICATE, axum::http::HeaderValue::from_static("Bearer"));
    }
    res
}

impl ApiAuth {
    /// Whether the same request would still be let in. To be asked again when its body took long: a
    /// token may have been revoked meanwhile, and a session ended.
    pub fn still_valid(&self, state: &AppState, headers: &HeaderMap) -> anyhow::Result<bool> {
        Ok(match (&self.token, bearer(headers)) {
            (Some(token), Some(sent)) => state.db.user_for_api_token(&auth::sha256_hex(sent))?.is_some_and(|(_, now)| now.id == token.id),
            (None, None) => session_of(state, headers)?.is_some_and(|(user, _)| user.id == self.user.id),
            _ => false,
        })
    }
}

impl FromRequestParts<AppState> for ApiAuth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let failed = |e: anyhow::Error| AppError::Internal(e).into_response();
        let Some(token) = bearer(&parts.headers) else {
            return match session_of(state, &parts.headers).map_err(failed)? {
                Some((user, _)) => Ok(Self { user, token: None }),
                None => Err(refuse(StatusCode::UNAUTHORIZED, "sign in, or send an API token as `Authorization: Bearer <token>`")),
            };
        };
        let Some((user, token)) = state.db.user_for_api_token(&auth::sha256_hex(token)).map_err(failed)? else {
            return Err(refuse(StatusCode::UNAUTHORIZED, "this API token is wrong, expired or revoked"));
        };
        if let Some(project) = token.project_id
            && !in_scope(parts, state, project).await.map_err(failed)? {
                // The same answer whether or not the other project exists.
                return Err(refuse(StatusCode::FORBIDDEN, "this API token is for one project and cannot do that"));
            }
        Ok(Self { user, token: Some(token) })
    }
}

/// Whether a request is about `project` or one of its previews. Decided by the form of the route:
///
/// - `/api/v1/projects/{id}` and everything below it: the project in the path;
/// - `/api/v1/deploys/{id}` and everything below it: the project that deploy belongs to;
/// - `GET /api/v1/projects`: yes, and the handler shows only what [`ApiAuth::may_see`] allows.
///
/// Anything else is about the whole server, and the answer is no.
async fn in_scope(parts: &mut Parts, state: &AppState, project: i64) -> anyhow::Result<bool> {
    let route = parts.extensions.get::<MatchedPath>().map(|m| m.as_str().to_string()).unwrap_or_default();
    if route == "/api/v1/projects" {
        return Ok(parts.method == axum::http::Method::GET);
    }
    let id = Path::<HashMap<String, String>>::from_request_parts(parts, state).await.ok().and_then(|p| p.get("id")?.parse::<i64>().ok());
    let Some(id) = id else { return Ok(false) };
    let below = |base: &str| route.strip_prefix(base).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    let about = if below("/api/v1/projects/{id}") {
        id
    } else if below("/api/v1/deploys/{id}") {
        match state.db.get_deploy(id)? {
            Some(d) => d.project_id,
            None => return Ok(false),
        }
    } else {
        return Ok(false);
    };
    Ok(about == project || state.db.find_project(about)?.is_some_and(|p| p.parent_id == Some(project)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn a_bearer_header_is_recognised_however_it_is_written() {
        let of = |v: &'static [u8]| {
            let mut h = HeaderMap::new();
            h.insert(AUTHORIZATION, HeaderValue::from_bytes(v).unwrap());
            bearer(&h).map(str::to_string)
        };
        assert_eq!(of(b"Bearer rhs_x").as_deref(), Some("rhs_x"));
        assert_eq!(of(b"bearer   rhs_x ").as_deref(), Some("rhs_x"));
        // Claims to be a token, so it must be treated as a (bad) one, never as "no token".
        for broken in [&b"Bearer"[..], b"Bearer ", b"Bearer \xff\xfe"] {
            assert_eq!(of(broken).as_deref(), Some(""));
        }
        for other in [&b"Basic abc"[..], b"Bearerx y", b"", b"x"] {
            assert_eq!(of(other), None);
        }
        assert_eq!(bearer(&HeaderMap::new()), None);
    }

    #[test]
    fn the_audit_log_names_the_token_in_full() {
        let user = User { id: 1, username: "a".repeat(64) };
        let token = ApiToken { id: 123_456, user_id: 1, name: "n".repeat(MAX_NAME), project_id: None, created_at: 0, expires_at: None, last_used_at: None };
        let actor = ApiAuth { user: user.clone(), token: Some(token) }.actor();
        // The store keeps 64 characters of it.
        assert!(actor.chars().take(64).collect::<String>().contains("nnn #123456 "), "{actor}");
        assert_eq!(ApiAuth { user, token: None }.actor(), "a".repeat(64));
    }
}
