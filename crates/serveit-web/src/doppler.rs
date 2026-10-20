//! Doppler: a project's environment variables can come from a Doppler config instead of being
//! typed into the settings form.
//!
//! The owner pastes a Doppler *service token* (it is scoped to one project and config, so the
//! token alone says what to fetch). At deploy time serveit downloads the config's secrets and
//! merges them over the manually entered variables (Doppler wins on a clash); builds, the running
//! app and rollbacks all see the same set. Nothing about a secret's value is ever logged.
//!
//! The request is made by `curl`, as alert delivery is: the token is written to a 0600 config file
//! that is deleted right after, never put on a command line where other users could read it.
//!
//! Branch previews never use the production token. A project can have a second token for its
//! previews (a different Doppler config), and previews only also get the production secrets if
//! the owner enabled "previews inherit production variables".
//!
//! If Doppler cannot be reached, a new deploy fails (it would otherwise ship stale secrets
//! unnoticed). Restarting an app after serveit restarts, and rolling back, fall back to the last
//! successful fetch, kept in a root-only file, so a Doppler outage never blocks recovery.

use crate::alerts::config_path;
use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use serveit_core::models::Project;
use std::collections::HashMap;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const DEFAULT_API: &str = "https://api.doppler.com";
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// Doppler tokens are short; refuse anything absurd before it is written to a file.
const MAX_TOKEN: usize = 200;

/// Where the API lives. Overridable so tests (and a self-hosted gateway) can point elsewhere.
fn api_base() -> String {
    std::env::var("SERVEIT_DOPPLER_API")
        .ok()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| DEFAULT_API.to_string())
}

/// Only service tokens (`dp.st.<config>.<secret>`) identify a project and config by themselves.
pub fn check_token(token: &str) -> Result<(), String> {
    let t = token.trim();
    if !t.starts_with("dp.st.") {
        return Err("expected a Doppler service token, which starts with dp.st. (create one under the config's Access tab)".into());
    }
    if t.len() > MAX_TOKEN || t.len() < 12 || !t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err("that does not look like a complete Doppler service token".into());
    }
    Ok(())
}

/// `dp.st.prd.…wxyz`: enough to recognise the token, not to use it.
pub fn mask(token: &str) -> String {
    let t = token.trim();
    let prefix: String = t.splitn(4, '.').take(3).collect::<Vec<_>>().join(".");
    let tail: String = t.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{prefix}.…{tail}")
}

/// The curl config: the URL and the credential, which must not appear in argv.
pub fn curl_config(url: &str, token: &str) -> String {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "url = \"{}\"\nheader = \"Authorization: Bearer {}\"\nheader = \"Accept: application/json\"\nuser-agent = \"serveit\"\n",
        q(url),
        q(token)
    )
}

/// Everything on curl's command line: no URL, no token.
pub fn curl_args(config: &Path) -> Vec<String> {
    [
        "--silent", "--show-error",
        "--max-time", "15",
        "--max-redirs", "0",
        "--proto", "=http,https",
        "--write-out", "\n%{http_code}",
        "--config",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([config.display().to_string()])
    .collect()
}

/// What a fetch returned.
#[derive(Debug, PartialEq, Eq)]
pub struct Fetched {
    pub vars: Vec<(String, String)>,
    /// Secrets whose names cannot be environment variables (and so were left out).
    pub skipped: usize,
}

fn valid_name(key: &str) -> bool {
    !key.is_empty() && !key.starts_with(|c: char| c.is_ascii_digit()) && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Turn curl's output (`<body>\n<http status>`) into variables, or an error fit to show a user.
pub fn parse_response(stdout: &str) -> Result<Fetched> {
    let (body, code) = stdout.rsplit_once('\n').unwrap_or(("", stdout));
    let code: u16 = code.trim().parse().unwrap_or(0);
    // Doppler's own explanation, if it sent one (a short list of plain sentences, no secrets).
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("messages")?.as_array()?.first()?.as_str().map(|m| m.chars().take(200).collect::<String>()));
    match code {
        200 => {}
        401 | 403 => bail!("Doppler rejected the token{} (is it revoked, or for a different config?)", message.map(|m| format!(": {m}")).unwrap_or_default()),
        404 => bail!("Doppler could not find that config{}", message.map(|m| format!(": {m}")).unwrap_or_default()),
        429 => bail!("Doppler is rate limiting requests; try again in a minute"),
        0 => bail!("no response from Doppler"),
        other => bail!("Doppler returned HTTP {other}{}", message.map(|m| format!(": {m}")).unwrap_or_default()),
    }
    let json: serde_json::Value = serde_json::from_str(body).map_err(|_| anyhow!("Doppler sent something that is not JSON"))?;
    let object = json.as_object().ok_or_else(|| anyhow!("Doppler sent an unexpected response shape"))?;
    let (mut vars, mut skipped) = (Vec::new(), 0);
    for (key, value) in object {
        let text = match value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => continue, // null (an unset secret) and nested data are not variables
        };
        if valid_name(key) {
            vars.push((key.clone(), text));
        } else {
            skipped += 1;
        }
    }
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Fetched { vars, skipped })
}

/// Download one config's secrets with `token`.
pub async fn fetch(root: &Path, token: &str) -> Result<Fetched> {
    check_token(token).map_err(|e| anyhow!(e))?;
    let config = config_path(root)?;
    let url = format!("{}/v3/configs/config/secrets/download?format=json", api_base());
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&config)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(curl_config(&url, token.trim()).as_bytes())
        })
        .context("writing the curl config")?;
    let output = run_curl(&config).await;
    let _ = std::fs::remove_file(&config);
    parse_response(&output?)
}

async fn run_curl(config: &Path) -> Result<String> {
    let child = Command::new("curl")
        .args(curl_args(config))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting curl (is it installed?)")?;
    let out = tokio::time::timeout(FETCH_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("timed out talking to Doppler after {}s", FETCH_TIMEOUT.as_secs()))??;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        bail!("could not reach Doppler: {}", msg.trim().chars().take(200).collect::<String>());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `base` with `overlay` on top: an overlay variable replaces a same-named base one.
pub fn merge(base: Vec<(String, String)>, overlay: Vec<(String, String)>) -> Vec<(String, String)> {
    let replaced: std::collections::HashSet<&str> = overlay.iter().map(|(k, _)| k.as_str()).collect();
    let mut out: Vec<_> = base.iter().filter(|(k, _)| !replaced.contains(k.as_str())).cloned().collect();
    out.extend(overlay);
    out
}

/// The tokens whose secrets this project's processes get, lowest priority first. A production
/// project uses its own token. A preview uses its parent's *preview* token, and the parent's
/// production token only if the owner opted previews in to production's variables.
pub fn tokens_for(state: &AppState, project: &Project) -> Result<Vec<String>> {
    Ok(match project.parent_id {
        None => project.doppler_token.iter().cloned().collect(),
        Some(parent_id) => {
            let parent = state.db.get_project(parent_id)?.context("this preview's parent project no longer exists")?;
            let mut tokens = Vec::new();
            if parent.preview_inherit_env {
                tokens.extend(parent.doppler_token.clone());
            }
            tokens.extend(parent.doppler_preview_token.clone());
            tokens
        }
    })
}

fn cache_write(state: &AppState, project: i64, vars: &[(String, String)]) -> Result<()> {
    let path = state.paths.doppler_cache(project);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    }
    let map: HashMap<&str, &str> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(serde_json::to_string(&map)?.as_bytes())
        })?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn cache_read(state: &AppState, project: i64) -> Option<Vec<(String, String)>> {
    let text = std::fs::read_to_string(state.paths.doppler_cache(project)).ok()?;
    let map: HashMap<String, String> = serde_json::from_str(&text).ok()?;
    let mut vars: Vec<_> = map.into_iter().collect();
    vars.sort();
    Some(vars)
}

/// `base` plus this project's Doppler secrets. Returns `base` unchanged if the project does not
/// use Doppler. With `allow_cache`, a failed fetch falls back to the last good one (noted in `log`).
pub async fn apply(
    state: &AppState,
    project: &Project,
    base: Vec<(String, String)>,
    allow_cache: bool,
    log: Option<&Path>,
) -> Result<Vec<(String, String)>> {
    let tokens = tokens_for(state, project)?;
    if tokens.is_empty() {
        return Ok(base);
    }
    let note = |msg: &str| {
        if let Some(log) = log {
            serveit_run::exec::append_log(log, msg);
        }
    };
    let mut overlay: Vec<(String, String)> = Vec::new();
    let mut failure = None;
    for token in &tokens {
        match fetch(state.paths.root(), token).await {
            Ok(fetched) => {
                if fetched.skipped > 0 {
                    note(&format!("doppler: {} secret name(s) are not valid environment variable names and were skipped", fetched.skipped));
                }
                overlay = merge(overlay, fetched.vars);
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    match failure {
        None => {
            note(&format!("doppler: fetched {} variable(s)", overlay.len()));
            if let Err(e) = cache_write(state, project.id, &overlay) {
                tracing::warn!("saving the Doppler fallback copy for project {}: {e:#}", project.id);
            }
            Ok(merge(base, overlay))
        }
        Some(e) if allow_cache => match cache_read(state, project.id) {
            Some(cached) => {
                note(&format!("doppler: {e:#}; using the last successful fetch ({} variable(s))", cached.len()));
                tracing::warn!("{}: Doppler unavailable, using the last good copy: {e:#}", project.name);
                Ok(merge(base, cached))
            }
            None => Err(e.context("Doppler is unavailable and there is no earlier copy to fall back to")),
        },
        Some(e) => Err(e.context("fetching variables from Doppler (the deploy was stopped rather than ship stale secrets)")),
    }
}

/// `SERVEIT_DOPPLER_API` is process-wide, so tests that set it take turns.
#[cfg(test)]
pub(crate) static API_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::Request;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use std::sync::{Arc, Mutex};

    #[test]
    fn only_service_tokens_are_accepted() {
        assert!(check_token("dp.st.prd.abcdEFGH1234567890").is_ok());
        assert!(check_token("  dp.st.prd.abcdEFGH1234567890  ").is_ok(), "surrounding space is ignored");
        for bad in ["dp.pt.abcdEFGH1234567890", "abc", "", "dp.st.", "dp.st.prd.abc def", "dp.st.prd.\"x\"\nheader=evil"] {
            assert!(check_token(bad).is_err(), "{bad:?}");
        }
        assert!(check_token(&format!("dp.st.{}", "a".repeat(300))).is_err());
    }

    #[test]
    fn masking_shows_the_kind_of_token_but_not_the_secret() {
        let m = mask("dp.st.prd.abcdEFGH1234567890wxyz");
        assert_eq!(m, "dp.st.prd.…wxyz");
        assert!(!m.contains("EFGH"));
    }

    #[test]
    fn the_token_is_in_the_curl_config_and_never_on_the_command_line() {
        let cfg = curl_config("https://api.doppler.com/x", "dp.st.prd.secret");
        assert!(cfg.contains("Authorization: Bearer dp.st.prd.secret") && cfg.contains("https://api.doppler.com/x"));
        let args = curl_args(Path::new("/srv/serveit/tmp/curl-1.conf")).join(" ");
        assert!(!args.contains("dp.st") && !args.contains("doppler") && !args.contains("Bearer"), "{args}");
        assert!(args.contains("--max-redirs 0") && args.contains("--proto =http,https"));
        // A quote in a (hostile) token cannot break out of the config line.
        assert!(!curl_config("u", "a\"\nheader = \"X-Evil: 1").contains("\nheader = \"X-Evil"));
    }

    #[test]
    fn responses_become_variables_or_clear_errors() {
        let ok = parse_response("{\"DB_URL\":\"postgres://x\",\"PORT_N\":5,\"ON\":true,\"EMPTY\":\"\",\"UNSET\":null,\"bad-name\":\"x\",\"1BAD\":\"y\",\"NESTED\":{\"a\":1}}\n200").unwrap();
        assert_eq!(
            ok.vars,
            vec![
                ("DB_URL".into(), "postgres://x".into()),
                ("EMPTY".into(), "".into()),
                ("ON".into(), "true".into()),
                ("PORT_N".into(), "5".into()),
            ]
        );
        assert_eq!(ok.skipped, 2, "names that cannot be variables are counted, not silently lost");

        let rejected = parse_response("{\"messages\":[\"Invalid Auth token\"],\"success\":false}\n401").unwrap_err().to_string();
        assert!(rejected.contains("rejected the token") && rejected.contains("Invalid Auth token"), "{rejected}");
        assert!(parse_response("{}\n404").unwrap_err().to_string().contains("could not find that config"));
        assert!(parse_response("x\n429").unwrap_err().to_string().contains("rate limiting"));
        assert!(parse_response("x\n500").unwrap_err().to_string().contains("HTTP 500"));
        assert!(parse_response("<html>\n200").unwrap_err().to_string().contains("not JSON"));
        assert!(parse_response("[1,2]\n200").unwrap_err().to_string().contains("unexpected"));
        assert!(parse_response("").unwrap_err().to_string().contains("no response"));
    }

    #[test]
    fn doppler_values_win_over_manual_ones_and_other_variables_survive() {
        let base = vec![("A".into(), "manual".into()), ("B".into(), "keep".into())];
        let overlay = vec![("A".into(), "doppler".into()), ("C".into(), "new".into())];
        assert_eq!(
            merge(base, overlay),
            vec![("B".into(), "keep".into()), ("A".into(), "doppler".into()), ("C".into(), "new".into())]
        );
    }

    /// A stand-in for api.doppler.com that records who asked and answers with `status`/`body`.
    async fn fake_doppler(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<(String, Option<String>)>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = Router::new().route(
            "/v3/configs/config/secrets/download",
            get(move |headers: HeaderMap, req: Request| {
                let log = log.clone();
                async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
                    log.lock().unwrap().push((req.uri().to_string(), auth));
                    (StatusCode::from_u16(status).unwrap(), body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    #[tokio::test]
    async fn fetch_talks_to_doppler_with_a_bearer_token_and_returns_the_secrets() {
        let _serial = API_LOCK.lock().await;
        let (url, seen) = fake_doppler(200, "{\"API_KEY\":\"s3cret\",\"DOPPLER_CONFIG\":\"prd\"}").await;
        // SAFETY: serialised by API_LOCK; no other thread reads the environment concurrently here.
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", &url) };
        let dir = tempfile::tempdir().unwrap();
        let fetched = fetch(dir.path(), "dp.st.prd.abcdEFGH1234567890").await.unwrap();
        assert_eq!(fetched.vars.iter().find(|(k, _)| k == "API_KEY").unwrap().1, "s3cret");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1.as_deref(), Some("Bearer dp.st.prd.abcdEFGH1234567890"));
        assert!(seen[0].0.contains("format=json"), "{}", seen[0].0);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("tmp")).unwrap().collect();
        assert!(leftovers.is_empty(), "the credential file is deleted afterwards");
    }

    #[tokio::test]
    async fn a_rejected_token_is_a_readable_error() {
        let _serial = API_LOCK.lock().await;
        let (url, _) = fake_doppler(401, "{\"messages\":[\"Invalid Auth token\"],\"success\":false}").await;
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", &url) };
        let dir = tempfile::tempdir().unwrap();
        let err = fetch(dir.path(), "dp.st.prd.abcdEFGH1234567890").await.unwrap_err().to_string();
        assert!(err.contains("rejected the token"), "{err}");
        assert!(!err.contains("abcdEFGH"), "the token never appears in an error: {err}");
    }

    #[tokio::test]
    async fn an_unreachable_doppler_is_an_error_not_a_hang() {
        let _serial = API_LOCK.lock().await;
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", format!("http://127.0.0.1:{closed}")) };
        let dir = tempfile::tempdir().unwrap();
        let err = fetch(dir.path(), "dp.st.prd.abcdEFGH1234567890").await.unwrap_err().to_string();
        assert!(err.contains("could not reach Doppler"), "{err}");
    }
    /// A fake Doppler that answers by token: `(token, status, body)`; an unknown token is a 401.
    async fn fake_by_token(rules: Vec<(&'static str, u16, &'static str)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = Router::new().route(
            "/v3/configs/config/secrets/download",
            get(move |headers: HeaderMap| {
                let log = log.clone();
                let rules = rules.clone();
                async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").trim_start_matches("Bearer ").to_string();
                    log.lock().unwrap().push(auth.clone());
                    match rules.iter().find(|(t, _, _)| *t == auth) {
                        Some((_, status, body)) => (StatusCode::from_u16(*status).unwrap(), *body),
                        None => (StatusCode::UNAUTHORIZED, "{\"messages\":[\"Invalid Auth token\"]}"),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    const PROD: &str = "dp.st.prd.PRODTOKEN1234567890";
    const PREVIEW: &str = "dp.st.dev.PREVIEWTOKEN1234567890";

    #[tokio::test]
    async fn a_project_gets_its_doppler_secrets_over_its_manual_variables() {
        let _serial = API_LOCK.lock().await;
        let (url, _) = fake_by_token(vec![(PROD, 200, "{\"A\":\"from-doppler\",\"C\":\"3\"}")]).await;
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", &url) };
        let state = crate::state::test_state();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        state.db.update_project_settings(id, "main", "A=manual\nB=2").unwrap();

        // Without a token the project is untouched and Doppler is never contacted.
        let project = state.db.get_project(id).unwrap().unwrap();
        let env = crate::deploy::runtime_env(&state, &project, false, None).await.unwrap();
        assert_eq!(env, vec![("A".to_string(), "manual".to_string()), ("B".to_string(), "2".to_string())]);

        state.db.set_doppler_tokens(id, Some(PROD), None).unwrap();
        let project = state.db.get_project(id).unwrap().unwrap();
        let env = crate::deploy::runtime_env(&state, &project, false, None).await.unwrap();
        assert_eq!(env, vec![("B".into(), "2".into()), ("A".into(), "from-doppler".into()), ("C".into(), "3".into())]);

        // The fallback copy is a root-only file.
        use std::os::unix::fs::PermissionsExt;
        let cache = state.paths.doppler_cache(id);
        assert_eq!(std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(cache.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[tokio::test]
    async fn a_deploy_stops_when_doppler_fails_but_a_restart_or_rollback_uses_the_last_good_copy() {
        let _serial = API_LOCK.lock().await;
        let (good, _) = fake_by_token(vec![(PROD, 200, "{\"SECRET\":\"v1\"}")]).await;
        let state = crate::state::test_state();
        let id = state.db.create_project("api", "/r", "main").unwrap();
        state.db.set_doppler_tokens(id, Some(PROD), None).unwrap();
        let project = state.db.get_project(id).unwrap().unwrap();

        // No earlier copy and Doppler down: even a restart has nothing to fall back to.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", format!("http://127.0.0.1:{closed}")) };
        let err = format!("{:#}", crate::deploy::runtime_env(&state, &project, true, None).await.unwrap_err());
        assert!(err.contains("no earlier copy"), "{err}");

        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", &good) };
        let log = state.paths.build_log(id, 1);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        assert_eq!(crate::deploy::runtime_env(&state, &project, false, Some(&log)).await.unwrap(), vec![("SECRET".to_string(), "v1".to_string())]);
        assert!(std::fs::read_to_string(&log).unwrap().contains("fetched 1 variable"), "the deploy log says how many, never the values");
        assert!(!std::fs::read_to_string(&log).unwrap().contains("v1"));

        // Doppler goes down. A new deploy must not ship without the secrets...
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", format!("http://127.0.0.1:{closed}")) };
        let err = format!("{:#}", crate::deploy::runtime_env(&state, &project, false, None).await.unwrap_err());
        assert!(err.contains("rather than ship stale secrets"), "{err}");
        // ...but restarting or rolling back keeps working from the last good fetch.
        let env = crate::deploy::runtime_env(&state, &project, true, Some(&log)).await.unwrap();
        assert_eq!(env, vec![("SECRET".to_string(), "v1".to_string())]);
        assert!(std::fs::read_to_string(&log).unwrap().contains("using the last successful fetch"));

        // Deleting the project removes the copy.
        crate::deploy::delete_project(&state, id).await.unwrap();
        assert!(!state.paths.doppler_cache(id).exists());
    }

    #[tokio::test]
    async fn previews_never_get_the_production_token_unless_the_owner_opted_in() {
        let _serial = API_LOCK.lock().await;
        let (url, seen) = fake_by_token(vec![
            (PROD, 200, "{\"DB\":\"production-db\",\"SHARED\":\"prod\"}"),
            (PREVIEW, 200, "{\"DB\":\"preview-db\",\"ONLY_PREVIEW\":\"1\"}"),
        ])
        .await;
        unsafe { std::env::set_var("SERVEIT_DOPPLER_API", &url) };
        let state = crate::state::test_state();
        let parent = state.db.create_project("shop", "/r", "main").unwrap();
        state.db.set_doppler_tokens(parent, Some(PROD), Some(PREVIEW)).unwrap();
        let preview = state.db.create_preview(parent, "shop-x", "/r", "x").unwrap();
        let get = |id| state.db.get_project(id).unwrap().unwrap();

        let env = crate::deploy::runtime_env(&state, &get(preview), false, None).await.unwrap();
        assert_eq!(env, vec![("DB".to_string(), "preview-db".to_string()), ("ONLY_PREVIEW".to_string(), "1".to_string())]);
        assert!(seen.lock().unwrap().iter().all(|t| t != PROD), "production's token was never even sent: {:?}", seen.lock().unwrap());

        // Opting in layers production's secrets underneath the preview's own.
        state.db.set_preview_settings(parent, true, Some("pv.example.com"), 3, "", true).unwrap();
        let env = crate::deploy::runtime_env(&state, &get(preview), false, None).await.unwrap();
        assert_eq!(
            env,
            vec![
                ("SHARED".to_string(), "prod".to_string()),
                ("DB".to_string(), "preview-db".to_string()),
                ("ONLY_PREVIEW".to_string(), "1".to_string()),
            ]
        );

        // A preview with no preview token and no opt-in gets nothing from Doppler at all.
        state.db.set_doppler_tokens(parent, None, Some("")).unwrap();
        state.db.set_preview_settings(parent, true, Some("pv.example.com"), 3, "", false).unwrap();
        let before = seen.lock().unwrap().len();
        assert!(crate::deploy::runtime_env(&state, &get(preview), false, None).await.unwrap().is_empty());
        assert_eq!(seen.lock().unwrap().len(), before, "no request was made");
    }
}
