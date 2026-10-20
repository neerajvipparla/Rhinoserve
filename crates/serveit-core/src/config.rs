//! `serveit.toml`: the optional per-repo config. Milestone 2 reads a subset of the schema in
//! docs/DESIGN.md; keys that are designed but not built yet produce a warning, not an error.

use crate::models::RateLimit;
use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    pub app: AppConfig,
    pub build: BuildConfig,
    #[serde(rename = "static")]
    pub static_site: StaticConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub start: Option<String>,
    pub health: Option<String>,
    pub rate_limit: Option<RateLimitConfig>,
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

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct StaticConfig {
    pub dir: Option<String>,
    pub spa: bool,
}

const IMPLEMENTED: &[&str] = &[
    "app.start",
    "app.health",
    "app.rate_limit.requests_per_second",
    "app.rate_limit.burst",
    "build.install",
    "build.commands",
    "static.dir",
    "static.spa",
];

/// Keys from the design doc that a later milestone will honour.
const PLANNED: &[&str] = &[
    "domains",
    "app.memory",
    "app.port",
    "workers",
    "cron",
    "storage",
];

/// Parse `serveit.toml` text. Returns the config plus human-readable warnings.
pub fn parse(text: &str) -> Result<(ProjectConfig, Vec<String>), String> {
    let value: toml::Value = toml::from_str(text).map_err(|e| format!("serveit.toml: {e}"))?;
    let cfg: ProjectConfig = value
        .clone()
        .try_into()
        .map_err(|e| format!("serveit.toml: {e}"))?;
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
        out.push(format!("serveit.toml: `{path}` is not supported yet and was ignored"));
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
    out.push(format!("serveit.toml: unknown key `{path}` was ignored"));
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
            memory = "512M"
            bogus = 1
            [cron.nightly]
            run = "x"
            "#,
        )
        .unwrap();
        assert_eq!(warns.len(), 4, "{warns:?}");
        assert!(warns.iter().any(|w| w.contains("`domains`") && w.contains("not supported yet")));
        assert!(warns.iter().any(|w| w.contains("`app.bogus`") && w.contains("unknown")));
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
}
