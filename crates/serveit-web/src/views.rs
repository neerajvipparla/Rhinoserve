//! Server-rendered pages. Plain forms, no JS framework; the deploy log page has one small
//! inline script that tails a Server-Sent Events stream.

use maud::{DOCTYPE, Markup, PreEscaped, html};
use std::collections::HashSet;
use serveit_core::models::{Alert, AuditEntry, Check, Deploy, Project, status};
use crate::alerts::AlertSettings;
use crate::charts;
use serveit_core::util::fmt_ts;

const CSS: &str = r#"
:root{color-scheme:light dark;--bg:#fff;--fg:#1a1a1a;--mut:#666;--line:#e3e3e3;--card:#fafafa;
--acc:#2f6feb;--ok:#1a7f37;--bad:#cf222e;--warn:#9a6700}
@media (prefers-color-scheme:dark){:root{--bg:#0e1116;--fg:#e6e6e6;--mut:#9aa4b2;--line:#262c36;
--card:#151a21;--acc:#6ea1ff;--ok:#3fb950;--bad:#f85149;--warn:#d29922}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,sans-serif}
header{border-bottom:1px solid var(--line);padding:12px 20px;display:flex;gap:16px;align-items:center}
header a.brand{font-weight:700;color:var(--fg);text-decoration:none}
header .sp{flex:1}
nav{display:flex;gap:14px} nav a{color:var(--mut);text-decoration:none} nav a:hover{color:var(--fg)}
main{max-width:980px;margin:0 auto;padding:20px}
a{color:var(--acc)} h1{font-size:22px;margin:0 0 16px} h2{font-size:16px;margin:28px 0 8px}
table{width:100%;border-collapse:collapse}
th,td{text-align:left;padding:8px 10px;border-bottom:1px solid var(--line);vertical-align:top}
th{color:var(--mut);font-weight:500;font-size:13px}
.card{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:16px}
.muted{color:var(--mut)} .mono{font-family:ui-monospace,Menlo,monospace;font-size:13px}
label{display:block;margin:12px 0 4px;font-weight:500}
input[type=text],input[type=password],textarea{width:100%;padding:8px;border:1px solid var(--line);
border-radius:6px;background:var(--bg);color:var(--fg);font:inherit}
textarea{min-height:110px;font-family:ui-monospace,Menlo,monospace;font-size:13px}
button{padding:8px 14px;border:0;border-radius:6px;background:var(--acc);color:#fff;font:inherit;cursor:pointer}
button.link{background:none;color:var(--acc);padding:0}
button.danger{background:var(--bad)}
label.check{display:flex;gap:8px;align-items:flex-start;font-weight:400;margin:10px 0}
input[type=checkbox]{width:auto;margin-top:5px}
input[type=number]{width:100px;padding:8px;border:1px solid var(--line);border-radius:6px;background:var(--bg);color:var(--fg);font:inherit}
code{font-family:ui-monospace,Menlo,monospace;font-size:13px;background:var(--card);border:1px solid var(--line);border-radius:4px;padding:1px 5px;word-break:break-all}
.dot{display:inline-block;width:9px;height:9px;border-radius:50%;background:var(--line);margin-right:6px}
.dot.up{background:var(--ok)} .dot.down{background:var(--bad)}
.strip{display:flex;gap:2px;align-items:flex-end;height:22px;margin:8px 0}
.strip i{display:block;flex:1;max-width:8px;height:100%;border-radius:2px;background:var(--ok)} .strip i.bad{background:var(--bad)}
.chartbox{margin:0 0 10px} .charthead{margin-bottom:2px}
svg.chart{width:100%;height:auto;display:block} svg.chart text{fill:var(--mut);font:11px system-ui,sans-serif}
.charts{display:grid;grid-template-columns:repeat(auto-fit,minmax(300px,1fr));gap:12px}
.banner{background:var(--card);border:1px solid var(--line);border-left:3px solid var(--acc);border-radius:6px;padding:8px 12px;margin:0 0 12px}
.badge{display:inline-block;padding:1px 8px;border-radius:10px;font-size:12px;border:1px solid var(--line)}
.b-live{color:var(--ok);border-color:var(--ok)} .b-failed{color:var(--bad);border-color:var(--bad)}
.b-active{color:var(--warn);border-color:var(--warn)}
.err{background:color-mix(in srgb,var(--bad) 12%,transparent);border:1px solid var(--bad);
border-radius:6px;padding:8px 12px;margin-bottom:12px}
pre.log{background:#0b0e13;color:#d6dbe3;padding:14px;border-radius:8px;overflow:auto;
max-height:70vh;font:12.5px/1.45 ui-monospace,Menlo,monospace;white-space:pre-wrap;word-break:break-word}
.row{display:flex;gap:12px;align-items:center;flex-wrap:wrap}
"#;

pub fn page(title: &str, user: Option<&str>, refresh: bool, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                @if refresh { meta http-equiv="refresh" content="3"; }
                link rel="icon" href="data:,";
                title { (title) " · serveit" }
                style { (PreEscaped(CSS)) }
            }
            body {
                header {
                    a.brand href="/" { "serveit" }
                    @if user.is_some() {
                        nav { a href="/" { "Projects" } a href="/alerts" { "Alerts" } a href="/system" { "System" } a href="/audit" { "Audit" } }
                    }
                    span.sp {}
                    @if let Some(user) = user {
                        span.muted { (user) }
                        form method="post" action="/logout" { button.link type="submit" { "Sign out" } }
                    }
                }
                main { (body) }
            }
        }
    }
}

pub fn badge(s: &str) -> Markup {
    let class = if s == status::LIVE {
        "badge b-live"
    } else if s == status::FAILED {
        "badge b-failed"
    } else if status::is_active(s) {
        "badge b-active"
    } else {
        "badge"
    };
    html! { span class=(class) { (s) } }
}

fn short(sha: &Option<String>) -> String {
    sha.as_deref().map(|s| s.chars().take(8).collect()).unwrap_or_else(|| "—".into())
}

fn error_box(error: Option<&str>) -> Markup {
    html! { @if let Some(e) = error { div.err { (e) } } }
}

pub fn login(error: Option<&str>, no_users: bool) -> Markup {
    page("Sign in", None, false, html! {
        div.card style="max-width:360px;margin:60px auto" {
            h1 { "Sign in" }
            (error_box(error))
            @if no_users {
                p.muted { "No users yet. On the server run " code { "serveit init" } "." }
            }
            form method="post" action="/login" {
                label for="u" { "Username" }
                input #u type="text" name="username" autocomplete="username" autofocus required;
                label for="p" { "Password" }
                input #p type="password" name="password" autocomplete="current-password" required;
                p { button type="submit" { "Sign in" } }
            }
        }
    })
}

pub struct ProjectRow {
    pub project: Project,
    pub current: Option<Deploy>,
    pub latest: Option<Deploy>,
    pub domains: Vec<String>,
    pub previews: usize,
    pub last_check: Option<Check>,
}

/// A project's CPU and memory over the chart window.
pub struct ResourceView {
    pub cpu: Vec<(i64, f64)>,
    pub mem_mb: Vec<(i64, f64)>,
    pub window: (i64, i64),
    pub gap_secs: i64,
}

/// Uptime of one project over the last 24 hours.
pub struct UptimeView {
    pub total: i64,
    pub ok: i64,
    pub last: Option<Check>,
    /// Newest check last.
    pub strip: Vec<bool>,
    pub down_alert: bool,
}

pub struct PreviewRow {
    pub project: Project,
    pub latest: Option<Deploy>,
    /// The live deploy's direct port, if it is live.
    pub live_port: Option<u16>,
    pub domains: Vec<String>,
}

pub fn app_url(host: &str, port: u16) -> String {
    format!("http://{host}:{port}")
}

pub fn dashboard(user: &str, rows: &[ProjectRow], host: &str, proxy_port: Option<u16>) -> Markup {
    let busy = rows
        .iter()
        .any(|r| r.latest.as_ref().is_some_and(|d| status::is_active(&d.status)));
    page("Dashboard", Some(user), busy, html! {
        div.row { h1 style="margin:0;flex:1" { "Projects" } a href="/projects/new" { "New project" } }
        @if rows.is_empty() {
            p.muted { "No projects yet. Create one to deploy a branch." }
        } @else {
            table {
                thead { tr { th { "Name" } th { "Branch" } th { "Status" } th { "Health" } th { "Live URL" } th { "Last deploy" } } }
                tbody {
                    @for r in rows {
                        tr {
                            td {
                                a href=(format!("/projects/{}", r.project.id)) { (r.project.name) }
                                @if r.previews > 0 {
                                    " " span.muted { "+" (r.previews) @if r.previews == 1 { " preview" } @else { " previews" } }
                                }
                            }
                            td.mono { (r.project.branch) }
                            td {
                                @match (&r.latest, &r.current) {
                                    (Some(d), _) if status::is_active(&d.status) => { (badge(&d.status)) }
                                    (_, Some(d)) => { (badge(&d.status)) }
                                    (Some(d), None) => { (badge(&d.status)) }
                                    (None, None) => { span.muted { "never deployed" } }
                                }
                            }
                            td {
                                @match &r.last_check {
                                    Some(c) if c.ok => { span.dot.up {} "up" }
                                    Some(_) => { span.dot.down {} "down" }
                                    None => { span.dot {} span.muted { "—" } }
                                }
                            }
                            td {
                                @if let Some(Deploy { port: Some(port), status: s, .. }) = &r.current {
                                    @if s == status::LIVE {
                                        @match (proxy_port, r.domains.first()) {
                                            (Some(pp), Some(domain)) => {
                                                a href=(public_url(domain, pp)) { (public_url(domain, pp)) }
                                            }
                                            _ => { a href=(app_url(host, *port)) { (app_url(host, *port)) } }
                                        }
                                    }
                                }
                            }
                            td.muted { @if let Some(d) = &r.latest { (fmt_ts(d.created_at)) } }
                        }
                    }
                }
            }
        }
    })
}

pub fn new_project(user: &str, error: Option<&str>, name: &str, repo: &str, branch: &str) -> Markup {
    page("New project", Some(user), false, html! {
        h1 { "New project" }
        (error_box(error))
        form.card method="post" action="/projects" {
            label for="n" { "Name" }
            input #n type="text" name="name" value=(name) placeholder="my-api" required;
            label for="r" { "Repository" }
            input #r type="text" name="repo_url" value=(repo) placeholder="https://github.com/you/app.git or /path/to/repo" required;
            label for="b" { "Branch" }
            input #b type="text" name="branch" value=(branch) required;
            p { button type="submit" { "Create project" } }
        }
    })
}

pub struct ProjectPage<'a> {
    pub user: &'a str,
    pub project: &'a Project,
    pub deploys: &'a [Deploy],
    pub domains: &'a [String],
    /// Superseded deploys whose release files still exist.
    pub rollbackable: &'a HashSet<i64>,
    pub host: &'a str,
    /// Port the proxy listens on, if it is enabled.
    pub proxy_port: Option<u16>,
    pub error: Option<&'a str>,
    /// For a preview: the project it belongs to.
    pub parent: Option<&'a Project>,
    pub previews: &'a [PreviewRow],
    /// Where the Git host should send push events, e.g. `https://deploy.example.com/hooks/github/3`.
    pub hook_url: &'a str,
    pub poll_secs: Option<u64>,
    pub uptime: &'a UptimeView,
    pub resources: &'a ResourceView,
}

fn public_url(domain: &str, proxy_port: u16) -> String {
    if proxy_port == 80 {
        format!("http://{domain}")
    } else {
        format!("http://{domain}:{proxy_port}")
    }
}

pub fn project(v: &ProjectPage) -> Markup {
    let p = v.project;
    let busy = v.deploys.iter().any(|d| status::is_active(&d.status));
    let live = v
        .deploys
        .iter()
        .find(|d| Some(d.id) == p.current_deploy_id && d.status == status::LIVE);
    page(&p.name, Some(v.user), busy, html! {
        div.row {
            h1 style="margin:0;flex:1" { (p.name) }
            a href=(format!("/projects/{}/logs", p.id)) { "Logs" }
            form method="post" action=(format!("/projects/{}/deploy", p.id)) {
                button type="submit" { "Deploy " (p.branch) }
            }
        }
        p.muted { span.mono { (p.repo_url) } " · branch " span.mono { (p.branch) } }
        @if let Some(parent) = v.parent {
            div.banner {
                "Branch preview of " a href=(format!("/projects/{}", parent.id)) { (parent.name) }
                ". It follows " code { (p.branch) } " and gets the parent's preview variables."
            }
        }
        (error_box(v.error))
        @if let Some(Deploy { port: Some(port), .. }) = live {
            p { "Live at " a href=(app_url(v.host, *port)) { (app_url(v.host, *port)) }
                " " span.muted { "(direct port)" } }
        }
        @if let Some(proxy_port) = v.proxy_port {
            @for d in v.domains {
                p { "Served at " a href=(public_url(d, proxy_port)) { (public_url(d, proxy_port)) } }
            }
        }

        (uptime_card(v))
        (resources_card(v))

        h2 { "Deploys" }
        @if v.deploys.is_empty() {
            p.muted { "No deploys yet." }
        } @else {
            table {
                thead { tr { th { "#" } th { "Status" } th { "Commit" } th { "Branch" } th { "Source" } th { "Started" } th {} } }
                tbody {
                    @for d in v.deploys {
                        tr {
                            td { a href=(format!("/projects/{}/deploys/{}", p.id, d.id)) { (d.id) } }
                            td { (badge(&d.status)) }
                            td.mono { (short(&d.commit_sha)) }
                            td.mono { (d.branch) }
                            td.muted { (d.source) }
                            td.muted { (fmt_ts(d.created_at)) }
                            td {
                                @if v.rollbackable.contains(&d.id) {
                                    form method="post" action=(format!("/projects/{}/rollback/{}", p.id, d.id))
                                        onsubmit="return confirm('Switch traffic back to this release?')" {
                                        button.link type="submit" { "Roll back" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        h2 { "Domains" }
        form.card method="post" action=(format!("/projects/{}/domains", p.id)) {
            label for="d" { "Hostnames served by this project (one per line)" }
            textarea #d name="domains" spellcheck="false" placeholder="api.example.com" { (v.domains.join("\n")) }
            @if v.proxy_port.is_none() {
                p.muted { "The proxy is off. Start serveit with " code { "--proxy-bind 0.0.0.0:80" } " to serve these." }
            }
            p { button type="submit" { "Save domains" } }
        }

        @if v.parent.is_none() {
            (auto_deploy_section(v))
            (previews_section(v))

            h2 { "Settings" }
            form.card method="post" action=(format!("/projects/{}/settings", p.id)) {
                label for="b" { "Branch to deploy" }
                input #b type="text" name="branch" value=(p.branch) required;
                label for="e" { "Environment variables (KEY=VALUE per line)" }
                textarea #e name="env" spellcheck="false" { (p.env) }
                p.muted { "Stored in plaintext for now; encryption lands in milestone 6. Applied on the next deploy." }
                p { button type="submit" { "Save" } }
            }
        }

        h2 { "Danger zone" }
        form method="post" action=(format!("/projects/{}/delete", p.id))
            onsubmit="return confirm('Stop and delete this project, its releases and logs?')" {
            button.danger type="submit" { "Delete project" }
        }
    })
}

fn resources_card(v: &ProjectPage) -> Markup {
    let r = v.resources;
    html! {
        @if !r.cpu.is_empty() || !r.mem_mb.is_empty() {
            h2 { "Resources" }
            div.card {
                div.charts {
                    (charts::chart("CPU", "%", &r.cpu, r.window, r.gap_secs, 10.0, None))
                    (charts::chart("Memory", " MB", &r.mem_mb, r.window, r.gap_secs, 50.0, None))
                }
                p.muted style="margin:4px 0 0" { "CPU is percent of one core, averaged between samples. Memory is resident size of the app and its child processes." }
            }
        }
    }
}

pub struct SystemPage<'a> {
    pub user: &'a str,
    pub load: Vec<(i64, f64)>,
    pub mem: Vec<(i64, f64)>,
    pub disk: Vec<(i64, f64)>,
    pub window: (i64, i64),
    pub gap_secs: i64,
    pub firing: &'a [(Alert, String)],
}

pub fn system(v: &SystemPage) -> Markup {
    page("System", Some(v.user), false, html! {
        h1 { "System" }
        p.muted { "This server over the last 24 hours. Thresholds and notifications are set under " a href="/alerts" { "Alerts" } "." }
        @if !v.firing.is_empty() {
            h2 style="margin-top:0" { "Firing now" }
            (alert_table(v.firing))
        }
        div.card style="margin-top:12px" {
            div.charts {
                (charts::chart("CPU load", "%", &v.load, v.window, v.gap_secs, 100.0, None))
                (charts::chart("Disk used", "%", &v.disk, v.window, v.gap_secs, 100.0, Some(100.0)))
                @if v.mem.is_empty() {
                    div.chartbox { strong { "Memory used" } br; span.muted { "not measured on this platform" } }
                } @else {
                    (charts::chart("Memory used", "%", &v.mem, v.window, v.gap_secs, 100.0, Some(100.0)))
                }
            }
            p.muted style="margin:4px 0 0" { "CPU load is the one-minute load average as a percent of the CPU count (100% means every core is busy)." }
        }
    })
}

fn uptime_card(v: &ProjectPage) -> Markup {
    let u = v.uptime;
    html! {
        @if u.total > 0 || u.down_alert {
            h2 { "Uptime" }
            div.card {
                div.row {
                    @if u.down_alert { span.badge.b-failed { "down" } }
                    @else if u.last.as_ref().is_some_and(|c| c.ok) { span.badge.b-live { "up" } }
                    strong { @if u.total > 0 { (format!("{:.2}%", 100.0 * u.ok as f64 / u.total as f64)) } @else { "—" } }
                    span.muted { "over the last 24 hours (" (u.total) " checks)" }
                    @if let Some(c) = &u.last {
                        span.muted { "· last check " (fmt_ts(c.ts)) @if let Some(ms) = c.latency_ms { " · " (ms) " ms" } }
                    }
                }
                div.strip title="The most recent checks, oldest on the left" {
                    @for ok in &u.strip { i class=(if *ok { "" } else { "bad" }) {} }
                }
            }
        }
    }
}

pub struct AlertsPage<'a> {
    pub user: &'a str,
    pub settings: &'a AlertSettings,
    pub firing: &'a [(Alert, String)],
    pub recent: &'a [(Alert, String)],
    /// (succeeded, message) from the last test or settings change.
    pub notice: Option<(bool, String)>,
}

pub fn alerts(v: &AlertsPage) -> Markup {
    let s = v.settings;
    page("Alerts", Some(v.user), false, html! {
        h1 { "Alerts" }
        @if let Some((ok, msg)) = &v.notice {
            div class=(if *ok { "banner" } else { "err" }) { (msg) }
        }
        h2 style="margin-top:0" { "Firing now" }
        @if v.firing.is_empty() { p.muted { "Nothing is firing." } }
        @else { (alert_table(v.firing)) }

        h2 { "Notifications" }
        form.card method="post" action="/alerts/settings" {
            label for="wu" { "Webhook URL" }
            input #wu type="text" name="webhook_url" autocomplete="off" spellcheck="false"
                placeholder=(match &s.url { Some(u) => format!("Current: {} (leave blank to keep it)", crate::alerts::mask_url(u)), None => "https://hooks.slack.com/services/…".into() });
            p.muted {
                "Slack, Discord and any receiver that accepts a JSON POST. The URL is stored as is (it is a secret) and is never shown again in full. Email is not supported yet."
            }
            div.row {
                div { label for="cp" { "CPU above (%)" } input #cp type="number" name="cpu_pct" value=(s.cpu_pct) min="1" max="100" step="any"; }
                div { label for="mp" { "Memory above (%)" } input #mp type="number" name="mem_pct" value=(s.mem_pct) min="1" max="100" step="any"; }
                div { label for="dp" { "Disk above (%)" } input #dp type="number" name="disk_pct" value=(s.disk_pct) min="1" max="100" step="any"; }
                div { label for="dc" { "Down after" } input #dc type="number" name="down_checks" value=(s.down_checks) min="1" max="20"; }
            }
            label.check {
                input type="checkbox" name="notify_live" checked[s.notify_live];
                span { "Also notify when a deploy goes live (failures are always sent)" }
            }
            p { button type="submit" { "Save" } }
        }
        @if s.url.is_some() {
            div.card style="margin-top:12px" {
                strong { "Verifying deliveries" }
                p.muted style="margin:4px 0 8px" {
                    "Each POST carries " code { "X-Serveit-Signature-256: sha256=<hmac>" } ", the HMAC-SHA256 of the raw body with this secret, and " code { "X-Serveit-Event" } "."
                }
                p { "Secret " code #alert-secret { (s.secret) } }
                div.row {
                    form method="post" action="/alerts/test" { button type="submit" { "Send a test notification" } }
                    form method="post" action="/alerts/secret"
                        onsubmit="return confirm('Generate a new signing secret? Update your receiver afterwards.')" { button.link type="submit" { "Regenerate secret" } }
                    form method="post" action="/alerts/webhook/remove"
                        onsubmit="return confirm('Stop sending notifications?')" { button.link type="submit" { "Remove webhook" } }
                }
            }
        }

        h2 { "History" }
        @if v.recent.is_empty() { p.muted { "No alerts yet." } }
        @else { (alert_table(v.recent)) }
    })
}

fn alert_table(rows: &[(Alert, String)]) -> Markup {
    html! {
        table {
            thead { tr { th { "Alert" } th { "Where" } th { "Message" } th { "State" } th { "Started" } th { "Resolved" } } }
            tbody {
                @for (a, who) in rows {
                    tr {
                        td.mono { (a.kind) }
                        td { (who) }
                        td { (a.message)
                            @if let Some(e) = &a.last_delivery_error { br; span.muted { "delivery failed: " (e) } }
                        }
                        td { @if a.state == "firing" { span.badge.b-failed { "firing" } } @else { span.badge.b-live { "resolved" } } }
                        td.muted style="white-space:nowrap" { (fmt_ts(a.started_at)) }
                        td.muted style="white-space:nowrap" { @if let Some(t) = a.resolved_at { (fmt_ts(t)) } }
                    }
                }
            }
        }
    }
}

fn auto_deploy_section(v: &ProjectPage) -> Markup {
    let p = v.project;
    html! {
        h2 { "Auto-deploy" }
        form.card method="post" action=(format!("/projects/{}/auto-deploy", p.id)) {
            label.check {
                input type="checkbox" name="auto_deploy" checked[p.auto_deploy];
                span { "Deploy automatically when " code { (p.branch) } " changes" }
            }
            p.muted {
                "Triggered by the webhook below"
                @if let Some(secs) = v.poll_secs { ", and by checking the remote every " (secs) "s" }
                @else { " (polling is off; start serveit with " code { "--poll-interval 60" } " to also poll)" }
                ". A project must be deployed by hand once before polling will deploy it."
            }
            p { button type="submit" { "Save" } }
        }
        @if let Some(secret) = &p.webhook_secret {
            div.card style="margin-top:12px" {
                strong { "Webhook" }
                p.muted style="margin:4px 0 8px" { "In your repository: Settings → Webhooks → Add webhook." }
                table {
                    tr { td { "Payload URL" } td { code #webhook-url { (v.hook_url) } } }
                    tr { td { "Content type" } td { code { "application/json" } } }
                    tr { td { "Secret" } td { code #webhook-secret { (secret) } } }
                    tr { td { "Events" } td { "Just the push event" } }
                }
                form method="post" action=(format!("/projects/{}/webhook/regenerate", p.id))
                    onsubmit="return confirm('Generate a new secret? You must update it in your Git host.')" {
                    p style="margin:12px 0 0" { button.link type="submit" { "Regenerate secret" } }
                }
            }
        } @else {
            p.muted { "Turn on auto-deploy to create a webhook secret." }
        }
    }
}

fn previews_section(v: &ProjectPage) -> Markup {
    let p = v.project;
    html! {
        h2 { "Branch previews" }
        form.card method="post" action=(format!("/projects/{}/previews/settings", p.id)) {
            label.check {
                input type="checkbox" name="previews_enabled" checked[p.previews_enabled];
                span { "Create a preview for every other branch that is pushed (needs the webhook)" }
            }
            label for="pd" { "Base domain" }
            input #pd type="text" name="preview_domain" value=(p.preview_domain.clone().unwrap_or_default()) placeholder="preview.example.com";
            p.muted { "A preview is served at " code { "<branch>-" (p.name) ".<base domain>" } ". Point a wildcard DNS record (" code { "*.preview.example.com" } ") at this server." }
            label for="mp" { "Keep at most" }
            input #mp type="number" name="max_previews" value=(p.max_previews) min="1" max="20";
            p.muted { "When a new preview would exceed this, the least recently active one is removed." }
            label for="pe" { "Preview variables (KEY=VALUE per line)" }
            textarea #pe name="preview_env" spellcheck="false" { (p.preview_env) }
            label.check {
                input type="checkbox" name="preview_inherit_env" checked[p.preview_inherit_env];
                span { "Also give previews this project's production variables (the preview values above win). "
                       strong { "Off by default" } ": a preview runs whatever was pushed to a branch." }
            }
            p { button type="submit" { "Save preview settings" } }
        }
        @if !v.previews.is_empty() {
            table style="margin-top:12px" {
                thead { tr { th { "Preview" } th { "Branch" } th { "Status" } th { "URL" } th {} } }
                tbody {
                    @for r in v.previews {
                        tr {
                            td { a href=(format!("/projects/{}", r.project.id)) { (r.project.name) } }
                            td.mono { (r.project.branch) }
                            td {
                                @if let Some(d) = &r.latest { (badge(&d.status)) } @else { span.muted { "—" } }
                            }
                            td {
                                @match (v.proxy_port, r.domains.first(), r.live_port) {
                                    (Some(pp), Some(domain), Some(_)) => { a href=(public_url(domain, pp)) { (public_url(domain, pp)) } }
                                    (_, _, Some(port)) => { a href=(app_url(v.host, port)) { (app_url(v.host, port)) } }
                                    _ => {}
                                }
                            }
                            td {
                                form method="post" action=(format!("/projects/{}/delete", r.project.id))
                                    onsubmit="return confirm('Stop and delete this preview?')" {
                                    button.link type="submit" { "Delete" }
                                }
                            }
                        }
                    }
                }
            }
        }
        form.card method="post" action=(format!("/projects/{}/previews", p.id)) style="margin-top:12px" {
            label for="pb" { "Deploy any branch as a preview" }
            div.row {
                input #pb type="text" name="branch" placeholder="feature/login" style="flex:1" required;
                button type="submit" { "Deploy preview" }
            }
        }
    }
}

pub fn deploy_page(user: &str, p: &Project, d: &Deploy) -> Markup {
    let src = format!("/projects/{}/deploys/{}/stream", p.id, d.id);
    page(&format!("Deploy #{}", d.id), Some(user), false, html! {
        p { a href=(format!("/projects/{}", p.id)) { "← " (p.name) } }
        div.row {
            h1 style="margin:0" { "Deploy #" (d.id) }
            span #status { (badge(&d.status)) }
            span.muted.mono { (short(&d.commit_sha)) " · " (d.branch) " · " (d.source) }
        }
        @if let Some(e) = &d.error { div.err style="margin-top:12px" { (e) } }
        p.muted style="margin:12px 0 6px" {
            "Build log "
            a href=(format!("/projects/{}/deploys/{}/log", p.id, d.id)) { "(raw)" } " · "
            a href=(format!("/projects/{}/deploys/{}/app-log", p.id, d.id)) { "app output" }
        }
        pre.log #log data-src=(src) {}
        script { (PreEscaped(LOG_JS)) }
    })
}

const LOG_JS: &str = r#"
(function(){
  var pre=document.getElementById('log'), st=document.getElementById('status');
  var es=new EventSource(pre.dataset.src);
  es.onmessage=function(e){
    var stick=pre.scrollTop+pre.clientHeight>=pre.scrollHeight-24;
    pre.textContent+=JSON.parse(e.data);
    if(stick) pre.scrollTop=pre.scrollHeight;
  };
  es.addEventListener('status',function(e){
    var s=JSON.parse(e.data), c='badge';
    if(s==='live')c+=' b-live'; else if(s==='failed')c+=' b-failed';
    else if(['queued','cloning','building','starting'].indexOf(s)>=0)c+=' b-active';
    st.innerHTML='<span class="'+c+'"></span>'; st.firstChild.textContent=s;
  });
  es.addEventListener('done',function(){ es.close(); });
})();
"#;

pub fn app_logs(user: &str, p: &Project, d: &Deploy, choices: &[Deploy]) -> Markup {
    let src = format!("/projects/{}/logs/stream?deploy={}", p.id, d.id);
    page(&format!("{} logs", p.name), Some(user), false, html! {
        p { a href=(format!("/projects/{}", p.id)) { "← " (p.name) } }
        div.row {
            h1 style="margin:0" { "Logs" }
            (badge(&d.status))
            span.muted.mono { "deploy #" (d.id) " · " (short(&d.commit_sha)) }
            span.sp style="flex:1" {}
            a href=(format!("/projects/{}/deploys/{}/app-log", p.id, d.id)) { "raw" }
        }
        p.muted style="margin:8px 0" {
            "stdout and stderr of the running app, following live. Older releases: "
            @for c in choices.iter().take(8) {
                @if c.id == d.id { strong { "#" (c.id) } " " }
                @else { a href=(format!("/projects/{}/logs?deploy={}", p.id, c.id)) { "#" (c.id) } " " }
            }
        }
        pre.log #log data-src=(src) {}
        script { (PreEscaped(APP_LOG_JS)) }
    })
}

const APP_LOG_JS: &str = r#"
(function(){
  var pre=document.getElementById('log');
  var es=new EventSource(pre.dataset.src);
  es.onmessage=function(e){
    var stick=pre.scrollTop+pre.clientHeight>=pre.scrollHeight-24;
    pre.textContent+=JSON.parse(e.data);
    if(pre.textContent.length>400000) pre.textContent=pre.textContent.slice(-300000);
    if(stick) pre.scrollTop=pre.scrollHeight;
  };
})();
"#;

pub fn audit(user: &str, entries: &[AuditEntry], next: Option<i64>) -> Markup {
    page("Audit log", Some(user), false, html! {
        h1 { "Audit log" }
        p.muted { "Who did what. Variable values, secrets and webhook URLs are never recorded; entries are kept for a year." }
        @if entries.is_empty() {
            p.muted { "Nothing recorded yet." }
        } @else {
            table {
                thead { tr { th { "Time" } th { "Who" } th { "Action" } th { "Target" } th { "Detail" } } }
                tbody {
                    @for e in entries {
                        tr {
                            td.muted style="white-space:nowrap" { (fmt_ts(e.ts)) }
                            td { (e.actor) @if !e.ip.is_empty() { br; span.muted.mono { (e.ip) } } }
                            td.mono { (e.action) }
                            td { (e.target) }
                            td.muted { (e.detail) }
                        }
                    }
                }
            }
            @if let Some(before) = next {
                p { a href=(format!("/audit?before={before}")) { "Older entries →" } }
            }
        }
    })
}

pub fn error_page(user: Option<&str>, code: u16, message: &str) -> Markup {
    page(&format!("Error {code}"), user, false, html! {
        h1 { "Error " (code) }
        p { (message) }
        p { a href="/" { "Back to the dashboard" } }
    })
}
