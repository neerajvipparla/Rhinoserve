//! `rhinoserve.toml`: the optional per-repo config. Milestone 2 reads a subset of the schema in
//! docs/DESIGN.md; keys that are designed but not built yet produce a warning, not an error.

use crate::background::{Background, Job};
use crate::models::RateLimit;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    pub app: AppConfig,
    pub build: BuildConfig,
    #[serde(rename = "static")]
    pub static_site: StaticConfig,
    pub storage: StorageConfig,
    pub deploy: DeployConfig,
    pub workers: BTreeMap<String, String>,
    pub cron: BTreeMap<String, Job>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub start: Option<String>,
    pub health: Option<String>,
    pub rate_limit: Option<RateLimitConfig>,
    pub memory: Option<MemoryConfig>,
}

/// The limit a new project starts with. Enough for a typical web app, small enough that one with a
/// leak cannot take the others down.
pub const DEFAULT_MEMORY_MB: u32 = 512;

/// Less than this and nothing starts; more than this is a typing mistake.
const MEMORY_MB: std::ops::RangeInclusive<u64> = 32..=1_048_576;

/// A memory limit as people write it: `512`, `512M`, `512 MB`, `1G`. A bare number is MB.
pub fn parse_memory_mb(text: &str) -> Result<u32, String> {
    let text = text.trim().to_ascii_uppercase();
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let per_unit = match text[digits.len()..].trim() {
        "" | "M" | "MB" => Some(1),
        "G" | "GB" => Some(1024),
        _ => None,
    };
    per_unit
        .and_then(|unit| digits.parse::<u64>().ok()?.checked_mul(unit))
        .filter(|mb| MEMORY_MB.contains(mb))
        .and_then(|mb| u32::try_from(mb).ok())
        .ok_or_else(|| format!("must be a whole number of MB between {} and {}, for example 512", MEMORY_MB.start(), MEMORY_MB.end()))
}

/// `app.memory`: a number of MB, or text such as `"512M"`.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, expecting = "app.memory must be a size such as \"512M\"")]
pub enum MemoryConfig {
    Mb(u32),
    Text(String),
}

impl MemoryConfig {
    pub fn resolve(&self) -> Result<u32, String> {
        let text = match self {
            Self::Mb(mb) => mb.to_string(),
            Self::Text(text) => text.clone(),
        };
        parse_memory_mb(&text).map_err(|e| format!("rhinoserve.toml: app.memory {e}"))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct RateLimitConfig {
    pub requests_per_second: u32,
    /// Defaults to twice the rate.
    pub burst: Option<u32>,
}

impl RateLimitConfig {
    pub fn resolve(&self) -> Result<RateLimit, String> {
        if self.requests_per_second == 0 || self.requests_per_second > 1_000_000 {
            return Err("app.rate_limit.requests_per_second must be between 1 and 1000000".into());
        }
        let burst = self.burst.unwrap_or(self.requests_per_second.saturating_mul(2));
        if burst == 0 {
            return Err("app.rate_limit.burst must be at least 1".into());
        }
        Ok(RateLimit { requests_per_second: self.requests_per_second, burst })
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BuildConfig {
    pub install: Option<String>,
    pub commands: Option<Vec<String>>,
}

/// Build and start overrides set on the project page. They win over `rhinoserve.toml` and over what
/// stack detection would pick; `None` leaves the other source in charge.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOverrides {
    /// Runs once before the build commands (for example `npm ci`). `true` skips it.
    pub install: Option<String>,
    /// One command per line, run in order. Replaces the detected build steps.
    pub build: Option<String>,
    /// How the app is started. It must listen on `$PORT`.
    pub start: Option<String>,
    /// A path such as `/healthz` that answers 2xx/3xx/4xx when the app is up.
    pub health: Option<String>,
}

const MAX_COMMAND: usize = 2000;
const MAX_BUILD_LINES: usize = 20;

impl CommandOverrides {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The names of the fields that are set, for logs and the audit trail (never their content,
    /// which may contain a token).
    pub fn set_fields(&self) -> Vec<&'static str> {
        [("install", &self.install), ("build", &self.build), ("start", &self.start), ("health", &self.health)]
            .into_iter()
            .filter(|(_, v)| v.as_ref().is_some_and(|s| !s.trim().is_empty()))
            .map(|(n, _)| n)
            .collect()
    }

    /// Check and normalise what a form submitted. Blank fields become `None`.
    pub fn validate(install: &str, build: &str, start: &str, health: &str) -> Result<Self, String> {
        let single = |label: &str, v: &str| -> Result<Option<String>, String> {
            let v = v.trim();
            if v.is_empty() {
                return Ok(None);
            }
            if v.contains(['\n', '\r', '\0']) {
                return Err(format!("{label} must be a single line"));
            }
            if v.len() > MAX_COMMAND {
                return Err(format!("{label} is too long (the limit is {MAX_COMMAND} characters)"));
            }
            Ok(Some(v.to_string()))
        };
        let lines: Vec<&str> = build.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        if lines.len() > MAX_BUILD_LINES {
            return Err(format!("at most {MAX_BUILD_LINES} build commands; put the rest in a script"));
        }
        if lines.iter().any(|l| l.len() > MAX_COMMAND || l.contains('\0')) {
            return Err(format!("a build command is too long (the limit is {MAX_COMMAND} characters)"));
        }
        let health = single("the health check path", health)?;
        if health.as_deref().is_some_and(|h| !h.starts_with('/') || h.contains(char::is_whitespace)) {
            return Err("the health check path must start with / and contain no spaces".into());
        }
        Ok(Self {
            install: single("the install command", install)?,
            build: (!lines.is_empty()).then(|| lines.join("\n")),
            start: single("the start command", start)?,
            health,
        })
    }
}

impl ProjectConfig {
    /// Kept folders, the command before a deploy, workers and jobs.
    pub fn background(&self) -> Result<Background, String> {
        let all = Background { keep: self.storage.keep.clone(), before: self.deploy.before.clone(), workers: self.workers.clone(), jobs: self.cron.clone() };
        all.checked().map_err(|p| p.in_file())
    }

    /// Apply the project page's overrides on top of what `rhinoserve.toml` said.
    pub fn apply_overrides(&mut self, o: &CommandOverrides) {
        if let Some(install) = &o.install {
            self.build.install = Some(install.clone());
        }
        if let Some(build) = &o.build {
            self.build.commands = Some(build.lines().map(str::to_string).collect());
        }
        if let Some(start) = &o.start {
            self.app.start = Some(start.clone());
        }
        if let Some(health) = &o.health {
            self.app.health = Some(health.clone());
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct StaticConfig {
    pub dir: Option<String>,
    pub spa: bool,
}

/// Folders that are kept between deploys.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub keep: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DeployConfig {
    /// Runs in the new release before it goes live, such as database migrations.
    pub before: Option<String>,
}

const IMPLEMENTED: &[&str] = &[
    "app.start",
    "app.health",
    "app.memory",
    "app.rate_limit.requests_per_second",
    "app.rate_limit.burst",
    "build.install",
    "build.commands",
    "static.dir",
    "static.spa",
    "storage.keep",
    "deploy.before",
    "workers",
    "cron", // an unknown key in a job is an error: it could be a misspelled time zone
];

/// Keys from the design doc that a later milestone will honour.
const PLANNED: &[&str] = &[
    "domains",
    "app.port",
];

/// Parse `rhinoserve.toml` text. Returns the config plus human-readable warnings.
pub fn parse(text: &str) -> Result<(ProjectConfig, Vec<String>), String> {
    let value: toml::Value = toml::from_str(text).map_err(|e| format!("rhinoserve.toml: {e}"))?;
    let cfg: ProjectConfig = value
        .clone()
        .try_into()
        .map_err(|e| format!("rhinoserve.toml: {e}"))?;
    let mut warnings = Vec::new();
    if let toml::Value::Table(top) = &value {
        for (k, v) in top {
            collect(k, v, &mut warnings);
        }
    }
    Ok((cfg, warnings))
}

fn collect(path: &str, value: &toml::Value, out: &mut Vec<String>) {
    if IMPLEMENTED.contains(&path) {
        return;
    }
    if PLANNED.iter().any(|p| path == *p || path.starts_with(&format!("{p}."))) {
        out.push(format!("rhinoserve.toml: `{path}` is not supported yet and was ignored"));
        return;
    }
    // A table that contains implemented keys is fine; recurse. Anything else is unknown.
    if let toml::Value::Table(t) = value {
        let is_parent = IMPLEMENTED
            .iter()
            .any(|p| p.starts_with(&format!("{path}.")));
        if is_parent {
            for (k, v) in t {
                collect(&format!("{path}.{k}"), v, out);
            }
            return;
        }
    }
    out.push(format!("rhinoserve.toml: unknown key `{path}` was ignored"));
}

/// Parse a project's `KEY=VALUE` env text. Blank lines and `#` comments are skipped; invalid
/// lines are returned as errors so the settings form can reject them.
pub fn parse_env(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {}: expected KEY=VALUE", i + 1))?;
        let key = key.trim();
        let valid = !key.is_empty()
            && !key.starts_with(|c: char| c.is_ascii_digit())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(format!("line {}: invalid variable name `{key}`", i + 1));
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_keys_without_warnings() {
        let (cfg, warns) = parse(
            r#"
            [app]
            start = "./run"
            health = "/healthz"
            [build]
            commands = ["make"]
            [static]
            dir = "public"
            spa = true
            "#,
        )
        .unwrap();
        assert_eq!(cfg.app.start.as_deref(), Some("./run"));
        assert_eq!(cfg.build.commands.as_deref(), Some(&["make".to_string()][..]));
        assert!(cfg.static_site.spa);
        assert!(warns.is_empty(), "{warns:?}");
    }

    #[test]
    fn warns_on_planned_and_unknown_keys() {
        let (_, warns) = parse(
            r#"
            domains = ["a.example.com"]
            [app]
            port = 3000
            bogus = 1
            [storage]
            size = "1G"
            "#,
        )
        .unwrap();
        assert_eq!(warns.len(), 4, "{warns:?}");
        assert!(warns.iter().any(|w| w.contains("`domains`") && w.contains("not supported yet")));
        assert!(warns.iter().any(|w| w.contains("`app.bogus`") && w.contains("unknown")));
    }

    #[test]
    fn reads_kept_folders_workers_jobs_and_the_command_before_a_deploy() {
        let (cfg, warns) = parse(
            r#"
            [storage]
            keep = ["uploads", "data/"]
            [deploy]
            before = "npm run migrate"
            [workers]
            queue = "node worker.js"
            [cron.nightly]
            schedule = "0 3 * * *"
            timezone = "Europe/Berlin"
            run = "node nightly.js"
            timeout_minutes = 5
            [cron.hourly]
            schedule = "0 * * * *"
            run = "./tidy"
            "#,
        )
        .unwrap();
        assert!(warns.is_empty(), "{warns:?}");
        let b = cfg.background().unwrap();
        assert_eq!(b.keep, ["data", "uploads"]);
        assert_eq!(b.before.as_deref(), Some("npm run migrate"));
        assert_eq!(b.workers["queue"], "node worker.js");
        assert_eq!((b.jobs["nightly"].timezone.as_str(), b.jobs["nightly"].timeout_minutes), ("Europe/Berlin", 5));
        assert_eq!((b.jobs["hourly"].timezone.as_str(), b.jobs["hourly"].timeout_minutes), ("UTC", 60));

        for (text, want) in [
            ("[cron.nightly]\nschedule = \"0 3 * * *\"\n", "run"),
            ("[cron.nightly]\nschedule = \"0 3 * * *\"\nrun = \"x\"\ntimezome = \"UTC\"\n", "timezome"),
            ("[workers]\nqueue = 3\n", "queue"),
            ("[storage]\nkeep = \"uploads\"\n", "keep"),
        ] {
            let why = parse(text).unwrap_err();
            assert!(why.contains(want), "{text}: {why}");
        }
        let (cfg, _) = parse("[storage]\nkeep = [\"../x\"]\n").unwrap();
        assert!(cfg.background().unwrap_err().starts_with("rhinoserve.toml: `storage.keep`"));
    }

    #[test]
    fn resolves_rate_limits() {
        let (cfg, warns) = parse("[app.rate_limit]\nrequests_per_second = 50\n").unwrap();
        assert!(warns.is_empty(), "{warns:?}");
        let rl = cfg.app.rate_limit.unwrap().resolve().unwrap();
        assert_eq!((rl.requests_per_second, rl.burst), (50, 100));

        let (cfg, _) = parse("[app.rate_limit]\nrequests_per_second = 5\nburst = 7\n").unwrap();
        assert_eq!(cfg.app.rate_limit.unwrap().resolve().unwrap().burst, 7);

        let (cfg, _) = parse("[app.rate_limit]\nrequests_per_second = 0\n").unwrap();
        assert!(cfg.app.rate_limit.unwrap().resolve().is_err());
        let (_, warns) = parse("[app.rate_limit]\nrequests_per_second = 5\nkey = \"ip\"\n").unwrap();
        assert_eq!(warns.len(), 1, "{warns:?}");
    }

    #[test]
    fn memory_limits_are_read_as_people_write_them() {
        for (text, mb) in [("512", 512), (" 512 MB ", 512), ("256m", 256), ("1G", 1024), ("2gb", 2048)] {
            assert_eq!(parse_memory_mb(text), Ok(mb), "{text}");
        }
        for bad in ["", "M", "abc", "-5", "1.5G", "31", "0", "512K", "1048577", "99999999999999999999", "5 5", "9999999999G", "512é"] {
            assert!(parse_memory_mb(bad).unwrap_err().contains("whole number of MB"), "{bad}");
        }
        let memory = |text: &str| {
            let (cfg, warns) = parse(text).unwrap();
            assert!(warns.is_empty(), "{warns:?}");
            cfg.app.memory.unwrap().resolve()
        };
        assert_eq!(memory("[app]\nmemory = 300\n"), Ok(300));
        assert_eq!(memory("[app]\nmemory = \"1G\"\n"), Ok(1024));
        assert!(memory("[app]\nmemory = \"lots\"\n").unwrap_err().contains("app.memory must be"));
        assert!(parse("[app]\nmemory = -1\n").unwrap_err().contains("app.memory must be a size"));
    }

    #[test]
    fn rejects_bad_toml_and_types() {
        assert!(parse("[app").is_err());
        assert!(parse("[app]\nstart = 3").is_err());
    }

    #[test]
    fn parses_env() {
        let env = parse_env("# c\nA=1\n\nB = \"two words\"\nC='x'\n").unwrap();
        assert_eq!(
            env,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "x".into())
            ]
        );
        assert!(parse_env("nope").is_err());
        assert!(parse_env("1A=2").is_err());
    }
    #[test]
    fn project_overrides_win_over_rhinoserve_toml_and_blank_ones_do_not() {
        let (mut cfg, _) = parse("[app]\nstart = \"node a.js\"\nhealth = \"/old\"\n[build]\ncommands = [\"make\"]\n").unwrap();
        let o = CommandOverrides::validate("  ", "go build -o app .\n\n# comment\n chmod +x app ", "./app", "").unwrap();
        assert_eq!(o.install, None);
        assert_eq!(o.build.as_deref(), Some("go build -o app .\nchmod +x app"), "blank lines and comments are dropped");
        cfg.apply_overrides(&o);
        assert_eq!(cfg.build.commands, Some(vec!["go build -o app .".to_string(), "chmod +x app".to_string()]));
        assert_eq!(cfg.app.start.as_deref(), Some("./app"));
        assert_eq!(cfg.app.health.as_deref(), Some("/old"), "an unset override leaves rhinoserve.toml in charge");
        assert_eq!(o.set_fields(), vec!["build", "start"]);
        assert!(CommandOverrides::default().is_empty() && !o.is_empty());
    }

    #[test]
    fn bad_command_input_is_refused_with_a_reason() {
        let v = CommandOverrides::validate;
        assert!(v("", "", "node a.js\nrm -rf /", "").unwrap_err().contains("single line"));
        assert!(v("", "", &"x".repeat(3000), "").unwrap_err().contains("too long"));
        assert!(v("", &"make\n".repeat(25), "", "").unwrap_err().contains("at most 20"));
        assert!(v("", "", "", "healthz").unwrap_err().contains("start with /"));
        assert!(v("", "", "", "/a b").is_err());
        assert!(v("", "", "ok\0bad", "").is_err(), "NUL bytes are refused");
        assert_eq!(v("", "", "", "").unwrap(), CommandOverrides::default());
    }
}
