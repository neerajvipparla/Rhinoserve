//! Alerts: who is told, what they are told, and how.
//!
//! Delivery is one signed JSON POST to a webhook URL (Slack, Discord and generic receivers all
//! accept it: the body carries both `text` and `content`). Email is not built yet; it needs TLS,
//! which arrives with the ACME work in milestone 6.
//!
//! The webhook URL is itself a secret (a Slack URL grants posting rights) and build scripts run
//! as an unprivileged user that can read other processes' command lines, so it never goes in
//! argv: curl reads it, and the signature header, from a 0600 config file that is deleted right
//! after, and the body arrives on stdin.

use crate::state::AppState;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use rhinoserve_core::auth::{new_token, sign_webhook};
use rhinoserve_core::db::Db;
use rhinoserve_core::models::Alert;
use rhinoserve_core::sql::SqlError;
use rhinoserve_core::util::now;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const K_URL: &str = "alert_webhook_url";
pub const K_SECRET: &str = "alert_webhook_secret";
pub const K_CPU: &str = "alert_cpu_pct";
pub const K_MEM: &str = "alert_mem_pct";
pub const K_DISK: &str = "alert_disk_pct";
pub const K_NOTIFY_LIVE: &str = "alert_notify_live";
pub const K_DOWN_CHECKS: &str = "alert_down_checks";

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct AlertSettings {
    /// Where to deliver. `None` turns delivery off (alerts are still recorded).
    pub url: Option<String>,
    /// HMAC key for the `X-Rhinoserve-Signature-256` header. Encrypted in the database.
    pub secret: String,
    /// Why nothing can be delivered although there is an address: it or the key cannot be decrypted,
    /// or there is no key to sign with. That must not keep alerts from being raised and shown.
    pub unreadable: Option<String>,
    pub cpu_pct: f64,
    pub mem_pct: f64,
    pub disk_pct: f64,
    /// Also tell the webhook about successful deploys.
    pub notify_live: bool,
    /// Consecutive failed checks before a project counts as down.
    pub down_checks: u32,
}

impl AlertSettings {
    pub fn load(db: &Db) -> Result<Self> {
        let num = |key: &str, default: f64| -> Result<f64> {
            Ok(db.get_setting(key)?.and_then(|v| v.parse().ok()).unwrap_or(default))
        };
        let secret = |key: &str| match db.get_setting(key) {
            Err(e) => match e.downcast_ref() {
                Some(SqlError::Unreadable(why)) => Ok(Err(why.clone())),
                _ => Err(e),
            },
            Ok(v) => Ok(Ok(v.filter(|v| !v.is_empty()))),
        };
        let (url, key) = (secret(K_URL)?, secret(K_SECRET)?);
        let unreadable = match (&url, &key) {
            (Err(why), _) | (Ok(Some(_)), Err(why)) => Some(why.clone()),
            // Signed with an empty key, anyone could forge them.
            (Ok(Some(_)), Ok(None)) => Some("there is no secret to sign them with. Press \"Regenerate secret\" on the Alerts page, then give the new one to your receiver".into()),
            _ => None,
        };
        Ok(Self {
            url: url.ok().flatten(),
            secret: key.ok().flatten().unwrap_or_default(),
            unreadable,
            cpu_pct: num(K_CPU, 90.0)?,
            mem_pct: num(K_MEM, 90.0)?,
            disk_pct: num(K_DISK, 90.0)?,
            notify_live: db.get_setting(K_NOTIFY_LIVE)?.as_deref() == Some("1"),
            down_checks: num(K_DOWN_CHECKS, 3.0)? as u32,
        })
    }
}

/// Accept `http(s)://host/...` only, with no whitespace or control characters (the URL is
/// written into a curl config file, one line).
pub fn validate_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or("the URL must start with http:// or https://")?;
    if url.len() > 2000 || rest.is_empty() || rest.starts_with('/') {
        return Err("that does not look like a webhook URL. It must start with https:// or http://".into());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\') {
        return Err("the URL must not contain spaces, quotes, backslashes or control characters".into());
    }
    Ok(url.to_string())
}

/// `https://hooks.slack.com/services/T000/B000/XXXX` -> `https://hooks.slack.com/…`
pub fn mask_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?']).next().unwrap_or("");
            format!("{scheme}://{host}/…")
        }
        None => "…".into(),
    }
}

pub enum Event<'a> {
    Firing(&'a Alert),
    Resolved(&'a Alert),
    DeployFailed { project: &'a str, deploy_id: i64, branch: &'a str, source: &'a str, error: &'a str },
    DeployLive { project: &'a str, deploy_id: i64, branch: &'a str, source: &'a str, commit: &'a str },
    Test,
}

/// (event name, JSON body). Both `text` (Slack) and `content` (Discord) carry the message.
fn payload(event: &Event, project_of_alert: Option<&str>) -> (&'static str, Value) {
    let with_text = |name: &'static str, text: String, mut body: Value| {
        body["event"] = json!(name);
        body["text"] = json!(text);
        body["content"] = json!(text);
        body["sent_at"] = json!(now());
        (name, body)
    };
    let alert_json = |a: &Alert| {
        json!({
            "id": a.id, "kind": a.kind, "scope": a.scope, "project": project_of_alert,
            "message": a.message, "state": a.state,
            "started_at": a.started_at, "resolved_at": a.resolved_at,
        })
    };
    match event {
        Event::Firing(a) => with_text("alert.firing", format!("[Rhino Serve] ALERT: {}", a.message), json!({ "alert": alert_json(a) })),
        Event::Resolved(a) => with_text("alert.resolved", format!("[Rhino Serve] RESOLVED: {}", a.message), json!({ "alert": alert_json(a) })),
        Event::DeployFailed { project, deploy_id, branch, source, error } => with_text(
            "deploy.failed",
            format!("[Rhino Serve] deploy #{deploy_id} of {project} ({branch}) failed: {error}"),
            json!({ "deploy": { "id": deploy_id, "project": project, "branch": branch, "source": source, "error": error } }),
        ),
        Event::DeployLive { project, deploy_id, branch, source, commit } => with_text(
            "deploy.live",
            format!("[Rhino Serve] {project} deploy #{deploy_id} ({branch}) is live"),
            json!({ "deploy": { "id": deploy_id, "project": project, "branch": branch, "source": source, "commit": commit } }),
        ),
        Event::Test => with_text("alert.test", "[Rhino Serve] test notification: alert delivery works".into(), json!({})),
    }
}

/// The curl config file's contents: the URL and the headers, which must not appear in argv.
pub fn curl_config(url: &str, event: &str, signature: &str) -> String {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "url = \"{}\"\nheader = \"Content-Type: application/json\"\nheader = \"X-Rhinoserve-Event: {}\"\n\
         header = \"X-Rhinoserve-Signature-256: {}\"\nuser-agent = \"rhinoserve\"\n",
        q(url),
        q(event),
        q(signature)
    )
}

/// Everything on curl's command line. Note what is absent: the URL and the signature.
pub fn curl_args(config: &Path) -> Vec<String> {
    [
        "--silent", "--show-error", "--fail",
        "--max-time", "10",
        "--max-redirs", "0",
        "--proto", "=http,https",
        "--data-binary", "@-",
        "--config",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([config.display().to_string()])
    .collect()
}

pub(crate) fn config_path(root: &Path) -> Result<PathBuf> {
    let dir = root.join("tmp");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir.join(format!("curl-{}.conf", &new_token()[..16])))
}

/// POST `body`, signed with `secret`. Returns an error message safe to show: it never contains
/// the URL.
pub async fn deliver(root: &Path, url: &str, secret: &str, event: &str, body: &[u8]) -> Result<()> {
    let config = config_path(root)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&config)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(curl_config(url, event, &sign_webhook(secret, body)).as_bytes())
        })
        .context("writing the curl config")?;
    let result = run_curl(&config, body).await;
    let _ = std::fs::remove_file(&config);
    result.map_err(|e| anyhow::anyhow!(e.to_string().replace(url, "***")))
}

async fn run_curl(config: &Path, body: &[u8]) -> Result<()> {
    let mut child = Command::new("curl")
        .args(curl_args(config))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting curl (is it installed?)")?;
    if let Some(mut stdin) = child.stdin.take() {
        // curl may exit before reading (connection refused); that error shows up below.
        let _ = stdin.write_all(body).await;
    }
    let out = tokio::time::timeout(DELIVERY_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {}s", DELIVERY_TIMEOUT.as_secs()))??;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        bail!("{}", msg.trim().chars().take(300).collect::<String>());
    }
    Ok(())
}

/// Tell the configured webhook about `event`, in the background. Does nothing if no webhook is
/// set. A failed delivery is recorded on the alert, never retried in a loop.
pub fn notify(state: &AppState, event: Event<'_>) {
    let settings = match AlertSettings::load(&state.db) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("loading alert settings: {e:#}");
            return;
        }
    };
    if matches!(event, Event::DeployLive { .. }) && !settings.notify_live {
        return;
    }
    let alert_id = match &event {
        Event::Firing(a) | Event::Resolved(a) => Some(a.id),
        _ => None,
    };
    if let Some(why) = settings.unreadable {
        tracing::warn!("nothing was sent to the alert webhook: {why}");
        if let Some(id) = alert_id {
            let _ = state.db.set_alert_delivery_error(id, Some(&why));
        }
        return;
    }
    let Some(url) = settings.url else { return };
    let project_name = match &event {
        Event::Firing(a) | Event::Resolved(a) => a
            .project_id
            .and_then(|id| state.db.get_project(id).ok().flatten())
            .map(|p| p.name),
        _ => None,
    };
    let (name, body) = payload(&event, project_name.as_deref());
    let bytes = serde_json::to_vec(&body).unwrap_or_default();
    let (root, db, secret) = (state.paths.root().to_path_buf(), state.db.clone(), settings.secret);
    tokio::spawn(async move {
        let result = deliver(&root, &url, &secret, name, &bytes).await;
        match (&result, alert_id) {
            (Ok(()), Some(id)) => {
                let _ = db.set_alert_delivery_error(id, None);
            }
            (Err(e), Some(id)) => {
                let _ = db.set_alert_delivery_error(id, Some(&format!("{e:#}")));
            }
            _ => {}
        }
        if let Err(e) = result {
            tracing::warn!("delivering `{name}` to the alert webhook failed: {e:#}");
        }
    });
}

/// Deliver a test event and report the outcome to the person who clicked the button.
pub async fn send_test(state: &AppState) -> Result<()> {
    let settings = AlertSettings::load(&state.db)?;
    if let Some(why) = settings.unreadable {
        bail!(why);
    }
    let Some(url) = settings.url else {
        bail!("no webhook URL is set. Save one first");
    };
    let (name, body) = payload(&Event::Test, None);
    deliver(state.paths.root(), &url, &settings.secret, name, &serde_json::to_vec(&body)?).await
}

/// Announce how a deploy ended. Failures always go out; successes only if enabled, and never
/// for previews (they would be noise).
pub fn notify_deploy(state: &AppState, project_id: i64, deploy_id: i64, error: Option<&str>) {
    let (Ok(Some(project)), Ok(Some(deploy))) = (state.db.find_project(project_id), state.db.get_deploy(deploy_id)) else {
        return;
    };
    match error {
        Some(err) => notify(
            state,
            Event::DeployFailed { project: &project.name, deploy_id, branch: &deploy.branch, source: &deploy.source, error: err },
        ),
        None if project.parent_id.is_none() => notify(
            state,
            Event::DeployLive {
                project: &project.name,
                deploy_id,
                branch: &deploy.branch,
                source: &deploy.source,
                commit: deploy.commit_sha.as_deref().unwrap_or(""),
            },
        ),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_url_and_signature_never_appear_in_the_command_line() {
        let url = "https://hooks.slack.com/services/T000/B000/SUPERSECRETTOKEN";
        let sig = sign_webhook("k", b"body");
        let args = curl_args(Path::new("/srv/rhinoserve/tmp/curl-abc.conf"));
        let joined = args.join(" ");
        assert!(!joined.contains("SUPERSECRETTOKEN") && !joined.contains("hooks.slack.com"), "{joined}");
        assert!(!joined.contains(&sig) && !joined.contains("Signature"), "{joined}");
        assert!(!joined.contains("Rhinoserve"), "{joined}");
        // Hardening is present.
        for want in ["--fail", "--max-time", "--max-redirs", "--proto", "=http,https", "@-", "--config"] {
            assert!(args.iter().any(|a| a == want), "missing {want}: {joined}");
        }
        // What the config file holds instead:
        let cfg = curl_config(url, "alert.firing", &sig);
        assert!(cfg.contains("SUPERSECRETTOKEN") && cfg.contains(&sig));
    }

    #[test]
    fn curl_config_escapes_quotes_and_backslashes() {
        let cfg = curl_config("https://h/\"x\\y", "e\"vil", "s");
        assert!(cfg.contains(r#"url = "https://h/\"x\\y""#), "{cfg}");
        assert_eq!(cfg.lines().count(), 5, "no injected lines: {cfg}");
    }

    #[test]
    fn urls_are_validated_and_masked() {
        assert!(validate_url("https://hooks.slack.com/services/a/b/c").is_ok());
        assert!(validate_url(" http://127.0.0.1:9000/hook ").is_ok());
        for bad in ["", "ftp://x/y", "https://", "https:///x", "https://a b/c", "https://a/\"b", "https://a/b\nheader = \"x\"", "javascript:alert(1)"] {
            assert!(validate_url(bad).is_err(), "{bad:?}");
        }
        assert_eq!(mask_url("https://hooks.slack.com/services/T000/B000/XXXX"), "https://hooks.slack.com/…");
        assert_eq!(mask_url("http://127.0.0.1:9000/hook?token=abc"), "http://127.0.0.1:9000/…");
        assert!(!mask_url("https://h.example/secret-path").contains("secret"));
    }

    #[test]
    fn payloads_work_for_slack_and_discord_and_generic_receivers() {
        let alert = Alert {
            id: 7, kind: "down".into(), scope: "p:3".into(), project_id: Some(3),
            message: "api is not responding".into(), state: "firing".into(),
            started_at: 100, resolved_at: None, last_delivery_error: None,
        };
        let (name, body) = payload(&Event::Firing(&alert), Some("api"));
        assert_eq!(name, "alert.firing");
        assert_eq!(body["event"], "alert.firing");
        assert_eq!(body["text"], body["content"], "Slack and Discord read different keys");
        assert!(body["text"].as_str().unwrap().contains("api is not responding"));
        assert_eq!(body["alert"]["project"], "api");
        assert_eq!(body["alert"]["state"], "firing");
        let (name, body) = payload(&Event::DeployFailed { project: "api", deploy_id: 9, branch: "main", source: "webhook", error: "boom" }, None);
        assert_eq!((name, body["deploy"]["error"].as_str()), ("deploy.failed", Some("boom")));
        assert_eq!(payload(&Event::Test, None).0, "alert.test");
    }

    #[test]
    fn settings_default_sensibly() {
        let db = Db::open_test().unwrap();
        let s = AlertSettings::load(&db).unwrap();
        assert_eq!((s.url, s.cpu_pct, s.disk_pct, s.down_checks, s.notify_live), (None, 90.0, 90.0, 3, false));
        db.set_setting(K_URL, "https://x/y").unwrap();
        db.set_setting(K_NOTIFY_LIVE, "1").unwrap();
        db.set_setting(K_DOWN_CHECKS, "5").unwrap();
        let s = AlertSettings::load(&db).unwrap();
        assert_eq!((s.url.as_deref(), s.notify_live, s.down_checks), (Some("https://x/y"), true, 5));
        db.set_setting(K_URL, "").unwrap();
        assert_eq!(AlertSettings::load(&db).unwrap().url, None, "an empty URL means off");
    }
}
