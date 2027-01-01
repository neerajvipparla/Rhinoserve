//! The setup a new owner goes through on the first visit.
//!
//! Until someone has an account this is open to whoever can reach the dashboard, so that part is
//! small: [`page_get`] shows a form and tells nobody anything, and [`create_owner`] wants the code from
//! the one-time link that `rhinoserve setup-link` prints. The code stands behind the `#` of the link,
//! which browsers do not send, so it is in no log, no `Referer`, and opening the link does not use it
//! up. Everything after the account is for someone who is signed in, like every other page.
//!
//! How far the setup has come is kept in the database ([`SETUP_STEP`]), so it goes on after a reload, a
//! restart or on another computer. Whether a step is done is read from the server itself wherever it
//! shows there: a step cannot be marked done and not be.

use crate::account::{password_field, private};
use crate::https::{self, Mode};
use crate::routes::{self, AppError, AuthUser, ClientIp, Res, SecureCookie, check_password, html_status, session_of};
use crate::state::AppState;
use crate::ui::{Nav, alert, badge, card, icon, page, page_head, status_badge};
use crate::{deploy as deploys, domaincheck, source_ui, sources, views};
use axum::Form;
use axum::extract::{Query, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect};
use maud::{Markup, PreEscaped, html as markup};
use rhinoserve_core::auth::{self, Limit};
use rhinoserve_core::{config, ssh};
use rhinoserve_core::models::{Project, User, status};
use rhinoserve_core::pg::PgCheck;
use rhinoserve_core::store::SETUP_STEP;
use rhinoserve_core::util::{normalize_domain, redact_url};
use serde::Deserialize;
use std::time::Duration;

/// How long a setup link works.
pub const LINK_TTL: i64 = 3600;
/// Wrong codes allowed for one address in a period.
const MAX_CODES: u32 = 10;
const CODE_WINDOW: Duration = Duration::from_secs(300);
/// Databases one user may try out in a period.
const MAX_CHECKS: u32 = 10;
const CHECK_WINDOW: Duration = Duration::from_secs(300);
/// From looking up the name to being signed in.
const CHECK_LIMIT: Duration = Duration::from_secs(10);

/// What the owner said they saved. Nothing else can know.
const KEY_SAVED: &str = "setup.key_saved";
/// Ports to try for an app without a domain.
const APP_PORTS: std::ops::RangeInclusive<u16> = 8100..=8119;
/// What was tried for HTTPS (mode, domain, email), to fill in again if it did not work.
const TRIED: &str = "setup.https";
const DATABASE_URL: &str = "DATABASE_URL";
/// The project this setup made, as [`mark`] writes it.
const PROJECT: &str = "setup.project";

/// What comes after the account.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    Domain,
    Key,
    Project,
    Database,
    Deploy,
}

const STEPS: [(Step, &str, &str); 5] = [
    (Step::Domain, "domain", "Domain"),
    (Step::Key, "key", "Recovery key"),
    (Step::Project, "project", "Project"),
    (Step::Database, "database", "Database"),
    (Step::Deploy, "deploy", "Deploy"),
];

impl Step {
    fn as_str(self) -> &'static str {
        STEPS[self as usize].1
    }
}

/// Whether the setup was started and not finished.
pub fn is_open(state: &AppState) -> anyhow::Result<bool> {
    Ok(state.db.get_setting(SETUP_STEP)?.is_some())
}

/// Every step after the account is for a signed-in admin while the setup is open. Otherwise, back to
/// the dashboard.
macro_rules! only_while_open {
    ($state:expr) => {
        if !is_open(&$state)? {
            return Ok(Redirect::to("/").into_response());
        }
    };
}

// ---------- the account ----------

const BAD_LINK: &str = "This setup link does not work. It may have been used, be more than an hour old, or have been replaced by a newer one. On the server, run `sudo rhinoserve setup-link` to get a new one.";

/// Takes the code from the address into the form and out of the address bar. Kept for a reload, in
/// this tab only, until the server says that it is no good.
const CODE_JS: &str = r#"
(function(){
  var f=document.getElementById('code'), c=location.hash.slice(1);
  if(c){ f.value=c; sessionStorage.setItem('setup',c); history.replaceState(null,'',location.pathname); }
  else if(!f.value){ if(f.dataset.refused) sessionStorage.removeItem('setup'); else f.value=sessionStorage.getItem('setup')||''; }
  if(f.value){ document.getElementById('code-field').hidden=true; document.getElementById('su').focus(); }
})();
"#;

fn owner_page(error: Option<&str>, code: &str, username: &str) -> Markup {
    page("Set up", None, Nav::None, false, markup! {
        div.auth { div.card {
            div.card-header {
                h1.card-title style="font-size:20px" { "Set up Rhino Serve" }
                p.card-description { "First, an account for you. You will sign in with it from now on." }
            }
            div.card-content {
                @if let Some(e) = error { div style="margin-bottom:16px" { (alert("destructive", e)) } }
                form method="post" action="/setup" {
                    // Hidden by the script if the link brought the code, and if not, it has to be pasted.
                    div.field #code-field {
                        label for="code" { "Setup link" }
                        input.input #code type="text" name="code" value=(code) data-refused=[error.map(|_| "yes")] autocomplete="off" autocapitalize="off" spellcheck="false" required;
                        p.help { "Paste the whole link here. To get one, run " code { "sudo rhinoserve setup-link" } " on the server." }
                    }
                    div.field { label for="su" { "User name" } input.input #su type="text" name="username" value=(username) maxlength="64" autocomplete="username" autocapitalize="off" spellcheck="false" required; }
                    (password_field("sp", "Password", "password", "new-password"))
                    p.help { "At least 8 characters. Whoever has it controls this server." }
                    (password_field("sr", "Repeat the password", "repeat", "new-password"))
                    div.field { button.btn type="submit" style="width:100%" { "Create account" } }
                }
                script { (PreEscaped(CODE_JS)) }
            }
        } }
    })
}

#[derive(Deserialize)]
pub struct StepQuery {
    /// Look at this step instead of the one that is next.
    step: Option<Step>,
}

/// For someone who opens the address a form was sent to, or whose page refreshes itself there.
pub async fn back(AuthUser(_): AuthUser) -> Redirect {
    Redirect::to("/setup")
}

pub async fn page_get(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<StepQuery>) -> Res {
    let Some((user, _)) = session_of(&state, &headers)? else {
        if state.db.user_count()? > 0 {
            return Ok(Redirect::to("/login").into_response());
        }
        return Ok(private(html_status(StatusCode::OK, owner_page(None, "", "admin"))));
    };
    only_while_open!(state);
    let step = match q.step {
        Some(step) => step,
        None => current(&state)?,
    };
    render(&state, &user, &headers, step, StatusCode::OK, None, None)
}

#[derive(Deserialize)]
pub struct OwnerForm {
    /// The code, or the whole link.
    code: String,
    username: String,
    password: String,
    repeat: String,
}

pub async fn create_owner(State(state): State<AppState>, ClientIp(ip): ClientIp, SecureCookie(secure): SecureCookie, Form(f): Form<OwnerForm>) -> Res {
    let code = f.code.rsplit('#').next().unwrap_or("").trim();
    let username = f.username.trim();
    let again = |status: StatusCode, why: &str, code: &str| Ok(private(html_status(status, owner_page(Some(why), code, username))));
    let dead = || -> Res {
        if state.db.user_count()? > 0 {
            return Ok(html_status(StatusCode::GONE, views::login(Some("This server is set up already, so the setup link no longer works. Sign in instead."), false)));
        }
        again(StatusCode::GONE, BAD_LINK, "")
    };

    let hash = auth::sha256_hex(code);
    if !state.db.setup_link_fits(&hash)? {
        // Only wrong codes count: through an SSH tunnel everybody has the same address, and someone else's
        // mistakes must not keep the owner out. The code is far too long to guess.
        if state.db.user_count()? == 0 {
            let limit = [Limit { key: format!("setup {}", auth::address_key(&ip)), max: MAX_CODES, period: CODE_WINDOW }];
            if let Err(wait) = state.throttle.attempt(&limit) {
                return again(StatusCode::TOO_MANY_REQUESTS, &format!("Too many wrong links from your network address. Wait {} minute(s), or use the newest link.", wait.as_secs() / 60 + 1), "");
            }
            state.audit_unauth("anonymous", &ip, "setup.refused", "", "wrong or expired setup link");
        }
        return dead();
    }

    // From here on the visitor holds the right code, so the work below is not for strangers.
    let wrong = if f.password != f.repeat { Err("the two passwords are not the same") } else { auth::check_username(username).and_then(|()| auth::check_new_password(&f.password)) };
    if let Err(why) = wrong {
        return again(StatusCode::BAD_REQUEST, &format!("No account was created: {why}."), code);
    }
    let password_hash = state.passwords.hash(&ip, f.password).await.map_err(|auth::Busy| AppError::Busy)??;
    let Some(id) = state.db.claim_setup_link(&hash, username, &password_hash, Step::Domain.as_str())? else { return dead() };
    state.audit(username, &ip, "setup.owner", username, "created with the setup link");
    let user = User { id, username: username.to_string() };
    let mut res = routes::start_session(&state, &user, &password_hash, None, &ip, secure)?;
    res.headers_mut().insert(LOCATION, HeaderValue::from_static("/setup"));
    Ok(res)
}

// ---------- the steps ----------

/// What tells a project from every other, before and after it. SQLite gives the number of a deleted
/// project to the next one, so the number alone does not.
fn mark(p: &Project) -> String {
    format!("{} {} {}", p.id, p.created_at, p.name)
}

/// The project the setup made, while it exists. Never another one: it is about to get a password.
fn project_of(state: &AppState) -> anyhow::Result<Option<Project>> {
    let made = state.db.get_setting(PROJECT)?.unwrap_or_default();
    let Some(id) = made.split(' ').next().and_then(|id| id.parse().ok()) else { return Ok(None) };
    Ok(state.db.find_project(id)?.filter(|p| p.unreadable.is_none() && mark(p) == made))
}

/// The project a form was sent for, if the setup is still about it: a page can stay open for long.
fn project_sent(state: &AppState, sent: &str) -> anyhow::Result<Result<Project, String>> {
    Ok(match project_of(state)? {
        Some(p) if mark(&p) == sent => Ok(p),
        Some(p) => Err(format!("The page you sent was about another project. The setup is now about {}: check that this is the one you mean, then try again.", p.name)),
        None => Err("The project that page was about is gone, or its secrets cannot be read.".into()),
    })
}

fn about(p: &Project) -> Markup {
    markup! { input type="hidden" name="project" value=(mark(p)); }
}

fn current(state: &AppState) -> anyhow::Result<Step> {
    let stored = state.db.get_setting(SETUP_STEP)?.unwrap_or_default();
    Ok(STEPS.iter().find(|(_, name, _)| *name == stored).map_or(Step::Domain, |(step, ..)| *step))
}

fn database_of(p: &Project) -> Option<String> {
    config::parse_env(&p.env).ok()?.into_iter().rfind(|(k, _)| k == DATABASE_URL).map(|(_, v)| v)
}

fn has_database(p: &Project) -> bool {
    database_of(p).is_some()
}

fn done(state: &AppState, project: Option<&Project>) -> anyhow::Result<[bool; 5]> {
    Ok([
        https::working_dashboard(state).is_some(),
        state.db.get_setting(KEY_SAVED)?.is_some(),
        project.is_some(),
        project.is_some_and(has_database),
        project.is_some_and(|p| p.current_deploy_id.is_some()),
    ])
}

/// On to the next step after `step` that is not done yet.
fn go_on(state: &AppState, step: Step) -> Res {
    let done = done(state, project_of(state)?.as_ref())?;
    let next = STEPS.iter().skip(step as usize + 1).find(|(s, ..)| !done[*s as usize]).map_or(Step::Deploy, |(s, ..)| *s);
    state.db.set_setting(SETUP_STEP, next.as_str())?;
    Ok(Redirect::to("/setup").into_response())
}

#[derive(Deserialize)]
pub struct StepForm {
    step: Step,
}

pub async fn skip(State(state): State<AppState>, AuthUser(_): AuthUser, Form(f): Form<StepForm>) -> Res {
    only_while_open!(state);
    go_on(&state, f.step)
}

/// Close the setup. What was skipped can still be done from the other pages.
pub async fn finish(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp) -> Res {
    only_while_open!(state);
    for key in [TRIED, KEY_SAVED, PROJECT, SETUP_STEP] {
        state.db.delete_setting(key)?;
    }
    state.audit(&user.username, &ip, "setup.finish", "", "");
    Ok(Redirect::to("/").into_response())
}

type Message<'a> = Option<(&'a str, &'a str)>;

/// One step. `message`: a kind of alert, and its text. `reveal`: the recovery key, to show this once.
fn render(state: &AppState, user: &User, headers: &HeaderMap, step: Step, code: StatusCode, message: Message, reveal: Option<&str>) -> Res {
    let project = project_of(state)?;
    let done = done(state, project.as_ref())?;
    let deploy = match &project {
        Some(p) => state.db.list_deploys(p.id, 1)?.into_iter().next(),
        None => None,
    };
    let job = state.https.progress();
    let waiting = step == Step::Domain && job.running;
    let body = match step {
        Step::Domain => domain_step(state, &job)?,
        Step::Key => key_step(done[1], reveal),
        Step::Project => project_step(project.as_ref(), &ProjectForm::default()),
        Step::Database => database_step(project.as_ref()),
        Step::Deploy => deploy_step(state, headers, project.as_ref(), deploy.as_ref(), done[1])?,
    };
    Ok(private(html_status(code, shell(user, step, &done, waiting, message, body))))
}

fn shell(user: &User, step: Step, done: &[bool; 5], waiting: bool, message: Message, body: Markup) -> Markup {
    page("Set up", Some(&user.username), Nav::None, waiting, markup! {
        div.setup {
            (page_head("Set up Rhino Serve", Some("Every step can be skipped. Leave this page whenever you like: the dashboard leads back here until you end the setup."), markup! {
                form method="post" action="/setup/finish" { button.btn.ghost type="submit" { "End setup" } }
            }))
            nav aria-label="Setup steps" { ol.steps {
                li.done { span.num { (icon("check")) } span { "Account" } }
                @for (i, (s, name, label)) in STEPS.iter().enumerate() {
                    li.done[done[i]] { a href=(format!("/setup?step={name}")) aria-current=[(*s == step).then_some("step")] {
                        span.num { @if done[i] { (icon("check")) span.sr { "Done: " } } @else { (i + 2) } }
                        span { (label) }
                    } }
                }
            } }
            div.stack {
                @if let Some((kind, text)) = message { (alert(kind, text)) }
                (body)
            }
        }
    })
}

/// To the next step without doing this one, or after it was done.
fn next_button(step: Step, done: bool) -> Markup {
    markup! {
        form method="post" action="/setup/skip" {
            input type="hidden" name="step" value=(step.as_str());
            @if done { button.btn type="submit" { "Next" } } @else { button.btn.outline type="submit" { "Skip for now" } }
        }
    }
}

// ---------- domain and HTTPS ----------

fn domain_step(state: &AppState, job: &https::Progress) -> Result<Markup, AppError> {
    if job.running {
        return Ok(card(Some("Setting up HTTPS"), Some("This can take a few minutes. The page refreshes by itself, and you may close it: the work goes on."), markup! {
            p role="status" { (badge("warning", "working")) }
            pre.log style="margin-top:12px" { (job.log.join("\n")) }
        }));
    }
    if let (Some(host), Some(addr)) = (https::working_dashboard(state), state.public_addr()) {
        let url = views::public_url(&host, addr);
        return Ok(card(Some("This dashboard has its own address"), None, markup! {
            p { (views::ext_link(&url)) }
            p.help { "From now on, sign in there from any computer, without SSH. You can go on with the setup here or there." }
            @if https::Settings::load(&state.db).mode == Mode::Internal { p.help { "Its certificate is from this server's own authority, so browsers warn about it until you trust that authority." } }
            div.card-actions { (next_button(Step::Domain, true)) a.btn.ghost href="/https" { "Change it on the HTTPS page" } }
        }));
    }
    let tried = state.db.get_setting(TRIED)?.unwrap_or_default();
    let mut tried = tried.splitn(3, ' ');
    let mut settings = https::Settings::load(&state.db);
    settings.mode = tried.next().and_then(Mode::parse).unwrap_or(settings.mode);
    let typed = tried.next().unwrap_or("");
    settings.email = tried.next().filter(|e| !e.is_empty()).map(str::to_string).or(settings.email);
    let address = match domaincheck::own_public_address() {
        Some(ip) => format!("this server's address, {ip}"),
        None => "this server's public address, which your provider shows".into(),
    };
    let failed = match &job.last {
        Some(Err(why)) => Some(format!("That did not work: {why}")),
        _ => None,
    };
    // Rhino Serve was stopped before it had seen the address work, or HTTPS was changed since.
    let unseen = https::chosen_dashboard(state).filter(|_| failed.is_none() && state.https.active());
    let domain = unseen.as_deref().unwrap_or(typed);
    Ok(markup! {
        @if let Some(why) = &failed { (alert("destructive", why)) }
        @if let Some(host) = &unseen { (alert("", &format!("HTTPS is on, but it is not known yet whether https://{host} works. Press \"Turn on HTTPS\" to finish and check it."))) }
        (card(Some("A domain and HTTPS for this dashboard"), Some("With a domain of its own you can sign in from anywhere, and everything you send is encrypted. Certificates are free and renew themselves."), markup! {
            form method="post" action="/setup/domain" {
                div.field {
                    label for="sd" { "Domain" }
                    input.input #sd type="text" name="domain" value=(domain) placeholder="dash.example.com" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="sdh" required;
                    p.help #sdh { "Before you go on, open your domain's DNS settings and add an A record for this name that points to " (address) "." }
                }
                (crate::https_ui::mode_fields(&settings))
                div.field { button.btn type="submit" { "Turn on HTTPS" } }
            }
            div.card-actions { (next_button(Step::Domain, false)) }
            p.help { "Without a domain you reach this dashboard the way you do now. You can add one later on the HTTPS page." }
        }))
        @if failed.is_some() && !job.log.is_empty() {
            (card(Some("What was tried"), None, markup! { pre.log { (job.log.join("\n")) } }))
        }
    })
}

#[derive(Deserialize)]
pub struct DomainForm {
    domain: String,
    mode: String,
    #[serde(default)]
    email: String,
}

pub async fn domain(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<DomainForm>) -> Res {
    only_while_open!(state);
    if state.https.progress().running {
        return Ok(Redirect::to("/setup?step=domain").into_response()); // a second click: show the work that goes on
    }
    let domain = f.domain.trim();
    let started = match Mode::parse(&f.mode) {
        Some(mode) => {
            let typed = |text: &str| text.chars().filter(|c| !c.is_whitespace()).take(253).collect::<String>();
            state.db.set_setting(TRIED, &format!("{} {} {}", mode.as_str(), typed(domain), typed(&f.email)))?;
            https::start_dashboard(&state, domain, mode, Some(f.email.trim().to_string()).filter(|e| !e.is_empty())).map(|()| mode)
        }
        None => Err("Choose how visitors reach this server.".into()),
    };
    match started {
        Err(why) => render(&state, &user, &headers, Step::Domain, StatusCode::BAD_REQUEST, Some(("destructive", &why)), None),
        Ok(mode) => {
            state.audit(&user.username, &ip, "https.enable", "https", &format!("mode {}, dashboard {domain}", mode.as_str()));
            state.db.set_setting(SETUP_STEP, Step::Domain.as_str())?;
            Ok(Redirect::to("/setup").into_response())
        }
    }
}

// ---------- recovery key ----------

fn key_step(done: bool, reveal: Option<&str>) -> Markup {
    let about = "Your apps' variables, tokens and webhook secrets are stored encrypted, with a key that is only on this server. If you lose the server, a backup of the database gives them back only together with this key.";
    card(Some("Save your recovery key"), Some(about), markup! {
        @if let Some(key) = reveal {
            pre.log.secret { (key) }
            p.help { "Copy it into your password manager, or print it. Do not keep it only on this server. Anyone who has it and a copy of the database can read every secret." }
            form method="post" action="/setup/key/saved" style="margin-top:16px" {
                div.field { label.check { input type="checkbox" name="saved" value="yes" required; span { "I saved the recovery key somewhere else than on this server" } } }
                div.field { button.btn type="submit" { "Go on" } }
            }
        } @else {
            @if done { p { (badge("success", "saved")) " " span.muted { "You said that you saved it. You can look at it again here while the setup is open." } } }
            form method="post" action="/setup/key" {
                (password_field("kp", "Your password", "password", "current-password"))
                div.field { button.btn.outline[done] type="submit" { "Show the recovery key" } }
            }
        }
        div.card-actions { (next_button(Step::Key, done)) }
        p.help { "Later, " code { "sudo rhinoserve key export" } " on the server prints it." }
    })
}

#[derive(Deserialize)]
pub struct KeyForm {
    password: String,
}

/// Asks for the password: this key reads every secret, and a borrowed session must not be enough.
pub async fn show_key(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<KeyForm>) -> Res {
    only_while_open!(state);
    if check_password(&state, &ip, &user.username, f.password).await?.is_none() {
        return render(&state, &user, &headers, Step::Key, StatusCode::BAD_REQUEST, Some(("destructive", "That is not your password. Try again.")), None);
    }
    let Some(key) = state.db.recovery_key() else {
        return render(&state, &user, &headers, Step::Key, StatusCode::INTERNAL_SERVER_ERROR, Some(("destructive", "This server has no key to show. Restart Rhino Serve and try again.")), None);
    };
    state.audit(&user.username, &ip, "setup.recovery_key", "", "shown");
    render(&state, &user, &headers, Step::Key, StatusCode::OK, None, Some(&key))
}

#[derive(Deserialize)]
pub struct SavedForm {
    saved: Option<String>,
}

pub async fn key_saved(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<SavedForm>) -> Res {
    only_while_open!(state);
    if f.saved.as_deref() != Some("yes") {
        let why = "Save the key first, then tick the box. Enter your password to see it again.";
        return render(&state, &user, &headers, Step::Key, StatusCode::BAD_REQUEST, Some(("destructive", why)), None);
    }
    state.db.set_setting(KEY_SAVED, "yes")?;
    state.audit(&user.username, &ip, "setup.recovery_key", "", "confirmed as saved");
    go_on(&state, Step::Key)
}

// ---------- first project ----------

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ProjectForm {
    name: String,
    repo_url: String,
    branch: String,
    domain: String,
    /// Sent by the form for a project that has no repository.
    uploads: String,
}

fn project_step(existing: Option<&Project>, f: &ProjectForm) -> Markup {
    if let Some(p) = existing.filter(|_| f.name.is_empty()) {
        return card(Some("Your project"), None, markup! {
            p { strong { (p.name) } " " span.muted { @if p.has_repo() { (redact_url(&p.repo_url)) " · branch " (p.branch) } @else { "takes uploads only" } } }
            @if p.current_deploy_id.is_none() { form method="post" action="/setup/address" style="margin-top:16px" {
                (about(p))
                div.field { label for="pr" { "Repository address" }
                    input.input #pr type="text" name="repo_url" value=(routes::safe_to_repeat(if f.repo_url.is_empty() { &p.repo_url } else { &f.repo_url })) placeholder="https://github.com/you/app.git" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="prh";
                    p.help #prh { "You can correct it here, and the rest of the project stays as it is. Empty: this project only takes uploads." } }
                div.field { button.btn.outline type="submit" { "Save address" } }
            } }
            div.card-actions { (next_button(Step::Project, true)) a.btn.ghost href=(format!("/projects/{}", p.id)) { "Its settings" } }
        });
    }
    let uploads = !f.uploads.is_empty();
    markup! {
    (card(Some("Your first project"), Some("A project is one app, built from a Git repository. Rhino Serve finds out by itself how to build most Node, Go and Rust apps and static sites."), markup! {
        form method="post" action="/setup/project" {
            div.field { label for="pr" { "Repository address" }
                input.input #pr type="text" name="repo_url" value=(routes::safe_to_repeat(&f.repo_url)) placeholder="https://github.com/you/app.git" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="prh" required;
                p.help #prh { "For a private repository, use its SSH address (git@github.com:you/app.git). You can create a key for it before the first deploy." } }
            div.field { label for="pn" { "Name" }
                input.input #pn type="text" name="name" value=(if uploads { "" } else { &f.name }) placeholder="my-app" maxlength="40" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="pnh" required;
                p.help #pnh { "Lowercase letters, digits and dashes." } }
            div.field { label for="pb" { "Branch" }
                input.input #pb type="text" name="branch" value=(if f.branch.is_empty() { "main" } else { &f.branch }) autocomplete="off" autocapitalize="off" spellcheck="false" required; }
            div.field { label for="pd" { "Domain for the app (optional)" }
                input.input #pd type="text" name="domain" value=(f.domain) placeholder="app.example.com" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="pdh";
                p.help #pdh { "Point its DNS at this server, as you did for the dashboard. Without one, a port is opened for it, and the app is reached by this server's address and that port." } }
            div.field { button.btn type="submit" { "Create project" } }
        }
    }))
    (card(Some("I will upload builds"), Some("Build somewhere else, such as on your own computer or in GitHub Actions, and send only the files to run. Recommended for Rust, and for servers with 1 GB of memory."), markup! {
        form method="post" action="/setup/project" {
            div.field { label for="un" { "Name" }
                input.input #un type="text" name="name" value=(if uploads { &f.name } else { "" }) placeholder="my-app" maxlength="40" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="unh" required;
                p.help #unh { "Lowercase letters, digits and dashes. You can add a domain or a repository later." } }
            div.field { input type="hidden" name="uploads" value="yes"; button.btn type="submit" { "Create project for uploads" } }
        }
    }))
    div.card-actions { (next_button(Step::Project, false)) }
    }
}

#[derive(Deserialize)]
pub struct AddressForm {
    #[serde(default)]
    project: String,
    repo_url: String,
}

/// Correct the address of the project that this setup made.
pub async fn address(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<AddressForm>) -> Res {
    only_while_open!(state);
    let p = match project_sent(&state, &f.project)? {
        Ok(p) => p,
        Err(why) => return render(&state, &user, &headers, Step::Project, StatusCode::CONFLICT, Some(("destructive", &format!("Nothing was saved. {why}"))), None),
    };
    if p.current_deploy_id.is_some() {
        return render(&state, &user, &headers, Step::Project, StatusCode::CONFLICT, Some(("destructive", "Nothing was saved. This project is live. To build it from another repository, change the address on its own page.")), None);
    }
    if let Err(why) = source_ui::set_address(&state, &user, &ip, &p, f.repo_url.trim())? {
        let (done, typed) = (done(&state, Some(&p))?, ProjectForm { repo_url: f.repo_url, ..Default::default() });
        return Ok(private(html_status(StatusCode::BAD_REQUEST, shell(&user, Step::Project, &done, false, Some(("destructive", why)), project_step(Some(&p), &typed)))));
    }
    if state.db.list_deploys(p.id, 1)?.is_empty() {
        return go_on(&state, Step::Project);
    }
    // Back to the deploy that did not work because of it.
    state.db.set_setting(SETUP_STEP, Step::Deploy.as_str())?;
    Ok(Redirect::to("/setup").into_response())
}

pub async fn project(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<ProjectForm>) -> Res {
    only_while_open!(state);
    let refuse = |why: &str, existing: Option<&Project>| -> Res {
        let done = done(&state, project_of(&state)?.as_ref())?;
        Ok(private(html_status(StatusCode::BAD_REQUEST, shell(&user, Step::Project, &done, false, Some(("destructive", why)), project_step(existing, &f)))))
    };
    // Before the project exists, so that a typing mistake does not leave half of it behind.
    let has_domain = !f.domain.trim().is_empty();
    if has_domain && let Err(why) = normalize_domain(&f.domain) {
        return refuse(&why, None);
    }
    let (repo, branch) = if f.uploads.is_empty() { (f.repo_url.trim(), f.branch.trim()) } else { ("", "main") };
    if repo.is_empty() && f.uploads.is_empty() {
        return refuse("Enter the address of the repository, or choose to upload builds.", None);
    }
    let id = match routes::add_project(&state, &user, &ip, f.name.trim(), repo, branch) {
        Ok(id) => id,
        Err(why) => return refuse(&why, None),
    };
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    state.db.set_setting(PROJECT, &mark(&p))?;
    if has_domain {
        if let Err(why) = routes::set_domains(&state, &user, &ip, &p, &f.domain) {
            state.db.set_setting(SETUP_STEP, Step::Project.as_str())?;
            let done = done(&state, Some(&p))?;
            let why = format!("The project was created, but without its domain: {why} You can set one on the project's page.");
            return Ok(private(html_status(StatusCode::BAD_REQUEST, shell(&user, Step::Project, &done, false, Some(("destructive", &why)), project_step(Some(&p), &ProjectForm::default())))));
        }
    } else if state.opts.proxy_bind.is_some() {
        // If none can be opened the app still runs, and the last step says what is missing.
        for port in APP_PORTS {
            if crate::ports::change(&state, id, Some(port)).await.is_ok() {
                state.audit(&user.username, &ip, "project.public_port", f.name.trim(), &format!("port {port}"));
                break;
            }
        }
    }
    go_on(&state, Step::Project)
}

// ---------- database ----------

/// For the steps that are about a project, when there is none.
fn project_first(step: Step) -> Markup {
    card(Some("Add a project first"), Some("This step is for a project made in this setup, and there is none. Projects you made elsewhere have it on their own page."), markup! {
        div.card-actions { a.btn href="/setup?step=project" { "Add a project" } @if step == Step::Deploy { (finish_button("btn outline")) } @else { (next_button(step, false)) } }
    })
}

fn finish_button(class: &str) -> Markup {
    markup! { form method="post" action="/setup/finish" { button class=(class) type="submit" { "Finish setup" } } }
}

fn database_step(project: Option<&Project>) -> Markup {
    let Some(p) = project else { return project_first(Step::Database) };
    let has_one = has_database(p);
    card(Some(&format!("A database for {}", p.name)), Some("If your app keeps data, it needs a database. The simplest is a hosted one: another company runs it and backs it up, and this server keeps its memory for your app."), markup! {
        @if has_one { p { (badge("success", "set")) " " code { (DATABASE_URL) } " is set for " strong { (p.name) } ". Saving another address here replaces it, and the one it has now is gone." } }
        ol.howto {
            li { "Create a database at a provider, for example " (views::ext_link("https://supabase.com")) " or " (views::ext_link("https://neon.tech")) "." }
            li { "Copy its connection string. It starts with " code { "postgresql://" } ". At Supabase, press Connect and take the one called " strong { "Session pooler" } ": the direct one works only over IPv6." }
            li { "Put your database password into it, and paste it here." }
        }
        form method="post" action="/setup/database" {
            (about(p))
            @if has_one { input type="hidden" name="replace" value="yes"; }
            div.field { label for="du" { "Connection string" }
                input.input #du type="text" name="url" data-secret placeholder="postgresql://user:password@host:5432/postgres" autocomplete="off" autocapitalize="off" spellcheck="false" aria-describedby="duh" required;
                p.help #duh { strong { (p.name) } " gets it as " code { (DATABASE_URL) } ". It is stored encrypted, and not shown on this page again." } }
            div.field.row {
                button.btn type="submit" name="action" value="check" { "Check and save" }
                button.btn.outline type="submit" name="action" value="save" { "Save without checking" }
            }
        }
        div.card-actions { (next_button(Step::Database, has_one)) }
        p.help { "The check signs in to the database once from this server, for up to " (CHECK_LIMIT.as_secs()) " seconds. It works for PostgreSQL databases with a public address. For anything else, save without checking." }
    })
}

#[derive(Deserialize)]
pub struct DatabaseForm {
    #[serde(default)]
    project: String,
    /// The page said that the project has an address already, and that this one replaces it.
    #[serde(default)]
    replace: String,
    url: String,
    #[serde(default)]
    action: String,
}

/// `env` with this variable set, in place of any line that sets it already.
fn with_variable(env: &str, key: &str, value: &str) -> String {
    let others = env.lines().filter(|line| line.split_once('=').is_none_or(|(k, _)| k.trim() != key));
    others.map(str::to_string).chain([format!("{key}={value}")]).collect::<Vec<_>>().join("\n")
}

pub async fn database(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<DatabaseForm>) -> Res {
    only_while_open!(state);
    let url = f.url.trim();
    let target = || {
        Ok::<_, AppError>(match project_sent(&state, &f.project)? {
            // The same address again is a second click, and the first one has saved it.
            Ok(p) if f.replace.is_empty() && database_of(&p).is_some_and(|now| now != url) => Err(format!("{} got a {DATABASE_URL} after you opened that page. To replace it, enter the address again.", p.name)),
            other => other,
        })
    };
    let refuse = |code: StatusCode, why: &str| render(&state, &user, &headers, Step::Database, code, Some(("destructive", why)), None);
    let p = match target()? {
        Ok(p) => p,
        Err(why) => return refuse(StatusCode::CONFLICT, &format!("Nothing was saved. {why}")),
    };
    if url.len() > 2000 || !url.contains("://") || url.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'')) {
        return refuse(StatusCode::BAD_REQUEST, "Nothing was saved: that is not a database address. Copy the whole connection string from your provider; it starts with postgresql:// and has no spaces or quotes.");
    }
    if f.action != "save" {
        let limit = [Limit { key: format!("database check {}", user.id), max: MAX_CHECKS, period: CHECK_WINDOW }];
        if let Err(wait) = state.throttle.attempt(&limit) {
            return refuse(StatusCode::TOO_MANY_REQUESTS, &format!("Nothing was saved: that was many checks in a short time. Wait {} minute(s), or save without checking.", wait.as_secs() / 60 + 1));
        }
        let checked = match PgCheck::parse(url) {
            Ok(check) => check.run(CHECK_LIMIT, domaincheck::is_public).await,
            Err(why) => Err(why),
        };
        state.audit(&user.username, &ip, "setup.database_check", &p.name, if checked.is_ok() { "signed in" } else { "failed" });
        if let Err(why) = checked {
            return refuse(StatusCode::BAD_REQUEST, &format!("Nothing was saved. {why}"));
        }
    }
    // The check took a while, and the project may have changed or gone.
    let p = match target()? {
        Ok(p) => p,
        Err(why) => return refuse(StatusCode::CONFLICT, &format!("Nothing was saved. {why}")),
    };
    let env = with_variable(&p.env, DATABASE_URL, url);
    state.db.update_project_settings(p.id, &p.branch, &env)?;
    state.audit(&user.username, &ip, "project.settings", &p.name, &routes::env_key_changes(&p.env, &env));
    go_on(&state, Step::Database)
}

// ---------- deploy ----------

/// What stands in for the Deploy button if there is no repository to deploy from.
fn how_to_upload(state: &AppState, headers: &HeaderMap, p: &Project) -> Markup {
    let url = routes::dashboard_url(state, headers);
    markup! {
        ol.howto {
            li { a href="/account" { "Create an API token" } " that is limited to " strong { (p.name) } "." }
            li { "On the computer with the finished build, put the token into the variable " code { "TOKEN" } " and run:" pre.log style="margin-top:8px" { (source_ui::from_terminal(&url, p.id)) } }
            li { "Come back to this page and press \"Show the upload\"." }
        }
        @if url.starts_with("http://") && !routes::is_local(&routes::host_of(headers)) { div style="margin-bottom:16px" { (alert("", "This address is not encrypted, so others on the way can read the token. Give the dashboard a domain with HTTPS first.")) } }
        p.help { "GitHub Actions can do this at every push. The examples are on " a href=(format!("/projects/{}#upload", p.id)) { "the page of " (p.name) } "." }
    }
}

fn deploy_step(state: &AppState, headers: &HeaderMap, project: Option<&Project>, latest: Option<&rhinoserve_core::models::Deploy>, key_saved: bool) -> Result<Markup, AppError> {
    let Some(p) = project else { return Ok(project_first(Step::Deploy)) };
    let button = |class: &str, text: &str| markup! { form method="post" action="/setup/deploy" { (about(p)) button class=(class) type="submit" { (icon("play")) (text) } } };
    let show_upload = || markup! { a.btn.outline href="/setup?step=deploy" { "Show the upload" } };
    let Some(d) = latest else {
        if !p.has_repo() {
            return Ok(card(Some(&format!("Upload {}", p.name)), Some("Rhino Serve unpacks what you send, starts it, and checks that it answers. Nothing is built on this server."), markup! {
                (how_to_upload(state, headers, p))
                div.card-actions { (show_upload()) (finish_button("btn ghost")) }
            }));
        }
        return Ok(card(Some(&format!("Deploy {}", p.name)), Some("Rhino Serve fetches the code, builds it, starts it, and checks that it answers. You can watch."), markup! {
            div.card-actions { (button("btn", "Deploy")) (finish_button("btn ghost")) }
            @if has_database(p) { p.help { "It gets " code { (DATABASE_URL) } " from the step before." } }
            @if ssh::address(&p.repo_url).is_some() && p.deploy_key.is_none() { p.help { "If the repository is private, first " a href=(format!("/projects/{}#source", p.id)) { "create a key for it" } " and add that where it is hosted." } }
        }));
    };
    let log = markup! {
        pre.log #log tabindex="0" aria-label="Build log" data-src=(format!("/projects/{}/deploys/{}/stream", p.id, d.id)) data-reload=[status::is_active(&d.status).then_some("yes")] {}
        script { (PreEscaped(views::LOG_JS)) }
    };
    let head = |title: &str| markup! { div.row { h2.card-title { (title) } span #status role="status" { (status_badge(&d.status)) } } };
    Ok(markup! {
        @if d.status == status::LIVE {
            (card(Some(&format!("{} is running", p.name)), None, markup! {
                (app_link(state, headers, p)?)
                @if !key_saved { div style="margin-top:16px" { (alert("", "You have not saved your recovery key yet. You need it if you ever lose this server.")) } }
                div.card-actions { (finish_button("btn")) a.btn.outline href=(format!("/projects/{}", p.id)) { "Open the project" } @if !key_saved { a.btn.ghost href="/setup?step=key" { "Save the recovery key" } } }
                p.help style="margin-top:16px" { "It runs with the variables it had when it was deployed. If you changed one since, such as " code { (DATABASE_URL) } ", " @if p.has_repo() { "deploy it again." } @else { "upload it again." } }
                @if p.has_repo() { div style="margin-top:12px" { (button("btn outline sm", &format!("Deploy {} again", p.name))) } }
            }))
        } @else if !status::is_active(&d.status) {
            (views::not_running(d))
            div.row { @if p.has_repo() { (button("btn", &format!("Deploy {} again", p.name))) } @else { (show_upload()) } a.btn.outline href=(format!("/projects/{}", p.id)) { "Change its settings" } (finish_button("btn ghost")) }
            @if !p.has_repo() { (card(Some(&format!("Upload {} again", p.name)), None, how_to_upload(state, headers, p))) }
            @else if d.status == status::FAILED { p.help { "Is the repository address wrong? " a href="/setup?step=project" { "Correct it in the Project step" } "." } }
        }
        section.card { div.card-header { (head(&format!("Build log of {}", p.name))) } div.card-content { (log) } }
    })
}

/// Where the app answers, for the owner to open: its domain, else the port that was opened for it.
fn app_link(state: &AppState, headers: &HeaderMap, p: &Project) -> Result<Markup, AppError> {
    let open = p.public_port.filter(|port| state.public_ports.is_open(*port, p.id));
    // Through an SSH tunnel the browser's own idea of the server's address is no use.
    let asked_as = routes::host_of(headers);
    let host = match state.opts.proxy_bind.map(|bind| bind.ip()) {
        Some(ip) if routes::is_local(&asked_as) && ip.is_unspecified() => domaincheck::own_public_address().map(|ip| ip.to_string()),
        Some(ip) if routes::is_local(&asked_as) && !ip.is_loopback() => Some(ip.to_string()),
        _ => Some(asked_as),
    };
    let domains = state.db.project_domains(p.id)?;
    Ok(markup! {
        @match (views::visitor_url(host.as_deref().unwrap_or("<this server's address>"), state.public_addr(), &domains, open), &host) {
            (Some(url), None) if domains.is_empty() => p { code { (url) } },
            (Some(url), _) => p { (views::ext_link(&url)) },
            (None, _) => p { "Visitors cannot reach it yet: it has no domain, and no port is open for it. Open the project and add one." },
        }
        @if let (Some(port), true) = (open, domains.is_empty()) {
            p.help { "If it does not open, allow port " (port) " in this server's firewall, and in your provider's if it has one. A domain gives it a better address, and HTTPS: add one on the project's page." }
        }
    })
}

#[derive(Deserialize)]
pub struct DeployForm {
    #[serde(default)]
    project: String,
}

pub async fn deploy(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, headers: HeaderMap, Form(f): Form<DeployForm>) -> Res {
    only_while_open!(state);
    let p = match project_sent(&state, &f.project)? {
        Ok(p) => p,
        Err(why) => return render(&state, &user, &headers, Step::Deploy, StatusCode::CONFLICT, Some(("destructive", &format!("Nothing was deployed. {why}"))), None),
    };
    if !p.has_repo() {
        return render(&state, &user, &headers, Step::Deploy, StatusCode::BAD_REQUEST, Some(("destructive", &format!("Nothing was deployed: {}", sources::NO_REPO))), None);
    }
    // A second click shows the deploy that is running instead of queueing another.
    if !state.db.list_deploys(p.id, 1)?.first().is_some_and(|d| status::is_active(&d.status)) {
        let id = deploys::trigger(&state, p.id, "manual").await?;
        state.audit(&user.username, &ip, "deploy.trigger", &p.name, &format!("deploy {id}, manual"));
    }
    state.db.set_setting(SETUP_STEP, Step::Deploy.as_str())?;
    Ok(Redirect::to("/setup").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_is_set_in_place_of_the_old_one_and_the_rest_stays() {
        assert_eq!(with_variable("", "A", "1"), "A=1");
        assert_eq!(with_variable("# note\nB=2\n A = old\nA=older\nAB=3", "A", "x=y#z"), "# note\nB=2\nAB=3\nA=x=y#z");
        let env = with_variable("B=2", DATABASE_URL, "postgresql://u:p%20w@h/db?sslmode=require");
        assert_eq!(config::parse_env(&env).unwrap()[1].1, "postgresql://u:p%20w@h/db?sslmode=require");
    }

    #[test]
    fn steps_are_in_the_order_of_their_numbers() {
        for (i, (step, name, _)) in STEPS.iter().enumerate() {
            assert!(*step as usize == i && step.as_str() == *name);
        }
    }
}
