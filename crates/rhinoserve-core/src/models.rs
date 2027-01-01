use serde::{Deserialize, Serialize};

pub mod status {
    pub const QUEUED: &str = "queued";
    pub const CLONING: &str = "cloning";
    pub const BUILDING: &str = "building";
    pub const STARTING: &str = "starting";
    pub const LIVE: &str = "live";
    pub const SUPERSEDED: &str = "superseded";
    pub const FAILED: &str = "failed";
    pub const STOPPED: &str = "stopped";
    /// Abandoned by the user while it was still being built or started.
    pub const CANCELLED: &str = "cancelled";

    /// In-flight states: the deploy task is (or should be) running.
    pub fn is_active(s: &str) -> bool {
        matches!(s, QUEUED | CLONING | BUILDING | STARTING)
    }

    /// The log for this deploy will not grow any more.
    pub fn is_terminal(s: &str) -> bool {
        matches!(s, LIVE | SUPERSEDED | FAILED | STOPPED | CANCELLED)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct User {
    pub id: i64,
    pub username: String,
}

/// A user's two-factor setup. Deliberately not `Debug` or `Serialize`.
pub struct TwoFactor {
    /// The shared secret, as hex.
    pub secret: String,
    /// Unused recovery codes.
    pub codes_left: i64,
}

/// An API token as its owner sees it. The token itself is shown once and only its hash is kept.
#[derive(Clone, Debug, Serialize)]
pub struct ApiToken {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    /// The one project (with its previews) it is for. `None`: everything.
    pub project_id: Option<i64>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    /// To the minute.
    pub last_used_at: Option<i64>,
}

fn redacted<S: serde::Serializer>(url: &str, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&crate::util::redact_url(url))
}

#[derive(Clone, Debug, Serialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    /// May hold a password if it was saved before those were refused: show it with
    /// [`crate::util::redact_url`], as the JSON API does. Empty for a project that only receives
    /// uploads: ask [`has_repo`](Self::has_repo).
    #[serde(serialize_with = "redacted")]
    pub repo_url: String,
    pub branch: String,
    pub auto_deploy: bool,
    /// `KEY=VALUE` lines. Encrypted in the database, like the other secrets here.
    #[serde(skip)]
    pub env: String,
    pub current_deploy_id: Option<i64>,
    pub created_at: i64,
    /// HMAC key for GitHub webhooks. Never serialized: it must not leave through the JSON API.
    #[serde(skip)]
    pub webhook_secret: Option<String>,
    /// Set on a branch preview: the production project it belongs to.
    pub parent_id: Option<i64>,
    pub previews_enabled: bool,
    /// Previews are served at `<label>.<preview_domain>`.
    pub preview_domain: Option<String>,
    pub max_previews: u32,
    /// Variables every preview gets (and, if enabled, on top of production's).
    #[serde(skip)]
    pub preview_env: String,
    /// Also give previews the production variables. Off by default: a preview runs whatever
    /// anyone pushed to a branch and must not see production secrets unless asked to.
    pub preview_inherit_env: bool,
    /// Doppler service token: this project's variables are fetched from Doppler at deploy time.
    /// Never serialized.
    #[serde(skip)]
    pub doppler_token: Option<String>,
    /// A separate Doppler service token for this project's branch previews (a different Doppler
    /// config), so previews never need the production token.
    #[serde(skip)]
    pub doppler_preview_token: Option<String>,
    /// Overrides set on the project page for how it is built and run. `None` means "whatever
    /// `rhinoserve.toml` or stack detection says". A project's own beat the repository's.
    pub install_command: Option<String>,
    /// One command per line.
    pub build_commands: Option<String>,
    pub start_command: Option<String>,
    pub health_path: Option<String>,
    /// A fixed port the proxy listens on for this project, whatever the host. `None`: host routing only.
    pub public_port: Option<u16>,
    /// The most memory the app may use. `None`: what `rhinoserve.toml` says, or no limit. A preview
    /// has none of its own and uses its parent's.
    pub memory_limit_mb: Option<u32>,
    /// Kept folders, workers and so on, as set on the project page. A preview uses its parent's.
    pub background: crate::background::BackgroundSettings,
    /// The private half of the project's own SSH key. `None`: the server's own SSH setup is used.
    /// Like the next two, a preview has none of its own and uses its parent's.
    #[serde(skip)]
    pub deploy_key: Option<String>,
    pub deploy_key_public: Option<String>,
    /// `known_hosts` lines of Git hosts that were trusted the first time.
    #[serde(skip)]
    pub repo_host_keys: Option<String>,
    /// Why one of the secrets above could not be decrypted, if so. They are then left out, which is
    /// not the same as being empty: see [`secrets_ok`](Self::secrets_ok).
    #[serde(skip)]
    pub unreadable: Option<String>,
}

impl Project {
    /// `false` for a project that only receives builds made elsewhere. There is then nothing to
    /// fetch: no "Deploy" button, no automatic deploys and no previews.
    pub fn has_repo(&self) -> bool {
        !self.repo_url.is_empty()
    }

    /// An error if one of this project's secrets could not be decrypted. The lists of projects
    /// include such a project, so that one damaged value does not take the others down with it:
    /// call this before using the secrets of a project from a list. `get_project` has done so.
    pub fn secrets_ok(&self) -> crate::sql::Result<()> {
        match &self.unreadable {
            Some(why) => Err(crate::sql::SqlError::Unreadable(why.clone())),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub ts: i64,
    pub ok: bool,
    pub status: Option<u16>,
    pub latency_ms: Option<u32>,
}

/// One metrics sample (or a 15-minute average of several). Fields a scope does not measure,
/// and values that could not be measured, are `None`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MetricPoint {
    pub ts: i64,
    pub cpu: Option<f64>,
    pub mem_bytes: Option<i64>,
    pub load_pct: Option<f64>,
    pub mem_pct: Option<f64>,
    pub disk_pct: Option<f64>,
    /// Requests in the interval this point covers, and their status classes.
    pub req: Option<i64>,
    pub s2xx: Option<i64>,
    pub s3xx: Option<i64>,
    pub s4xx: Option<i64>,
    pub s5xx: Option<i64>,
    /// 429s sent by the rate limiter (also counted in `s4xx`).
    pub limited: Option<i64>,
    pub bytes_out: Option<i64>,
    /// Seconds the counts cover, so a rate is `req / span_s` whatever the sampling interval.
    pub span_s: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
}

/// A project's request totals over a window, for the dashboard.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RequestTotals {
    pub scope: String,
    pub req: i64,
    pub s2xx: i64,
    pub s3xx: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    pub limited: i64,
    pub bytes_out: i64,
    pub span_s: f64,
    /// The worst 1-minute p95 in the window.
    pub worst_p95_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Alert {
    pub id: i64,
    /// `down`, `cpu_high`, `memory_high`, `disk_high`.
    pub kind: String,
    /// `p:<project id>` or `host`.
    pub scope: String,
    pub project_id: Option<i64>,
    pub message: String,
    /// `firing` or `resolved`.
    pub state: String,
    pub started_at: i64,
    pub resolved_at: Option<i64>,
    pub last_delivery_error: Option<String>,
}

/// One line of the audit log. `detail` never holds variable values, secrets or webhook URLs.
#[derive(Clone, Debug, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub ts: i64,
    /// A username, or `webhook`, `poller` or `system` for automatic actions.
    pub actor: String,
    pub ip: String,
    pub action: String,
    pub target: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Deploy {
    pub id: i64,
    pub project_id: i64,
    pub branch: String,
    pub commit_sha: Option<String>,
    pub status: String,
    pub port: Option<u16>,
    pub pid: Option<u32>,
    pub error: Option<String>,
    #[serde(skip)]
    pub plan: Option<String>,
    pub source: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// The first line of it.
    pub commit_message: Option<String>,
}

impl Deploy {
    /// The `source` of a deploy whose files were uploaded rather than fetched.
    pub const UPLOAD: &str = "upload";

    pub fn is_upload(&self) -> bool {
        self.source == Self::UPLOAD
    }

    /// Taken down by the user rather than by a failure. A relaunch that failed after a restart
    /// is also `stopped`, but records why, so only this one stays down across restarts.
    pub fn stopped_on_purpose(&self) -> bool {
        self.status == status::STOPPED && self.error.is_none()
    }
}

/// What to run for a release. Serialized into `deploys.plan` so a release can be
/// restarted after rhinoserve restarts without re-detecting the stack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunKind {
    Command { cmd: String },
    Static { dir: String, spa: bool },
}

/// Per-client-IP token bucket applied by the proxy to one project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimit {
    pub requests_per_second: u32,
    pub burst: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub stack: String,
    pub install: Option<String>,
    pub build: Vec<String>,
    pub run: RunKind,
    /// Custom health path. `None` means any answer to `GET /` other than 502-504.
    pub health: Option<String>,
    /// `#[serde(default)]`: plans stored before milestone 3 have no such field.
    #[serde(default)]
    pub rate_limit: Option<RateLimit>,
    /// `app.memory`, in MB. The project's own setting wins.
    #[serde(default)]
    pub memory_mb: Option<u32>,
    /// Folders that go in front of `PATH`, for builds and for the app: the exact tools this release
    /// was built with, and folders of its own (relative to the release). Pruning keeps every tool
    /// that a release which can still be started has in here.
    #[serde(default)]
    pub path: Vec<String>,
}

/// One run of a scheduled job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JobRun {
    pub id: i64,
    pub project_id: i64,
    /// The release it ran in.
    pub deploy_id: i64,
    pub job: String,
    /// When its schedule asked for it. `None`: someone pressed "Run now".
    pub due: Option<i64>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// `None` while it runs.
    pub ok: Option<bool>,
    /// Why it failed.
    pub detail: Option<String>,
    /// How often it was due again while it was still running.
    pub skipped: i64,
}

/// What one route of a project did in one sampling interval.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RouteSample {
    pub route: String,
    pub ts: i64,
    pub span_s: f64,
    pub req: i64,
    pub s2xx: i64,
    pub s3xx: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    pub limited: i64,
    pub upstream_errors: i64,
    pub bytes_out: i64,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
}

/// One route's totals over a window. "Served" is a 2xx or 3xx; "not served" is what the rate
/// limiter refused (`limited`) plus 5xx (`s5xx`, which includes `upstream_errors`); every other 4xx
/// is the client's error (`client_errors`, a 404 for instance).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct RouteTotals {
    pub route: String,
    pub req: i64,
    pub served: i64,
    pub client_errors: i64,
    pub limited: i64,
    pub s5xx: i64,
    pub upstream_errors: i64,
    pub bytes_out: i64,
    /// Request-weighted mean of the intervals' medians.
    pub p50_ms: Option<f64>,
    /// The worst interval p95 in the window.
    pub p95_ms: Option<f64>,
}
