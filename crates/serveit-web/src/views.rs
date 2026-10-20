//! Server-rendered pages. Plain forms, no JS framework; the deploy log page has one small
//! inline script that tails a Server-Sent Events stream.

use maud::{DOCTYPE, Markup, PreEscaped, html};
use std::collections::HashSet;
use serveit_core::models::{Deploy, Project, status};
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
                title { (title) " · serveit" }
                style { (PreEscaped(CSS)) }
            }
            body {
                header {
                    a.brand href="/" { "serveit" }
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
}

pub fn app_url(host: &str, port: u16) -> String {
    format!("http://{host}:{port}")
}

pub fn dashboard(user: &str, rows: &[ProjectRow], host: &str) -> Markup {
    let busy = rows
        .iter()
        .any(|r| r.latest.as_ref().is_some_and(|d| status::is_active(&d.status)));
    page("Dashboard", Some(user), busy, html! {
        div.row { h1 style="margin:0;flex:1" { "Projects" } a href="/projects/new" { "New project" } }
        @if rows.is_empty() {
            p.muted { "No projects yet. Create one to deploy a branch." }
        } @else {
            table {
                thead { tr { th { "Name" } th { "Branch" } th { "Status" } th { "Live URL" } th { "Last deploy" } } }
                tbody {
                    @for r in rows {
                        tr {
                            td { a href=(format!("/projects/{}", r.project.id)) { (r.project.name) } }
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
                                @if let Some(Deploy { port: Some(port), status: s, .. }) = &r.current {
                                    @if s == status::LIVE {
                                        a href=(app_url(host, *port)) { (app_url(host, *port)) }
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
            form method="post" action=(format!("/projects/{}/deploy", p.id)) {
                button type="submit" { "Deploy " (p.branch) }
            }
        }
        p.muted { span.mono { (p.repo_url) } " · branch " span.mono { (p.branch) } }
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

        h2 { "Settings" }
        form.card method="post" action=(format!("/projects/{}/settings", p.id)) {
            label for="b" { "Branch to deploy" }
            input #b type="text" name="branch" value=(p.branch) required;
            label for="e" { "Environment variables (KEY=VALUE per line)" }
            textarea #e name="env" spellcheck="false" { (p.env) }
            p.muted { "Stored in plaintext for now; encryption lands in milestone 6. Applied on the next deploy." }
            p { button type="submit" { "Save" } }
        }

        h2 { "Danger zone" }
        form method="post" action=(format!("/projects/{}/delete", p.id))
            onsubmit="return confirm('Stop and delete this project, its releases and logs?')" {
            button.danger type="submit" { "Delete project" }
        }
    })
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

pub fn error_page(user: Option<&str>, code: u16, message: &str) -> Markup {
    page(&format!("Error {code}"), user, false, html! {
        h1 { "Error " (code) }
        p { (message) }
        p { a href="/" { "Back to the dashboard" } }
    })
}
