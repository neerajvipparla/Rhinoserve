//! The page about what a project has besides its app: workers, scheduled jobs, kept folders and the
//! command before a deploy. What runs is at the top, the settings are below it.
//! The work itself is in [`crate::background`], [`crate::jobs`] and [`crate::kept`].

use crate::background::{self, stored, worker_name, worker_prefix};
use crate::deploy::KEEP_RELEASES;
use crate::kept::{self, KeptFolder};
use crate::routes::{AppError, AuthUser, ClientIp, Res, html, html_status};
use crate::state::AppState;
use crate::ui::{Nav, alert, badge, card, card_flush, empty, fmt_bytes, icon, page, page_head};
use crate::jobs;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use maud::{Markup, html};
use rhinoserve_core::background::{Background, BackgroundSettings, Job};
use rhinoserve_core::models::{JobRun, Project, User, status};
use rhinoserve_core::util::{fmt_ts, now};
use rhinoserve_run::{ProcessState, ProcessStatus};
use std::collections::BTreeMap;

struct View<'a> {
    user: &'a str,
    project: &'a Project,
    /// The release that is live, and what it runs.
    live: Option<(i64, Background)>,
    /// Where the current version is, running or not.
    release: Option<String>,
    /// Files that will not be taken along when a folder is kept.
    left_behind: Vec<String>,
    /// What `rhinoserve.toml` said the last time it was read.
    file: Background,
    /// `None` if they could not be asked for.
    workers: Option<Vec<ProcessStatus>>,
    runs: Vec<JobRun>,
    /// With their sizes, where those are known.
    folders: Vec<(KeptFolder, Option<u64>)>,
    settings: &'a BackgroundSettings,
    error: Option<&'a str>,
    note: Option<&'a str>,
}

// ---- handlers ----

pub async fn page_get(State(state): State<AppState>, AuthUser(user): AuthUser, Path(id): Path<i64>) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    Ok(html(render(&state, &user, &p, &p.background, None, None).await?))
}

async fn render(state: &AppState, user: &User, p: &Project, settings: &BackgroundSettings, error: Option<&str>, note: Option<&str>) -> Result<Markup, AppError> {
    let live = match p.current_deploy_id.map(|d| state.db.get_deploy(d)).transpose()?.flatten() {
        Some(d) if d.status == status::LIVE => Some((d.id, background::of_release(&d)?)),
        _ => None,
    };
    let newest = state.db.list_deploys(p.id, 30)?.into_iter().find(|d| d.plan.is_some());
    let file = newest.map(|d| stored(&d)).transpose()?.flatten().map(|s| s.background_file).unwrap_or_default();
    let listed = if settings.set.keep.is_empty() { &file.keep } else { &settings.set.keep };
    let left_behind = listed.iter().filter_map(|folder| kept::left_behind(state, p, folder)).collect();
    let folders = kept::folders(state, p)?;
    let sizes = futures_util::future::join_all(folders.iter().map(|f| kept::size(&f.dir))).await;
    Ok(view(&View {
        user: &user.username,
        project: p,
        live,
        release: p.current_deploy_id.map(|d| state.paths.release_dir(p.id, d).display().to_string()),
        left_behind,
        file,
        workers: state.runner.processes(&worker_prefix(p.id)).await.ok(),
        runs: state.db.job_runs(p.id, 50)?,
        folders: folders.into_iter().zip(sizes).collect(),
        settings,
        error,
        note,
    }))
}

/// Change one of the lists. `what` says which, and the other fields are its rows: every `name` begins
/// a new one. A row that was emptied is removed.
pub async fn save(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Res {
    let p = state.db.get_project(id)?.filter(|p| p.parent_id.is_none()).ok_or(AppError::NotFound)?; // a preview uses its parent's
    let mut settings = p.background.clone();
    let checked = read_form(&mut settings, &fields).and_then(|()| settings.set.clone().checked().map_err(|p| p.on_page()));
    match checked {
        Ok(set) => settings.set = set,
        // With what was typed, so that it can be corrected.
        Err(why) => return Ok(html_status(StatusCode::BAD_REQUEST, render(&state, &user, &p, &settings, Some(&format!("Not saved. {why}")), None).await?)),
    }
    state.db.set_background(id, &settings)?;
    // Names, never commands: those can hold a token.
    let detail = format!("{}{}", settings.set.summary(), if settings.previews { "; previews run workers and jobs" } else { "" });
    state.audit(&user.username, &ip, "project.background", &p.name, &detail);
    Ok(html(render(&state, &user, &p, &settings, None, Some("Saved. This applies from the next deploy.")).await?))
}

/// Put the fields into `settings` as they are. Checking them comes later, but for what would be lost
/// in the process.
fn read_form(settings: &mut BackgroundSettings, fields: &[(String, String)]) -> Result<(), String> {
    let all = |key: &'static str| fields.iter().filter(move |(k, _)| k == key).map(|(_, v)| v.trim().to_string());
    let one = |key: &'static str| all(key).next().unwrap_or_default();
    // Columns of the same length, as the form has them.
    let rows = |keys: &[&'static str]| -> Result<Vec<Vec<String>>, String> {
        let columns: Vec<Vec<String>> = keys.iter().map(|k| all(k).collect()).collect();
        if columns.iter().any(|c| c.len() != columns[0].len()) {
            return Err("The form is not complete".into());
        }
        let filled = |row: &Vec<String>| !(row[0].is_empty() && row[1].is_empty());
        Ok((0..columns[0].len()).map(|i| columns.iter().map(|c| c[i].clone()).collect()).filter(filled).collect())
    };
    fn add<T>(list: &mut BTreeMap<String, T>, name: &str, value: T) -> Result<(), String> {
        match list.insert(name.to_string(), value) {
            Some(_) => Err(format!("There are two with the name `{name}`")),
            None => Ok(()),
        }
    }
    match one("what").as_str() {
        "keep" => settings.set.keep = one("keep").lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect(),
        "before" => settings.set.before = Some(one("before")).filter(|c| !c.is_empty()),
        "workers" => {
            settings.set.workers.clear();
            for row in rows(&["name", "run"])? {
                add(&mut settings.set.workers, &row[0], row[1].clone())?;
            }
        }
        "jobs" => {
            settings.set.jobs.clear();
            for row in rows(&["name", "run", "schedule", "timezone", "minutes"])? {
                let timeout_minutes = row[4].parse().map_err(|_| format!("The time limit of the job `{}` is not a number of minutes", row[0]))?;
                let job = Job { schedule: row[2].clone(), timezone: row[3].clone(), run: row[1].clone(), timeout_minutes };
                add(&mut settings.set.jobs, &row[0], job)?;
            }
        }
        "previews" => settings.previews = one("previews") == "1",
        _ => return Err("The form is not complete".into()),
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub struct Named {
    name: String,
}

pub async fn delete_folder(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>, Form(f): Form<Named>) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let result = kept::delete(&state, id, &f.name).await;
    if result.is_ok() {
        state.audit(&user.username, &ip, "project.folder_delete", &p.name, &f.name);
    }
    done(&state, &user, &p, result).await
}

pub async fn run_job(State(state): State<AppState>, AuthUser(user): AuthUser, ClientIp(ip): ClientIp, Path(id): Path<i64>, Form(f): Form<Named>) -> Res {
    let p = state.db.get_project(id)?.ok_or(AppError::NotFound)?;
    let result = jobs::run_now(&state, id, &f.name).await;
    if result.is_ok() {
        state.audit(&user.username, &ip, "project.job_run", &p.name, &f.name);
    }
    done(&state, &user, &p, result).await
}

/// Back to the page, or the page with what went wrong.
async fn done(state: &AppState, user: &User, p: &Project, result: anyhow::Result<()>) -> Res {
    match result {
        Ok(()) => Ok(Redirect::to(&format!("/projects/{}/background", p.id)).into_response()),
        Err(e) => Ok(html_status(StatusCode::BAD_REQUEST, render(state, user, p, &p.background, Some(&format!("{e:#}")), None).await?)),
    }
}

// ---- pages ----

/// For the project page.
pub fn summary_card(state: &AppState, p: &Project) -> Markup {
    let live = p.current_deploy_id.and_then(|id| state.db.get_deploy(id).ok().flatten()).and_then(|d| background::of_release(&d).ok());
    let summary = live.map(|b| b.summary()).filter(|s| s != "nothing");
    card(Some("Workers, jobs and files"), Some("Processes that run next to the app, commands on a schedule or before each deploy, and folders that survive deploys."), html! {
        @if let Some(summary) = summary { p { "The live release has " (summary) "." } }
        div.field { a.btn.outline href=(format!("/projects/{}/background", p.id)) { "Open" } }
    })
}

fn view(v: &View) -> Markup {
    let p = v.project;
    let busy = v.runs.iter().any(|r| r.ok.is_none());
    // Reloading would throw away what someone is typing, so only when there is nothing else to look at.
    page(&format!("{}: workers, jobs and files", p.name), Some(v.user), Nav::Projects, busy && v.error.is_none() && p.parent_id.is_some(), html! {
        a.crumb href=(format!("/projects/{}", p.id)) { (icon("back")) (p.name) }
        (page_head("Workers, jobs and files", Some("What this project has besides its app. All of it runs as the project's own user, with its variables."), html! {}))
        div.stack {
            @if let Some(e) = v.error { (alert("destructive", e)) }
            @if let Some(n) = v.note { (alert("success", n)) }
            (workers(v))
            (jobs_card(v))
            (runs(v))
            (folders(v))
            @match p.parent_id {
                Some(parent) => { (alert("", "This is a branch preview. It has folders of its own, and its workers and jobs are off unless the project says otherwise.")) a href=(format!("/projects/{parent}/background")) { "Open the project's settings" } }
                None => { (settings(v)) }
            }
        }
    })
}

fn workers(v: &View) -> Markup {
    card_flush("Workers", html! {}, html! {
        @match &v.live {
            Some((deploy, b)) if !b.workers.is_empty() => { div.table-wrap { table {
                thead { tr { th { "Name" } th { "State" } th { "Command" } th {} } }
                tbody { @for (name, command) in &b.workers {
                    @let found = v.workers.as_ref().map(|all| all.iter().find(|w| w.name == worker_name(v.project.id, *deploy, name)));
                    tr {
                        td { (name) }
                        td { (worker_state(found)) }
                        td.mono { (command) }
                        td.num { a.btn.outline.sm href=(format!("/projects/{}/logs?deploy={deploy}&worker={name}", v.project.id)) { "Logs" } }
                    }
                } }
            } } }
            Some(_) => { (empty("The live release has no workers.")) }
            None if v.workers.is_none() => { (empty("Nothing is live. Rhino Serve could not find out whether a worker still runs: systemd did not answer.")) }
            None if strays(v).is_empty() => { (empty("Nothing is live, so no worker runs.")) }
            None => {}
        }
        @if !strays(v).is_empty() {
            div.card-content { (alert("destructive", &format!(
                "These workers of an earlier release still run: {}. After a deploy or a stop they get some time to end. If they are here for longer than a minute, the next deploy tries again, and so does a restart of Rhino Serve",
                strays(v).join(", ")
            ))) }
        }
    })
}

/// Workers that run although the live version, if there is one, does not have them.
fn strays(v: &View) -> Vec<String> {
    let wanted = |name: &str| v.live.as_ref().is_some_and(|(deploy, b)| b.workers.keys().any(|w| worker_name(v.project.id, *deploy, w) == name));
    let prefix = worker_prefix(v.project.id);
    let of = |name: &str| name.strip_prefix(&prefix)?.split_once('-').map(|(deploy, worker)| format!("`{worker}` of release {deploy}"));
    v.workers.iter().flatten().filter(|w| !wanted(&w.name)).map(|w| of(&w.name).unwrap_or_else(|| w.name.clone())).collect()
}

/// `None`: systemd did not say. `Some(None)`: it does not know the worker.
fn worker_state(found: Option<Option<&ProcessStatus>>) -> Markup {
    let Some(found) = found else { return badge("outline", "unknown") };
    html! {
        @match found.map(|w| w.state) {
            Some(ProcessState::Running) => { (badge("success", "running")) }
            Some(_) => { (badge("destructive", "crashed, starts again")) }
            None => { (badge("destructive", "not running")) " " span.muted.small { "Deploy again to start it. The deploy's log says what went wrong." } }
        }
        @if let Some(n) = found.map(|w| w.restarts).filter(|n| *n > 0) { " " span.muted.small { "started again " (n) " time(s)" } }
    }
}

fn jobs_card(v: &View) -> Markup {
    let last = |job: &str| v.runs.iter().find(|r| r.job == job);
    card_flush("Scheduled jobs", html! {}, html! {
        @match &v.live {
            Some((_, b)) if !b.jobs.is_empty() => { div.table-wrap { table {
                thead { tr { th { "Name" } th { "Schedule" } th { "Next" } th { "Last result" } th {} } }
                tbody { @for (name, job) in &b.jobs { tr {
                    td { (name) }
                    td { span.mono { (job.schedule) } " " span.muted.small { (job.timezone) } }
                    td.muted.nowrap { @if let Some(next) = job.schedule().ok().and_then(|s| s.next_after(now())) { (fmt_ts(next)) } }
                    td { @match last(name) { Some(run) => { (result(run)) } None => { span.muted { "has not run yet" } } } }
                    td.num {
                        form method="post" action=(format!("/projects/{}/jobs/run", v.project.id)) {
                            input type="hidden" name="name" value=(name);
                            button.btn.outline.sm type="submit" disabled[last(name).is_some_and(|r| r.ok.is_none())] { (icon("play")) "Run now" }
                        }
                    }
                } } }
            } } }
            Some(_) => { (empty("The live release has no scheduled jobs.")) }
            None => { (empty("Nothing is live. Jobs only run while the project does.")) }
        }
    })
}

fn result(run: &JobRun) -> Markup {
    html! {
        @match run.ok {
            None => { (badge("warning", "running")) }
            Some(true) => { (badge("success", "succeeded")) }
            Some(false) => { (badge("destructive", "failed")) @if let Some(why) = &run.detail { " " span.small { (why) } } }
        }
    }
}

fn runs(v: &View) -> Markup {
    if v.runs.is_empty() {
        return html! {};
    }
    card_flush("Last runs", html! {}, html! { div.table-wrap { table {
        thead { tr { th { "Job" } th { "Started" } th { "Took" } th { "Result" } th {} } }
        tbody { @for run in &v.runs { tr {
            td { (run.job) @if run.due.is_none() { " " span.muted.small { "by hand" } } }
            td.muted.nowrap { (fmt_ts(run.started_at)) }
            td.muted.nowrap { @if let Some(end) = run.finished_at { (end - run.started_at) " s" } }
            td { (result(run)) @if run.skipped > 0 { " " span.muted.small { "came due again " (run.skipped) " time(s) meanwhile" } } }
            td.num { a.btn.outline.sm href=(format!("/projects/{}/logs?run={}", v.project.id, run.id)) { "Log" } }
        } } }
    } } })
}

fn folders(v: &View) -> Markup {
    card_flush("Kept folders", html! {}, html! {
        @if v.folders.is_empty() { (empty("No folder is kept. Everything the app writes into its own directory is gone after the next deploy.")) }
        @else { div.table-wrap { table {
            thead { tr { th { "Folder" } th { "Size" } th { "Used by the live release" } th {} } }
            tbody { @for (folder, size) in &v.folders { tr {
                td.mono { (folder.path) }
                td.nowrap { @match size { Some(bytes) => { (fmt_bytes(i64::try_from(*bytes).unwrap_or(i64::MAX))) } None => { span.muted { "too many files to count quickly" } } } }
                td { @if folder.in_use { "yes" } @else { "no" } }
                td.num { @if !folder.in_use {
                    form method="post" action=(format!("/projects/{}/folders/delete", v.project.id))
                        data-confirm=(format!("Delete {} and every file in it? This cannot be undone. If you go back to a release that used it, it will be empty.", folder.path)) onsubmit="return confirm(this.dataset.confirm)" {
                        input type="hidden" name="name" value=(folder.path);
                        button.btn.destructive.sm type="submit" { (icon("trash")) "Delete files" }
                    }
                } }
            } } }
        } } }
    })
}

fn settings(v: &View) -> Markup {
    let (set, file) = (&v.settings.set, &v.file);
    let action = format!("/projects/{}/background", v.project.id);
    let form = |what: &str, body: Markup| html! {
        form method="post" action=(action) {
            input type="hidden" name="what" value=(what);
            (body)
            div.field { button.btn type="submit" { "Save" } }
        }
    };
    // What the file has, which stays in force as long as nothing is set here.
    let from_file = |names: Vec<&str>| html! {
        @if !names.is_empty() { p.help { code { "rhinoserve.toml" } " has: " (names.join(", ")) ". What you save here is used instead of that." } }
    };
    html! {
        (card(Some("Folders to keep"), Some("Folders inside the project that survive every deploy and rollback, such as uploads or a SQLite database."), form("keep", html! {
            div style="overflow-wrap:anywhere" { // long paths
                @for what in &v.left_behind { (alert("", what)) }
                // Once a folder is kept, what the app stores is in it: `left_behind` has the exceptions.
                @if let (Some(release), true) = (&v.release, v.left_behind.is_empty() && set.keep.is_empty() && file.keep.is_empty()) {
                    (alert("", &format!("Does the app store files in such a folder already? They are not copied into the kept one. They stay with the current release, in {release}, and are deleted with it once {KEEP_RELEASES} newer ones have gone live. Copy what you need before that")))
                }
            }
            div.field { label for="bk" { "Folders, one per line" }
                textarea #bk name="keep" rows="3" spellcheck="false" placeholder="uploads" { (set.keep.join("\n")) }
                (from_file(file.keep.iter().map(String::as_str).collect()))
                p.help { "The first time, a folder starts with the files the repository has there. After that the kept files stay as they are, whatever the repository says. During a deploy the old and the new release use it at the same time." } }
        })))
        (card(Some("Command before each deploy"), Some("For database migrations. It runs once in the new release, after the build. If it fails, the old release stays live."), form("before", html! {
            div.field { label for="bb" { "Command" }
                input.input #bb type="text" name="before" value=(set.before.as_deref().unwrap_or_default()) placeholder="npm run migrate" spellcheck="false" autocomplete="off";
                (from_file(file.before.iter().map(String::as_str).collect()))
                p.help { "The old release is still running when this command changes the database, so both releases have to work with the result. A rollback does not run it." } }
        })))
        (card(Some("Workers"), Some("Processes that run as long as the app does, without a port, such as one that takes work from a queue."), form("workers", html! {
            @for (i, (name, command)) in set.workers.iter().map(|(n, c)| (n.as_str(), c.as_str())).chain([("", "")]).enumerate() {
                div.grid-form style="margin-bottom:14px" {
                    div { label for=(format!("wn{i}")) { "Name" } input.input id=(format!("wn{i}")) type="text" name="name" value=(name) placeholder="queue" spellcheck="false" autocomplete="off"; }
                    div { label for=(format!("wr{i}")) { "Command" } input.input id=(format!("wr{i}")) type="text" name="run" value=(command) placeholder="node worker.js" spellcheck="false" autocomplete="off"; }
                }
            }
            (from_file(file.workers.keys().map(String::as_str).collect()))
            p.help { "Empty both fields to remove one. A worker that ends is started again after 5 seconds. When a new release goes live, the old workers stop first, with 30 seconds to finish what they are doing." }
        })))
        (card(Some("Scheduled jobs"), Some("Commands that run at set times while the project is live."), form("jobs", html! {
            @let blank = (String::new(), Job { schedule: String::new(), timezone: "UTC".into(), run: String::new(), timeout_minutes: 60 });
            @for (i, (name, job)) in set.jobs.iter().chain([(&blank.0, &blank.1)]).enumerate() {
                div.grid-form style="margin-bottom:14px" {
                    div { label for=(format!("jn{i}")) { "Name" } input.input id=(format!("jn{i}")) type="text" name="name" value=(name) placeholder="nightly" spellcheck="false" autocomplete="off"; }
                    div { label for=(format!("jr{i}")) { "Command" } input.input id=(format!("jr{i}")) type="text" name="run" value=(job.run) placeholder="node report.js" spellcheck="false" autocomplete="off"; }
                    div { label for=(format!("js{i}")) { "Schedule" } input.input id=(format!("js{i}")) type="text" name="schedule" value=(job.schedule) placeholder="0 3 * * *" spellcheck="false" autocomplete="off"; }
                    div { label for=(format!("jz{i}")) { "Time zone" } input.input id=(format!("jz{i}")) type="text" name="timezone" value=(job.timezone) placeholder="Europe/Berlin" spellcheck="false" autocomplete="off"; }
                    div { label for=(format!("jm{i}")) { "Time limit (minutes)" } input.input id=(format!("jm{i}")) type="number" name="minutes" value=(job.timeout_minutes) min="1" max="1440"; }
                }
            }
            (from_file(file.jobs.keys().map(String::as_str).collect()))
            p.help { "A schedule is minute, hour, day of the month, month and day of the week: " code { "0 3 * * *" } " is every day at 3:00, and " code { "*/15 * * * *" } " every 15 minutes. Empty the name and the command to remove a job." }
            p.help { "A job that is still running is not started again. If the server was off at the time, the job runs once when it is back, unless that was more than an hour ago. A failed run raises an alert." }
        })))
        (card(Some("Branch previews"), Some("Previews always have kept folders of their own. Workers and jobs are off there, because they could send mail or take work twice."), form("previews", html! {
            label.check { input type="checkbox" name="previews" value="1" checked[v.settings.previews]; "Previews run the workers and scheduled jobs too" }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn read(pairs: &[(&str, &str)]) -> Result<BackgroundSettings, String> {
        let mut settings = BackgroundSettings::default();
        read_form(&mut settings, &form(pairs))?;
        settings.set = settings.set.checked().map_err(|p| p.on_page())?;
        Ok(settings)
    }

    #[test]
    fn forms_become_settings_and_empty_rows_are_left_out() {
        let set = read(&[("what", "workers"), ("name", "queue"), ("run", "node w.js"), ("name", ""), ("run", ""), ("name", "mail"), ("run", "node m.js")]).unwrap().set;
        assert_eq!(set.workers.keys().collect::<Vec<_>>(), ["mail", "queue"]);
        let job = [("what", "jobs"), ("name", "nightly"), ("run", "x"), ("schedule", "0 3 * * *"), ("timezone", "Europe/Berlin"), ("minutes", "5")];
        let blank = [("name", ""), ("run", ""), ("schedule", ""), ("timezone", "UTC"), ("minutes", "60")];
        assert_eq!(read(&[&job[..], &blank[..]].concat()).unwrap().set.jobs["nightly"].timeout_minutes, 5);
        assert_eq!(read(&[("what", "keep"), ("keep", "uploads/\r\n\r\n ./data \r\n")]).unwrap().set.keep, ["data", "uploads"]);
        assert_eq!(read(&[("what", "before"), ("before", "  ")]).unwrap(), BackgroundSettings::default());
        assert!(read(&[("what", "previews"), ("previews", "1")]).unwrap().previews && !read(&[("what", "previews")]).unwrap().previews);

        for (pairs, want) in [
            (vec![("what", "workers"), ("name", "a"), ("run", "x"), ("name", "a"), ("run", "y")], "There are two with the name `a`"),
            (vec![("what", "workers"), ("name", "a"), ("run", "")], "The worker `a` has no command"),
            (vec![("what", "workers"), ("name", ""), ("run", "x")], "The worker `` needs a name"),
            (vec![("what", "workers"), ("name", "a")], "The form is not complete"),
            (vec![("what", "nope")], "The form is not complete"),
            (vec![("what", "keep"), ("keep", "../etc")], "The list of kept folders has `../etc`"),
        ] {
            let why = read(&pairs).unwrap_err();
            assert!(why.starts_with(want), "{why}");
        }
    }

    #[tokio::test]
    async fn the_page_saves_runs_and_deletes_only_what_belongs_to_its_project() {
        use crate::auth_tests::{Client, text, with_admin};
        let state = with_admin();
        let (p, other) = (state.db.create_project("api", "/r", "main").unwrap(), state.db.create_project("other", "/r", "main").unwrap());
        let preview = state.db.create_preview(p, "api-x", "/r", "x").unwrap();
        let owner = Client::new(&state, "203.0.113.5").signed_in().await;
        let path = format!("/projects/{p}/background");
        let page = text(owner.get(&path).await).await;
        assert!(page.contains("Nothing is live") && page.contains("No folder is kept"), "{page}");

        let res = owner.post(&path, "what=workers&name=queue&run=node+w.js+--token%3Ds3cret&name=&run=").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(text(res).await.contains("Saved. This applies from the next deploy."));
        assert_eq!(state.db.get_project(p).unwrap().unwrap().background.set.workers["queue"], "node w.js --token=s3cret");
        let entry = state.db.recent_audit(1, None).unwrap().remove(0);
        assert_eq!((entry.action.as_str(), entry.detail.as_str()), ("project.background", "workers: queue"), "no command in the audit log");

        // What was typed stays on the page when it is refused, and nothing is stored.
        let res = owner.post(&path, "what=jobs&name=nightly&run=x&schedule=61+*+*+*+*&timezone=UTC&minutes=5").await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let page = text(res).await;
        assert!(page.contains("The schedule of the job `nightly` has `61` for the minute") && page.contains("61 * * * *"), "{page}");
        assert!(state.db.get_project(p).unwrap().unwrap().background.set.jobs.is_empty());

        // A preview has no settings of its own.
        assert_eq!(owner.post(&format!("/projects/{preview}/background"), "what=keep&keep=x").await.status(), StatusCode::NOT_FOUND);
        let page = text(owner.get(&format!("/projects/{preview}/background")).await).await;
        assert!(page.contains("branch preview") && !page.contains("name=\"what\""));

        // Logs: only of this project, and only by names that are in the database.
        let d = state.db.create_deploy(p, "main", "test").unwrap();
        state.db.set_deploy_plan(d, r#"{"stack":"x","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null,"background":{"workers":{"queue":"w"},"jobs":{"nightly":{"schedule":"0 3 * * *","run":"n"}}}}"#).unwrap();
        state.db.promote_deploy(p, d).unwrap();
        let run = state.db.start_job_run(p, d, "nightly", Some(5)).unwrap().unwrap();
        let logs = async |project: i64, query: &str| text(owner.get(&format!("/projects/{project}/logs?{query}")).await).await;
        assert!(logs(p, "worker=queue").await.contains(&format!("/projects/{p}/logs/stream?deploy={d}&amp;worker=queue")));
        assert!(logs(p, &format!("run={run}")).await.contains(&format!("Job nightly, run {run}")));
        for (project, query) in [(p, "worker=nope".to_string()), (p, "worker=..%2F..%2Fx".to_string()), (other, format!("run={run}")), (p, "run=999".to_string())] {
            assert!(logs(project, &query).await.contains("There is no such log."), "{query}");
            assert_eq!(owner.get(&format!("/projects/{project}/logs/stream?{query}")).await.status(), StatusCode::NOT_FOUND, "{query}");
        }
        let page = text(owner.get(&path).await).await;
        assert!(page.contains("not running") && page.contains("nightly") && page.contains("running"), "{page}");

        // Before a folder is kept: what happens to files that are there already. Once it is on the list:
        // where exactly they are.
        let release = state.paths.release_dir(p, d);
        assert!(page.contains("They are not copied into the kept one") && page.contains(&release.display().to_string()), "{page}");
        std::fs::create_dir_all(release.join("data")).unwrap();
        let page = text(owner.post(&path, "what=keep&keep=data").await).await;
        assert!(page.contains(&release.join("data").display().to_string()) && page.contains("once 3 newer ones have gone live"), "{page}");

        // A worker that did not stop with the project is not hidden.
        let spec = rhinoserve_run::ProcessSpec {
            name: worker_name(p, d, "queue"),
            project: p,
            cwd: release.clone(),
            script: "exec sleep 600".into(),
            env: Vec::new(),
            kept: Vec::new(),
            log: release.join("log"),
            memory_mb: None,
            timeout: None,
        };
        state.runner.start_process(spec).await.unwrap();
        assert!(!text(owner.get(&path).await).await.contains("should have ended"));
        state.db.mark_stopped(d, None).unwrap();
        let page = text(owner.get(&path).await).await;
        assert!(page.contains(&format!("still run: `queue` of release {d}.")) && !page.contains("no worker runs"), "{page}");
        state.runner.stop_all().await;
        assert!(text(owner.get(&path).await).await.contains("Nothing is live, so no worker runs."));

        for (action, name, why) in [("jobs/run", "nightly", "is not running"), ("folders/delete", "..", "no such kept folder")] {
            let res = owner.post(&format!("/projects/{p}/{action}"), &format!("name={name}")).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            assert!(text(res).await.contains(why), "{action}");
        }
    }
}
