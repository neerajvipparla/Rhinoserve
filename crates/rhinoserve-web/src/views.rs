//! Server-rendered pages, built from the components in `ui.rs`. No page needs JavaScript except
//! the two that follow a log.

use crate::alerts::{AlertSettings, mask_url};
use crate::charts::{self, Series};
use crate::ui::{self, Nav, alert, badge, card, card_flush, empty, fmt_bytes, fmt_count, fmt_ms, fmt_pct_of, fmt_rate, icon, page, page_head, stat, status_badge};
use maud::{Markup, PreEscaped, html};
use rhinoserve_core::models::{Alert, AuditEntry, Check, Deploy, Project, RateLimit, RequestTotals, RouteTotals, status};
use rhinoserve_core::util::{fmt_ts, redact_url};
use std::collections::HashSet;

fn short(sha: &Option<String>) -> String {
    sha.as_deref().map(|s| s.chars().take(8).collect()).unwrap_or_else(|| "—".into())
}

pub fn app_url(host: &str, port: u16) -> String {
    format!("http://{host}:{port}")
}

/// Where visitors reach a project: its domain, else its fixed public port. Never the port of the
/// release itself: that one changes with every deploy, a firewall should block it, and a browser
/// would send the dashboard's sign-in cookie straight to the app.
pub(crate) fn visitor_url(host: &str, proxy: Option<PublicAddr>, domains: &[String], public_port: Option<u16>) -> Option<String> {
    match (proxy, domains.first()) {
        (Some(proxy), Some(domain)) => Some(public_url(domain, proxy)),
        _ => public_port.map(|port| app_url(host, port)),
    }
}

/// How visitors reach the apps: through the proxy over HTTP, or through Caddy over HTTPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicAddr {
    pub port: u16,
    pub https: bool,
}

pub(crate) fn public_url(domain: &str, a: PublicAddr) -> String {
    let (scheme, default) = if a.https { ("https", 443) } else { ("http", 80) };
    if a.port == default { format!("{scheme}://{domain}") } else { format!("{scheme}://{domain}:{}", a.port) }
}

pub(crate) fn ext_link(href: &str) -> Markup {
    html! { a href=(href) target="_blank" rel="noopener" { (href) " " span style="display:inline-block;width:12px;height:12px;vertical-align:-1px" { (icon("external")) } } }
}

// ---------- sign in ----------

pub fn login(error: Option<&str>, no_users: bool) -> Markup {
    page("Sign in", None, Nav::None, false, html! {
        div.auth {
            div.card {
                div.card-header {
                    h1.card-title style="font-size:20px" { "Sign in to Rhino Serve" }
                    p.card-description { "Deploy, serve and watch your backends." }
                }
                div.card-content {
                    @if let Some(e) = error { div style="margin-bottom:16px" { (alert("destructive", e)) } }
                    @if no_users {
                        div style="margin-bottom:16px" { (alert("", "Nobody has an account here yet. If this is your server, run `sudo rhinoserve setup-link` on it and open the link it prints.")) }
                    }
                    form method="post" action="/login" {
                        div.field { label for="u" { "Username" } input.input #u type="text" name="username" autocomplete="username" autofocus required; }
                        div.field { label for="p" { "Password" } input.input #p type="password" name="password" autocomplete="current-password" required; }
                        div.field { button.btn type="submit" style="width:100%" { "Sign in" } }
                    }
                }
            }
        }
    })
}

// ---------- dashboard ----------

pub struct ProjectRow {
    pub project: Project,
    /// Its fixed public port, if that is really open.
    pub open_port: Option<u16>,
    pub current: Option<Deploy>,
    pub latest: Option<Deploy>,
    pub domains: Vec<String>,
    pub previews: usize,
    pub last_check: Option<Check>,
    pub totals: Option<RequestTotals>,
}

/// Fleet-wide numbers for the dashboard's headline cards.
#[derive(Default)]
pub struct Summary {
    pub req: i64,
    pub s5xx: i64,
    pub limited: i64,
    pub bytes_out: i64,
    pub span_s: f64,
    pub apps_up: usize,
    pub apps_down: usize,
    pub apps_total: usize,
}

pub struct DashboardPage<'a> {
    /// The owner started the web setup and has not finished it.
    pub setup_open: bool,
    pub user: &'a str,
    pub rows: &'a [ProjectRow],
    pub host: &'a str,
    pub proxy_port: Option<PublicAddr>,
    pub summary: &'a Summary,
    /// (timestamp, requests per minute, 5xx per minute) across all projects.
    pub traffic: &'a [(i64, f64, f64)],
    pub window: (i64, i64),
    pub gap_secs: i64,
    /// Whether another app fits.
    pub room: Markup,
}

pub fn dashboard(v: &DashboardPage) -> Markup {
    let busy = v.rows.iter().any(|r| r.latest.as_ref().is_some_and(|d| status::is_active(&d.status)));
    let s = v.summary;
    let avg_rate = if s.span_s > 0.0 { s.req as f64 / s.span_s } else { 0.0 };
    let total_rpm: Vec<(i64, f64)> = v.traffic.iter().map(|t| (t.0, t.1)).collect();
    let err_rpm: Vec<(i64, f64)> = v.traffic.iter().map(|t| (t.0, t.2)).collect();
    page("Projects", Some(v.user), Nav::Projects, busy, html! {
        (page_head("Projects", Some(&format!("{} project{}", v.rows.len(), if v.rows.len() == 1 { "" } else { "s" })), html! {
            a.btn href="/projects/new" { (icon("plus")) "New project" }
        }))
        div.stack {
            @if v.setup_open {
                (card(Some("Finish setting up"), Some("There are steps left, such as a domain with HTTPS, or saving your recovery key."), html! {
                    div.row {
                        a.btn href="/setup" { "Go on with the setup" }
                        form method="post" action="/setup/finish" { button.btn.ghost type="submit" { "Do not show this again" } }
                    }
                }))
            }
            div.stats {
                (stat("Requests · 24h", &fmt_count(s.req), Some(&format!("avg {}", fmt_rate(avg_rate))), ""))
                (stat("Server errors", &fmt_pct_of(s.s5xx, s.req), Some(&format!("{} 5xx responses", fmt_count(s.s5xx))),
                    if s.req > 0 && s.s5xx * 100 > s.req { "bad" } else { "" }))
                (stat("Rate limited", &fmt_count(s.limited), Some("429 responses"), ""))
                (stat("Data served", &fmt_bytes(s.bytes_out), Some("response bodies"), ""))
                (stat("Apps up", &format!("{}/{}", s.apps_up, s.apps_total),
                    Some(&if s.apps_down > 0 { format!("{} not responding", s.apps_down) } else { "all responding".to_string() }),
                    if s.apps_down > 0 { "bad" } else if s.apps_total > 0 { "good" } else { "" }))
                (v.room)
            }
            @if !total_rpm.is_empty() {
                (card(Some("Traffic"), Some("Requests per minute across every project, last 24 hours"), html! {
                    (charts::chart_multi("Requests", "/min", &[
                        Series { label: "requests", color: "var(--chart-1)", points: &total_rpm },
                        Series { label: "5xx errors", color: "var(--destructive)", points: &err_rpm },
                    ], v.window, v.gap_secs, 5.0, None))
                }))
            }
            @if v.rows.is_empty() {
                (card(None, None, empty("No projects yet. Press New project, and give it the address of a Git repository to build and run.")))
            } @else {
                (card_flush("All projects", html! {}, html! {
                    div.table-wrap { table {
                        thead { tr {
                            th { "Name" } th { "Status" } th { "Health" } th.num { "Requests" } th.num { "5xx" } th.num { "p95" }
                            th { "Live URL" } th { "Last deploy" }
                        } }
                        tbody {
                            @for r in v.rows {
                                tr {
                                    td {
                                        a.name href=(format!("/projects/{}", r.project.id)) { (r.project.name) }
                                        @if r.previews > 0 {
                                            " " span.muted.small { "+" (r.previews) @if r.previews == 1 { " preview" } @else { " previews" } }
                                        }
                                        div.muted.small.mono { (r.project.branch) }
                                    }
                                    td {
                                        @match (&r.latest, &r.current) {
                                            (Some(d), _) if status::is_active(&d.status) => { (status_badge(&d.status)) }
                                            (_, Some(d)) => { (status_badge(&d.status)) }
                                            (Some(d), None) => { (status_badge(&d.status)) }
                                            (None, None) => { span.muted { "never deployed" } }
                                        }
                                    }
                                    td {
                                        @match &r.last_check {
                                            Some(c) if c.ok => { span.dot.up {} " up" }
                                            Some(_) => { span.dot.down {} " down" }
                                            None => { span.dot {} " " span.muted { "—" } }
                                        }
                                    }
                                    td.num { @if let Some(t) = &r.totals { (fmt_count(t.req)) } @else { span.muted { "—" } } }
                                    td.num { @if let Some(t) = r.totals.as_ref().filter(|t| t.req > 0) { (fmt_pct_of(t.s5xx, t.req)) } @else { span.muted { "—" } } }
                                    td.num { @if let Some(ms) = r.totals.as_ref().and_then(|t| t.worst_p95_ms) { (fmt_ms(ms)) } @else { span.muted { "—" } } }
                                    td {
                                        @if r.current.as_ref().is_some_and(|d| d.status == status::LIVE) {
                                            @match visitor_url(v.host, v.proxy_port, &r.domains, r.open_port) {
                                                Some(url) => { a href=(url) { (url) } }
                                                None => { span.muted { "no domain yet" } }
                                            }
                                        }
                                    }
                                    td.muted.nowrap { @if let Some(d) = &r.latest { (fmt_ts(d.created_at)) } }
                                }
                            }
                        }
                    } }
                }))
            }
        }
    })
}

// ---------- new project ----------

pub fn new_project(user: &str, error: Option<&str>, name: &str, repo: &str, branch: &str, local_repos: &[String], room: Markup) -> Markup {
    page("New project", Some(user), Nav::Projects, false, html! {
        a.crumb href="/" { (icon("back")) "Projects" }
        (page_head("New project", Some("One app, built from a Git repository or uploaded as a finished build."), html! {}))
        @if let Some(e) = error { div style="margin-bottom:16px" { (alert("destructive", e)) } }
        (room)
        form method="post" action="/projects" style="max-width:640px" {
            (card(None, None, html! {
                div.field { label for="n" { "Name" } input.input #n type="text" name="name" value=(name) placeholder="my-api" required; p.help { "Lowercase letters, digits and dashes." } }
                div.field {
                    label for="r" { "Repository" }
                    input.input #r type="text" name="repo_url" value=(repo) placeholder="git@github.com:you/app.git" list=[(!local_repos.is_empty()).then_some("local-repos")] autocomplete="off";
                    @if !local_repos.is_empty() {
                        datalist #local-repos { @for r in local_repos { option value=(r) {} } }
                        p.help { "Pick a folder from the list, or type a URL or path." }
                    }
                    p.help { "For a private repository use its SSH address (git@…). You get a key for it on the next page. Leave this empty if you will only upload builds." }
                }
                div.field { label for="b" { "Branch" } input.input #b type="text" name="branch" value=(branch) required; }
                div.field { button.btn type="submit" { "Create project" } }
            }))
        }
    })
}

// ---------- project ----------

pub struct PreviewRow {
    pub project: Project,
    pub latest: Option<Deploy>,
    /// The live deploy's direct port, if it is live.
    pub live_port: Option<u16>,
    pub domains: Vec<String>,
}

/// A project's CPU, memory and request series over the chart window.
pub struct ResourceView {
    pub cpu: Vec<(i64, f64)>,
    pub mem_mb: Vec<(i64, f64)>,
    pub rpm: Vec<(i64, f64)>,
    pub err_rpm: Vec<(i64, f64)>,
    pub limited_rpm: Vec<(i64, f64)>,
    pub p50_ms: Vec<(i64, f64)>,
    pub p95_ms: Vec<(i64, f64)>,
    pub kbps: Vec<(i64, f64)>,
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

pub struct ProjectPage<'a> {
    pub user: &'a str,
    pub project: &'a Project,
    pub deploys: &'a [Deploy],
    pub domains: &'a [String],
    /// Superseded deploys whose release files still exist.
    pub rollbackable: &'a HashSet<i64>,
    pub host: &'a str,
    /// Port the proxy listens on, if it is enabled.
    pub proxy_port: Option<PublicAddr>,
    pub error: Option<&'a str>,
    /// For a preview: the project it belongs to.
    pub parent: Option<&'a Project>,
    pub previews: &'a [PreviewRow],
    /// Where the Git host should send push events, e.g. `https://deploy.example.com/hooks/github/3`.
    pub hook_url: &'a str,
    /// The dashboard's own address, e.g. `https://deploy.example.com`.
    pub base_url: &'a str,
    /// Why the last look for new commits failed.
    pub source_problem: Option<String>,
    /// It only works on this machine.
    pub hook_is_local: bool,
    pub poll_secs: Option<u64>,
    pub uptime: &'a UptimeView,
    pub resources: &'a ResourceView,
    /// Requests over the last 24 hours.
    pub totals: Option<&'a RequestTotals>,
    pub rate_limit: Option<RateLimit>,
    /// Busiest routes over the last `route_hours` hours.
    pub routes: &'a [RouteTotals],
    pub route_hours: i64,
    /// A positive message to show above the page (for example after connecting Doppler).
    pub note: Option<&'a str>,
    pub public_port: crate::ports::PortStatus,
    /// The card about workers, jobs and kept folders.
    pub background: Markup,
    /// Whether the next deploy fits.
    pub room: Markup,
}

pub fn project(v: &ProjectPage) -> Markup {
    let p = v.project;
    let busy = v.deploys.iter().any(|d| status::is_active(&d.status));
    let current = v.deploys.iter().find(|d| Some(d.id) == p.current_deploy_id);
    let live = current.filter(|d| d.status == status::LIVE);
    let stopped = current.is_some_and(|d| d.status == status::STOPPED);
    let stopped_on_purpose = current.is_some_and(|d| d.stopped_on_purpose());
    let open_port = match &v.public_port {
        crate::ports::PortStatus::Listening(addr) => Some(addr.port()),
        _ => None,
    };
    let live_url = visitor_url(v.host, v.proxy_port, v.domains, open_port);
    let other_urls = (v.domains.iter().filter_map(|d| Some(public_url(d, v.proxy_port?))))
        .chain(open_port.map(|port| app_url(v.host, port)))
        .skip(usize::from(live.is_some()));
    page(&p.name, Some(v.user), Nav::Projects, busy, html! {
        @match v.parent {
            Some(parent) => { a.crumb href=(format!("/projects/{}", parent.id)) { (icon("back")) (parent.name) } }
            None => { a.crumb href="/" { (icon("back")) "Projects" } }
        }
        div.page-head {
            div.titles {
                div.row {
                    h1 { (p.name) }
                    @if let Some(d) = current { (status_badge(&d.status)) }
                    @if stopped {}
                    @else if v.uptime.down_alert { span.badge.destructive data-health="down" { span.dot.down {} "down" } }
                    @else if v.uptime.last.as_ref().is_some_and(|c| c.ok) { span.badge.success data-health="up" { span.dot.up {} "up" } }
                }
                @if p.has_repo() { p.muted { span.mono { (redact_url(&p.repo_url)) } " · branch " code { (p.branch) } } }
                @else { p.muted { "Takes uploads only" } }
            }
            div.actions {
                a.btn.outline href=(format!("/projects/{}/logs", p.id)) { (icon("terminal")) "Logs" }
                @if live.is_some() { (stop_project_form(p)) }
                @if p.has_repo() {
                    form method="post" action=(format!("/projects/{}/deploy", p.id)) {
                        button.btn type="submit" { (icon("play")) "Deploy " (p.branch) }
                    }
                } @else { a.btn href="#upload" { "Upload a build" } }
            }
        }
        @if let Some(parent) = v.parent {
            div style="margin-bottom:16px" { (alert("", &format!("Branch preview of {}. It follows {} and gets the parent's preview variables.", parent.name, p.branch))) }
        }
        @if stopped_on_purpose {
            div style="margin-bottom:16px" { (alert("", "Stopped. Nothing is served until you deploy again.")) }
        }
        @if let Some(e) = v.error { div style="margin-bottom:16px" { (alert("destructive", e)) } }
        @if let Some(n) = v.note { div style="margin-bottom:16px" { (alert("success", n)) } }
        div.stack {
            @if live.is_some() || (v.proxy_port.is_some() && !v.domains.is_empty()) {
                div.row.small {
                    @if let Some(d) = live {
                        @match &live_url {
                            Some(url) => { span { "Live at " (ext_link(url)) } }
                            None => { span {
                                "Live, but visitors cannot reach it yet: "
                                @if v.proxy_port.is_none() { "the proxy is off. Start Rhino Serve with " code { "--proxy-bind 0.0.0.0:80" } "." }
                                @else { "no domain is set and no public port is open. Add one below." }
                                @if let Some(port) = d.port { " On the server itself it answers at " code { "127.0.0.1:" (port) } "." }
                            } }
                        }
                    }
                    @for url in other_urls { span { "Also at " (ext_link(&url)) } }
                }
            }
            @if !busy { (v.room) }
            (stats_row(v))
            (traffic_card(v))
            (routes_card(v))
            (uptime_card(v))

            (card_flush("Deploys", html! {}, html! {
                @if v.deploys.is_empty() { (empty(if p.has_repo() { "No deploys yet. Press Deploy to build this branch." } else { "No deploys yet. Upload a build to start." })) }
                @else {
                    div.table-wrap { table {
                        thead { tr { th { "#" } th { "Status" } th { "Commit" } th { "Branch" } th { "Source" } th { "Started" } th {} } }
                        tbody {
                            @for d in v.deploys {
                                tr {
                                    td { a href=(format!("/projects/{}/deploys/{}", p.id, d.id)) { (d.id) } }
                                    td { (status_badge(&d.status)) }
                                    td { span.mono { (short(&d.commit_sha)) }
                                        @if let Some(message) = &d.commit_message { div.muted.small.nowrap style="max-width:280px;overflow:hidden;text-overflow:ellipsis" title=(message) { (message) } } }
                                    td.mono { (d.branch) }
                                    td.muted { (d.source) }
                                    td.muted.nowrap { (fmt_ts(d.created_at)) }
                                    td.num {
                                        @if status::is_active(&d.status) {
                                            form method="post" action=(format!("/projects/{}/deploys/{}/cancel", p.id, d.id))
                                                onsubmit="return confirm('Cancel this deploy? The build is stopped and the current release keeps running.')" {
                                                button.btn.outline.sm type="submit" { (icon("stop")) "Cancel" }
                                            }
                                        }
                                        @if v.rollbackable.contains(&d.id) {
                                            form method="post" action=(format!("/projects/{}/rollback/{}", p.id, d.id))
                                                data-confirm=(format!("Switch {} back to deploy #{}?", p.name, d.id)) onsubmit="return confirm(this.dataset.confirm)" {
                                                button.btn.outline.sm type="submit" { (icon("undo")) "Roll back" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } }
                }
            }))

            (card(Some("Domains"), Some("Hostnames the proxy serves for this project, one per line."), html! {
                form method="post" action=(format!("/projects/{}/domains", p.id)) {
                    textarea name="domains" aria-label="Domains, one per line" spellcheck="false" placeholder="api.example.com" { (v.domains.join("\n")) }
                    @if v.proxy_port.is_none() {
                        p.help { "The proxy is off, so these do not work yet. Start Rhino Serve with " code { "--proxy-bind 0.0.0.0:80" } "." }
                    }
                    @if !v.domains.is_empty() {
                        p.help { "Want HTTPS for these? " a href="/https" { "Set it up and check each domain" } "." }
                    }
                    div.field { button.btn type="submit" { "Save domains" } }
                }
            }))

            @if v.parent.is_none() {
                (crate::source_ui::source_card(v))
                (crate::source_ui::upload_card(v))
                @if p.has_repo() {
                    (auto_deploy_section(v))
                    (previews_section(v))
                }
                (card(Some("Settings"), Some("The branch to deploy and the environment your app runs with."), html! {
                    form method="post" action=(format!("/projects/{}/settings", p.id)) {
                        div.field { label for="b" { "Branch to deploy" } input.input #b type="text" name="branch" value=(p.branch) required; }
                        div.field { label for="e" { "Environment variables (KEY=VALUE per line)" } textarea #e name="env" spellcheck="false" { (p.env) }
                            p.help { "Stored encrypted. Applied on the next deploy." } }
                        div.field { label for="m" { "Memory limit (MB)" }
                            input.input #m type="number" min="32" step="1" name="memory" value=(p.memory_limit_mb.map(|mb| mb.to_string()).unwrap_or_default()) placeholder="No limit";
                            p.help { "For the app, its workers and its jobs together. What goes over it is stopped and started again, so it cannot take other projects down. Empty: what " code { "app.memory" } " in " code { "rhinoserve.toml" } " says, or no limit. Previews use the same limit. Applied the next time the app starts, so deploy again after changing it." } }
                        div.field { button.btn type="submit" { "Save" } }
                    }
                }))
                (public_port_card(v))
                (v.background)
                (commands_card(v))
                (doppler_card(v))
            }

            @if v.parent.is_some() { (v.background) }

            section.card style="border-color:color-mix(in oklab,var(--destructive) 40%,transparent)" {
                div.card-header { h2.card-title { "Danger zone" } p.card-description { "Stops the app and deletes its releases, logs, metrics, variables, previews and kept folders, with all files in them. The Git repository is not touched." } }
                div.card-content { (delete_project_form(p)) }
            }
        }
    })
}

/// A fixed port for this project, so a firewall or cloud security rule can name it. The app's own
/// port changes on every deploy; this one does not, and always forwards to the live release.
fn public_port_card(v: &ProjectPage) -> Markup {
    use crate::ports::PortStatus;
    let p = v.project;
    let value = p.public_port.map(|n| n.to_string()).unwrap_or_default();
    card(Some("Public port"), Some("Serve this project on a fixed port, whatever the hostname. Handy when you reach it by IP, or your cloud firewall only allows specific ports."), html! {
        div.row.small {
            @match &v.public_port {
                PortStatus::Off => { span.badge.outline { "off" } }
                PortStatus::Listening(addr) => { span.badge.success { "listening" } code { (addr.to_string()) } }
                PortStatus::Failed(why) => { span.badge.destructive { "not listening" } span { (why) } }
            }
        }
        form method="post" action=(format!("/projects/{}/public-port", p.id)) style="margin-top:12px" {
            div.field { label for="pp" { "Port" }
                input.input #pp type="number" name="port" min="1" max="65535" value=(value) placeholder="9090";
                p.help { "Leave empty to turn it off." } }
            div.field { button.btn type="submit" { "Save" } }
        }
        p.help {
            "Open this port in your firewall or cloud security group to reach the project directly at " code { "http://<this-server>:<port>" } ". "
            "Your app still gets its own internal port in " code { "$PORT" } "; this one forwards to whichever release is live, so redeploys do not change it. "
            "Rate limiting and metrics apply as usual. It listens on the same address as " code { "--proxy-bind" } ", and the proxy must be on."
        }
    })
}

/// Custom install/build/start commands, for stacks rhinoserve does not detect or detects wrongly, or
/// toolchains installed somewhere off the default PATH. Blank fields mean "detect it".
fn commands_card(v: &ProjectPage) -> Markup {
    let p = v.project;
    let val = |o: &Option<String>| o.clone().unwrap_or_default();
    card(Some("Build and start commands"), Some("Run your own commands instead of the ones Rhino Serve finds out by itself. Leave a field empty to keep the detected one."), html! {
        form method="post" action=(format!("/projects/{}/commands", p.id)) {
            div.field { label for="ci" { "Install command" }
                input.input #ci type="text" name="install" value=(val(&p.install_command)) placeholder="npm ci" spellcheck="false" autocomplete="off"; }
            div.field { label for="cb" { "Build commands (one per line)" }
                textarea #cb name="build" rows="3" spellcheck="false" placeholder="/usr/local/go/bin/go build -o app ." { (val(&p.build_commands)) } }
            div.field { label for="cs" { "Start command" }
                input.input #cs type="text" name="start" value=(val(&p.start_command)) placeholder="./app" spellcheck="false" autocomplete="off";
                p.help { "Must listen on the port in " code { "$PORT" } ", for example " code { "./app --port $PORT" } "." } }
            div.field { label for="ch" { "Health check path" }
                input.input #ch type="text" name="health" value=(val(&p.health_path)) placeholder="/healthz" spellcheck="false" autocomplete="off"; }
            div.field { button.btn type="submit" { "Save" } }
        }
        p.help {
            "Commands run in the checked-out release, as this project's own user, with your environment variables. "
            "They override " code { "rhinoserve.toml" } " in the repository. Use " code { "true" } " to skip a step. "
            "If a tool is not found (" code { "go: not found" } "), install it on the server, or give its full path here."
        }
    })
}

/// Where this project's variables can come from Doppler. Tokens are write-only: the page shows
/// only a masked form of a saved one.
fn doppler_card(v: &ProjectPage) -> Markup {
    let p = v.project;
    let status = |label: &str, token: &Option<String>| -> Markup {
        html! {
            div.row.small {
                strong { (label) }
                @match token {
                    Some(t) => { span.badge.success { "connected" } code { (crate::doppler::mask(t)) } }
                    None => { span.badge.outline { "not connected" } }
                }
            }
        }
    };
    card(Some("Doppler"), Some("Fetch this project's environment variables from Doppler at every deploy, instead of copying them here."), html! {
        (status("Production", &p.doppler_token))
        (status("Previews", &p.doppler_preview_token))
        form method="post" action=(format!("/projects/{}/doppler", p.id)) style="margin-top:12px" autocomplete="off" {
            input type="hidden" name="action" value="save";
            div.field { label for="dt" { "Service token for production" }
                input.input #dt type="password" name="token" placeholder="dp.st.prd.…" autocomplete="off" spellcheck="false"; }
            div.field { label for="dpt" { "Service token for branch previews (optional)" }
                input.input #dpt type="password" name="preview_token" placeholder="dp.st.dev.…" autocomplete="off" spellcheck="false";
                p.help { "Use a different Doppler config here. Previews run code from any branch, so they never get the production token unless you also enable \"previews inherit production variables\"." } }
            div.field { button.btn type="submit" { "Verify and save" } }
        }
        @if p.doppler_token.is_some() || p.doppler_preview_token.is_some() {
            div.row style="margin-top:4px" {
                form method="post" action=(format!("/projects/{}/doppler", p.id)) { input type="hidden" name="action" value="test"; button.btn.outline.sm type="submit" { "Test connection" } }
                @if p.doppler_token.is_some() {
                    form method="post" action=(format!("/projects/{}/doppler", p.id)) data-confirm=(format!("Remove the Doppler production token? From then on, the next deploy of {} runs without what Doppler gives it.", p.name)) onsubmit="return confirm(this.dataset.confirm)" { input type="hidden" name="action" value="remove"; input type="hidden" name="which" value="production"; button.btn.ghost.sm type="submit" { "Remove production token" } }
                }
                @if p.doppler_preview_token.is_some() {
                    form method="post" action=(format!("/projects/{}/doppler", p.id)) data-confirm=(format!("Remove the Doppler preview token? From then on, the next previews of {} run without what Doppler gives them.", p.name)) onsubmit="return confirm(this.dataset.confirm)" { input type="hidden" name="action" value="remove"; input type="hidden" name="which" value="preview"; button.btn.ghost.sm type="submit" { "Remove preview token" } }
                }
            }
        }
        p.help style="margin-top:8px" {
            "Create a " strong { "service token" } " on the Doppler config's Access tab (it starts with " code { "dp.st." } "). "
            "Doppler's values override same-named variables typed in Settings. They are fetched before each build, so builds see them too. "
            "If Doppler is unreachable a new deploy stops instead of shipping stale secrets; restarts and rollbacks use the last good copy. "
            "The token is stored like other secrets here (encrypted) and is never shown again."
        }
    })
}

fn stats_row(v: &ProjectPage) -> Markup {
    let u = v.uptime;
    let t = v.totals;
    let req = t.map_or(0, |t| t.req);
    let span = t.map_or(0.0, |t| t.span_s);
    let uptime_pct = (u.total > 0).then_some(100.0 * u.ok as f64 / u.total as f64);
    html! {
        div.stats {
            (stat("Uptime · 24h", &uptime_pct.map_or("—".into(), |p| format!("{p:.2}%")), Some(&format!("{} checks", fmt_count(u.total))),
                if u.down_alert { "bad" } else if uptime_pct.is_some_and(|p| p >= 99.9) { "good" } else { "" }))
            (stat("Requests · 24h", &fmt_count(req), Some(&format!("avg {}", fmt_rate(if span > 0.0 { req as f64 / span } else { 0.0 }))), ""))
            (stat("Server errors", &fmt_pct_of(t.map_or(0, |t| t.s5xx), req), Some(&format!("{} 5xx", fmt_count(t.map_or(0, |t| t.s5xx)))),
                if req > 0 && t.is_some_and(|t| t.s5xx * 100 > req) { "bad" } else { "" }))
            (stat("p95 latency", &t.and_then(|t| t.worst_p95_ms).map_or("—".into(), fmt_ms), Some("worst minute"), ""))
            (stat("Rate limited", &fmt_count(t.map_or(0, |t| t.limited)),
                Some(&match v.rate_limit {
                    Some(l) => format!("limit {}/s, burst {} per client", l.requests_per_second, l.burst),
                    None => "no limit set".to_string(),
                }), ""))
            (stat("Data served", &fmt_bytes(t.map_or(0, |t| t.bytes_out)), Some("response bodies"), ""))
        }
    }
}

fn traffic_card(v: &ProjectPage) -> Markup {
    let r = v.resources;
    let any = !(r.rpm.is_empty() && r.cpu.is_empty() && r.mem_mb.is_empty());
    html! {
        @if any {
            (card(Some("Resources"), Some("Last 24 hours. Requests are counted by the proxy. CPU is the app's own; memory is that of the app, its workers and its jobs."), html! {
                div.charts {
                    (charts::chart_multi("Requests", "/min", &[
                        Series { label: "requests", color: "var(--chart-1)", points: &r.rpm },
                        Series { label: "5xx", color: "var(--destructive)", points: &r.err_rpm },
                        Series { label: "rate limited", color: "var(--chart-3)", points: &r.limited_rpm },
                    ], r.window, r.gap_secs, 5.0, None))
                    (charts::chart_multi("Latency", " ms", &[
                        Series { label: "p95", color: "var(--chart-4)", points: &r.p95_ms },
                        Series { label: "p50", color: "var(--chart-2)", points: &r.p50_ms },
                    ], r.window, r.gap_secs, 5.0, None))
                    (charts::chart("CPU", "%", &r.cpu, r.window, r.gap_secs, 10.0, None))
                    (charts::chart_multi("Memory", " MB", &[Series { label: "memory", color: "var(--chart-2)", points: &r.mem_mb }], r.window, r.gap_secs, 50.0, None))
                    (charts::chart_multi("Bandwidth", " KB/s", &[Series { label: "out", color: "var(--chart-5)", points: &r.kbps }], r.window, r.gap_secs, 10.0, None))
                }
                p.help { "CPU is percent of one core between samples. Latency is time to the first byte; a minute's p95 is an upper bound within 25%." }
            }))
        }
    }
}

/// Requests per route: what each endpoint served and what it did not. Served is a 2xx/3xx; not
/// served is rate limited plus server errors; other 4xx (a 404, say) are the client's.
fn routes_card(v: &ProjectPage) -> Markup {
    let windows = [1, 6, 24];
    let actions = html! {
        @for h in windows {
            a.btn.sm.ghost href=(format!("/projects/{}?routes={h}", v.project.id)) aria-current=[(h == v.route_hours).then_some("true")] { (h) "h" }
        }
    };
    card_flush("Routes", actions, html! {
        @if v.routes.is_empty() {
            div.empty { "No requests in the last " @if v.route_hours == 1 { "hour" } @else { (v.route_hours) " hours" } ". Visits through the project's domain show here." }
        } @else {
            div.table-wrap {
                table {
                    thead { tr {
                        th { "Route" } th.num { "Requests" } th.num { "Served" } th.num { "Rate limited" }
                        th.num { "Server errors" } th.num { "Client errors" } th.num { "p50" } th.num { "p95" }
                    } }
                    tbody {
                        @for r in v.routes {
                            @let (method, path) = r.route.split_once(' ').unwrap_or(("", &r.route));
                            @let failing = r.req > 0 && r.s5xx * 20 > r.req; // over 5% server errors
                            tr {
                                td {
                                    @if !method.is_empty() { span.badge.outline { (method) } " " }
                                    code { (path) }
                                }
                                td.num { (fmt_count(r.req)) }
                                td.num { (fmt_count(r.served)) " " span.muted { "(" (fmt_pct_of(r.served, r.req)) ")" } }
                                td.num { (fmt_count(r.limited)) }
                                td.num style=(if failing { "color:var(--destructive);font-weight:600" } else { "" }) { (fmt_count(r.s5xx)) }
                                td.num { (fmt_count(r.client_errors)) }
                                td.num { (r.p50_ms.map_or("—".into(), fmt_ms)) }
                                td.num { (r.p95_ms.map_or("—".into(), fmt_ms)) }
                            }
                        }
                    }
                }
            }
            p.help style="padding:12px 16px" {
                "Ids in paths are grouped, so " code { "/orders/42" } " counts under " code { "/orders/:id" } ". "
                "Served is a 2xx or 3xx; not served is rate limited plus server errors; other 4xx (such as a 404) are client errors. "
                "A project tracks up to 64 routes; the rest are counted under " code { "(other)" } ". Kept for 24 hours."
            }
        }
    })
}

fn uptime_card(v: &ProjectPage) -> Markup {
    let u = v.uptime;
    html! {
        @if u.total > 0 || u.down_alert {
            (card(Some("Uptime"), Some("The most recent checks, oldest on the left."), html! {
                div.row style="margin-bottom:10px" {
                    @if u.down_alert { span.badge.destructive data-health="down" { span.dot.down {} "down" } }
                    @else if u.last.as_ref().is_some_and(|c| c.ok) { span.badge.success data-health="up" { span.dot.up {} "up" } }
                    @if let Some(c) = &u.last { span.muted.small { "last check " (fmt_ts(c.ts)) @if let Some(ms) = c.latency_ms { " · " (ms) " ms" } } }
                }
                div.strip { @for ok in &u.strip { i class=(if *ok { "" } else { "bad" }) {} } }
            }))
        }
    }
}

fn auto_deploy_section(v: &ProjectPage) -> Markup {
    let p = v.project;
    html! {
        (card(Some("Auto-deploy"), Some("Deploy automatically when the branch changes."), html! {
            form method="post" action=(format!("/projects/{}/auto-deploy", p.id)) {
                label.check { input type="checkbox" name="auto_deploy" checked[p.auto_deploy]; span { "Deploy automatically when " code { (p.branch) } " changes" } }
                p.help {
                    "Triggered by the webhook below"
                    @if let Some(secs) = v.poll_secs { ", and by checking the remote every " (secs) "s" }
                    @else { " (polling is off; start Rhino Serve with " code { "--poll-interval 60" } " to also poll)" }
                    ". A project must be deployed by hand once before polling will deploy it."
                }
                div.field { button.btn type="submit" { "Save" } }
            }
            @if let Some(secret) = &p.webhook_secret {
                div style="margin-top:20px;padding-top:20px;border-top:1px solid var(--border)" {
                    strong { "Webhook" }
                    p.help style="margin:2px 0 12px" { "In your repository: Settings → Webhooks → Add webhook." }
                    dl.kv {
                        dt { "Payload URL" } dd { code #webhook-url { (v.hook_url) }
                            @if v.hook_is_local { p.help { "Your Git host cannot reach this address. " a href="/https" { "Give this dashboard a domain" } " first, and the right address shows here." } } }
                        dt { "Content type" } dd { code { "application/json" } }
                        dt { "Secret" } dd { code #webhook-secret { (secret) } }
                        dt { "Events" } dd { "Just the push event" }
                    }
                    form method="post" action=(format!("/projects/{}/webhook/regenerate", p.id))
                        onsubmit="return confirm('Replace the webhook secret? Pushes stop deploying until you enter the new one at your Git host.')" {
                        div.field { button.btn.link type="submit" { "Regenerate secret" } }
                    }
                }
            } @else {
                p.help style="margin-top:12px" { "Turn on auto-deploy to create a webhook secret." }
            }
        }))
    }
}

fn previews_section(v: &ProjectPage) -> Markup {
    let p = v.project;
    html! {
        (card(Some("Branch previews"), Some("Build any branch on its own hostname, next to production."), html! {
            form method="post" action=(format!("/projects/{}/previews/settings", p.id)) {
                label.check { input type="checkbox" name="previews_enabled" checked[p.previews_enabled]; span { "Create a preview for every other branch that is pushed (needs the webhook)" } }
                div.field { label for="pd" { "Base domain" } input.input #pd type="text" name="preview_domain" value=(p.preview_domain.clone().unwrap_or_default()) placeholder="preview.example.com";
                    p.help { "A preview is served at " code { "<branch>-" (p.name) ".<base domain>" } ". Point a wildcard DNS record (" code { "*.preview.example.com" } ") at this server." } }
                div.field { label for="mp" { "Keep at most" } input.input #mp type="number" name="max_previews" value=(p.max_previews) min="1" max="20";
                    p.help { "When a new preview would exceed this, the least recently active one is removed." } }
                div.field { label for="pe" { "Preview variables (KEY=VALUE per line)" } textarea #pe name="preview_env" spellcheck="false" { (p.preview_env) } }
                div.field { label.check { input type="checkbox" name="preview_inherit_env" checked[p.preview_inherit_env];
                    span { "Also give previews this project's production variables (the preview values above win). " strong { "Off by default" } ": a preview runs whatever was pushed to a branch." } } }
                div.field { button.btn type="submit" { "Save preview settings" } }
            }
        }))
        @if !v.previews.is_empty() {
            (card_flush("Previews", html! {}, html! {
                div.table-wrap { table {
                    thead { tr { th { "Preview" } th { "Branch" } th { "Status" } th { "URL" } th {} } }
                    tbody {
                        @for r in v.previews {
                            tr {
                                td { a.name href=(format!("/projects/{}", r.project.id)) { (r.project.name) } }
                                td.mono { (r.project.branch) }
                                td { @if let Some(d) = &r.latest { (status_badge(&d.status)) } @else { span.muted { "—" } } }
                                td {
                                    @if r.live_port.is_some() {
                                        @match visitor_url(v.host, v.proxy_port, &r.domains, None) {
                                            Some(url) => { a href=(url) { (url) } }
                                            None => { span.muted { "no domain yet" } }
                                        }
                                    }
                                }
                                td.num {
                                    form method="post" action=(format!("/projects/{}/delete", r.project.id)) data-confirm=(format!("Stop the preview {} and delete it, with its releases, logs and metrics? This cannot be undone.", r.project.name)) onsubmit="return confirm(this.dataset.confirm)" {
                                        button.btn.ghost.sm type="submit" aria-label=(format!("Delete preview {}", r.project.name)) { (icon("trash")) "Delete preview" }
                                    }
                                }
                            }
                        }
                    }
                } }
            }))
        }
        (card(Some("Deploy any branch"), Some("Build a branch as a preview on demand, whether or not previews are switched on."), html! {
            form method="post" action=(format!("/projects/{}/previews", p.id)) {
                div.row { input.input #pb type="text" name="branch" aria-label="Branch to preview" placeholder="feature/login" style="flex:1;min-width:200px" required; button.btn type="submit" { "Deploy preview" } }
            }
        }))
    }
}

// ---------- deploy and logs ----------

pub(crate) const LOG_JS: &str = r#"
(function(){
  var pre=document.getElementById('log'), st=document.getElementById('status');
  var es=new EventSource(pre.dataset.src);
  es.onmessage=function(e){
    var stick=pre.scrollTop+pre.clientHeight>=pre.scrollHeight-24;
    pre.textContent+=JSON.parse(e.data);
    if(pre.textContent.length>400000) pre.textContent=pre.textContent.slice(-300000);
    if(stick) pre.scrollTop=pre.scrollHeight;
  };
  if(st) es.addEventListener('status',function(e){
    var s=JSON.parse(e.data), c='badge secondary';
    if(s==='live')c='badge success'; else if(s==='failed')c='badge destructive';
    else if(['queued','cloning','building','starting'].indexOf(s)>=0)c='badge warning';
    st.innerHTML='<span class="'+c+'"></span>'; st.firstChild.textContent=s;
  });
  es.addEventListener('done',function(){ es.close(); var c=document.getElementById('cancel'); if(c) c.remove(); if(pre.dataset.reload) location.reload(); });
})();
"#;

/// Why a deploy is not running, and for one that failed, where to look next.
pub(crate) fn not_running(d: &Deploy) -> Markup {
    let why = ui::sentence(d.error.as_deref().unwrap_or(if d.status == status::CANCELLED { "The deploy was cancelled" } else { "The deploy was stopped" }));
    match d.status.as_str() {
        status::FAILED => alert("destructive", &format!("{why} The log below shows what happened. Fix the cause, then deploy again.")),
        _ => alert(if d.error.is_some() { "destructive" } else { "" }, &why),
    }
}

pub fn deploy_page(user: &str, p: &Project, d: &Deploy) -> Markup {
    let src = format!("/projects/{}/deploys/{}/stream", p.id, d.id);
    page(&format!("Deploy #{}", d.id), Some(user), Nav::Projects, false, html! {
        a.crumb href=(format!("/projects/{}", p.id)) { (icon("back")) (p.name) }
        div.page-head {
            div.titles {
                div.row { h1 { "Deploy #" (d.id) } span #status { (status_badge(&d.status)) } }
                p.muted { code { (short(&d.commit_sha)) } " · " span.mono { (d.branch) } " · " (d.source) }
                @if let Some(message) = &d.commit_message { p.muted { (message) } }
            }
            div.actions {
                @if status::is_active(&d.status) {
                    form #cancel method="post" action=(format!("/projects/{}/deploys/{}/cancel", p.id, d.id))
                        onsubmit="return confirm('Cancel this deploy? The build is stopped and the current release keeps running.')" {
                        button.btn.outline.sm type="submit" { (icon("stop")) "Cancel deploy" }
                    }
                }
                a.btn.outline.sm href=(format!("/projects/{}/deploys/{}/log", p.id, d.id)) { "Raw build log" }
                a.btn.outline.sm href=(format!("/projects/{}/deploys/{}/app-log", p.id, d.id)) { "App output" }
            }
        }
        @if d.error.is_some() { div style="margin-bottom:16px" { (not_running(d)) } }
        pre.log #log tabindex="0" aria-label="Build log" data-src=(src) {}
        script { (PreEscaped(LOG_JS)) }
    })
}

pub fn app_logs(user: &str, p: &Project, log: &crate::routes::LogOf, stream: &str, choices: &[Deploy]) -> Markup {
    let d = &log.deploy;
    let src = format!("/projects/{}/logs/stream?{stream}", p.id);
    page(&format!("{} logs", p.name), Some(user), Nav::Projects, false, html! {
        @match &log.title {
            None => { a.crumb href=(format!("/projects/{}", p.id)) { (icon("back")) (p.name) } }
            Some(_) => { a.crumb href=(format!("/projects/{}/background", p.id)) { (icon("back")) (p.name) ": workers, jobs and files" } }
        }
        div.page-head {
            div.titles {
                div.row { h1 { (log.title.as_deref().unwrap_or("Logs")) } (status_badge(&d.status)) }
                p.muted { "deploy #" (d.id) " · " (short(&d.commit_sha)) " · following live" }
            }
            @if log.title.is_none() {
                div.actions { a.btn.outline.sm href=(format!("/projects/{}/deploys/{}/app-log", p.id, d.id)) { "Raw" } }
            }
        }
        @if let Some(query) = &log.query {
            div.chips style="margin-bottom:12px" {
                span.muted.small { "Releases:" }
                @for c in choices.iter().take(8) {
                    a.chip href=(format!("/projects/{}/logs?deploy={}{query}", p.id, c.id)) aria-current=[(c.id == d.id).then_some("true")] { "#" (c.id) }
                }
            }
        }
        pre.log #log tabindex="0" aria-label="App output" data-src=(src) {}
        script { (PreEscaped(LOG_JS)) }
    })
}

// ---------- alerts ----------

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
    page("Alerts", Some(v.user), Nav::Alerts, false, html! {
        (page_head("Alerts", Some("Get told when something breaks, and when it recovers."), html! {}))
        div.stack {
            @if let Some((ok, msg)) = &v.notice { (alert(if *ok { "success" } else { "destructive" }, msg)) }
            @if let Some(why) = &s.unreadable { (alert("destructive", &format!("Alerts are shown here, but not sent: {why}."))) }
            (card_flush("Firing now", html! {}, html! {
                @if v.firing.is_empty() { (empty("Nothing is wrong right now. Alerts show here when an app is down, or the server runs short of memory or disk.")) } @else { (alert_table(v.firing)) }
            }))
            (card(Some("Notifications"), Some("One signed JSON POST per event, to a webhook. Slack, Discord and any receiver that accepts JSON work. Email is not supported yet."), html! {
                form method="post" action="/alerts/settings" {
                    div.field { label for="wu" { "Webhook URL" }
                        input.input #wu type="text" name="webhook_url" autocomplete="off" spellcheck="false"
                            placeholder=(match &s.url { Some(u) => format!("Current: {} (leave blank to keep it)", mask_url(u)), None => "https://hooks.slack.com/services/…".into() });
                        p.help { "Stored encrypted, and never shown again in full." } }
                    div.grid-form style="margin-top:16px" {
                        div { label for="cp" { "CPU above (%)" } input.input #cp type="number" name="cpu_pct" value=(s.cpu_pct) min="1" max="100" step="any"; }
                        div { label for="mp" { "Memory above (%)" } input.input #mp type="number" name="mem_pct" value=(s.mem_pct) min="1" max="100" step="any"; }
                        div { label for="dp" { "Disk above (%)" } input.input #dp type="number" name="disk_pct" value=(s.disk_pct) min="1" max="100" step="any"; }
                        div { label for="dc" { "Down after (checks)" } input.input #dc type="number" name="down_checks" value=(s.down_checks) min="1" max="20"; }
                    }
                    div.field { label.check { input type="checkbox" name="notify_live" checked[s.notify_live]; span { "Also notify when a deploy goes live (failures are always sent)" } } }
                    div.field { button.btn type="submit" { "Save" } }
                }
            }))
            @if s.url.is_some() {
                (card(Some("Verifying deliveries"), None, html! {
                    p.muted { "Each POST carries " code { "X-Rhinoserve-Signature-256: sha256=<hmac>" } ", the HMAC-SHA256 of the raw body with this secret, and " code { "X-Rhinoserve-Event" } "." }
                    p style="margin:12px 0" { "Secret " code #alert-secret { (s.secret) } }
                    div.row {
                        form method="post" action="/alerts/test" { button.btn type="submit" { "Send a test notification" } }
                        form method="post" action="/alerts/secret" onsubmit="return confirm('Replace the signing secret? Enter the new one at your receiver afterwards.')" { button.btn.outline type="submit" { "Regenerate secret" } }
                        form method="post" action="/alerts/webhook/remove" onsubmit="return confirm('Remove the webhook? Alerts are then only shown on this page.')" { button.btn.ghost type="submit" { "Remove webhook" } }
                    }
                }))
            }
            (card_flush("History", html! {}, html! {
                @if v.recent.is_empty() { (empty("No alerts yet. Past ones are kept here.")) } @else { (alert_table(v.recent)) }
            }))
        }
    })
}

fn alert_table(rows: &[(Alert, String)]) -> Markup {
    html! {
        div.table-wrap { table {
            thead { tr { th { "Alert" } th { "Where" } th { "Message" } th { "State" } th { "Started" } th { "Resolved" } } }
            tbody {
                @for (a, who) in rows {
                    tr {
                        td.mono { (a.kind) }
                        td { (who) }
                        td { (a.message) @if let Some(e) = &a.last_delivery_error { br; span.muted.small { "delivery failed: " (e) } } }
                        td { @if a.state == "firing" { (badge("destructive", "firing")) } @else { (badge("success", "resolved")) } }
                        td.muted.nowrap { (fmt_ts(a.started_at)) }
                        td.muted.nowrap { @if let Some(t) = a.resolved_at { (fmt_ts(t)) } }
                    }
                }
            }
        } }
    }
}

// ---------- system ----------

pub struct SystemPage<'a> {
    pub user: &'a str,
    pub load: Vec<(i64, f64)>,
    pub mem: Vec<(i64, f64)>,
    pub disk: Vec<(i64, f64)>,
    /// rhinoserve's own memory (MB) and CPU (%), so its footprint is visible.
    pub own_mem_mb: Vec<(i64, f64)>,
    pub own_cpu: Vec<(i64, f64)>,
    pub window: (i64, i64),
    pub gap_secs: i64,
    pub firing: &'a [(Alert, String)],
    /// Requests that matched no project since rhinoserve started.
    pub unrouted: u64,
    /// Where rhinoserve's own data lives, e.g. `SQLite /srv/rhinoserve/rhinoserve.db` or
    /// `PostgreSQL db.xyz.supabase.co:5432/postgres` (never a password).
    pub database: &'a str,
    /// What needs how much of it, and what is left.
    pub room: Markup,
}

pub fn system(v: &SystemPage) -> Markup {
    let last = |s: &[(i64, f64)]| s.last().map(|p| p.1);
    page("System", Some(v.user), Nav::System, false, html! {
        (page_head("System", Some("This server over the last 24 hours."), html! { a.btn.outline href="/alerts" { (icon("bell")) "Alert settings" } }))
        div.stack {
            @if !v.firing.is_empty() { (card_flush("Firing now", html! {}, alert_table(v.firing))) }
            div.stats {
                (stat("CPU load", &last(&v.load).map_or("—".into(), |x| format!("{x:.0}%")), Some("1-minute load ÷ cores"), ""))
                (stat("Memory used", &last(&v.mem).map_or("n/a".into(), |x| format!("{x:.0}%")), Some(if v.mem.is_empty() { "not measured on this platform" } else { "of physical memory" }), ""))
                (stat("Disk used", &last(&v.disk).map_or("—".into(), |x| format!("{x:.0}%")), Some("data directory's filesystem"), ""))
                (stat("Rhino Serve's memory", &last(&v.own_mem_mb).map_or("—".into(), |x| format!("{x:.0} MB")), Some("this process"), ""))
                (stat("Unrouted requests", &fmt_count(v.unrouted as i64), Some("unknown host, since start"), ""))
                (stat("Database", v.database.split_once(' ').map_or(v.database, |(kind, _)| kind), Some(v.database.split_once(' ').map_or("", |(_, rest)| rest)), ""))
            }
            (v.room)
            (card(Some("Machine"), Some("Disk and memory are percent used; CPU load is the one-minute load average as a percent of the CPU count."), html! {
                div.charts {
                    (charts::chart("CPU load", "%", &v.load, v.window, v.gap_secs, 100.0, None))
                    (charts::chart("Disk used", "%", &v.disk, v.window, v.gap_secs, 100.0, Some(100.0)))
                    @if v.mem.is_empty() {
                        div.chartbox { strong { "Memory used" } br; span.muted { "not measured on this platform" } }
                    } @else {
                        (charts::chart("Memory used", "%", &v.mem, v.window, v.gap_secs, 100.0, Some(100.0)))
                    }
                }
            }))
            (card(Some("Rhino Serve itself"), Some("What the dashboard, proxy and monitor cost to run."), html! {
                div.charts {
                    (charts::chart("Rhino Serve's memory", " MB", &v.own_mem_mb, v.window, v.gap_secs, 20.0, None))
                    (charts::chart("Rhino Serve's CPU", "%", &v.own_cpu, v.window, v.gap_secs, 5.0, None))
                }
            }))
        }
    })
}

// ---------- audit and errors ----------

pub fn audit(user: &str, entries: &[AuditEntry], next: Option<i64>) -> Markup {
    page("Audit log", Some(user), Nav::Audit, false, html! {
        (page_head("Audit log", Some("Who did what. Variable values, secrets and webhook URLs are never recorded; entries are kept for a year."), html! {}))
        (card_flush("Activity", html! {}, html! {
            @if entries.is_empty() { (empty("Nothing recorded yet. Sign-ins and changes show here.")) } @else {
                div.table-wrap { table {
                    thead { tr { th { "Time" } th { "Who" } th { "Action" } th { "Target" } th { "Detail" } } }
                    tbody {
                        @for e in entries {
                            tr {
                                td.muted.nowrap { (fmt_ts(e.ts)) }
                                td { (e.actor) @if !e.ip.is_empty() { br; span.muted.small.mono { (e.ip) } } }
                                td { code { (e.action) } }
                                td { (e.target) }
                                td.muted { (e.detail) }
                            }
                        }
                    }
                } }
            }
        }))
        @if let Some(before) = next { p style="margin-top:16px" { a.btn.outline href=(format!("/audit?before={before}")) { "Older entries" } } }
    })
}

pub fn error_page(user: Option<&str>, code: u16, message: &str) -> Markup {
    page(&format!("Error {code}"), user, Nav::None, false, html! {
        div.auth { div.card {
            div.card-header { h1.card-title style="font-size:20px" { "Error " (code) } p.card-description { (message) } }
            div.card-content { a.btn.outline href="/" { (icon("back")) "Back to the dashboard" } }
        } }
    })
}

fn delete_project_form(p: &Project) -> Markup {
    html! {
        form method="post" action=(format!("/projects/{}/delete", p.id))
            data-confirm=(format!("Stop {} and delete it, with its releases, logs, metrics, variables, previews and kept folders? Files that the app stored are gone for good.", p.name)) onsubmit="return confirm(this.dataset.confirm)" {
            button.btn.destructive type="submit" { (icon("trash")) "Delete " (p.name) }
        }
    }
}

fn stop_project_form(p: &Project) -> Markup {
    html! {
        form method="post" action=(format!("/projects/{}/stop", p.id))
            data-confirm=(format!("Stop {}? The app goes offline until you deploy again.", p.name)) onsubmit="return confirm(this.dataset.confirm)" {
            button.btn.outline type="submit" { (icon("stop")) "Stop" }
        }
    }
}

/// In place of the page of a project that has a secret which cannot be read. Stopping and deleting it
/// still work.
pub fn damaged_project(user: &str, p: &Project, running: bool, why: &str) -> Markup {
    page(&p.name, Some(user), Nav::None, false, html! {
        div.auth { div.card {
            div.card-header { h1.card-title style="font-size:20px" { (p.name) } p.card-description { "Something stored here is damaged: " (why) "." } }
            div.card-content {
                div.row {
                    a.btn.outline href="/" { (icon("back")) "Back to the dashboard" }
                    @if running { (stop_project_form(p)) }
                    (delete_project_form(p))
                }
                @if p.parent_id.is_none() { p.help { "Deleting this project also deletes its branch previews." } }
            }
        } }
    })
}

/// The stylesheet's URL, including its content hash.
pub fn stylesheet_url() -> String {
    format!("/static/app.css?v={}", ui::css_version())
}
