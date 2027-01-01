//! The HTTPS page: turn HTTPS on or off, see what is running, and check each domain.
//! The work itself is in [`crate::https`] and [`crate::domaincheck`].

use crate::domaincheck::{self, Dns, Finding, Level, Probe};
use crate::https::{self, Mode, Settings, View};
use crate::routes::{AppError, AuthUser, ClientIp, Res, html, html_status};
use crate::state::AppState;
use crate::ui::{Nav, alert, badge, card, card_flush, icon, page, page_head};
use axum::Form;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use maud::{Markup, html};
use serde::Deserialize;
use rhinoserve_core::models::User;
use std::net::IpAddr;

/// One domain's check.
pub struct CheckResult {
    pub domain: String,
    pub dns: Dns,
    pub https: Probe,
    pub findings: Vec<Finding>,
}

/// (domain, what it belongs to) for every name rhinoserve serves.
fn known_domains(state: &AppState) -> Result<Vec<(String, String)>, AppError> {
    let names: std::collections::HashMap<i64, String> = state.db.list_projects()?.into_iter().map(|p| (p.id, p.name)).collect();
    let mut out: Vec<(String, String)> = state
        .db
        .all_domains()?
        .into_iter()
        .map(|(d, id)| (d, names.get(&id).cloned().unwrap_or_default()))
        .collect();
    out.extend(https::dashboard_hosts(state).into_iter().map(|host| (host, "the dashboard".into())));
    out.sort();
    out.dedup();
    Ok(out)
}

pub async fn run_check(state: &AppState, domain: &str) -> CheckResult {
    let token = rhinoserve_core::auth::new_token();
    state.proxy.register_check(&token);
    let ranges = https::known_cloudflare_ranges(state).await;
    let (ips, mine) = tokio::join!(domaincheck::resolve(domain), domaincheck::public_ip());
    let dns = domaincheck::classify(&ips, &domaincheck::cidrs(&ranges), mine);
    let (https_probe, http_probe) = tokio::join!(domaincheck::probe(domain, "https", &token), domaincheck::probe(domain, "http", &token));
    state.proxy.unregister_check(&token);
    let findings = domaincheck::diagnose(domain, &dns, &https_probe, &http_probe, state.https.active(), mine);
    CheckResult { domain: domain.to_string(), dns, https: https_probe, findings }
}

// ---- handlers ----

pub async fn page_get(State(state): State<AppState>, AuthUser(user): AuthUser) -> Res {
    Ok(html(render(&state, &user, None, None, None).await?))
}

async fn render(state: &AppState, user: &User, error: Option<&str>, note: Option<&str>, check: Option<&CheckResult>) -> Result<Markup, AppError> {
    let v = state.https.view(state).await;
    let domains = known_domains(state)?;
    let refresh = v.running_job;
    Ok(view(&PageData {
        user: &user.username,
        v: &v,
        domains: &domains,
        check,
        error,
        note,
        internal: state.proxy_ctl.addr().map(|a| a.to_string()),
        refresh,
    }))
}

#[derive(Deserialize)]
pub struct EnableForm {
    mode: String,
    #[serde(default)]
    email: String,
    /// Also serve the dashboard on this name.
    #[serde(default)]
    dashboard: String,
}

pub async fn enable(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<EnableForm>) -> Res {
    let refuse = |msg: String| {
        let (state, user) = (state.clone(), user.clone());
        async move {
            let page = render(&state, &user, Some(&msg), None, None).await?;
            Ok::<_, AppError>(html_status(StatusCode::BAD_REQUEST, page))
        }
    };
    let Some(mode) = Mode::parse(&f.mode) else {
        return refuse("Choose how visitors reach this server".into()).await;
    };
    let email = Some(f.email.trim().to_string()).filter(|e| !e.is_empty());
    let dashboard = f.dashboard.trim();
    let (started, detail) = if dashboard.is_empty() {
        (https::start_enable(&state, mode, email), format!("mode {}", mode.as_str()))
    } else {
        (https::start_dashboard(&state, dashboard, mode, email), format!("mode {}, dashboard {dashboard}", mode.as_str()))
    };
    if let Err(e) = started {
        return refuse(e).await;
    }
    state.audit(&user.username, &ip, "https.enable", "https", &detail);
    Ok(Redirect::to("/https").into_response())
}

/// Get Caddy without turning anything on.
pub async fn install(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp) -> Res {
    if let Err(e) = https::start_install(&state) {
        let page = render(&state, &user, Some(&e), None, None).await?;
        return Ok(html_status(StatusCode::BAD_REQUEST, page));
    }
    state.audit(&user.username, &ip, "https.install", "https", "");
    Ok(Redirect::to("/https").into_response())
}

pub async fn disable(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp) -> Res {
    if let Err(e) = https::start_disable(&state) {
        let page = render(&state, &user, Some(&e), None, None).await?;
        return Ok(html_status(StatusCode::BAD_REQUEST, page));
    }
    state.audit(&user.username, &ip, "https.disable", "https", "");
    Ok(Redirect::to("/https").into_response())
}

#[derive(Deserialize)]
pub struct DashboardForm {
    /// Empty: take its name away.
    name: String,
}

/// Give the dashboard a name while HTTPS is on, change it, or take it away.
pub async fn dashboard(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Form(f): Form<DashboardForm>) -> Res {
    let name = f.name.trim();
    let started = if name.is_empty() {
        https::start_remove_dashboard(&state)
    } else if state.https.active() {
        let now = https::Settings::load(&state.db);
        https::start_dashboard(&state, name, now.mode, now.email)
    } else {
        Err("HTTPS is off. Turn it on first: that form has a field for the dashboard's address".into())
    };
    if let Err(e) = started {
        let page = render(&state, &user, Some(&e), None, None).await?;
        return Ok(html_status(StatusCode::BAD_REQUEST, page));
    }
    state.audit(&user.username, &ip, "https.dashboard", "https", if name.is_empty() { "removed" } else { name });
    Ok(Redirect::to("/https").into_response())
}

#[derive(Deserialize)]
pub struct CheckForm {
    domain: String,
}

pub async fn check(State(state): State<AppState>, AuthUser(user): AuthUser, Form(f): Form<CheckForm>) -> Res {
    let domain = f.domain.trim().to_ascii_lowercase();
    // Only names rhinoserve serves: this is a check of this server, not a way to make it fetch anything.
    if !known_domains(&state)?.iter().any(|(d, _)| *d == domain) {
        let page = render(&state, &user, Some("That is not one of this server's domains. Add it on a project's page first."), None, None).await?;
        return Ok(html_status(StatusCode::BAD_REQUEST, page));
    }
    let result = run_check(&state, &domain).await;
    Ok(html(render(&state, &user, None, None, Some(&result)).await?))
}

pub async fn api_status(State(state): State<AppState>, _auth: crate::tokens::ApiAuth) -> Json<serde_json::Value> {
    let v = state.https.view(&state).await;
    Json(serde_json::json!({
        "enabled": v.settings.enabled,
        "active": v.active,
        "mode": v.settings.mode.as_str(),
        "email": v.settings.email,
        "caddy": { "installed": v.host.installed, "running": v.host.running, "can_manage": v.host.can_manage, "blocker": v.host.blocker },
        "ports": { "http": v.ports.0, "https": v.ports.1 },
        "proxy": state.proxy_ctl.addr().map(|a| a.to_string()),
        "job": {
            "running": v.running_job,
            "ok": v.last.as_ref().and_then(|r| r.as_ref().ok().cloned()),
            "error": v.last.as_ref().and_then(|r| r.as_ref().err().cloned()),
        },
        "log": v.log,
    }))
}

// ---- the page ----

pub struct PageData<'a> {
    pub user: &'a str,
    pub v: &'a View,
    pub domains: &'a [(String, String)],
    pub check: Option<&'a CheckResult>,
    pub error: Option<&'a str>,
    pub note: Option<&'a str>,
    /// Where rhinoserve's own proxy listens now.
    pub internal: Option<String>,
    pub refresh: bool,
}

fn level_badge(l: Level) -> Markup {
    match l {
        Level::Ok => badge("success", "ok"),
        Level::Info => badge("outline", "note"),
        Level::Warn => badge("warning", "check"),
        Level::Error => badge("destructive", "problem"),
    }
}

fn dns_text(d: &Dns) -> String {
    match d {
        Dns::NotFound => "does not resolve".into(),
        Dns::ThisServer => "points at this server".into(),
        Dns::Cloudflare => "goes through Cloudflare".into(),
        Dns::Elsewhere(ips) => format!("points at {}", ips.iter().map(IpAddr::to_string).collect::<Vec<_>>().join(", ")),
    }
}

/// How visitors reach this server, and an address for Let's Encrypt.
pub(crate) fn mode_fields(settings: &Settings) -> Markup {
    html! {
        fieldset.field {
            legend { "How do visitors reach this server?" }
            div.stack style="margin-top:8px" {
                @for (mode, text) in [
                    (Mode::LetsEncrypt, "Your DNS points straight at this server. Needs ports 80 and 443 open to the internet."),
                    (Mode::Cloudflare, "Your DNS record is proxied through Cloudflare (orange cloud). In Cloudflare, set SSL/TLS to Full or Full (strict)."),
                    (Mode::Internal, "Certificates from Caddy's own private authority. Browsers will not trust them until you do: for testing and private networks."),
                ] {
                    label style="display:flex;gap:10px;align-items:flex-start;cursor:pointer" {
                        input type="radio" name="mode" value=(mode.as_str()) checked[mode == settings.mode] style="margin-top:4px;width:auto;height:auto";
                        span { strong { (mode.label()) } br; span.muted { (text) } }
                    }
                }
            }
        }
        div.field {
            label for="em" { "Email for certificate notices (optional)" }
            input.input #em type="email" name="email" placeholder="you@example.com" autocomplete="off" value=(settings.email.clone().unwrap_or_default());
            p.help { "Let's Encrypt writes to it only if a certificate is about to expire and cannot be renewed." }
        }
    }
}

pub fn view(d: &PageData) -> Markup {
    let v = d.v;
    let (http_port, https_port) = v.ports;
    page("HTTPS", Some(d.user), Nav::Https, d.refresh, html! {
        (page_head("HTTPS", Some("Certificates and secure connections for your domains, handled for you."), html! {}))
        div.stack {
            @if let Some(e) = d.error { (alert("destructive", e)) }
            @if let Some(n) = d.note { (alert("success", n)) }
            @if v.running_job {
                (alert("success", "Working on it… this page refreshes by itself."))
            } @else if let Some(last) = &v.last {
                @match last {
                    Ok(msg) => { (alert("success", msg)) }
                    Err(msg) => { (alert("destructive", &format!("That did not work: {msg}"))) }
                }
            }

            (card(Some("Status"), None, html! {
                dl.kv {
                    dt { "HTTPS" }
                    dd { @if v.active { (badge("success", "on")) " " span.muted { (v.settings.mode.label()) } } @else { (badge("outline", "off")) } }
                    dt { "Caddy" }
                    dd {
                        @match (&v.host.installed, v.host.running) {
                            (Some(ver), true) => { (badge("success", "running")) " " span.muted { (ver) } }
                            (Some(ver), false) => { (badge("outline", "installed")) " " span.muted { (ver) } }
                            (None, _) => {
                                (badge("outline", "not installed")) " " span.muted { "Download it now, or turn HTTPS on and Rhino Serve downloads it first." }
                                @if v.host.can_manage {
                                    form method="post" action="/https/install" style="margin-top:.5rem" {
                                        button.btn.outline.sm type="submit" disabled[v.running_job] { "Download Caddy" }
                                    }
                                }
                            }
                        }
                    }
                    dt { "Visitors connect to" }
                    dd { @if v.active { code { "ports " (http_port) " and " (https_port) } " (Caddy)" } @else { span.muted { "Rhino Serve's proxy directly" } } }
                    @if v.active {
                        dt { "Rhino Serve's proxy" }
                        dd { code { (d.internal.clone().unwrap_or_else(|| "?".into())) } " " span.muted { "(only reachable from this machine)" } }
                    }
                }
            }))

            @if v.active {
                (card(Some("Turn off HTTPS"), Some("Visitors go back to reaching Rhino Serve's proxy directly, as before. Certificates are kept."), html! {
                    @if let Some(name) = &v.dashboard {
                        p.help { "This dashboard stays at " code { (name) } ", but over plain HTTP: a password typed there can be read on its way. To prevent that, remove its address first." }
                    }
                    form method="post" action="/https/disable" onsubmit="return confirm('Turn HTTPS off? Sites, and this dashboard if it has an address, will be served over plain HTTP again.')" {
                        button.btn.destructive type="submit" disabled[v.running_job] { "Turn off HTTPS" }
                    }
                }))
            } @else {
                (card(Some("Turn on HTTPS"), Some("Rhino Serve installs Caddy, moves its own proxy out of the way, and gets a certificate for each domain the first time someone visits it."), html! {
                    @if let Some(why) = &v.host.blocker {
                        (alert("destructive", why))
                    }
                    form method="post" action="/https/enable" {
                        (mode_fields(&v.settings))
                        @if v.dashboard.is_none() {
                            div.field {
                                label for="dh" { "Dashboard address (optional)" }
                                input.input #dh name="dashboard" placeholder="dash.example.com" autocomplete="off";
                                p.help { "A domain for this dashboard, so that you can sign in to it over HTTPS too. Point its DNS at this server first." }
                            }
                        }
                        div.field { button.btn type="submit" disabled[v.running_job || !v.host.can_manage] { (icon("check")) "Turn on HTTPS" } }
                    }
                    p.help {
                        "Before you start: each domain's DNS must point at this server (or at Cloudflare), and ports "
                        code { (http_port) } " and " code { (https_port) } " must be free on this machine and open in your firewall or cloud security group. "
                        "Rhino Serve checks the ports first and puts everything back if anything fails."
                    }
                    @if (http_port, https_port) != (80, 443) {
                        p.help {
                            "On your own computer, choose the private certificate authority: Let's Encrypt and Cloudflare only work on a server that the internet can reach. "
                            "Your apps are then at " code { "https://<project>.localhost:" (https_port) } ", and the browser warns about the certificate."
                        }
                    }
                }))
            }

            @if v.active || v.dashboard.is_some() {
                (card(Some("Dashboard address"), Some("A domain for this dashboard, so that you can sign in to it from anywhere."), html! {
                    @if let (Some(name), false) = (&v.dashboard, v.active) {
                        (alert("destructive", &format!("HTTPS is off, so http://{name} shows the sign-in page over plain HTTP: a password typed there can be read on its way. Turn HTTPS on, or remove the address.")))
                    }
                    @if v.active {
                        form method="post" action="/https/dashboard" {
                            div.field {
                                label for="dn" { "Domain" }
                                input.input #dn name="name" required placeholder="dash.example.com" autocomplete="off" value=(v.dashboard.clone().unwrap_or_default());
                                p.help { "Point its DNS at this server first. If you change it, the old address stops working." }
                            }
                            div.field { button.btn type="submit" disabled[v.running_job] { "Save" } }
                        }
                    }
                    @if let Some(name) = &v.dashboard {
                        form method="post" action="/https/dashboard" onsubmit="return confirm('Remove the address of this dashboard? If you opened this page through it, you need another way in, such as SSH.')" {
                            input type="hidden" name="name" value="";
                            button.btn.outline type="submit" disabled[v.running_job] { "Remove " (name) }
                        }
                    }
                }))
            }

            (card_flush("Domains", html! {}, html! {
                @if d.domains.is_empty() {
                    div.empty { "No domains yet. Add one on a project's page, then check it here." }
                } @else {
                    div.table-wrap {
                        table {
                            thead { tr { th { "Domain" } th { "Belongs to" } th {} } }
                            tbody {
                                @for (domain, owner) in d.domains {
                                    tr {
                                        td { code { (domain) } }
                                        td.muted { (owner) }
                                        td.num {
                                            form method="post" action="/https/check" {
                                                input type="hidden" name="domain" value=(domain);
                                                button.btn.outline.sm type="submit" { "Check" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    p.help style="padding:12px 16px" { "A check looks up the domain's DNS and makes a real request to it from this server, then explains in plain words what it found." }
                }
            }))

            @if let Some(c) = d.check {
                (card(Some(&format!("Check: {}", c.domain)), Some(&format!("DNS: {}.", dns_text(&c.dns))), html! {
                    div.stack {
                        @for f in &c.findings {
                            div.row style="align-items:flex-start" { (level_badge(f.level)) span style="flex:1;min-width:240px" { (f.text) } }
                        }
                    }
                }))
            }

            @if !v.log.is_empty() {
                (card(Some("Setup log"), None, html! {
                    pre.mono style="white-space:pre-wrap;margin:0;font-size:12.5px;line-height:1.5" { (v.log.join("\n")) }
                }))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::https::{FakeHost, Host};
    use crate::state::test_state_with_host;
    use std::sync::atomic::Ordering::Relaxed;

    fn state() -> AppState {
        test_state_with_host(Host::Fake(FakeHost { ports: (0, 0), ..Default::default() }))
    }

    fn user(state: &AppState) -> User {
        let uid = state.db.create_user("admin", "h").unwrap();
        state.db.create_session("tok", uid, 3600).unwrap();
        state.db.user_for_session("tok").unwrap().unwrap()
    }

    async fn body(r: axum::response::Response) -> String {
        String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn the_page_offers_to_turn_https_on_and_lists_the_domains() {
        let s = state();
        let u = user(&s);
        let p = s.db.create_project("api", "/r", "main").unwrap();
        s.db.set_project_domains(p, &["api.example.com".into()]).unwrap();
        crate::deploy::sync_hosts(&s).unwrap();
        let page = render(&s, &u, None, None, None).await.ok().unwrap().into_string();
        for needle in ["Turn on HTTPS", "Encrypt, visitors connect directly", "Behind Cloudflare", "Private certificate authority", "api.example.com", "name=\"mode\"", "action=\"/https/enable\"", "Check"] {
            assert!(page.contains(needle), "missing {needle}");
        }
        assert!(!page.contains("Turn off HTTPS"));
    }

    #[tokio::test]
    async fn enabling_through_the_form_runs_the_job_audits_it_and_the_page_then_offers_to_turn_it_off() {
        let s = state();
        let u = user(&s);
        let r = enable(State(s.clone()), AuthUser(u.clone()), ClientIp("127.0.0.1".into()), Form(EnableForm { mode: "internal".into(), email: "ops@example.com".into(), dashboard: String::new() })).await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        for _ in 0..200 {
            if !s.https.view(&s).await.running_job {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let page = render(&s, &u, None, None, None).await.ok().unwrap().into_string();
        assert!(page.contains("Turn off HTTPS") && page.contains("HTTPS is on") && page.contains("Setup log"), "{page}");
        assert_eq!(Settings::load(&s.db).mode, Mode::Internal);
        let audit = s.db.recent_audit(10, None).unwrap();
        assert!(audit.iter().any(|e| e.action == "https.enable" && e.detail == "mode internal"));
        assert!(audit.iter().all(|e| !e.detail.contains("ops@")), "the email is not written to the audit log");

        let Json(status) = api_status(State(s.clone()), crate::tokens::ApiAuth { user: u.clone(), token: None }).await;
        assert_eq!((status["active"].as_bool(), status["mode"].as_str(), status["job"]["running"].as_bool()), (Some(true), Some("internal"), Some(false)));
        assert!(status["job"]["ok"].as_str().unwrap().contains("HTTPS is on"));

        // The same form can give the dashboard a name of its own; a bad one is refused on the spot.
        let named = |name: &str| enable(State(s.clone()), AuthUser(u.clone()), ClientIp("127.0.0.1".into()), Form(EnableForm { mode: "internal".into(), email: String::new(), dashboard: name.into() }));
        let r = named("203.0.113.9").await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("not a full domain name"));
        assert_eq!(named("dash.example.com").await.ok().unwrap().status(), StatusCode::SEE_OTHER);
        while s.https.progress().running {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let page = render(&s, &u, None, None, None).await.ok().unwrap().into_string();
        assert!(page.contains("The dashboard is at https://dash.example.com"), "{page}");
        assert!(s.db.recent_audit(10, None).unwrap().iter().any(|e| e.detail == "mode internal, dashboard dash.example.com"));

        // Later it can be changed and removed, and turning HTTPS off says what happens to it.
        let rename = |name: &str| dashboard(State(s.clone()), AuthUser(u.clone()), ClientIp("127.0.0.1".into()), Form(DashboardForm { name: name.into() }));
        let done = || async {
            while s.https.progress().running {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            render(&s, &u, None, None, None).await.ok().unwrap().into_string()
        };
        assert!(page.contains("This dashboard stays at <code>dash.example.com</code>") && page.contains("Remove dash.example.com"), "{page}");
        assert_eq!(rename("203.0.113.9").await.ok().unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(rename("panel.example.com").await.ok().unwrap().status(), StatusCode::SEE_OTHER);
        assert!(done().await.contains("Remove panel.example.com"));
        assert_eq!(https::dashboard_hosts(&s), vec!["panel.example.com"]);

        let r = disable(State(s.clone()), AuthUser(u.clone()), ClientIp("127.0.0.1".into())).await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let page = done().await;
        assert!(page.contains("http://panel.example.com shows the sign-in page over plain HTTP") && page.contains("Remove panel.example.com"), "{page}");
        assert!(!page.contains("name=\"dashboard\""), "one place to change it");
        let r = rename("dash.example.com").await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("HTTPS is off. Turn it on first"));
        assert_eq!(rename("").await.ok().unwrap().status(), StatusCode::SEE_OTHER);
        let page = done().await;
        assert!(!page.contains("panel.example.com shows") && page.contains("name=\"dashboard\""), "{page}");
        let audit = s.db.recent_audit(10, None).unwrap();
        assert!(["panel.example.com", "removed"].iter().all(|d| audit.iter().any(|e| e.action == "https.dashboard" && e.detail == *d)));
    }

    #[tokio::test]
    async fn caddy_can_be_downloaded_without_turning_https_on() {
        let s = state();
        let u = user(&s);
        let page = async || render(&s, &u, None, None, None).await.ok().unwrap().into_string();
        assert!(!page().await.contains("Download Caddy"), "there is one already");
        let Host::Fake(f) = &s.https.host else { unreachable!() };
        f.missing.store(true, Relaxed);
        assert!(page().await.contains("action=\"/https/install\""));
        let r = install(State(s.clone()), AuthUser(u.clone()), ClientIp("1.1.1.1".into())).await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        for _ in 0..200 {
            if !s.https.view(&s).await.running_job {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let after = page().await;
        assert!(after.contains("Caddy v2.10.0 is ready") && !after.contains("Download Caddy") && after.contains("Turn on HTTPS"), "{after}");
        assert_eq!(*f.calls.lock().unwrap(), ["install"], "nothing else was touched");
        assert!(!Settings::load(&s.db).enabled);
        assert!(s.db.recent_audit(10, None).unwrap().iter().any(|e| e.action == "https.install"));
    }

    #[tokio::test]
    async fn bad_input_and_a_blocked_host_are_explained_not_silently_ignored() {
        let s = state();
        let u = user(&s);
        let r = enable(State(s.clone()), AuthUser(u.clone()), ClientIp("1.1.1.1".into()), Form(EnableForm { mode: "bogus".into(), email: String::new(), dashboard: String::new() })).await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("Choose how visitors reach this server"));
        let r = enable(State(s.clone()), AuthUser(u.clone()), ClientIp("1.1.1.1".into()), Form(EnableForm { mode: "letsencrypt".into(), email: "not an email".into(), dashboard: String::new() })).await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("does not look like an email"));
        assert!(!Settings::load(&s.db).enabled);
        assert!(s.db.recent_audit(10, None).unwrap().iter().all(|e| e.action != "https.enable"), "a refused request is not audited as done");

        // A failing Caddy is reported on the page with the reason.
        if let Host::Fake(f) = &s.https.host {
            f.fail_apply.store(true, Relaxed);
        }
        enable(State(s.clone()), AuthUser(u.clone()), ClientIp("1.1.1.1".into()), Form(EnableForm { mode: "letsencrypt".into(), email: String::new(), dashboard: String::new() })).await.ok().unwrap();
        for _ in 0..200 {
            if !s.https.view(&s).await.running_job {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let page = render(&s, &u, None, None, None).await.ok().unwrap().into_string();
        assert!(page.contains("That did not work") && page.contains("port 443 is in use") && page.contains("Turn on HTTPS"), "{page}");
    }

    #[tokio::test]
    async fn only_names_rhinoserve_serves_can_be_checked() {
        let s = state();
        let u = user(&s);
        let r = check(State(s.clone()), AuthUser(u), Form(CheckForm { domain: "evil.example.net".into() })).await.ok().unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body(r).await.contains("not one of this server"));
    }

    #[test]
    fn check_results_render_with_plain_language_findings() {
        let v = View {
            settings: Settings { enabled: true, mode: Mode::Cloudflare, email: None },
            active: true,
            host: crate::https::HostStatus { can_manage: true, blocker: None, installed: Some("v2.10.0".into()), running: true },
            ports: (80, 443),
            running_job: false,
            last: None,
            log: vec![],
            dashboard: None,
        };
        let probe = Probe { outcome: domaincheck::Outcome::Other { status: 404 }, server: Some("cloudflare".into()), preview_error: true };
        let findings = domaincheck::diagnose("api.example.com", &Dns::Cloudflare, &probe, &probe, true, None);
        let c = CheckResult { domain: "api.example.com".into(), dns: Dns::Cloudflare, https: probe, findings };
        let html = view(&PageData { user: "admin", v: &v, domains: &[("api.example.com".into(), "api".into())], check: Some(&c), error: None, note: None, internal: Some("127.0.0.1:480".into()), refresh: false }).into_string();
        for needle in ["Check: api.example.com", "goes through Cloudflare", "Preview enabled", "problem", "Turn off HTTPS", "127.0.0.1:480", "ports 80 and 443"] {
            assert!(html.contains(needle), "missing {needle}");
        }
    }
}
