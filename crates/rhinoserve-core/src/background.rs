//! What a release can have besides the app: folders that are kept between deploys, a command that
//! runs before it goes live, workers and scheduled jobs. Set in `rhinoserve.toml` or on the project
//! page; what a release was deployed with is stored with its plan, so a rollback brings that back.

use crate::cron::Schedule;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_FOLDERS: usize = 20;
const MAX_WORKERS: usize = 10;
const MAX_JOBS: usize = 20;
const MAX_COMMAND: usize = 2000;
/// A day. What takes longer is a worker.
const MAX_MINUTES: u32 = 24 * 60;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Background {
    /// Kept folders, as paths inside the release.
    pub keep: Vec<String>,
    /// Runs once in a new release, before it replaces the live one.
    pub before: Option<String>,
    /// Commands that run as long as the release is live, by name.
    pub workers: BTreeMap<String, String>,
    pub jobs: BTreeMap<String, Job>,
}

impl Background {
    /// Every command in here.
    pub fn commands(&self) -> impl Iterator<Item = &str> {
        self.before.iter().chain(self.workers.values()).chain(self.jobs.values().map(|j| &j.run)).map(String::as_str)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// Cron form: see [`Schedule`].
    pub schedule: String,
    #[serde(default = "utc")]
    pub timezone: String,
    pub run: String,
    #[serde(default = "an_hour")]
    pub timeout_minutes: u32,
}

fn utc() -> String {
    "UTC".into()
}

fn an_hour() -> u32 {
    60
}

/// What the project page says. Each list or command that is not empty replaces that of
/// `rhinoserve.toml`, like the page's other settings do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundSettings {
    pub set: Background,
    /// Branch previews run the workers and jobs too.
    pub previews: bool,
}

/// Why a setting cannot be used: its key in `rhinoserve.toml`, what it is called on the page, and the
/// rest of a sentence that begins with either.
#[derive(Debug, PartialEq, Eq)]
pub struct Problem {
    pub key: String,
    pub what: String,
    pub why: String,
}

impl Problem {
    pub fn in_file(&self) -> String {
        format!("rhinoserve.toml: `{}` {}", self.key, self.why)
    }

    pub fn on_page(&self) -> String {
        format!("{} {}", self.what, self.why)
    }
}

impl Background {
    /// Trim everything and make sure that it can be used. Names and folders end up in paths and unit
    /// names, so this is what keeps them harmless there.
    pub fn checked(mut self) -> Result<Self, Problem> {
        let problem = |key: &str, what: &str, why: String| Problem { key: key.into(), what: what.into(), why };
        let keep = |why: String| problem("storage.keep", "The list of kept folders", why);
        for folder in &mut self.keep {
            *folder = clean_folder(folder).map_err(keep)?;
        }
        self.keep.sort();
        if let Some(pair) = self.keep.windows(2).find(|p| p[0] == p[1]) {
            return Err(keep(format!("has `{}` twice", pair[0])));
        }
        if let Some((inner, outer)) = self.keep.iter().flat_map(|a| self.keep.iter().map(move |b| (a, b))).find(|(a, b)| a.starts_with(&format!("{b}/"))) {
            return Err(keep(format!("has `{inner}`, which is already kept as a part of `{outer}`")));
        }
        if self.keep.len() > MAX_FOLDERS {
            return Err(keep(format!("has more than {MAX_FOLDERS} folders")));
        }

        self.before = match self.before.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(cmd) => Some(command(cmd).map_err(|why| problem("deploy.before", "The command before a deploy", why))?),
        };

        if self.workers.len() > MAX_WORKERS {
            return Err(problem("workers", "The list of workers", format!("has more than {MAX_WORKERS}")));
        }
        for (name, cmd) in &mut self.workers {
            let (key, what) = (format!("workers.{name}"), format!("The worker `{name}`"));
            *cmd = check_name(name).and_then(|()| command(cmd)).map_err(|why| problem(&key, &what, why))?;
        }

        if self.jobs.len() > MAX_JOBS {
            return Err(problem("cron", "The list of jobs", format!("has more than {MAX_JOBS}")));
        }
        for (name, job) in &mut self.jobs {
            let (key, what) = (format!("cron.{name}"), format!("The job `{name}`"));
            check_name(name).map_err(|why| problem(&key, &what, why))?;
            job.run = command(&job.run).map_err(|why| problem(&format!("{key}.run"), &what, why))?;
            for text in [&mut job.schedule, &mut job.timezone] {
                *text = text.trim().to_string();
            }
            job.schedule().map_err(|why| problem(&format!("{key}.schedule"), &format!("The schedule of the job `{name}`"), why))?;
            if !(1..=MAX_MINUTES).contains(&job.timeout_minutes) {
                return Err(problem(&format!("{key}.timeout_minutes"), &format!("The time limit of the job `{name}`"), format!("must be between 1 and {MAX_MINUTES} minutes")));
            }
        }
        Ok(self)
    }

    /// The names of what is set, for logs and the audit trail. Never the commands, which can hold a
    /// token.
    pub fn summary(&self) -> String {
        let names = |what: &str, names: Vec<&str>| (!names.is_empty()).then(|| format!("{what}: {}", names.join(", ")));
        let parts: Vec<String> = [
            names("kept folders", self.keep.iter().map(String::as_str).collect()),
            self.before.as_ref().map(|_| "a command before each deploy".to_string()),
            names("workers", self.workers.keys().map(String::as_str).collect()),
            names("jobs", self.jobs.keys().map(String::as_str).collect()),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() { "nothing".into() } else { parts.join("; ") }
    }
}

impl Job {
    pub fn schedule(&self) -> Result<Schedule, String> {
        Schedule::parse(&self.schedule, &self.timezone)
    }
}

fn check_name(name: &str) -> Result<(), String> {
    let ok = (1..=40).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && name.as_bytes()[0].is_ascii_alphanumeric();
    if ok { Ok(()) } else { Err("needs a name of at most 40 letters, digits, `-` and `_` that begins with a letter or digit".into()) }
}

fn command(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("has no command".into());
    }
    if text.contains('\0') || text.len() > MAX_COMMAND {
        return Err(format!("has a command that is too long (the limit is {MAX_COMMAND} characters); put it in a script"));
    }
    Ok(text.to_string())
}

/// `uploads`, from `./uploads/` too.
fn clean_folder(path: &str) -> Result<String, String> {
    let path = path.trim();
    let clean = path.strip_prefix("./").unwrap_or(path).trim_end_matches('/');
    let harmless = |part: &str| !matches!(part, "" | "." | "..") && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if clean.len() > 200 || !clean.split('/').all(harmless) {
        return Err(format!("has `{path}`. Give the path of a folder inside the project, such as `uploads` or `public/media`, with only letters, digits, `.`, `_` and `-` in its names"));
    }
    Ok(clean.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keep(folders: &[&str]) -> Result<Vec<String>, String> {
        Background { keep: folders.iter().map(|f| f.to_string()).collect(), ..Default::default() }.checked().map(|b| b.keep).map_err(|p| p.in_file())
    }

    #[test]
    fn kept_folders_stay_inside_the_release() {
        assert_eq!(keep(&["./uploads/", " public/media ", ".data", "a", "ab"]).unwrap(), [".data", "a", "ab", "public/media", "uploads"]);
        for bad in ["", ".", "..", "/", "/etc", "../x", "a/../b", "a//b", "a/./b", "a b", "a\nb", "a%b", "é", "a+b", "$HOME", &"x".repeat(201)] {
            let why = keep(&[bad]).unwrap_err();
            assert!(why.starts_with("rhinoserve.toml: `storage.keep` has `"), "{bad}: {why}");
        }
        assert!(keep(&["a", "a/"]).unwrap_err().contains("has `a` twice"));
        assert!(keep(&["a", "a-b", "a/b"]).unwrap_err().contains("`a/b`, which is already kept as a part of `a`"));
    }

    fn job(schedule: &str, minutes: u32) -> Job {
        Job { schedule: schedule.into(), timezone: "UTC".into(), run: " ./x ".into(), timeout_minutes: minutes }
    }

    #[test]
    fn names_commands_and_schedules_are_checked_and_the_key_is_named() {
        let worker = |name: &str, cmd: &str| Background { workers: [(name.to_string(), cmd.to_string())].into(), ..Default::default() }.checked();
        assert_eq!(worker("queue_1", " node w.js ").unwrap().workers["queue_1"], "node w.js");
        for bad in ["", "a b", "a/b", "-a", "a*", "a.service", &"x".repeat(41)] {
            assert!(worker(bad, "x").unwrap_err().why.contains("needs a name"), "{bad}");
        }
        assert_eq!(worker("queue", " ").unwrap_err().in_file(), "rhinoserve.toml: `workers.queue` has no command");
        assert!(worker("queue", "a\0b").is_err() && worker("queue", &"x".repeat(2001)).is_err());

        let jobs = |name: &str, job: Job| Background { jobs: [(name.to_string(), job)].into(), ..Default::default() }.checked();
        assert_eq!(jobs("nightly", job(" 0 3 * * * ", 60)).unwrap().jobs["nightly"], Job { run: "./x".into(), ..job("0 3 * * *", 60) });
        let why = jobs("nightly", job("hourly", 60)).unwrap_err();
        assert!(why.in_file().starts_with("rhinoserve.toml: `cron.nightly.schedule` needs five fields"), "{}", why.in_file());
        assert!(why.on_page().starts_with("The schedule of the job `nightly` needs five fields"), "{}", why.on_page());
        for minutes in [0, 1441] {
            assert_eq!(jobs("nightly", job("0 3 * * *", minutes)).unwrap_err().key, "cron.nightly.timeout_minutes");
        }
        assert_eq!(Background { before: Some("  ".into()), ..Default::default() }.checked().unwrap(), Background::default());
    }

    #[test]
    fn the_summary_names_things_without_their_commands() {
        let b = Background {
            keep: vec!["data".into()],
            before: Some("migrate --token s3cret".into()),
            workers: [("queue".to_string(), "w s3cret".to_string())].into(),
            jobs: [("nightly".to_string(), job("0 3 * * *", 60))].into(),
        };
        assert_eq!(b.summary(), "kept folders: data; a command before each deploy; workers: queue; jobs: nightly");
        assert_eq!(Background::default().summary(), "nothing");
    }
}
