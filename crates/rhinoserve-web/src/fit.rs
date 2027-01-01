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

use crate::deploy::{KEEP_RELEASES, MIN_FREE_MB};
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
use rhinoserve_run::{MachineMemory, ProjectMemory, stats};
use serde::Serialize;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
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
const LEAST_LIMIT: u64 = 128 * MB;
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
    pub now: Option<ProjectMemory>,
    /// The most it used, and for how many seconds it has been measured.
    pub peak: Option<(u64, i64)>,
    pub build_peak: Option<u64>,
    /// What the last build had when it ran out of memory. `None` once one got to its end.
    pub build_ran_out: Option<u64>,
    pub limit: Option<u64>,
    pub disk: Option<Sizes>,
    /// Counting them took too long, so `disk` is not known.
    pub too_many_files: bool,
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
    /// Some folders have not been measured yet, and are in `system` until then. Those with too many
    /// files to count stay there.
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
    /// What the last build had when it ran out of memory. `null` once one got to its end.
    pub build_ran_out: Option<u64>,
    /// `None` until it has been measured.
    pub disk: Option<Sizes>,
    /// It will not be: counting them takes too long.
    pub too_many_files: bool,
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

    fn at_most(self, limit: u64) -> Self {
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
    /// What its workers and jobs need now.
    fn background(&self) -> u64 {
        self.now.map_or(0, |m| m.background)
    }

    /// The most it used, if it was measured for long enough to tell.
    fn known_peak(&self) -> Option<u64> {
        self.peak.filter(|p| p.1 >= ENOUGH_SECS).map(|p| p.0)
    }
}

/// One thing that has to fit: how much room is left over, and the verdict if this is the tightest.
type Check = (i64, Verdict);

/// Of the memory, this much is not for apps. Without room for the files it reads all the time a server
/// gets slow long before it is full, and the numbers are never exact.
fn reserve(m: &MachineMemory) -> u64 {
    m.total / 10
}

/// Programs that do nothing can go to swap. Half of the memory again is what a server can stand before it
/// does little else than swapping.
fn usable_swap(m: &MachineMemory) -> u64 {
    m.swap_total.min(m.total / 2)
}

/// What always helps, after what helps here.
fn more_memory(m: &MachineMemory, mut advice: Vec<String>) -> Vec<String> {
    if m.swap_total == 0 {
        advice.push("Add swap: on the server, run `sudo rhinoserve install --swap 2G`".into());
    }
    advice.push("Move to a server with more memory".into());
    advice
}

/// `have` is memory, and `swap` what there is besides.
fn memory_check(m: &MachineMemory, about: About, need: Need, have: i64, swap: u64, text: String, advice: Vec<String>) -> Check {
    let swap = signed(swap);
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
    let advice = if fits == Fits::Yes { Vec::new() } else { more_memory(m, advice) };
    (over, Verdict { fits, about, why: text + end, guess: need.guess, advice })
}

fn unknown(about: About, why: &str) -> Check {
    (0, Verdict { fits: Fits::Unknown, about, why: why.into(), guess: false, advice: Vec::new() })
}

impl Numbers {
    /// The project that `app` is a preview of. It runs the same code, so what was measured of it is a
    /// better answer than a guess.
    fn project_of(&self, app: &App) -> Option<&App> {
        self.apps.iter().find(|a| Some(a.id) == app.parent)
    }

    /// The most that a limit lets through: it holds for the memory, and once more for swap.
    fn most(&self, limit: Option<u64>) -> u64 {
        let swap = self.memory.map_or(0, |m| m.swap_total);
        limit.map_or(u64::MAX, |limit| limit + limit.min(swap))
    }

    /// The memory an app has to have for good.
    fn needs(&self, app: &App) -> Need {
        self.needs_besides(app, 0)
    }

    /// The same without `less`, which is there already.
    fn needs_besides(&self, app: &App, less: u64) -> Need {
        // A preview has no workers and jobs.
        let known = app.known_peak().or_else(|| self.project_of(app).and_then(|p| Some(p.known_peak()?.saturating_sub(p.background()))));
        // During a deploy it uses more than it needs for good.
        let now = app.now.filter(|m| !m.deploying).map_or(0, |m| m.bytes);
        let seen = known.or(app.peak.map(|p| p.0)).unwrap_or(0).max(now).saturating_sub(less);
        let need = if known.is_some() {
            Need::measured(seen)
        } else {
            let usual = Need::guessed(GUESS_APP);
            Need { low: usual.low.max(seen), high: usual.high.max(seen), guess: true }
        };
        need.at_most(self.most(app.limit).saturating_sub(less))
    }

    /// Half more than it used at most, in steps that look like a limit, if the server has that much.
    fn suggested_limit(&self, app: &App) -> Option<u64> {
        let (peak, secs) = app.peak?;
        let (m, limit) = (self.memory.as_ref()?, (peak * 3 / 2).next_multiple_of(64 * MB).max(LEAST_LIMIT));
        let wanted = app.running && app.limit.is_none() && app.parent.is_none() && secs >= 24 * 3600;
        (wanted && limit + self.system(m) + self.own <= m.total).then_some(limit)
    }

    /// Memory in use by what Rhino Serve did not start. Swap counts: what is in there is used as well.
    fn system(&self, m: &MachineMemory) -> u64 {
        let used = m.total.saturating_sub(m.available) + m.swap_total.saturating_sub(m.swap_free);
        // An app that an older Rhino Serve started is measured another way until its next deploy, and has no
        // `now`. Without this it would count twice.
        let apps: u64 = self.apps.iter().filter_map(|a| a.now.map(|m| m.bytes).or(a.peak.filter(|_| a.running).map(|p| p.0))).sum();
        used.saturating_sub(apps + self.own + self.build_now)
    }

    /// What is left with every running app at its highest, `except` one.
    fn left(&self, m: &MachineMemory, except: i64) -> i64 {
        let apps: u64 = self.apps.iter().filter(|a| a.running && a.id != except).map(|a| self.needs(a).high).sum();
        signed(m.total) - signed(self.system(m) + self.own + apps)
    }

    fn deploy(&self, app: &App, new: bool) -> Verdict {
        let it = if new { "a new app" } else { "it" };
        let mut checks: Vec<Check> = Vec::new();
        if let Some(m) = &self.memory {
            // No other build runs when it is this one's turn.
            let free_now = signed(m.available + self.build_now);
            let free_swap = usable_swap(m).saturating_sub(m.swap_total.saturating_sub(m.swap_free));
            let free = |bytes: i64| size(bytes.max(0) as u64);
            if app.builds {
                let parent = self.project_of(app).filter(|_| app.build_peak.or(app.build_ran_out).is_none());
                let (like, whose) = parent.map_or((app, ""), |p| (p, " of its project"));
                let mut advice = vec!["Build it elsewhere, for example with GitHub Actions, and upload the finished build".into()];
                checks.push(if let Some(had) = like.build_ran_out {
                    // How much it would have needed, nobody knows. Nothing worked out is surer than that it failed.
                    if self.build_limit.is_some() {
                        advice.push("If the server has memory to spare, start Rhino Serve with a higher `--build-memory-mb`".into());
                    }
                    let why = format!("The last build{whose} seems to have run out of memory, at about {}. If nothing changed since, the next one will too.", size(had));
                    (i64::MIN, Verdict { fits: Fits::No, about: About::Build, why, guess: false, advice: more_memory(m, advice) })
                } else {
                    let need = like.build_peak.map_or(Need::guessed(GUESS_BUILD), Need::measured).at_most(self.most(self.build_limit));
                    let text = format!("Building {it} needs {}, and {} of memory is free now.", need.text(), free(free_now));
                    memory_check(m, About::Build, need, free_now, free_swap, text, advice)
                });
            }
            let biggest = self.apps.iter().filter(|a| a.running && a.id != app.id).max_by_key(|a| self.needs(a).high);
            let advice = biggest.map(|a| {
                // No name in the log of a deploy, see `log_warning`.
                let name = if a.name.is_empty() { String::new() } else { format!(", {},", a.name) };
                format!("Stop an app you do not need, or give one a lower limit if it can do with less. The biggest other app{name} needs {}", size(self.needs(a).high))
            });
            let advice = Vec::from_iter(advice);
            checks.push(if app.running {
                // The workers and jobs do not run twice: the old ones are stopped before the new ones start.
                let need = self.needs_besides(app, app.background());
                let text = format!("For a moment the new version runs next to the old one. It needs {}, and {} of memory is free now.", need.text(), free(free_now));
                memory_check(m, About::Memory, need, free_now, free_swap, text, advice)
            } else {
                let (need, left) = (self.needs(app), self.left(m, app.id));
                let it = if new { "A new app" } else { "It" };
                let text = format!("{it} needs {} of memory, and {} is left when all running apps are at their highest.", need.text(), free(left));
                // What is in swap already is in `left`.
                memory_check(m, About::Memory, need, left, usable_swap(m), text, advice)
            });
        } else {
            checks.push(unknown(About::Memory, "The memory of this machine could not be read."));
        }
        checks.push(match self.disk {
            None => unknown(About::Disk, "The free space on the disk could not be read."),
            Some((_, free)) => {
                let releases = |a: &App| a.disk.as_ref().map_or(Vec::new(), |d| d.releases.clone());
                let newest = |a: &App| releases(a).iter().max().map(|r| r.1);
                let need = newest(app).or_else(|| newest(self.project_of(app)?)).map_or(Need::guessed(GUESS_RELEASE), Need::measured);
                // How much more it will take in time. Once as many are there as are kept, each new one
                // replaces an old one, but only after it went live.
                let in_time = KEEP_RELEASES.saturating_sub(releases(app).len()).max(1) as u64 * need.high;
                // A deploy with less than this free is refused, before and after it fetched the code.
                let usable = signed(free) - signed(MIN_FREE_MB * MB);
                let text = format!("A release of {it} takes {} on the disk. {} is free, and {MIN_FREE_MB} MB has to stay free.", need.text(), size(free));
                let (fits, end) = if usable < signed(need.low) {
                    (Fits::No, " That is probably not enough.".to_string())
                } else if usable < signed(need.high) {
                    (Fits::Tight, " That may not be enough.".into())
                } else if usable < signed(in_time) {
                    (Fits::Tight, format!(" That is enough for the next one. Up to {KEEP_RELEASES} are kept, so in time it will take {} more.", size(in_time)))
                } else if usable < signed(in_time + need.high / 2) {
                    // Downloaded packages and what a build leaves behind.
                    (Fits::Tight, " That leaves little room to fetch and build it.".into())
                } else {
                    (Fits::Yes, String::new())
                };
                let advice = if fits == Fits::Yes { Vec::new() } else { vec!["Delete projects, previews or kept folders you no longer need".into(), "Use a bigger disk".into()] };
                (usable - signed(need.high), Verdict { fits, about: About::Disk, why: text + &end, guess: need.guess, advice })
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
        apps_now: n.apps.iter().filter_map(|a| a.now).map(|m| m.bytes).sum(),
        apps_highest: running().map(|a| n.needs(a).high).sum(),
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
            measuring: n.apps.iter().any(|a| a.disk.is_none() && !a.too_many_files),
        }
    });

    let mut notes = Vec::new();
    // A preview has the limit of its project, and no field to set one.
    for app in running().filter(|a| a.limit.is_none() && a.parent.is_none()) {
        let suggestion = n.suggested_limit(app).map_or(String::new(), |limit| {
            let why = if limit == LEAST_LIMIT { "is the least that makes sense" } else { "is about half more than the most it used in 7 days" };
            format!(": {} MB {why}", limit / MB)
        });
        notes.push(format!("{} has no memory limit, so it may use everything and take the other apps down with it. Set one on its page{suggestion}.", app.name));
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
            .map(|a| (a, n.needs(a)))
            .map(|(a, need)| ProjectAnswer {
                id: a.id,
                name: a.name.clone(),
                parent_id: a.parent,
                running: a.running,
                memory_now: a.now.map(|m| m.bytes),
                memory_highest: a.peak.map(|p| p.0),
                measured_secs: a.peak.map_or(0, |p| p.1),
                memory_counted: need.high,
                memory_guess: need.guess,
                memory_limit: a.limit,
                suggested_limit: n.suggested_limit(a),
                build_highest: a.build_peak,
                build_ran_out: a.build_ran_out,
                disk: a.disk.clone(),
                too_many_files: a.too_many_files,
                deploy: n.deploy(a, false),
            })
            .collect(),
        notes,
    }
}

// ---------- measuring ----------

/// Where the memory of a project's builds is kept among the metrics.
fn build_scope(project: i64) -> String {
    format!("b:{project}")
}

/// The same for the last one, if it ran out of memory: how much it had then, not how much it needed.
fn ran_out_scope(project: i64) -> String {
    format!("o:{project}")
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

/// Remember what a build needed that got to its end, or what it had when it ran out of memory. One that
/// failed for another reason may have stopped before it came to the big part.
pub fn record_build(state: &AppState, project: i64, peak: u64, ran_out: bool) {
    // Over before the first look, or nothing measures builds here.
    let measured = peak > 0;
    if ran_out && !measured {
        return;
    }
    let point = MetricPoint { ts: now(), mem_bytes: i64::try_from(peak).ok(), ..Default::default() };
    let record = || {
        state.db.delete_metrics(&ran_out_scope(project))?;
        if !measured {
            return Ok(());
        }
        // The last one counts, so that a build that was made smaller is believed at once.
        let scope = if ran_out { ran_out_scope(project) } else { build_scope(project) };
        state.db.delete_metrics(&scope)?;
        state.db.record_metric(&scope, &point)
    };
    if let Err(e) = record() {
        tracing::warn!("recording the memory of a build of project {project}: {e:#}");
    }
    forget_peaks(state);
}

/// Of a project that is deleted.
pub fn forget_builds(state: &AppState, project: i64) {
    for scope in [build_scope(project), ran_out_scope(project)] {
        let _ = state.db.delete_metrics(&scope);
    }
    forget_peaks(state);
}

/// What `Db::memory_peaks` said, and when. It reads a lot, and a page may ask every few seconds.
pub(crate) type Peaks = std::sync::Mutex<Option<(Instant, HashMap<String, (i64, i64)>)>>;

fn forget_peaks(state: &AppState) {
    *state.peaks.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Up to a minute old, because apps are not measured more often. Everything else is always read anew.
fn peaks(state: &AppState) -> Result<HashMap<String, (i64, i64)>> {
    let mut kept = state.peaks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, peaks)) = kept.as_ref()
        && at.elapsed() < Duration::from_secs(60)
    {
        return Ok(peaks.clone());
    }
    let peaks = state.db.memory_peaks(now() - PEAK_SECS)?;
    *kept = Some((Instant::now(), peaks.clone()));
    Ok(peaks)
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
    let out = tokio::time::timeout(Duration::from_secs(300), run_du(dirs)).await.ok()?.ok()?;
    // It fails for a file that went away meanwhile, and still prints the sums.
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().filter_map(|l| l.split_once('\t')).filter_map(|(kb, dir)| Some((dir.into(), kb.trim().parse::<u64>().ok()? * 1024))).collect())
}

async fn run_du(dirs: &[PathBuf]) -> std::io::Result<std::process::Output> {
    let mut du = tokio::process::Command::new("nice");
    du.args(["-n", "19", "du", "-skx", "--"]).args(dirs).env("LC_ALL", "C").stdin(Stdio::null()).kill_on_drop(true);
    // Not `output()`, which collects the errors too: a line for each file it cannot read or that went
    // away, and an app decides how many those are and how long their names.
    du.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?.wait_with_output().await
}

/// Read what there is to know. Nothing in here takes long: a few small files, a few queries, and for the
/// folders what was measured before.
fn numbers(state: &AppState) -> Result<Numbers> {
    let projects = state.db.list_projects()?;
    let latest = state.db.latest_deploy_per_project()?;
    let current = state.db.deploys_by_ids(&projects.iter().filter_map(|p| p.current_deploy_id).collect::<Vec<_>>())?;
    let peaks = peaks(state)?;
    let peak = |scope: String| peaks.get(&scope).map(|(bytes, since)| (u64::try_from(*bytes).unwrap_or(0), now() - since));
    let folders = state.folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let plan = |d: Option<&Deploy>| serde_json::from_str::<Plan>(d?.plan.as_deref()?).ok();
    let building = state.db.unfinished_deploys()?.into_iter().find(|d| d.status == status::BUILDING);
    let app = |p: &Project| {
        let (latest, current) = (latest.get(&p.id), p.current_deploy_id.and_then(|id| current.get(&id)));
        let new_plan = plan(latest);
        // At the start of a deploy its own plan is not known yet.
        let (planned, uploaded) = (new_plan.is_some(), latest.is_some_and(Deploy::is_upload));
        let build_ran_out = peak(ran_out_scope(p.id)).map(|p| p.0);
        let builds = match new_plan.clone().or_else(|| plan(current)) {
            // Of an upload, only the packages of a Python app are installed here (`uploads::plan`).
            Some(plan) if !planned && uploaded && plan.stack != "python" => false,
            // The live release may have no build. The one that failed after it had.
            _ if !planned && !uploaded && build_ran_out.is_some() => true,
            Some(plan) => plan.install.is_some() || !plan.build.is_empty(),
            None => p.has_repo() && !uploaded,
        };
        // As `deploy::memory_limit`, without asking the database for each preview.
        let settings = projects.iter().find(|s| Some(s.id) == p.parent_id).unwrap_or(p);
        let limit = settings.memory_limit_mb.or_else(|| plan(current).or(new_plan)?.memory_mb);
        let folders = folders.get(&Some(p.id));
        App {
            id: p.id,
            name: p.name.clone(),
            parent: p.parent_id,
            running: current.is_some_and(|d| d.status == status::LIVE),
            builds,
            now: state.runner.project_memory(p.id),
            peak: peak(format!("p:{}", p.id)),
            build_peak: peak(build_scope(p.id)).map(|p| p.0),
            build_ran_out,
            limit: limit.map(|mb| u64::from(mb) * MB),
            disk: folders.and_then(|f| f.1.clone()),
            too_many_files: folders.is_some_and(|f| f.1.is_none()),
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

/// What a deploy's log says at its start, if this one probably does not fit. Without the names of other
/// projects: who may read this log may know nothing of them.
pub fn log_warning(state: &AppState, project: &Project) -> Option<String> {
    let verdict = match numbers(state) {
        Ok(mut numbers) => {
            numbers.apps.iter_mut().for_each(|a| a.name.clear());
            numbers.deploy(numbers.apps.iter().find(|a| a.id == project.id)?, false)
        }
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
                        @if a.projects.iter().any(|p| p.too_many_files) { " Some have too many files to count, and are part of the rest." }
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
                                @else if p.measured_secs < ENOUGH_SECS { div.muted.small.nowrap { "counted as " (size(p.memory_counted)) ", like its project" } }
                                @else if p.measured_secs < 24 * 3600 { div.muted.small.nowrap { "measured for " (p.measured_secs / 3600) " h" } } }
                            td.num { @if let Some(limit) = p.memory_limit { (size(limit)) } @else { (badge("warning", "everything")) } }
                            td.num { (known(p.build_highest)) @if let Some(had) = p.build_ran_out { div.muted.small.nowrap { "ran out at " (size(had)) } } }
                            td.num { @if p.too_many_files { span.muted.small { "too many files to count" } } @else { (known(p.disk.as_ref().map(Sizes::total))) } }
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

    fn used(mb: u64) -> Option<ProjectMemory> {
        Some(ProjectMemory { bytes: mb * MB, ..ProjectMemory::default() })
    }

    /// Uses `now` MB and once used `peak` MB.
    fn app(id: i64, now: u64, peak: u64) -> App {
        App {
            id,
            name: format!("app{id}"),
            running: true,
            builds: true,
            now: used(now),
            peak: Some((peak * MB, WEEK)),
            build_peak: Some(250 * MB),
            limit: Some(512 * MB),
            disk: Some(Sizes { releases: vec![(id, 300 * MB)], ..Sizes::default() }),
            ..App::default()
        }
    }

    /// A server whose system needs 170 MB and Rhino Serve 30 MB. What is called 1 GB has 960 MB.
    fn server(total: u64, swap: u64, apps: Vec<App>) -> Numbers {
        let now: u64 = apps.iter().filter_map(|a| a.now).map(|m| m.bytes).sum();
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
        let change = |mut n: Numbers, change: fn(&mut Numbers)| {
            change(&mut n);
            n
        };
        let with = |f: fn(&mut Numbers)| change(server(960, 0, several(3, 90, 120)), f);
        // The first app is a preview of the second one, and was never deployed.
        let preview = |f: fn(&mut Numbers)| {
            let mut n = server(960, 0, several(3, 90, 120));
            n.apps[0] = App { id: 1, parent: Some(2), builds: true, limit: Some(512 * MB), ..App::default() };
            change(n, f)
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
            ("measured for ten minutes: still a guess", with(|n| { n.apps[0].builds = false; n.apps[0].peak = Some((40 * MB, 600)); n.apps[0].now = used(40) }), Tight, Some((Yes, "75 MB to 150 MB (a guess)"))),
            ("but never more than its limit", with(|n| { n.apps[0].builds = false; n.apps[0].peak = None; n.apps[0].limit = Some(100 * MB) }), Tight, Some((Yes, "90 MB to 100 MB (a guess)"))),
            ("a full disk", with(|n| n.disk = Some((25 * GB, 500 * MB))), No, Some((No, "about 300 MB on the disk. 500 MB is free, and 256 MB has to stay free. That is probably not enough"))),
            ("an almost full disk", with(|n| n.disk = Some((25 * GB, 700 * MB))), Tight, Some((Tight, "enough for the next one. Up to 3 are kept, so in time it will take 600 MB more"))),
            ("the same, and it has all the releases that are kept", with(|n| { n.disk = Some((25 * GB, 700 * MB)); n.apps[0].disk.as_mut().unwrap().releases = vec![(1, GB), (2, GB), (3, 200 * MB)] }), Tight, Some((Yes, ""))),
            ("but hardly more than the release itself", with(|n| { n.disk = Some((25 * GB, 600 * MB)); n.apps[0].disk.as_mut().unwrap().releases = vec![(1, GB), (2, GB), (3, 300 * MB)] }), Tight, Some((Tight, "little room to fetch and build it"))),
            ("only the app runs twice, not its workers", change(server(960, 0, vec![App { builds: false, ..app(1, 390, 400) }]), |n| n.apps[0].now.as_mut().unwrap().background = 300 * MB), Tight, Some((Yes, "It needs about 100 MB, and 370 MB"))),
            ("a build may use its limit once more in swap", change(server(960, 2048, several(1, 120, 120)), |n| n.apps[0].build_peak = Some(830 * MB)), Yes, Some((Tight, "about 830 MB, and 640 MB of memory is free now. It fits only with swap"))),
            ("and so may an app", change(server(960, 2048, vec![App { running: false, builds: false, now: None, ..app(1, 0, 400) }, App { limit: Some(160 * MB), ..app(2, 280, 280) }]), |_| ()), Tight, Some((Tight, "about 400 MB of memory, and 480 MB is left"))),
            ("most of the swap is in use: no room in it for a build", change(server(960, 2048, several(3, 90, 120)), |n| { n.memory.as_mut().unwrap().swap_free -= 600 * MB; n.apps[0].build_peak = Some(560 * MB) }), Tight, Some((No, "about 560 MB, and 490 MB"))),
            ("what is in swap already is only counted once", change(server(960, 256, vec![App { running: false, builds: false, now: None, ..app(1, 0, 500) }, app(2, 90, 120), app(3, 90, 120)]), |n| n.memory.as_mut().unwrap().swap_free -= 200 * MB), Yes, Some((Tight, "about 500 MB of memory, and 320 MB is left when all running apps are at their highest. It fits only with swap"))),
            ("the last build ran out of memory", with(|n| n.apps[0].build_ran_out = Some(300 * MB)), Tight, Some((No, "seems to have run out of memory, at about 300 MB."))),
            ("a preview builds like its project", preview(|n| n.apps[1].build_peak = Some(470 * MB)), Tight, Some((Tight, "Building it needs about 470 MB, and 490 MB"))),
            ("and runs out of memory like it", preview(|n| n.apps[1].build_ran_out = Some(300 * MB)), Tight, Some((No, "The last build of its project seems"))),
            ("but what is known of the preview itself is better", preview(|n| { n.apps[1].build_ran_out = Some(300 * MB); n.apps[0].build_peak = Some(200 * MB) }), Tight, Some((Yes, "Building it needs about 200 MB"))),
            ("it needs as much memory, without workers", preview(|n| { n.apps[0].builds = false; n.apps[1].peak = Some((450 * MB, WEEK)); n.apps[1].now.as_mut().unwrap().background = 50 * MB }), Tight, Some((No, "It needs about 400 MB of memory, and 100 MB is left"))),
            ("and as much of the disk", preview(|n| n.disk = Some((25 * GB, 500 * MB))), No, Some((No, "about 300 MB on the disk"))),
            ("an app in the middle of its deploy does not need that much for good", change(server(960, 0, vec![App { running: false, builds: false, now: None, ..app(1, 0, 400) }, app(2, 240, 120)]), |n| n.apps[1].now.as_mut().unwrap().deploying = true), Yes, Some((Yes, "640 MB is left"))),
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
        assert!(a.notes[0].contains("app3 has no memory limit, so it may use everything") && a.notes[0].contains("Set one on its page: 192 MB is about half more than the most it used"), "{:?}", a.notes);
        let note = |peak: u64, parent: Option<i64>| {
            let mut n = n.clone();
            (n.apps[2].peak, n.apps[2].parent) = (Some((peak * MB, WEEK)), parent);
            work_out(&n).notes.remove(0)
        };
        assert!(note(50, None).contains("128 MB is the least that makes sense"));
        assert!(note(500, None).ends_with("Set one on its page."), "768 MB is more than the system leaves");
        assert!(!note(120, Some(1)).contains("no memory limit"), "a preview has the limit of its project, and no field for one");

        n.apps[2].limit = Some(512 * MB);
        assert!(work_out(&n).notes[0].contains("1.5 GB, more than this server has. That is usual"), "limits are no reason to worry");

        let crowded = work_out(&server(960, 0, several(8, 90, 120))).new_app;
        assert_eq!((crowded.fits, crowded.about), (Fits::No, About::Build));
        let help = crowded.advice.join("\n");
        assert!(help.contains("upload the finished build") && help.contains("--swap 2G") && help.contains("more memory"), "{help}");
        let crowded = work_out(&server(960, 256, vec![App { builds: false, ..app(1, 100, 900) }, app(2, 500, 600)])).projects.remove(0).deploy;
        assert!(crowded.fits == Fits::No && crowded.advice[0].contains("The biggest other app, app2, needs 600 MB") && !crowded.advice.join("").contains("swap"), "{crowded:?}");

        let alone = work_out(&server(960, 0, vec![App { builds: false, ..app(1, 450, 500) }])).projects.remove(0).deploy;
        assert!(alone.fits == Fits::No && !alone.advice.join("").contains("Stop an app"), "there is no other: {alone:?}");

        n.apps[0].disk = None;
        assert!(work_out(&n).disk.unwrap().measuring);
        n.apps[0].too_many_files = true;
        assert!(!work_out(&n).disk.unwrap().measuring, "it gave up");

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

        // The pages and the API say the same. An app is live a moment before its deploy has cleaned up,
        // and until then its folders are left for the next time.
        drop(state.project_lock(p).lock().await);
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
    #[tokio::test]
    async fn a_build_without_enough_memory_is_remembered_until_one_gets_to_its_end() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        *runner.machine.lock().unwrap() = small_server(900);
        *runner.build.lock().unwrap() = Some(450 * MB);
        let state = crate::state::test_state_with_runner(runner.clone());
        let flag = tempfile::NamedTempFile::new().unwrap();
        // As Node.js ends when its heap is full.
        let build = format!("[build]\ncommands = [\"sleep 0.4; test ! -e {} || exit 134\"]\n", flag.path().display());
        let files = repo(&[("index.html", "hi"), ("rhinoserve.toml", &build)]);
        let p = project(&state, "site", &files);
        let known = || { let p = answer(&state).unwrap().projects.remove(0); (p.build_highest, p.build_ran_out, p.deploy.fits) };

        let first = trigger(&state, p, "test").await.unwrap();
        assert!(finished(&state, first).await.error.unwrap().contains("most likely ran out of memory"));
        assert_eq!(known(), (None, Some(450 * MB), Fits::No));
        flag.close().unwrap();
        let second = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, second).await.status, status::LIVE);
        assert!(log_of(&state, p, second).contains("The last build seems to have run out of memory, at about 450 MB."));
        assert_eq!(known(), (Some(450 * MB), None, Fits::Yes), "at once, although the highest numbers are only read once a minute");

        // Apps are not measured more often, so nobody has to read all of that for each page.
        state.db.record_metric(&format!("p:{p}"), &MetricPoint { ts: now(), mem_bytes: Some(1), ..Default::default() }).unwrap();
        assert_eq!(answer(&state).unwrap().projects[0].memory_highest, None);
        state.db.set_memory_limit(p, Some(300)).unwrap();
        assert_eq!(answer(&state).unwrap().projects[0].memory_limit, Some(300 * MB), "what a person changes shows at once");
        record_build(&state, p, MB, true);
        record_build(&state, p, 0, true);
        assert_eq!(known().1, Some(MB), "one that was not measured takes nothing away");
        record_build(&state, p, 90 * MB, false);
        assert_eq!(known().0, Some(90 * MB), "the last build counts, also if it needs less");

        // A way out of a build with too little memory is to have none any more.
        record_build(&state, p, 450 * MB, true);
        std::fs::write(files.path().join("rhinoserve.toml"), "").unwrap();
        let commit = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"]).arg(files.path()).args(["commit", "-q", "-a", "-m", "no build"]).status();
        assert!(commit.unwrap().success());
        let third = trigger(&state, p, "test").await.unwrap();
        assert_eq!(finished(&state, third).await.status, status::LIVE);
        assert_eq!(known().1, None);
        crate::deploy::delete_project(&state, p).await.unwrap();
        assert!(state.db.memory_peaks(0).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_log_warns_without_naming_other_projects() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        *runner.machine.lock().unwrap() = small_server(900);
        *runner.project.lock().unwrap() = Some(ProjectMemory { bytes: 300 * MB, ..ProjectMemory::default() });
        let state = crate::state::test_state_with_runner(runner.clone());
        let files = repo(&[("index.html", "hi")]);
        let (p, other) = (project(&state, "site", &files), project(&state, "secret-plans", &files));
        for id in [p, other] {
            let deploy = trigger(&state, id, "test").await.unwrap();
            assert_eq!(finished(&state, deploy).await.status, status::LIVE);
        }
        *runner.machine.lock().unwrap() = small_server(50);
        let again = trigger(&state, p, "test").await.unwrap();
        finished(&state, again).await;
        let log = log_of(&state, p, again);
        assert!(log.contains("The biggest other app needs 300 MB") && !log.contains("secret-plans"), "{log}");
        let shown = answer(&state).unwrap().projects.into_iter().find(|a| a.id == p).unwrap().deploy;
        assert!(shown.advice[0].contains("The biggest other app, secret-plans, needs 300 MB"), "{shown:?}");
    }

    #[tokio::test]
    async fn what_is_read_about_builds_and_folders() {
        let runner = std::sync::Arc::new(TroubledRunner::default());
        *runner.build.lock().unwrap() = Some(450 * MB);
        let state = crate::state::test_state_with_runner(runner.clone());
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let python = r#"{"stack":"python","install":"pip install -r requirements.txt","build":[],"run":{"kind":"static","dir":".","spa":false},"health":null}"#;
        let live = state.db.create_upload_deploy(p, "main", None, None).unwrap();
        state.db.set_deploy_plan(live, python).unwrap();
        state.db.promote_deploy(p, live).unwrap();
        let first = || numbers(&state).unwrap().apps.remove(0);
        let waiting = state.db.create_upload_deploy(p, "main", None, None).unwrap();
        assert!(first().builds, "the packages of a Python app are installed here");
        state.db.set_deploy_plan(live, &python.replace("python", "node")).unwrap();
        record_build(&state, p, MB, true);
        assert!(!first().builds, "those of any other are in the upload");
        let pushed = state.db.create_deploy(p, "main", "test").unwrap();
        state.db.set_deploy_plan(live, r#"{"stack":"static","install":null,"build":[],"run":{"kind":"static","dir":".","spa":false},"health":null}"#).unwrap();
        assert!(first().builds, "the live release has no build, but the last deploy had one that ran out of memory");
        record_build(&state, p, 0, false);
        assert!(!first().builds);
        state.db.set_deploy_status(pushed, status::FAILED).unwrap();

        assert_eq!(numbers(&state).unwrap().build_now, 0);
        state.db.set_deploy_status(waiting, status::BUILDING).unwrap();
        state.db.create_deploy(p, "main", "test").unwrap();
        assert_eq!(numbers(&state).unwrap().build_now, 450 * MB, "also with a newer deploy waiting");

        assert!(!first().too_many_files);
        state.folders.lock().unwrap().insert(Some(p), (now(), None));
        assert!(first().too_many_files);
    }

    #[tokio::test]
    async fn what_du_complains_about_is_not_collected() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_du(&[dir.path().join("gone"), dir.path().to_path_buf()]).await.unwrap();
        assert!(!out.status.success() && out.stderr.is_empty(), "{out:?}");
        assert!(du(&[dir.path().join("gone"), dir.path().to_path_buf()]).await.unwrap().contains_key(dir.path()));
    }
}
