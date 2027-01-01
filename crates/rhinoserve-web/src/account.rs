//! The account page: changing the password, two-factor sign-in, and API tokens.
//!
//! Everything that would let someone with a stolen session keep the account, or keep its owner out
//! (a new password, two-factor sign-in on or off, new recovery codes, an API token), asks for the
//! password.

use crate::routes::{AppError, AuthUser, ClientIp, Res, check_password, host_of, html_status, session_of};
use crate::state::AppState;
use crate::tokens::{self, MAX_NAME};
use crate::ui::{Nav, alert, badge, card, card_flush, empty, page, page_head};
use axum::Form;
use axum::extract::{Path, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use maud::{Markup, PreEscaped, html as markup};
use rhinoserve_core::models::{ApiToken, Project, User};
use rhinoserve_core::util::{self, fmt_ts};
use rhinoserve_core::auth;
use rhinoserve_core::store::CredentialsChanged;
use serde::Deserialize;
use std::fmt::Write;

const WRONG_PASSWORD: &str = "That is not your current password. Nothing was changed.";

/// Pages here can show a secret, so neither the browser nor anything in between may keep one.
pub(crate) fn private(mut res: Response) -> Response {
    res.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// The account page with something to say, and `reveal` for what is shown only once.
fn answer(state: &AppState, user: &User, status: StatusCode, message: Option<&str>, reveal: Markup) -> Res {
    let two_factor = state.db.two_factor(user.id)?.map(|t| t.codes_left);
    let tokens = state.db.api_tokens(user.id)?;
    let projects = state.db.list_top_level_projects()?;
    let kind = if status.is_success() { "success" } else { "destructive" };
    Ok(private(html_status(
        status,
        page("Account", Some(&user.username), Nav::None, false, markup! {
            (page_head("Account", Some(&format!("Signed in as {}.", user.username)), markup! {}))
            div.stack {
                @if let Some(m) = message { (alert(kind, m)) }
                (reveal)
                (password_card())
                (two_factor_card(two_factor))
                (tokens_card(&tokens, &projects))
            }
        }),
    )))
}

fn refuse(state: &AppState, user: &User, message: &str) -> Res {
    answer(state, user, StatusCode::BAD_REQUEST, Some(message), markup! {})
}

pub async fn page_get(State(state): State<AppState>, AuthUser(user): AuthUser) -> Res {
    answer(&state, &user, StatusCode::OK, None, markup! {})
}

// ---------- password ----------

pub(crate) fn password_field(id: &str, label: &str, name: &str, autocomplete: &str) -> Markup {
    markup! {
        div.field { label for=(id) { (label) } input.input id=(id) type="password" name=(name) autocomplete=(autocomplete) required; }
    }
}

fn password_card() -> Markup {
    card(Some("Password"), Some("Changing it signs you out everywhere else. API tokens keep working: revoke the ones you no longer trust."), markup! {
        form method="post" action="/account/password" {
            (password_field("pc", "Current password", "current", "current-password"))
            (password_field("pn", "New password", "new", "new-password"))
            (password_field("pr", "Repeat the new password", "repeat", "new-password"))
            div.field { button.btn type="submit" { "Change password" } }
        }
    })
}

#[derive(Deserialize)]
pub struct PasswordForm {
    current: String,
    new: String,
    repeat: String,
}

pub async fn change_password(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<PasswordForm>) -> Res {
    if f.new != f.repeat {
        return refuse(&state, &user, "The two new passwords are not the same. Nothing was changed.");
    }
    if let Err(why) = auth::check_new_password(&f.new) {
        return refuse(&state, &user, &format!("Nothing was changed: {why}."));
    }
    let Some((_, checked)) = check_password(&state, &ip, &user.username, f.current).await? else {
        return refuse(&state, &user, WRONG_PASSWORD);
    };
    let hash = state.passwords.hash(&ip, f.new).await.map_err(|auth::Busy| AppError::Busy)??;
    let Some((_, session)) = session_of(&state, &headers)? else { return Ok(Redirect::to("/login").into_response()) };
    state.db.set_password(user.id, Some(&checked), &hash, Some(&session))?;
    state.audit(&user.username, &ip, "account.password", &user.username, "changed");
    answer(&state, &user, StatusCode::OK, Some("Password changed. Your other sessions were signed out."), markup! {})
}

// ---------- two-factor sign-in ----------

fn two_factor_card(codes_left: Option<i64>) -> Markup {
    let about = "After your password, sign-in also asks for a six-digit code from an authenticator app on your phone.";
    card(Some("Two-factor sign-in"), Some(about), markup! {
        @match codes_left {
            None => {
                form method="post" action="/account/two-factor/start" {
                    button.btn type="submit" { "Set up two-factor sign-in" }
                }
            }
            Some(left) => {
                p { (badge("success", "on")) " " span.muted { (left) " recovery code(s) left" } }
                @if left < 3 { p.help { "Make new recovery codes before these run out: they are how you get in without your phone." } }
                form method="post" style="margin-top:16px" {
                    (password_field("tp", "Your password", "password", "current-password"))
                    div.field {
                        button.btn.outline type="submit" formaction="/account/two-factor/recovery-codes" { "Make new recovery codes" }
                        " "
                        button.btn.destructive type="submit" formaction="/account/two-factor/disable" { "Turn off" }
                    }
                }
            }
        }
    })
}

/// A QR code as SVG: dark squares on white whatever the theme, because cameras need the contrast.
fn qr(text: &str) -> Markup {
    let Ok(code) = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium) else { return markup! {} };
    let size = code.size();
    let mut path = String::new();
    for (x, y) in (0..size).flat_map(|y| (0..size).map(move |x| (x, y))) {
        if code.get_module(x, y) {
            let _ = write!(path, "M{x} {y}h1v1h-1z");
        }
    }
    PreEscaped(format!(
        r##"<svg viewBox="-4 -4 {0} {0}" width="220" height="220" role="img" aria-label="QR code for your authenticator app" shape-rendering="crispEdges"><path fill="#fff" d="M-4-4h{0}v{0}h-{0}z"/><path d="{path}"/></svg>"##,
        size + 8
    ))
}

/// The setup step. The new secret is not stored yet: it travels in the form, and only counts once a
/// code made from it and the password have come back.
fn setup_page(user: &User, host: &str, secret: &str, error: Option<&str>) -> Res {
    let Some(text) = auth::totp_secret_text(secret) else { return Ok(Redirect::to("/account").into_response()) };
    let link = auth::otpauth_url(&text, &user.username, host);
    let status = if error.is_some() { StatusCode::BAD_REQUEST } else { StatusCode::OK };
    Ok(private(html_status(
        status,
        page("Two-factor sign-in", Some(&user.username), Nav::None, false, markup! {
            (page_head("Set up two-factor sign-in", Some("It is not on yet. It is once you enter a code from your app."), markup! {}))
            div.stack {
                @if let Some(e) = error { (alert("destructive", e)) }
                (card(Some("1. Add it to your authenticator app"), Some("Scan this with the app, or open the link on your phone, or type the key in."), markup! {
                    (qr(&link))
                    p style="margin-top:12px" { a href=(link) { "Open in an authenticator app" } }
                    p { "Key: " code { (auth::grouped(&text)) } }
                }))
                (card(Some("2. Confirm"), None, markup! {
                    form method="post" action="/account/two-factor/confirm" {
                        input type="hidden" name="secret" value=(secret);
                        div.field { label for="tc" { "The six-digit code it shows" } input.input #tc type="text" name="code" inputmode="numeric" autocomplete="one-time-code" required; }
                        (password_field("tp", "Your password", "password", "current-password"))
                        div.field { button.btn type="submit" { "Turn on" } " " a.btn.outline href="/account" { "Cancel" } }
                    }
                }))
            }
        }),
    )))
}

pub async fn start_two_factor(State(state): State<AppState>, AuthUser(user): AuthUser, headers: HeaderMap) -> Res {
    if state.db.two_factor(user.id)?.is_some() {
        return refuse(&state, &user, "Two-factor sign-in is already on. To set up another phone, turn it off first.");
    }
    setup_page(&user, &host_of(&headers), &auth::new_totp_secret(), None)
}

#[derive(Deserialize)]
pub struct ConfirmForm {
    secret: String,
    code: String,
    password: String,
}

pub async fn confirm_two_factor(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<ConfirmForm>) -> Res {
    if state.db.two_factor(user.id)?.is_some() {
        return refuse(&state, &user, "Two-factor sign-in is already on.");
    }
    let host = host_of(&headers);
    let Some(step) = auth::check_totp(&f.secret, &f.code, util::now()) else {
        return setup_page(&user, &host, &f.secret, Some("That code is not right. Check that the time on your phone and on this server is correct, and enter the code the app shows now."));
    };
    let Some((_, checked)) = check_password(&state, &ip, &user.username, f.password).await? else {
        return setup_page(&user, &host, &f.secret, Some("That is not your password. Two-factor sign-in is still off."));
    };
    let Some((_, session)) = session_of(&state, &headers)? else { return Ok(Redirect::to("/login").into_response()) };
    let codes = auth::new_recovery_codes();
    state.db.enable_two_factor(user.id, &checked, &f.secret, step, &hashes(&codes), &session)?;
    state.audit(&user.username, &ip, "account.two_factor", &user.username, "on");
    answer(&state, &user, StatusCode::OK, Some("Two-factor sign-in is on. Your other sessions were signed out."), codes_card(&codes))
}

fn hashes(codes: &[String]) -> Vec<String> {
    codes.iter().filter_map(|c| auth::recovery_code_hash(c)).collect()
}

fn codes_card(codes: &[String]) -> Markup {
    card(
        Some("Save your recovery codes now"),
        Some("They are shown only this once. Each one gets you in one time, instead of a code from your phone. Keep them where you can reach them without it."),
        markup! { pre.log { @for c in codes { (c) "\n" } } },
    )
}

#[derive(Deserialize)]
pub struct ConfirmPassword {
    password: String,
}

pub async fn disable_two_factor(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<ConfirmPassword>) -> Res {
    let Some((_, checked)) = check_password(&state, &ip, &user.username, f.password).await? else {
        return refuse(&state, &user, WRONG_PASSWORD);
    };
    if state.db.disable_two_factor(user.id, Some(&checked))? {
        state.audit(&user.username, &ip, "account.two_factor", &user.username, "off");
    }
    answer(&state, &user, StatusCode::OK, Some("Two-factor sign-in is off. Your password alone gets you in."), markup! {})
}

pub async fn new_recovery_codes(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<ConfirmPassword>) -> Res {
    let Some((_, checked)) = check_password(&state, &ip, &user.username, f.password).await? else {
        return refuse(&state, &user, WRONG_PASSWORD);
    };
    if state.db.two_factor(user.id)?.is_none() {
        return refuse(&state, &user, "Two-factor sign-in is off, so there is nothing to recover from.");
    }
    let codes = auth::new_recovery_codes();
    state.db.replace_recovery_codes(user.id, &checked, &hashes(&codes))?;
    state.audit(&user.username, &ip, "account.recovery_codes", &user.username, "replaced");
    answer(&state, &user, StatusCode::OK, Some("New recovery codes made. The old ones no longer work."), codes_card(&codes))
}

/// The second step of signing in. `pending` proves that the password was right.
pub fn code_page(pending: &str, error: Option<&str>) -> Markup {
    page("Sign in", None, Nav::None, false, markup! {
        div.auth { div.card {
            div.card-header {
                h1.card-title style="font-size:20px" { "Enter your code" }
                p.card-description { "The six digits your authenticator app shows for Rhino Serve, or one of your recovery codes." }
            }
            div.card-content {
                @if let Some(e) = error { div style="margin-bottom:16px" { (alert("destructive", e)) } }
                form method="post" action="/login/code" {
                    input type="hidden" name="pending" value=(pending);
                    div.field { label for="c" { "Code" } input.input #c type="text" name="code" autocomplete="one-time-code" autocapitalize="off" spellcheck="false" autofocus required; }
                    div.field { button.btn type="submit" style="width:100%" { "Sign in" } }
                }
                p.help { "Lost your phone and your codes? Someone with root access can run " code { "rhinoserve user disable-two-factor" } " on the server." }
            }
        } }
    })
}

// ---------- API tokens ----------

/// How long a token can be made to last, in days.
const LIFETIMES: [i64; 4] = [7, 30, 90, 365];

fn tokens_card(tokens: &[ApiToken], projects: &[Project]) -> Markup {
    let scope = |t: &ApiToken| match t.project_id {
        None => "everything".to_string(),
        Some(id) => projects.iter().find(|p| p.id == id).map_or_else(|| format!("project #{id}"), |p| p.name.clone()),
    };
    markup! {
        (card_flush("API tokens", markup! {}, markup! {
            @if tokens.is_empty() { (empty("No tokens yet. A token lets a script or the command line use this server as you. Create one below.")) } @else {
                div.table-wrap { table {
                    thead { tr { th { "Name" } th { "Can use" } th { "Last used" } th { "Expires" } th {} } }
                    tbody { @for t in tokens { tr {
                        td { (t.name) }
                        td { (scope(t)) }
                        td.muted { (t.last_used_at.map_or("never".into(), fmt_ts)) }
                        td.muted {
                            @match t.expires_at {
                                None => { "never" }
                                Some(at) if at <= util::now() => { (badge("destructive", "expired")) }
                                Some(at) => { (fmt_ts(at)) }
                            }
                        }
                        td { form method="post" action=(format!("/account/tokens/{}/revoke", t.id)) data-confirm=(format!("Revoke the token {}? Whatever uses it stops working at once.", t.name)) onsubmit="return confirm(this.dataset.confirm)" {
                            button.btn.outline.sm type="submit" { "Revoke" }
                        } }
                    } } }
                } }
            }
        }))
        (card(Some("New API token"), Some("Whoever has it can deploy, stop and roll back, and read and change variables, secrets included. Give it only the project it needs."), markup! {
            form method="post" action="/account/tokens" {
                div.field { label for="tn" { "Name" } input.input #tn type="text" name="name" maxlength=(MAX_NAME) placeholder="ci" autocomplete="off" required; }
                div.field { label for="ts" { "What it can use" } select.input #ts name="project" {
                    option value="" { "Everything I can" }
                    @for p in projects { option value=(p.id) { "Only " (p.name) " and its previews" } }
                } }
                div.field { label for="te" { "Expires" } select.input #te name="days" {
                    @for d in LIFETIMES { option value=(d) selected[d == 90] { "after " (d) " days" } }
                    option value="" { "never" }
                } }
                (password_field("tw", "Your password", "password", "current-password"))
                div.field { button.btn type="submit" { "Create token" } }
            }
        }))
    }
}

#[derive(Deserialize)]
pub struct TokenForm {
    name: String,
    /// A project's ID. Empty for everything.
    project: String,
    /// Empty for never.
    days: String,
    password: String,
}

pub async fn create_token(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<TokenForm>) -> Res {
    let name = f.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return refuse(&state, &user, &format!("Give the token a name of 1 to {MAX_NAME} characters."));
    }
    // A value that is not understood must never end up meaning "everything" or "never".
    let project = match f.project.as_str() {
        "" => None,
        id => match id.parse().ok().map(|id| state.db.get_project(id)).transpose()?.flatten().filter(|p| p.parent_id.is_none()) {
            Some(p) => Some(p),
            None => return refuse(&state, &user, "That project does not exist (any more). No token was made."),
        },
    };
    let days = match f.days.as_str() {
        "" => None,
        d => match d.parse().ok().filter(|d| LIFETIMES.contains(d)) {
            Some(d) => Some(d),
            None => return refuse(&state, &user, "Choose one of the listed times for the token to expire."),
        },
    };
    let Some((_, checked)) = check_password(&state, &ip, &user.username, f.password).await? else {
        return refuse(&state, &user, "That is not your password. No token was made.");
    };
    let (token, hash) = tokens::new_token();
    let id = match state.db.create_api_token(user.id, &checked, name, &hash, project.as_ref().map(|p| p.id), days.map(|d| util::now() + d * 86_400)) {
        Ok(id) => id,
        Err(e) if e.is::<CredentialsChanged>() => return Err(e.into()),
        Err(e) => return refuse(&state, &user, &format!("No token was made: {e}.")),
    };
    let detail = format!(
        "#{id}; {}; {}",
        project.as_ref().map_or("everything".into(), |p| format!("project {}", p.name)),
        days.map_or("never expires".into(), |d| format!("expires after {d} days"))
    );
    state.audit(&user.username, &ip, "token.create", name, &detail);
    let reveal = card(Some("Copy your token now"), Some("It is shown only this once. Send it as the header `Authorization: Bearer <token>`."), markup! { pre.log { (token) } });
    answer(&state, &user, StatusCode::OK, Some(&format!("Created the token {name}.")), reveal)
}

pub async fn revoke_token(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>) -> Res {
    let name = state.db.delete_api_token(user.id, id)?.ok_or(AppError::NotFound)?;
    state.audit(&user.username, &ip, "token.revoke", &name, &format!("#{id}"));
    answer(&state, &user, StatusCode::OK, Some(&format!("Revoked the token {name}. It no longer works.")), markup! {})
}
