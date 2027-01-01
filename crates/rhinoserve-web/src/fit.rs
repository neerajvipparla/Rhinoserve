//! "Will it fit?": what the apps, their builds and the system need of this server's memory and disk,
//! what is left, and whether one more app or the next deploy fits.
//!
//! [`work_out`] does the sums. It only sees [`Numbers`], so its test is a table of servers. The pages,
//! the deploy's log and `GET /api/v1/server` show what it returns and decide nothing themselves. It warns
//! and never blocks: a deploy whose numbers cannot be read goes on like any other.
//!
//! Three kinds of numbers, which are never mixed up in what people read:
//! - measured: memory once a minute for apps and four times a second for builds, folders once a day and
//!   after each deploy;
//! - limits: what something may use, which is usually far more than it does;
//! - guesses, for what was never measured. They always come with the word.

use crate::deploy::MIN_FREE_MB;
use crate::routes::Res;
use crate::state::AppState;
use crate::tokens::ApiAuth;
use crate::ui::{alert, badge, card, icon};
use anyhow::Result;
use axum::Json;
use axum::extract::State;
use maud::{Markup, html};
use rhinoserve_core::models::{Deploy, MetricPoint, Plan, Project, status};
use rhinoserve_core::util::now;
use rhinoserve_run::{MachineMemory, stats};
use serde::Serialize;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

/// The upper end of what is usual, where half of it is often enough: only if not even that fits is the
/// answer "no", or a guess would cry wolf. First a small backend in Node.js or Python.
const GUESS_APP: u64 = 150 * MB;
/// Installing packages and compiling TypeScript. Big front ends need more, and then the first build
/// that ends here replaces this.
const GUESS_BUILD: u64 = 400 * MB;
/// A release with its packages.
const GUESS_RELEASE: u64 = 500 * MB;
/// An app that was measured for less than this may not have had any visitors yet.
const ENOUGH_SECS: i64 = 3600;
/// Long enough to see a job that runs once a week, short enough to forget a leak that was fixed.
const PEAK_SECS: i64 = 7 * 24 * 3600;
const BUILD_TICK: Duration = Duration::from_millis(250);

// ---------- the sums ----------

/// Everything known about the server, in bytes.
#[derive(Clone, Debug, Default)]
pub struct Numbers {
    pub memory: Option<MachineMemory>,
    /// Rhino Serve's own memory.
    pub own: u64,
    /// What the build that runs at the moment uses.
    pub build_now: u64,
    /// The most one build may use. They run one at a time.
    pub build_limit: Option<u64>,
    /// Size and free space of the disk with the data.
    pub disk: Option<(u64, u64)>,
    pub tools: Option<u64>,
    /// Archives waiting for their deploy.
    pub uploads: u64,
    pub apps: Vec<App>,
}

/// A project, or a preview of one.
#[derive(Clone, Debug, Default)]
pub struct App {
    pub id: i64,
    pub name: String,
    pub parent: Option<i64>,
    pub running: bool,
    /// Whether a deploy has anything to install or build on this server.
    pub builds: bool,
    /// The app with its workers and jobs, which share the limit.
    pub now: Option<u64>,
    /// The most it used, and for how many seconds it has been measured.
    pub peak: Option<(u64, i64)>,
    pub build_peak: Option<u64>,
    pub limit: Option<u64>,
    pub disk: Option<Sizes>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Sizes {
    /// By deploy.
    pub releases: Vec<(i64, u64)>,
    pub kept: u64,
    pub logs: u64,
    /// Package caches, and what the app keeps in its home folder.
    pub other: u64,
}

impl Sizes {
    fn released(&self) -> u64 {
        self.releases.iter().map(|r| r.1).sum()
    }

    pub fn total(&self) -> u64 {
        self.released() + self.kept + self.logs + self.other
    }
}

/// From bad to good: of several checks, the first in this order is the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Fits {
    No,
    Unknown,
    Tight,
    Yes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum About {
    /// The memory for the build.
    Build,
    /// The memory for the app.
    Memory,
    Disk,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Verdict {
    pub fits: Fits,
    /// What `why` is about: where it gets tightest.
    pub about: About,
    /// In one or two sentences, with the numbers.
    pub why: String,
    /// Whether `why` rests on a guess.
    pub guess: bool,
    /// What to do about it. Empty if it fits.
    pub advice: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Answer {
    /// One more app, that nothing is known about.
    pub new_app: Verdict,
    /// `None` where it cannot be measured.
    pub memory: Option<MemoryAnswer>,
    pub disk: Option<DiskAnswer>,
    pub projects: Vec<ProjectAnswer>,
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MemoryAnswer {
    pub total: u64,
    pub available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    /// The operating system and everything that Rhino Serve did not start.
    pub system: u64,
    pub rhinoserve: u64,
    pub build_now: u64,
    pub build_limit: Option<u64>,
    pub apps_now: u64,
    /// All running apps at their highest at once.
    pub apps_highest: u64,
    /// All their limits together. `None` if one has no limit.
    pub apps_limit: Option<u64>,
    /// What is left with all apps at their highest.
    pub left: u64,
    /// How much of that the system should keep.
    pub reserve: u64,
}

#[derive(Debug, Serialize)]
pub struct DiskAnswer {
    pub total: u64,
    pub free: u64,
    pub releases: u64,
    pub kept: u64,
    pub logs: u64,
    pub caches: u64,
    pub tools: u64,
    pub uploads: u64,
    /// The operating system and everything else.
    pub system: u64,
    /// Some folders have not been measured yet, and are in `system` until then.
    pub measuring: bool,
}

#[derive(Debug, Serialize)]
pub struct ProjectAnswer {
    pub id: i64,
    pub name: String,
    pub parent_id: Option<i64>,
    pub running: bool,
    pub memory_now: Option<u64>,
    pub memory_highest: Option<u64>,
    /// For how long `memory_highest` has been measured, at most a week.
    pub measured_secs: i64,
    /// What it is taken to need in all sums: its highest, or a guess.
    pub memory_counted: u64,
    pub memory_guess: bool,
    /// `None`: no limit, so it may use everything.
    pub memory_limit: Option<u64>,
    /// For a running app without a limit that has been measured for a day.
    pub suggested_limit: Option<u64>,
    pub build_highest: Option<u64>,
    /// `None` until it has been measured.
    pub disk: Option<Sizes>,
    /// Whether its next deploy fits.
    pub deploy: Verdict,
}

/// Whole MB, because more digits would claim more than anyone knows.
fn size(bytes: u64) -> String {
    if bytes < GB { format!("{} MB", (bytes + MB / 2) / MB) } else { format!("{:.1} GB", bytes as f64 / GB as f64) }
}

fn signed(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// How much something takes: one number if it was measured, and a range if not.
#[derive(Clone, Copy)]
struct Need {
    low: u64,
    high: u64,
    guess: bool,
}

impl Need {
    fn measured(bytes: u64) -> Self {
        Self { low: bytes, high: bytes, guess: false }
    }

    fn guessed(usual: u64) -> Self {
        Self { low: usual / 2, high: usual, guess: true }
    }

    fn at_most(self, limit: Option<u64>) -> Self {
        let limit = limit.unwrap_or(u64::MAX);
        Self { low: self.low.min(limit), high: self.high.min(limit), ..self }
    }

    fn text(self) -> String {
        match self {
            Self { guess: false, high, .. } => format!("about {}", size(high)),
            Self { low, high, .. } if low == high => format!("about {} (a guess)", size(high)),
            Self { low, high, .. } => format!("{} to {} (a guess)", size(low), size(high)),
        }
    }
}

impl App {
    /// The memory it has to have for good.
    fn needs(&self) -> Need {
        let seen = self.peak.map_or(0, |p| p.0).max(self.now.unwrap_or(0));
        let need = if self.peak.is_some_and(|p| p.1 >= ENOUGH_SECS) {
            Need::measured(seen)
        } else {
            let usual = Need::guessed(GUESS_APP);
            Need { low: usual.low.max(seen), high: usual.high.max(seen), guess: true }
        };
        need.at_most(self.limit)
    }

    /// Half more than it ever used, in steps that look like a limit.
    fn suggested_limit(&self) -> Option<u64> {
        let (peak, secs) = self.peak?;
        (self.running && self.limit.is_none() && secs >= 24 * 3600).then(|| (peak * 3 / 2).next_multiple_of(64 * MB).max(128 * MB))
    }
}

/// One thing that has to fit: how much room is left over, and the verdict if this is the tightest.
type Check = (i64, Verdict);

/// Of the memory, this much is not for apps. Without room for the files it reads all the time a server
/// gets slow long before it is full, and the numbers are never exact.
fn reserve(m: &MachineMemory) -> u64 {
    m.total / 10
}

fn memory_check(m: &MachineMemory, about: About, need: Need, have: i64, text: String, advice: Vec<String>) -> Check {
    // Programs that do nothing can go to swap. Half of the memory again is what a server can stand
    // before it does little else than swapping.
    let swap = signed(m.swap_free.min(m.total / 2));
    let over = have - signed(need.high);
    let (fits, end) = if over >= signed(reserve(m)) {
        (Fits::Yes, "")
    } else if over >= 0 {
        (Fits::Tight, " That is only just enough.")
    } else if over + swap >= 0 {
        (Fits::Tight, " It fits only with swap, which is slow.")
    } else if have + swap >= signed(need.low) {
        (Fits::Tight, " That may not be enough.")
    } else {
        (Fits::No, " That is probably not enough.")
    };
    let mut advice = if fits == Fits::Yes { Vec::new() } else { advice };
    if !advice.is_empty() {
        if m.swap_total == 0 {
            advice.push("Add swap: on the server, run `sudo rhinoserve install --swap 2G`".into());
        }
        advice.push("Move to a server with more memory".into());
    }
    (over, Verdict { fits, about, why: text + end, guess: need.guess, advice })
}

fn unknown(about: About, why: &str) -> Check {
    (0, Verdict { fits: Fits::Unknown, about, why: why.into(), guess: false, advice: Vec::new() })
}

impl Numbers {
    /// Memory in use by what Rhino Serve did not start. Swap counts: what is in there is used as well.
    fn system(&self, m: &MachineMemory) -> u64 {
        let used = m.total.saturating_sub(m.available) + m.swap_total.saturating_sub(m.swap_free);
        // An app that an older Rhino Serve started is measured another way until its next deploy, and has no
        // `now`. Without this it would count twice.
        let apps: u64 = self.apps.iter().filter_map(|a| a.now.or(a.peak.filter(|_| a.running).map(|p| p.0))).sum();
        used.saturating_sub(apps + self.own + self.build_now)
    }

    /// What is left with every running app at its highest, `except` one.
    fn left(&self, m: &MachineMemory, except: i64) -> i64 {
        let apps: u64 = self.apps.iter().filter(|a| a.running && a.id != except).map(|a| a.needs().high).sum();
        signed(m.total) - signed(self.system(m) + self.own + apps)
    }

    fn deploy(&self, app: &App, new: bool) -> Verdict {
        let it = if new { "a new app" } else { "it" };
        let mut checks: Vec<Check> = Vec::new();
        if let Some(m) = &self.memory {
            // No other build runs when it is this one's turn.
            let free_now = signed(m.available + self.build_now);
            let free = |bytes: i64| size(bytes.max(0) as u64);
            if app.builds {
                let need = app.build_peak.map_or(Need::guessed(GUESS_BUILD), Need::measured).at_most(self.build_limit);
                let text = format!("Building {it} needs {}, and {} of memory is free now.", need.text(), free(free_now));
                let advice = vec!["Build it elsewhere, for example with GitHub Actions, and upload the finished build".into()];
                checks.push(memory_check(m, About::Build, need, free_now, text, advice));
            }
            let need = app.needs();
            let biggest = self.apps.iter().filter(|a| a.running && a.id != app.id).max_by_key(|a| a.needs().high);
            let biggest = biggest.map(|a| format!(". {} needs the most, {}", a.name, size(a.needs().high))).unwrap_or_default();
            let advice = vec![format!("Stop an app you do not need, or give one a lower limit if it can do with less{biggest}")];
            checks.push(if app.running {
                let text = format!("For a moment the new version runs next to the old one. It needs {}, and {} of memory is free now.", need.text(), free(free_now));
                memory_check(m, About::Memory, need, free_now, text, advice)
            } else {
                let left = self.left(m, app.id);
                let it = if new { "A new app" } else { "It" };
                let text = format!("{it} needs {} of memory, and {} is left when all running apps are at their highest.", need.text(), free(left));
                memory_check(m, About::Memory, need, left, text, advice)
            });
        } else {
            checks.push(unknown(About::Memory, "The memory of this machine could not be read."));
        }
        checks.push(match self.disk {
            None => unknown(About::Disk, "The free space on the disk could not be read."),
            Some((_, free)) => {
                let newest = app.disk.as_ref().and_then(|d| d.releases.iter().max().map(|r| r.1));
                let need = newest.map_or(Need::guessed(GUESS_RELEASE), Need::measured);
                // A deploy with less than this free is refused, before and after it fetched the code.
                let usable = signed(free) - signed(MIN_FREE_MB * MB);
                let text = format!("A release of {it} takes {} on the disk, and {} is free.", need.text(), size(free));
                let (fits, end) = if usable < signed(need.low) {
                    (Fits::No, " That is probably not enough.")
                } else if usable < signed(3 * need.high) {
                    // For this one, the two older ones that are kept, and what fetching and building leave.
                    (Fits::Tight, " That is only just enough, because up to three releases are kept.")
                } else {
                    (Fits::Yes, "")
                };
                let advice = if fits == Fits::Yes { Vec::new() } else { vec!["Delete projects, previews or kept folders you no longer need".into(), "Use a bigger disk".into()] };
                (usable - signed(need.high), Verdict { fits, about: About::Disk, why: text + end, guess: need.guess, advice })
            }
        });
        checks.into_iter().min_by_key(|(over, v)| (v.fits, *over)).expect("there is always a check of the disk").1
    }
}

pub fn work_out(n: &Numbers) -> Answer {
    let running = || n.apps.iter().filter(|a| a.running);
    let memory = n.memory.as_ref().map(|m| MemoryAnswer {
        total: m.total,
        available: m.available,
        swap_total: m.swap_total,
        swap_free: m.swap_free,
        system: n.system(m),
        rhinoserve: n.own,
        build_now: n.build_now,
        build_limit: n.build_limit,
        apps_now: n.apps.iter().filter_map(|a| a.now).sum(),
        apps_highest: running().map(|a| a.needs().high).sum(),
        apps_limit: running().map(|a| a.limit).sum(),
        left: n.left(m, 0).max(0) as u64,
        reserve: reserve(m),
    });
    let disk = n.disk.map(|(total, free)| {
        let of = |pick: fn(&Sizes) -> u64| n.apps.iter().filter_map(|a| a.disk.as_ref()).map(pick).sum::<u64>();
        let (tools, all) = (n.tools.unwrap_or(0), of(Sizes::total));
        DiskAnswer {
            total,
            free,
            releases: of(Sizes::released),
            kept: of(|s| s.kept),
            logs: of(|s| s.logs),
            caches: of(|s| s.other),
            tools,
            uploads: n.uploads,
            system: total.saturating_sub(free + all + tools + n.uploads),
            measuring: n.apps.iter().any(|a| a.disk.is_none()),
        }
    });

    let mut notes = Vec::new();
    for app in running().filter(|a| a.limit.is_none()) {
        let suggestion = app.suggested_limit().map_or("Set one on its page".into(), |mb| format!("{} would be half more than it ever used; set it on its page", size(mb)));
        notes.push(format!("{} has no memory limit, so it may use everything and take the other apps down with it. {suggestion}.", app.name));
    }
    if let Some(m) = &memory {
        if let Some(limits) = m.apps_limit.filter(|limits| limits + m.system + m.rhinoserve > m.total) {
            notes.push(format!("If every app went up to its limit at once, they would need {}, more than this server has. That is usual, and fine as long as they do not.", size(limits)));
        }
        if let Some(limit) = m.build_limit {
            notes.push(format!("Builds run one at a time, and each may use up to {}.", size(limit)));
        }
        notes.push(format!("{}, a tenth of the memory, is counted as needed by the system to stay fast.", size(m.reserve)));
    }

    Answer {
        new_app: n.deploy(&App { builds: true, ..App::default() }, true),
        memory,
        disk,
        projects: n
            .apps
            .iter()
            .map(|a| (a, a.needs()))
            .map(|(a, need)| ProjectAnswer {
                id: a.id,
                name: a.name.clone(),
                parent_id: a.parent,
                running: a.running,
                memory_now: a.now,
                memory_highest: a.peak.map(|p| p.0),
                measured_secs: a.peak.map_or(0, |p| p.1),
                memory_counted: need.high,
                memory_guess: need.guess,
                memory_limit: a.limit,
                suggested_limit: a.suggested_limit(),
                build_highest: a.build_peak,
                disk: a.disk.clone(),
                deploy: n.deploy(a, false),
            })
            .collect(),
        notes,
    }
}

// ---------- measuring ----------

/// Where the memory of a project's builds is kept among the metrics.
pub(crate) fn build_scope(project: i64) -> String {
    format!("b:{project}")
}

/// Wait for a build step, and keep the most memory that it needed in `peak`. What systemd itself keeps
/// does not help: it counts every file the build touched.
pub async fn watch_build<T>(state: &AppState, deploy: i64, peak: &mut u64, step: impl Future<Output = T>) -> T {
    let mut step = std::pin::pin!(step);
    let mut tick = tokio::time::interval(BUILD_TICK);
    loop {
        tokio::select! {
            end = &mut step => return end,
            _ = tick.tick() => *peak = state.runner.build_memory(deploy).unwrap_or(0).max(*peak),
        }
    }
}

/// Remember what a build needed. Only of one that got to its end, or that ran out of memory: another may
/// have stopped before it came to the big part.
pub fn record_build(state: &AppState, project: i64, peak: u64) {
    if peak == 0 {
        return; // over before the first look, or nothing measures builds here: still a guess
    }
    let point = MetricPoint { ts: now(), mem_bytes: i64::try_from(peak).ok(), ..Default::default() };
    if let Err(e) = state.db.record_metric(&build_scope(project), &point) {
        tracing::warn!("recording the memory of a build of project {project}: {e:#}");
    }
}

/// What `du` said, and when. `None` for the tools, which all projects share.
pub(crate) type Folders = std::sync::Mutex<HashMap<Option<i64>, (i64, Option<Sizes>)>>;

/// Measure the folders in the background, because that can take minutes on a slow disk.
pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(state.opts.monitor_interval) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        tokio::select! {
            done = measure_folders(&state) => if let Err(e) = done {
                tracing::error!("measuring the folders of the projects: {e:#}");
            },
            _ = stop.wait_for(|s| *s) => return,
        }
    }
}

/// Measure what is new or a day old, the oldest first, and leave the rest for the next time once this
/// has taken 10 seconds.
async fn measure_folders(state: &AppState) -> Result<()> {
    let started = Instant::now();
    let latest = state.db.latest_deploy_per_project()?;
    let changed = |d: &Deploy| d.finished_at.unwrap_or(0);
    let mut wanted = vec![(None, latest.values().map(changed).max().unwrap_or(0))];
    wanted.extend(state.db.list_projects()?.iter().map(|p| (Some(p.id), latest.get(&p.id).map_or(p.created_at, changed))));
    {
        let mut known = state.folders.lock().unwrap_or_else(|e| e.into_inner());
        known.retain(|key, _| wanted.iter().any(|w| w.0 == *key));
        let at = |key| known.get(&key).map_or(0, |k| k.0);
        wanted.retain(|(key, changed)| at(*key) <= *changed.max(&(now() - 24 * 3600)));
        wanted.sort_by_key(|w| at(w.0));
    }
    for (key, _) in wanted {
        if started.elapsed() > Duration::from_secs(10) {
            break;
        }
        // Not while a deploy is filling it.
        if key.is_some_and(|id| state.project_lock(id).try_lock().is_err()) {
            continue;
        }
        let at = now();
        let sizes = match key {
            Some(id) => project_sizes(state, id).await,
            None => match state.runner.tools_dir() {
                Some(dir) => du(&[dir]).await.map(|found| Sizes { other: found.values().sum(), ..Sizes::default() }),
                None => Some(Sizes::default()),
            },
        };
        state.folders.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (at, sizes));
    }
    Ok(())
}

async fn project_sizes(state: &AppState, project: i64) -> Option<Sizes> {
    let dir = state.paths.project_dir(project);
    // Only folders that root made are named, so nothing an app calls its files can look like a result.
    let releases: Vec<(i64, PathBuf)> = std::fs::read_dir(state.paths.releases_dir(project))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
        .collect();
    let [kept, logs, home] = ["keep", "logs", "home"].map(|name| dir.join(name));
    let mut dirs: Vec<PathBuf> = releases.iter().map(|r| r.1.clone()).collect();
    dirs.extend([kept.clone(), logs.clone(), home.clone()].into_iter().filter(|d| d.is_dir()));
    if dirs.is_empty() {
        return Some(Sizes::default());
    }
    let found = du(&dirs).await?;
    let of = |dir: &PathBuf| found.get(dir).copied().unwrap_or(0);
    Some(Sizes { releases: releases.iter().map(|(id, dir)| (*id, of(dir))).collect(), kept: of(&kept), logs: of(&logs), other: of(&home) })
}

/// The size of each folder, or `None` if there are so many files that counting them takes minutes.
async fn du(dirs: &[PathBuf]) -> Option<HashMap<PathBuf, u64>> {
    let mut du = tokio::process::Command::new("nice");
    du.args(["-n", "19", "du", "-skx", "--"]).args(dirs).env("LC_ALL", "C").stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(300), du.output()).await.ok()?.ok()?;
    // It fails for a file that went away meanwhile, and still prints the sums.
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().filter_map(|l| l.split_once('\t')).filter_map(|(kb, dir)| Some((dir.into(), kb.trim().parse::<u64>().ok()? * 1024))).collect())
}

/// Read what there is to know. Nothing in here takes long: a few small files, a few queries, and for the
/// folders what was measured before.
fn numbers(state: &AppState) -> Result<Numbers> {
    let projects = state.db.list_projects()?;
    let latest = state.db.latest_deploy_per_project()?;
    let current = state.db.deploys_by_ids(&projects.iter().filter_map(|p| p.current_deploy_id).collect::<Vec<_>>())?;
    let peaks = state.db.memory_peaks(now() - PEAK_SECS)?;
    let peak = |scope: String| peaks.get(&scope).map(|(bytes, since)| (u64::try_from(*bytes).unwrap_or(0), now() - since));
    let folders = state.folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let plan = |d: Option<&Deploy>| serde_json::from_str::<Plan>(d?.plan.as_deref()?).ok();
    let building = latest.values().find(|d| d.status == status::BUILDING);
    let app = |p: &Project| {
        let (latest, current) = (latest.get(&p.id), p.current_deploy_id.and_then(|id| current.get(&id)));
        let new_plan = plan(latest);
        let builds = match new_plan.as_ref().or(plan(current).as_ref()) {
            _ if new_plan.is_none() && latest.is_some_and(Deploy::is_upload) => false,
            Some(plan) => plan.install.is_some() || !plan.build.is_empty(),
            None => p.has_repo(),
        };
        // As `deploy::memory_limit`, without asking the database for each preview.
        let settings = projects.iter().find(|s| Some(s.id) == p.parent_id).unwrap_or(p);
        let limit = settings.memory_limit_mb.or_else(|| plan(current).or(new_plan)?.memory_mb);
        App {
            id: p.id,
            name: p.name.clone(),
            parent: p.parent_id,
            running: current.is_some_and(|d| d.status == status::LIVE),
            builds,
            now: state.runner.project_memory(p.id).map(|m| m.bytes),
            peak: peak(format!("p:{}", p.id)),
            build_peak: peak(build_scope(p.id)).map(|p| p.0),
            limit: limit.map(|mb| u64::from(mb) * MB),
            disk: folders.get(&Some(p.id)).and_then(|f| f.1.clone()),
        }
    };
    let uploads = std::fs::read_dir(state.paths.uploads_dir()).into_iter().flatten().flatten();
    Ok(Numbers {
        memory: state.runner.machine_memory(),
        own: stats::self_stats().map_or(0, |s| s.1),
        build_now: building.and_then(|d| state.runner.build_memory(d.id)).unwrap_or(0),
        build_limit: state.runner.build_memory_mb().map(|mb| u64::from(mb) * MB),
        disk: stats::disk_bytes(state.paths.root()),
        tools: folders.get(&None).and_then(|f| f.1.as_ref()).map(Sizes::total),
        uploads: uploads.filter_map(|e| Some(e.metadata().ok()?.len())).sum(),
        apps: projects.iter().map(app).collect(),
    })
}

/// The answer for this server now.
pub fn answer(state: &AppState) -> Result<Answer> {
    Ok(work_out(&numbers(state)?))
}

pub async fn api(State(state): State<AppState>, _auth: ApiAuth) -> Res<Json<Answer>> {
    Ok(Json(answer(&state)?))
}

/// What a deploy's log says at its start, if this one probably does not fit.
pub fn log_warning(state: &AppState, project: &Project) -> Option<String> {
    let verdict = match answer(state) {
        Ok(answer) => answer.projects.into_iter().find(|p| p.id == project.id)?.deploy,
        Err(e) => return Some(format!("could not work out whether this deploy fits on the server, going on without: {e:#}")),
    };
    match verdict.fits {
        Fits::No => Some(format!("warning: this may not fit on the server. {} Trying all the same. What helps:\n  - {}", verdict.why, verdict.advice.join("\n  - "))),
        Fits::Unknown => Some(format!("cannot tell whether this deploy fits on the server, going on without: {}", verdict.why)),
        Fits::Tight | Fits::Yes => None,
    }
}

// ---------- what the pages show ----------

/// The answer, or a page would rather do without than fail.
fn for_page(state: &AppState) -> Option<Answer> {
    answer(state).inspect_err(|e| tracing::error!("working out what fits on this server: {e:#}")).ok()
}

fn word(fits: Fits) -> (&'static str, &'static str) {
    match fits {
        Fits::Yes => ("success", "Yes"),
        Fits::Tight => ("warning", "Tight"),
        Fits::No => ("destructive", "No"),
        Fits::Unknown => ("secondary", "Unknown"),
    }
}

/// The tile on the dashboard.
pub fn tile(state: &AppState) -> Markup {
    let Some(a) = for_page(state) else { return html! {} };
    let left = [a.memory.map(|m| format!("{} memory", size(m.left))), a.disk.map(|d| format!("{} disk", size(d.free)))];
    let left = left.into_iter().flatten().collect::<Vec<_>>().join(", ");
    let (tone, sub) = match (a.new_app.fits, a.new_app.about) {
        (Fits::Yes, _) => ("good", format!("{left} left")),
        // Saying how much is left would sound like enough: it is for the app, but not for its build.
        (Fits::Tight, About::Build) => ("", "little memory free to build it here".into()),
        (Fits::No, About::Build) => ("bad", "too little memory free to build it here".into()),
        (Fits::No, _) => ("bad", format!("{left} left")),
        (Fits::Unknown | Fits::Tight, _) => ("", format!("{left} left")),
    };
    html! {
        a class=(format!("card stat {tone}")) href="/system#room" title=(a.new_app.why) {
            div.label { "Room for another app" }
            div.value { (word(a.new_app.fits).1) }
            div.sub { (sub) }
        }
    }
}

/// A question with its answer: a line while it fits, and a box with what to do once it does not.
fn line(question: &str, v: &Verdict, more: bool) -> Markup {
    let (variant, answer) = word(v.fits);
    html! {
        @if v.fits == Fits::No {
            div.alert.destructive role="status" {
                (icon("alert"))
                div.alert-body {
                    strong { (question) " Probably not." } " " (v.why) " You can try all the same. What helps:"
                    ul.plain { @for a in &v.advice { li { @for (i, part) in a.split('`').enumerate() { @if i % 2 == 1 { code { (part) } } @else { (part) } } "." } } }
                }
            }
        } @else {
            div.row.small { span { strong { (question) } " " (badge(variant, answer)) " " span.muted { (v.why) @if more { " " a href="/system#room" { "All numbers" } } } } }
        }
    }
}

/// Above the form for a new project.
pub fn for_new_app(state: &AppState) -> Markup {
    for_page(state).map_or(html! {}, |a| html! { div style="margin-bottom:16px;max-width:640px" { (line("Is there room for another app?", &a.new_app, true)) } })
}

/// On a project's page, near the button that deploys it.
pub fn for_project(state: &AppState, project: i64) -> Markup {
    let verdict = for_page(state).and_then(|a| a.projects.into_iter().find(|p| p.id == project)).map(|p| p.deploy);
    verdict.map_or(html! {}, |v| line("Does the next deploy fit?", &v, true))
}

/// A bar of parts that make up a whole, and what each is.
fn parts(title: &str, whole: u64, parts: &[(&str, &str, u64)]) -> Markup {
    html! {
        div.parts {
            div.small { strong { (title) } " " span.muted { (size(whole)) } }
            div.bar aria-hidden="true" { @for (_, colour, n) in parts { @if *n > 0 { i style=(format!("flex:{n} 0 0;background:{colour}")) {} } } }
            ul { @for (label, colour, n) in parts { li { i style=(format!("background:{colour}")) {} (label) " " strong { (size(*n)) } } } }
        }
    }
}

/// The card on the system page, with all numbers.
pub fn system_card(state: &AppState) -> Markup {
    let Some(a) = for_page(state) else { return alert("destructive", "What fits on this server could not be worked out. Rhino Serve's log says why") };
    let known = |n: Option<u64>| n.map_or("—".to_string(), size);
    html! {
        div #room {
            (card(Some("Will it fit?"), Some("What your apps, their builds and the system need, and what is left."), html! {
                (line("Is there room for another app?", &a.new_app, false))
                @if let Some(m) = &a.memory {
                    (parts("Memory, with every app at its highest", m.total, &[
                        ("System", "var(--muted-foreground)", m.system),
                        ("Rhino Serve", "var(--chart-4)", m.rhinoserve),
                        ("Apps", "var(--chart-1)", m.apps_highest),
                        ("Left", "var(--border)", m.left),
                    ]))
                    p.help {
                        "Right now the apps use " (size(m.apps_now)) @if m.build_now > 0 { ", a build uses " (size(m.build_now)) } " and " (size(m.available)) " is free. "
                        @if m.swap_total > 0 { "There is also " (size(m.swap_total)) " of swap, with " (size(m.swap_total - m.swap_free.min(m.swap_total))) " in use: disk that stands in for memory, and is much slower." }
                        @else { "There is no swap, so a build that needs more than is free is stopped." }
                    }
                }
                @if let Some(d) = &a.disk {
                    (parts("Disk", d.total, &[
                        ("System and the rest", "var(--muted-foreground)", d.system),
                        ("Language versions", "var(--chart-4)", d.tools),
                        ("Apps", "var(--chart-1)", d.releases + d.kept + d.logs + d.caches + d.uploads),
                        ("Free", "var(--border)", d.free),
                    ]))
                    p.help {
                        "Of the apps: releases " (size(d.releases)) ", kept folders " (size(d.kept)) ", logs " (size(d.logs)) ", package caches " (size(d.caches)) ", waiting uploads " (size(d.uploads)) "."
                        @if d.measuring { " Some folders are still being measured, and count as the rest until then." } @else { " Folders are measured once a day and after each deploy." }
                    }
                }
                @if !a.projects.is_empty() {
                    div.table-wrap { table {
                        thead { tr { th { "App" } th.num { "Uses now" } th.num { "Highest in 7 days" } th.num { "May use" } th.num { "Its build" } th.num { "Disk" } th { "Next deploy fits?" } } }
                        tbody { @for p in &a.projects { tr {
                            td { a.name href=(format!("/projects/{}", p.id)) { (p.name) } @if p.parent_id.is_some() { " " span.muted.small { "preview" } } }
                            td.num { @if p.running { (known(p.memory_now)) } @else { span.muted { "not running" } } }
                            td.num { (known(p.memory_highest)) 
                                @if p.memory_guess { div.muted.small.nowrap { "counted as " (size(p.memory_counted)) " (a guess)" } }
                                @else if p.measured_secs < 24 * 3600 { div.muted.small.nowrap { "measured for " (p.measured_secs / 3600) " h" } } }
                            td.num { @if let Some(limit) = p.memory_limit { (size(limit)) } @else { (badge("warning", "everything")) } }
                            td.num { (known(p.build_highest)) }
                            td.num { (known(p.disk.as_ref().map(Sizes::total))) }
                            td { @let (variant, answer) = word(p.deploy.fits); span title=(p.deploy.why) { (badge(variant, answer)) } }
                        } } }
                    } }
                    p.help { "Apps are measured once a minute, together with their workers and jobs. Files that the system only keeps in memory to be faster do not count." }
                }
                @for note in &a.notes { p.help { (note) } }
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_tests::{Client, PASSWORD, text};
    use crate::deploy::tests::{TroubledRunner, finished, log_of, project, repo};
    use crate::deploy::trigger;

    const WEEK: i64 = 7 * 24 * 3600;

    /// Uses `now` MB and once used `peak` MB.
    fn app(id: i64, now: u64, peak: u64) -> App {
        App {
            id,
            name: format!("app{id}"),
            running: true,
            builds: true,
            now: Some(now * MB),
            peak: Some((peak * MB, WEEK)),
            build_peak: Some(250 * MB),
            limit: Some(512 * MB),
            disk: Some(Sizes { releases: vec![(id, 300 * MB)], ..Sizes::default() }),
            ..App::default()
        }
    }

    /// A server whose system needs 170 MB and Rhino Serve 30 MB. What is called 1 GB has 960 MB.
    fn server(total: u64, swap: u64, apps: Vec<App>) -> Numbers {
        let now: u64 = apps.iter().filter_map(|a| a.now).sum();
        Numbers {
            memory: Some(MachineMemory { total: total * MB, available: (total - 200) * MB - now, swap_total: swap * MB, swap_free: swap * MB }),
            own: 30 * MB,
            build_limit: Some(total / 2 * MB),
            disk: Some((25 * GB, 15 * GB)),
            tools: Some(200 * MB),
            apps,
            ..Numbers::default()
        }
    }

    fn several(n: i64, now: u64, peak: u64) -> Vec<App> {
        (1..=n).map(|id| app(id, now, peak)).collect()
    }

    #[test]
    fn a_table_of_servers() {
        let with = |change: fn(&mut Numbers)| {
            let mut n = server(960, 0, several(3, 90, 120));
            change(&mut n);
            n
        };
        use Fits::*;
        // What it is, another app, the next deploy of the first one, and a part of the reason for the latter.
        type Case = (&'static str, Numbers, Fits, Option<(Fits, &'static str)>);
        let cases: Vec<Case> = vec![
            ("1 GB, empty", server(960, 0, vec![]), Yes, None),
            ("1 GB, three apps: a first build is a guess", server(960, 0, several(3, 90, 120)), Tight, Some((Yes, "Building it needs about 250 MB, and 490 MB"))),
            ("1 GB, five apps: a build may fit or not", server(960, 0, several(5, 90, 120)), Tight, Some((Tight, "only just enough"))),
            ("the same with swap", server(960, 2048, several(5, 90, 120)), Tight, Some((Tight, "only just enough"))),
            ("1 GB, seven apps and swap", server(960, 2048, several(7, 90, 120)), Tight, Some((Tight, "only with swap"))),
            ("1 GB, much swap: no more than half the memory counts", server(960, 9999, several(12, 60, 120)), No, Some((Tight, "only with swap"))),
            ("2 GB, five apps", server(1960, 0, several(5, 120, 150)), Yes, Some((Yes, ""))),
            ("2 GB, twelve apps", server(1960, 0, several(12, 120, 150)), No, Some((Tight, "only just enough"))),
            ("1 GB, seven apps: not even a small build", server(960, 0, several(7, 90, 120)), No, Some((No, "needs about 250 MB, and 130 MB"))),
            ("two versions of a big app do not fit side by side", server(960, 0, vec![app(1, 450, 500)]), Tight, Some((No, "next to the old one. It needs about 500 MB, and 310 MB"))),
            ("nothing to build here: only the app counts", with(|n| n.apps[0].builds = false), Tight, Some((Yes, "next to the old one. It needs about 120 MB, and 490 MB"))),
            ("a build never needs more than its limit", with(|n| n.apps[0].build_peak = Some(900 * MB)), Tight, Some((Tight, "about 480 MB"))),
            ("another build runs now, and is over when it is this one's turn", with(|n| { n.build_now = 300 * MB; n.memory.as_mut().unwrap().available -= 300 * MB }), Tight, Some((Yes, "490 MB of memory is free"))),
            ("a stopped app needs its memory for good, next to the others at their highest", with(|n| { n.apps[0].running = false; n.apps[0].now = None; n.apps[0].builds = false; n.apps[0].peak = Some((500 * MB, WEEK)); n.memory.as_mut().unwrap().available += 90 * MB }), Yes, Some((Tight, "about 500 MB of memory, and 520 MB is left"))),
            ("measured for ten minutes: still a guess", with(|n| { n.apps[0].builds = false; n.apps[0].peak = Some((40 * MB, 600)); n.apps[0].now = Some(40 * MB) }), Tight, Some((Yes, "75 MB to 150 MB (a guess)"))),
            ("but never more than its limit", with(|n| { n.apps[0].builds = false; n.apps[0].peak = None; n.apps[0].limit = Some(100 * MB) }), Tight, Some((Yes, "90 MB to 100 MB (a guess)"))),
            ("a full disk", with(|n| n.disk = Some((25 * GB, 500 * MB))), No, Some((No, "about 300 MB on the disk, and 500 MB is free"))),
            ("an almost full disk", with(|n| n.disk = Some((25 * GB, 700 * MB))), Tight, Some((Tight, "three releases"))),
            ("no memory known", with(|n| n.memory = None), Unknown, Some((Unknown, "could not be read"))),
            ("no memory known, and a full disk", with(|n| { n.memory = None; n.disk = Some((GB, 0)) }), No, Some((No, "on the disk"))),
            ("no disk known", with(|n| n.disk = None), Unknown, Some((Unknown, "disk could not be read"))),
        ];
        for (what, numbers, another, deploy) in cases {
            let a = work_out(&numbers);
            assert_eq!(a.new_app.fits, another, "{what}: {:?}", a.new_app);
            if let Some((fits, why)) = deploy {
                let d = &a.projects[0].deploy;
                assert!(d.fits == fits && d.why.contains(why), "{what}: {d:?}");
                assert_eq!(d.advice.is_empty(), matches!(fits, Yes | Unknown), "{what}: {d:?}");
                assert_eq!(d.guess, d.why.contains("(a guess)"), "{what}: {d:?}");
            }
        }
    }

    #[test]
    fn the_sums_add_up_and_say_what_helps() {
        let mut apps = several(3, 90, 120);
        apps[2].limit = None;
        apps[1].name = "blog".into();
        apps[1].peak = Some((260 * MB, WEEK));
        let mut n = server(960, 1024, apps);
        // 64 MB of it in swap: used, as much as if it were in memory.
        n.memory.as_mut().unwrap().swap_free -= 64 * MB;
        let a = work_out(&n);
        let m = a.memory.unwrap();
        assert_eq!([m.system, m.rhinoserve, m.apps_now, m.apps_highest, m.left].map(|b| b / MB), [234, 30, 270, 500, 196]);
        assert_eq!(m.system + m.rhinoserve + m.apps_highest + m.left, m.total);
        assert_eq!(m.apps_limit, None, "one of them may use everything");
        assert_eq!((a.projects[2].suggested_limit, a.projects[0].suggested_limit), (Some(192 * MB), None));
        assert!(a.notes[0].contains("app3 has no memory limit, so it may use everything") && a.notes[0].contains("192 MB would be half more"), "{:?}", a.notes);

        n.apps[2].limit = Some(512 * MB);
        assert!(work_out(&n).notes[0].contains("1.5 GB, more than this server has. That is usual"), "limits are no reason to worry");

        let crowded = work_out(&server(960, 0, several(8, 90, 120))).new_app;
        assert_eq!((crowded.fits, crowded.about), (Fits::No, About::Build));
        let help = crowded.advice.join("\n");
        assert!(help.contains("upload the finished build") && help.contains("--swap 2G") && help.contains("more memory"), "{help}");
        let crowded = work_out(&server(960, 256, vec![App { builds: false, ..app(1, 100, 900) }, app(2, 500, 600)])).projects.remove(0).deploy;
        assert!(crowded.fits == Fits::No && crowded.advice[0].contains("app2 needs the most, 512 MB") && !crowded.advice.join("").contains("swap"), "{crowded:?}");

        let d = a.disk.unwrap();
        assert_eq!(d.releases, 900 * MB);
        assert_eq!(d.system + d.releases + d.tools + d.free, d.total);
        assert!(!d.measuring);
    }

    fn small_server(available: u64) -> Option<MachineMemory> {
        Some(MachineMemory { total: 960 * MB, available: available * MB, swap_total: 0, swap_free: 0 })
    }

    #[tokio::test]
    async fn builds_are_measured_and_one_that_will_not_fit_is_announced_and_goes_on() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        *runner.machine.lock().unwrap() = small_server(500);
        *runner.build.lock().unwrap() = Some(450 * MB);
        let state = crate::state::test_state_with_runner(runner.clone());
        state.db.create_user("admin", &rhinoserve_core::auth::hash_password(PASSWORD).unwrap()).unwrap();
        let files = repo(&[("index.html", "hi"), ("rhinoserve.toml", "[build]\ncommands = [\"sleep 0.4\"]\n")]);
        let p = project(&state, "site", &files);

        let first = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, first).await.status, status::LIVE);
        assert!(!log_of(&state, p, first).contains("fit"), "nothing to say about what is only tight");
        assert_eq!(state.db.memory_peaks(0).unwrap()[&build_scope(p)].0, 450 * MB as i64);

        *runner.machine.lock().unwrap() = small_server(150);
        let second = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, second).await.status, status::LIVE, "a warning never stops a deploy");
        let log = log_of(&state, p, second);
        assert!(log.contains("may not fit on the server. Building it needs about 450 MB, and 150 MB of memory is free now.") && log.contains("upload the finished build"), "{log}");

        // The pages and the API say the same.
        measure_folders(&state).await.unwrap();
        let me = Client::new(&state, "192.0.2.1").signed_in().await;
        let page = async |path: &str| text(me.get(path).await).await;
        assert!(page("/").await.contains("Room for another app"));
        let project_page = page(&format!("/projects/{p}")).await;
        assert!(project_page.contains("Does the next deploy fit?") && project_page.contains("Probably not.") && project_page.contains("about 450 MB"), "{project_page}");
        assert!(page("/projects/new").await.contains("Is there room for another app? Probably not."));
        assert!(page("/system").await.contains("Memory, with every app at its highest"));
        let api: serde_json::Value = serde_json::from_str(&page("/api/v1/server").await).unwrap();
        let of = &api["projects"][0];
        assert_eq!((of["name"].as_str(), of["deploy"]["fits"].as_str(), of["build_highest"].as_u64()), (Some("site"), Some("no"), Some(450 * MB)));
        assert!(of["disk"]["releases"][0][1].as_u64() > Some(0) && api["disk"]["measuring"] == false, "{api}");
        assert_eq!((api["new_app"]["fits"].as_str(), api["memory"]["total"].as_u64()), (Some("no"), Some(960 * MB)));

        *runner.machine.lock().unwrap() = None;
        let third = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, third).await.status, status::LIVE, "nor does a number that cannot be read");
        assert!(log_of(&state, p, third).contains("cannot tell whether this deploy fits"));

        crate::deploy::delete_project(&state, p).await.unwrap();
        assert!(state.db.memory_peaks(0).unwrap().is_empty());
    }
}
