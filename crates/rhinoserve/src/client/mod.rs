//! The command line for a laptop or an agent, against a Rhino Serve dashboard elsewhere (or here).
//!
//! It is the same program as the server: one download, one version, and on the server itself it is
//! already there. Nothing in this module touches the server's data. Output shapes and exit codes are
//! in `docs/API.md`; `agents.txt` is the short version for AI agents.

mod http;
mod output;
mod pack;
#[cfg(test)]
mod tests;

use clap::Subcommand;
use http::{Address, Server};
use hyper::Method;
use output::{clean, line, print, print_json};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const AGENTS: &str = include_str!("agents.txt");

// Exit codes. 2 is also what a mistake in the arguments gives.
const FAILED: i32 = 1;
const USAGE: i32 = 2;
const AUTH: i32 = 3;
const UNREACHABLE: i32 = 4;
const DEPLOY_FAILED: i32 = 5;
const REPLACED: i32 = 6;
const UNKNOWN: i32 = 7;
const INTERRUPTED: i32 = 130;

/// How long a command that is watching goes on without an answer before it gives up.
const PATIENCE: Duration = Duration::from_secs(120);
/// For a rollback or restart, which answer once the app is healthy.
const SLOW: Duration = Duration::from_secs(15 * 60);

#[derive(Debug)]
pub struct Fail {
    pub exit: i32,
    pub code: String,
    /// What happened and what to do next.
    pub message: String,
}

impl Fail {
    fn new(exit: i32, code: &str, message: impl Into<String>) -> Self {
        Self { exit, code: code.into(), message: message.into() }
    }
    fn failed(message: impl Into<String>) -> Self {
        Self::new(FAILED, "error", message)
    }
    fn usage(message: impl Into<String>) -> Self {
        Self::new(USAGE, "usage", message)
    }
    fn auth(message: impl Into<String>) -> Self {
        Self::new(AUTH, "unauthorized", message)
    }
    fn unreachable(message: impl Into<String>) -> Self {
        Self::new(UNREACHABLE, "unreachable", message)
    }
    fn unknown(message: impl Into<String>) -> Self {
        Self::new(UNKNOWN, "unknown_outcome", message)
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Save a server's address and an API token. The token is read from standard input, never from
    /// an argument.
    Login {
        /// The dashboard's address, such as https://deploy.example.com.
        url: String,
        /// Read the token from this file instead.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Send the token over plain HTTP to another machine. Anyone on the way can read it.
        #[arg(long)]
        allow_http: bool,
    },
    /// Forget the saved address and token.
    Logout,
    /// List the projects this token can see.
    Projects,
    /// Will it fit? Whether the server has room for another app, and for each project's next deploy.
    /// Needs a token for everything, because the answer is about the whole server.
    Fit,
    /// Show a project: where it runs and its latest deploys.
    Status {
        /// Its name. Without it, the project that deploys this Git repository.
        project: Option<String>,
    },
    /// Deploy a project from its repository, or upload a folder that is built already.
    Deploy {
        /// Its name. Without it, the project that deploys this Git repository.
        project: Option<String>,
        /// Upload this folder instead of fetching from the repository. Nothing is built on the server,
        /// so pack what is needed to run. Left out: .git, .env files, Python environments, __pycache__.
        #[arg(long, value_name = "FOLDER")]
        upload: Option<PathBuf>,
        /// Upload the .env files too.
        #[arg(long, requires = "upload")]
        with_env_files: bool,
        /// Follow the build log and end with the deploy's outcome.
        #[arg(long)]
        wait: bool,
        /// Give up waiting after this many seconds.
        #[arg(long, value_name = "SECONDS", requires = "wait")]
        timeout: Option<u64>,
    },
    /// Show what an app wrote, or how a deploy was built.
    Logs {
        /// Its name. Without it, the project that deploys this Git repository.
        project: Option<String>,
        /// Keep showing new lines.
        #[arg(long, short)]
        follow: bool,
        /// The build log, of the newest deploy.
        #[arg(long)]
        build: bool,
        /// Of this deploy.
        #[arg(long)]
        deploy: Option<i64>,
        /// Of this worker.
        #[arg(long, conflicts_with = "build")]
        worker: Option<String>,
    },
    /// List, set and remove a project's variables.
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
    /// Make an earlier release live again, without building.
    Rollback {
        project: String,
        /// Which deploy. Without it, the one that was live before.
        deploy: Option<i64>,
    },
    /// Stop an app and start it again, for example after its variables changed.
    Restart { project: String },
    /// Stop an app.
    Stop { project: String },
    /// Start a stopped app.
    Start { project: String },
}

#[derive(Subcommand)]
pub enum EnvCommand {
    /// The names of the variables.
    List {
        project: Option<String>,
        /// Show the values too.
        #[arg(long)]
        values: bool,
    },
    /// Set one variable, with its value from standard input, or several from a file.
    Set {
        project: String,
        /// The variable's name.
        name: Vec<String>,
        /// A file of NAME=VALUE lines; `-` for standard input.
        #[arg(long, conflicts_with = "name")]
        file: Option<PathBuf>,
    },
    /// Remove variables.
    Unset {
        project: String,
        #[arg(required = true)]
        names: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Saved {
    url: String,
    token: String,
    #[serde(default)]
    allow_http: bool,
}

fn config_file() -> Result<PathBuf, Fail> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("RHINOSERVE_CONFIG")
        .or_else(|| var("XDG_CONFIG_HOME").map(|d| d.join("rhinoserve/cli.json")))
        .or_else(|| var("HOME").map(|d| d.join(".config/rhinoserve/cli.json")))
        .ok_or_else(|| Fail::usage("HOME is not set. Set RHINOSERVE_CONFIG to the file to keep the token in"))
}

fn load(file: &Path) -> Result<Option<Saved>, Fail> {
    let cannot = |why: &dyn std::fmt::Display| Fail::usage(format!("{} cannot be used: {why}. Log in again with `rhinoserve login <address>`", file.display()));
    let meta = match std::fs::metadata(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        meta => meta.map_err(|e| cannot(&e))?,
    };
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(Fail::usage(format!("others on this computer can read the token in {0}. Run `chmod 600 {0}`", file.display())));
    }
    let text = std::fs::read_to_string(file).map_err(|e| cannot(&e))?;
    // Not serde's message: it may quote what is in the file.
    serde_json::from_str(&text).map(Some).map_err(|_| cannot(&"it is damaged"))
}

/// Write the token to a file that only its owner can read, from the moment it exists.
fn save(file: &Path, saved: &Saved) -> std::io::Result<()> {
    if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let mut name = file.as_os_str().to_owned();
    name.push(format!(".new-{}", std::process::id()));
    let new = pack::Temporary(PathBuf::from(name));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new.0)?;
    out.write_all(serde_json::to_string(saved)?.as_bytes())?;
    out.sync_all()?;
    std::fs::rename(&new.0, file)
}

/// The server to talk to: `RHINOSERVE_URL` and `RHINOSERVE_TOKEN`, or what `login` saved.
fn server() -> Result<Server, Fail> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let saved = load(&config_file()?)?;
    let url = var("RHINOSERVE_URL").or_else(|| saved.as_ref().map(|s| s.url.clone()));
    let Some(url) = url else {
        return Err(Fail::auth("not logged in. Run `rhinoserve login https://your-server`, or set RHINOSERVE_URL and RHINOSERVE_TOKEN"));
    };
    let address = Address::parse(&url)?;
    // A saved token goes only to the address it was saved with.
    let saved = saved.filter(|s| Address::parse(&s.url).is_ok_and(|a| a == address));
    let Some(token) = var("RHINOSERVE_TOKEN").or_else(|| saved.as_ref().map(|s| s.token.clone())) else {
        return Err(Fail::auth(format!("there is no token for {}. Run `rhinoserve login {0}`, or set RHINOSERVE_TOKEN", address.url)));
    };
    let allow_http = var("RHINOSERVE_ALLOW_HTTP").as_deref() == Some("1") || saved.is_some_and(|s| s.allow_http);
    Server::new(address, token.trim(), allow_http)
}

/// Whether an argument looks like an API token. Such a command is refused without repeating it.
pub fn has_token(argument: &str) -> bool {
    argument.split("rhs_").skip(1).any(|rest| rest.bytes().take_while(u8::is_ascii_hexdigit).count() >= 16)
}

/// Run a command and return the exit code.
pub async fn run(command: Command, json: bool) -> i32 {
    match execute(command, json).await {
        Ok(()) => 0,
        Err(fail) => {
            report(&fail, json);
            fail.exit
        }
    }
}

pub fn report(fail: &Fail, json: bool) {
    if json {
        print_json(&json!({ "error": fail.message, "code": fail.code }));
    } else {
        // A broken pipe must not turn a failure into a crash.
        let _ = writeln!(std::io::stderr(), "error: {}", line(&fail.message));
    }
}

fn note(message: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

async fn execute(command: Command, json: bool) -> Result<(), Fail> {
    match command {
        Command::Login { url, token_file, allow_http } => login(&url, token_file, allow_http, json).await,
        Command::Logout => {
            let file = config_file()?;
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Fail::failed(format!("{} could not be removed: {e}", file.display()))),
                _ => {}
            }
            done(json, &json!({ "logged_out": true }), "Logged out. The token still works until you revoke it on the Account page.");
            Ok(())
        }
        Command::Projects => projects(&mut server()?, json).await,
        Command::Fit => {
            let answer = server()?.get("/api/v1/server").await?;
            if json { print_json(&answer) } else { print(&fit(&answer)) };
            Ok(())
        }
        Command::Status { project } => status(&mut server()?, project, json).await,
        Command::Deploy { project, upload, with_env_files, wait, timeout } => {
            let mut server = server()?;
            let project = find(&mut server, project.as_deref()).await?;
            deploy(&mut server, &project, upload, with_env_files, wait, timeout.map(Duration::from_secs), json).await
        }
        Command::Logs { project, follow, build, deploy, worker } => {
            let mut server = server()?;
            let project = find(&mut server, project.as_deref()).await?;
            if build {
                build_log(&mut server, &project, deploy, follow, json).await
            } else {
                app_log(&mut server, &project, deploy, worker, follow, json).await
            }
        }
        Command::Env { command } => env(&mut server()?, command, json).await,
        Command::Rollback { project, deploy } => {
            let body = deploy.map_or_else(|| json!({}), |id| json!({ "deploy_id": id }));
            act(&mut server()?, &project, "rollback", Some(body), json, |p, a| format!("{p} is running deploy {} again.", a["deploy_id"])).await
        }
        Command::Restart { project } => act(&mut server()?, &project, "restart", None, json, |p, _| format!("{p} was restarted and is healthy.")).await,
        Command::Start { project } => {
            act(&mut server()?, &project, "start", None, json, |p, a| if a["already"] == json!(true) { format!("{p} was running already.") } else { format!("{p} is running.") }).await
        }
        Command::Stop { project } => {
            act(&mut server()?, &project, "stop", None, json, |p, a| if a["already"] == json!(true) { format!("{p} was stopped already.") } else { format!("{p} is stopped.") }).await
        }
    }
}

/// Print the one result of a command.
fn done(json: bool, value: &Value, text: &str) {
    if json {
        print_json(value);
    } else {
        print(&format!("{}\n", clean(text, false)));
    }
}

async fn login(url: &str, token_file: Option<PathBuf>, allow_http: bool, json: bool) -> Result<(), Fail> {
    let address = Address::parse(url)?;
    let from = |what: &str, e: std::io::Error| Fail::usage(format!("the token could not be read from {what}: {e}"));
    let token = match token_file {
        Some(file) if file.as_os_str() != "-" => std::fs::read_to_string(&file).map_err(|e| from(&file.display().to_string(), e))?,
        None if std::io::stdin().is_terminal() => rpassword::prompt_password("API token (from the dashboard's Account page): ").map_err(|e| from("the terminal", e))?,
        _ => read_stdin()?,
    };
    let token = token.trim().to_string();
    if token.is_empty() {
        return Err(Fail::usage("no token was given. Pipe it in, or use --token-file <file>"));
    }
    let mut server = Server::new(Address::parse(url)?, &token, allow_http)?;
    let projects = server.get("/api/v1/projects").await?.as_array().map_or(0, Vec::len);
    let file = config_file()?;
    save(&file, &Saved { url: address.url.clone(), token, allow_http }).map_err(|e| Fail::failed(format!("the token could not be saved to {}: {e}", file.display())))?;
    done(json, &json!({ "url": address.url, "projects": projects, "config_file": file }), &format!("Logged in to {}. It can see {projects} project(s). Saved in {}.", address.url, file.display()));
    Ok(())
}

fn read_stdin() -> Result<String, Fail> {
    let mut text = String::new();
    std::io::stdin().take(1 << 20).read_to_string(&mut text).map_err(|e| Fail::usage(format!("standard input could not be read: {e}")))?;
    Ok(text)
}

struct Project {
    id: i64,
    name: String,
    /// As the API lists it.
    view: Value,
}

async fn list(server: &mut Server) -> Result<Vec<Project>, Fail> {
    let Value::Array(all) = server.get("/api/v1/projects").await? else {
        return Err(Fail::unreachable("the server's answer has no list of projects. Check the address"));
    };
    Ok(all.into_iter().filter_map(|view| Some(Project { id: view["id"].as_i64()?, name: view["name"].as_str()?.to_string(), view })).collect())
}

/// What two ways of writing a repository's address have in common.
fn repository(address: &str) -> String {
    let (had_scheme, rest) = match address.trim().split_once("://") {
        Some((_, rest)) => (true, rest),
        None => (false, address.trim()),
    };
    let rest = match rest.split_once('@') {
        Some((user, rest)) if !user.contains('/') => rest,
        _ => rest,
    };
    // `git@host:owner/repo`
    let rest = if had_scheme { rest.to_string() } else { rest.replacen(':', "/", 1) };
    let rest = rest.trim_end_matches('/');
    rest.strip_suffix(".git").unwrap_or(rest).to_string()
}

/// A question to Git about the folder, answered from what is on this computer.
fn git(folder: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(["-c", "core.fsmonitor=false", "--no-optional-locks"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("RHINOSERVE_TOKEN")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The project named, or else the one that deploys the repository we are in.
async fn find(server: &mut Server, wanted: Option<&str>) -> Result<Project, Fail> {
    let mut all = list(server).await?;
    let names = all.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ");
    let can_see = if names.is_empty() { "This token can see no project".to_string() } else { format!("This token can see: {names}") };
    let at = match wanted {
        Some(wanted) => all.iter().position(|p| p.name == wanted).or_else(|| all.iter().position(|p| wanted.parse() == Ok(p.id))),
        None => {
            let here = git(Path::new("."), &["remote", "get-url", "origin"]).map(|url| repository(&url));
            let mut same = all.iter().enumerate().filter(|(_, p)| p.view["parent_id"].is_null() && p.view["repo_url"].as_str().is_some_and(|url| !url.is_empty() && Some(repository(url)) == here));
            match (same.next(), same.next()) {
                (Some((at, _)), None) => Some(at),
                _ => None,
            }
        }
    };
    match at {
        Some(at) => Ok(all.swap_remove(at)),
        None => Err(Fail::new(FAILED, "not_found", match wanted {
            Some(wanted) => format!("there is no project `{wanted}` here. {can_see}"),
            None => format!("say which project: no single one deploys this folder's repository. {can_see}"),
        })),
    }
}

async fn projects(server: &mut Server, json: bool) -> Result<(), Fail> {
    let all = list(server).await?;
    if json {
        print_json(&json!({ "projects": all.into_iter().map(|p| p.view).collect::<Vec<_>>() }));
        return Ok(());
    }
    if all.is_empty() {
        print("There are no projects yet.\n");
    }
    for p in all {
        let domains: Vec<_> = p.view["domains"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        print(&format!("{:<24} {:<10} {}\n", line(&p.name), line(p.view["status"].as_str().unwrap_or("-")), line(&domains.join(" "))));
    }
    Ok(())
}

/// The server's answer to "will it fit?". It finds the words, so that they are the same everywhere.
fn fit(answer: &Value) -> String {
    let verdict = |name: &str, v: &Value| {
        let text = |v: &Value| line(v.as_str().unwrap_or(""));
        let advice = v["advice"].as_array().into_iter().flatten().map(|a| format!("    {}.\n", text(a)));
        format!("{:<24} {:<8} {}\n{}", line(name), text(&v["fits"]), text(&v["why"]), advice.collect::<String>())
    };
    let projects = answer["projects"].as_array().into_iter().flatten().map(|p| verdict(p["name"].as_str().unwrap_or(""), &p["deploy"]));
    let notes = answer["notes"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|n| format!("{}\n", line(n)));
    std::iter::once(verdict("(a new app)", &answer["new_app"])).chain(projects).chain(notes).collect()
}

fn one_deploy(d: &Value) -> String {
    let text = |key: &str| line(d[key].as_str().unwrap_or(""));
    let commit: String = text("commit_sha").chars().take(8).collect();
    let mut row = format!("{:>5}  {:<10} {:<7} {commit:<8} {}", d["id"], text("status"), text("source"), text("commit_message"));
    if !text("error").is_empty() {
        row.push_str(&format!("\n       {}", text("error")));
    }
    row
}

async fn status(server: &mut Server, project: Option<String>, json: bool) -> Result<(), Fail> {
    let project = find(server, project.as_deref()).await?;
    let mut answer = server.get(&format!("/api/v1/projects/{}", project.id)).await?;
    if let Some(deploys) = answer["deploys"].as_array_mut() {
        deploys.truncate(10);
    }
    if json {
        print_json(&answer);
        return Ok(());
    }
    let p = &answer["project"];
    let mut out = format!("{} ({})\n", line(&project.name), line(p["status"].as_str().unwrap_or("never deployed")));
    match p["repo_url"].as_str().filter(|u| !u.is_empty()) {
        Some(url) => out.push_str(&format!("  from {}, branch {}\n", line(url), line(p["branch"].as_str().unwrap_or("")))),
        None => out.push_str("  from uploads\n"),
    }
    for domain in p["domains"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        out.push_str(&format!("  address: {}\n", line(domain)));
    }
    if let Some(port) = p["public_port"].as_u64() {
        out.push_str(&format!("  public port: {port} on {}\n", server.address.host));
    }
    let deploys = answer["deploys"].as_array().map_or(&[][..], Vec::as_slice);
    out.push_str(if deploys.is_empty() { "  no deploys yet\n" } else { "deploys, newest first:\n" });
    for d in deploys {
        out.push_str(&format!("{}\n", one_deploy(d)));
    }
    print(&out);
    Ok(())
}

/// What the deploy from the repository will not have, if this folder is a checkout of it.
fn not_pushed(project: &Project) -> Option<&'static str> {
    let here = Path::new(".");
    let origin = git(here, &["remote", "get-url", "origin"])?;
    if project.view["repo_url"].as_str().map(repository) != Some(repository(&origin)) {
        return None;
    }
    if !git(here, &["status", "--porcelain"])?.is_empty() {
        return Some("note: there are uncommitted changes here. The server deploys what is in the repository, without them");
    }
    let ahead = git(here, &["rev-list", "--count", "@{upstream}..HEAD"])?;
    (ahead != "0").then_some("note: there are commits here that have not been pushed. The server deploys without them")
}

/// The headers that say what is in an upload, as far as Git knows it.
fn about(folder: &Path) -> Vec<(&'static str, String)> {
    let (Some(commit), Some(changes)) = (git(folder, &["rev-parse", "HEAD"]), git(folder, &["status", "--porcelain"])) else {
        return Vec::new();
    };
    // Without checking signatures, which would start gpg.
    let subject = git(folder, &["log", "-1", "--no-show-signature", "--format=%s"]).unwrap_or_default();
    let mut headers = Vec::new();
    // A commit is only named if the files are that commit's.
    let message = if changes.is_empty() {
        headers.push(("x-commit", commit));
        subject
    } else {
        format!("uncommitted changes after {}: {subject}", commit.chars().take(8).collect::<String>())
    };
    headers.push(("x-commit-message", message.chars().filter(|c| !c.is_control()).take(200).collect()));
    headers
}

async fn upload(server: &mut Server, project: &Project, folder: &Path, with_env: bool) -> Result<i64, Fail> {
    let cannot = |e: std::io::Error| Fail::failed(format!("{} cannot be uploaded: {e}", folder.display()));
    let packed = pack::pack(folder, with_env).map_err(cannot)?;
    if !packed.left_out.is_empty() {
        let mut shown = packed.left_out.iter().take(8).map(|n| line(n)).collect::<Vec<_>>().join(", ");
        if packed.left_out.len() > 8 {
            shown.push_str(&format!(" and {} more", packed.left_out.len() - 8));
        }
        note(format!("left out: {shown}"));
        if packed.left_out.iter().any(|n| Path::new(n).file_name().is_some_and(|f| f.to_string_lossy().starts_with(".env"))) {
            note("variables belong in `rhinoserve env set`; to upload the .env files anyway, add --with-env-files");
        }
    }
    if with_env {
        note("the .env files are uploaded too");
    }
    let limit = rhinoserve_web::uploads::MAX_MB;
    if packed.size > limit << 20 {
        return Err(Fail::new(FAILED, "too_large", format!("the packed folder is larger than {limit} MB, which is the most the server takes")));
    }
    note(format!("uploading {} file(s), {} KB", packed.files, packed.size.div_ceil(1024)));
    let mut headers = about(folder);
    headers.push(("x-sha256", packed.sha256.clone()));
    let file = tokio::fs::File::from_std(packed.archive);
    let path = format!("/api/v1/projects/{}/upload", project.id);
    let (status, answer) = server.send(Method::POST, &path, &headers, packed.size, || http::from_file(file), Duration::from_secs(2 * 60 * 60)).await?;
    deploy_id(&http::read(&server.address.url, status, &answer)?)
}

fn deploy_id(answer: &Value) -> Result<i64, Fail> {
    answer["deploy_id"].as_i64().ok_or_else(|| Fail::unknown("the server did not say which deploy this is. Check with `rhinoserve status`"))
}

async fn deploy(server: &mut Server, project: &Project, folder: Option<PathBuf>, with_env: bool, wait: bool, timeout: Option<Duration>, json: bool) -> Result<(), Fail> {
    let id = match &folder {
        Some(folder) => upload(server, project, folder, with_env).await?,
        None => {
            if project.view["repo_url"].as_str() == Some("") {
                return Err(Fail::new(FAILED, "no_repository", format!("{0} has no repository. Upload it: rhinoserve deploy {0} --upload <folder>", project.name)));
            }
            if let Some(warning) = not_pushed(project) {
                note(warning);
            }
            let answer = server.call(Method::POST, &format!("/api/v1/projects/{}/deploy", project.id), None, Duration::from_secs(60)).await?;
            deploy_id(&answer)?
        }
    };
    let name = line(&project.name);
    if !wait {
        done(json, &json!({ "project": project.name, "deploy_id": id }), &format!("Deploy {id} of {name} is queued. Watch it: rhinoserve logs {name} --build --follow"));
        return Ok(());
    }
    note(format!("deploy {id} of {name}"));
    let watch = async {
        follow_build(server, project, id, true, timeout, if json { To::Stderr } else { To::Stdout }).await?;
        patiently(server, &format!("/api/v1/deploys/{id}")).await
    };
    // Whatever goes wrong while watching, the deploy itself may go on.
    let unsure = |e: Fail| if [FAILED, UNREACHABLE].contains(&e.exit) { Fail::unknown(format!("{}. Deploy {id} may still be going: check with `rhinoserve status {name}`", e.message)) } else { e };
    let deploy = tokio::select! {
        deploy = watch => deploy.map_err(unsure)?,
        Ok(()) = tokio::signal::ctrl_c() => {
            return Err(Fail::new(INTERRUPTED, "interrupted", format!("stopped watching. Deploy {id} goes on on the server: rhinoserve status {name}")));
        }
    };
    let result = outcome(&deploy, project.id, id, &name);
    if result.is_ok() {
        done(json, &json!({ "project": project.name, "deploy_id": id, "status": "live", "deploy": deploy }), &format!("Deploy {id} of {name} is live."));
    }
    result
}

/// What became of a deploy that is over. Only `live` is success.
fn outcome(deploy: &Value, project: i64, id: i64, name: &str) -> Result<(), Fail> {
    if deploy["project_id"].as_i64() != Some(project) {
        return Err(Fail::new(UNKNOWN, "unknown_outcome", format!("deploy {id} is not one of {name}'s any more. Check with `rhinoserve status {name}`")));
    }
    let why = deploy["error"].as_str();
    let failed = |why: &str| Err(Fail::new(DEPLOY_FAILED, "deploy_failed", format!("deploy {id} failed: {why}. The log: rhinoserve logs {name} --build --deploy {id}")));
    let replaced = |what: &str| Err(Fail::new(REPLACED, "replaced", format!("deploy {id} {what}. See `rhinoserve status {name}`")));
    match (deploy["status"].as_str().unwrap_or(""), why) {
        ("live", _) => Ok(()),
        ("failed", why) => failed(why.unwrap_or("no reason was recorded")),
        ("stopped", Some(why)) => failed(why),
        ("stopped", None) => replaced("went live and was stopped since"),
        ("cancelled", _) => replaced("was cancelled, or replaced by a newer one, before it went live"),
        ("superseded", _) => replaced("went live, and another release has replaced it since"),
        (other, _) => Err(Fail::unknown(format!("deploy {id} is {} and may still be going. See `rhinoserve status {name}`", line(other)))),
    }
}

/// Ask, and go on asking while the server cannot be reached, for at most [`PATIENCE`].
async fn patiently(server: &mut Server, path: &str) -> Result<Value, Fail> {
    let mut since = None;
    loop {
        match server.get(path).await {
            Err(e) if e.exit == UNREACHABLE => wait_or_give_up(&mut since, &e).await?,
            answer => return answer,
        }
    }
}

async fn wait_or_give_up(since: &mut Option<Instant>, why: &Fail) -> Result<(), Fail> {
    let begun = *since.get_or_insert_with(|| {
        note(format!("no answer, trying again: {}", line(&why.message)));
        Instant::now()
    });
    if begun.elapsed() > PATIENCE {
        return Err(Fail::new(why.exit, &why.code, format!("gave up after {} seconds: {}", PATIENCE.as_secs(), why.message)));
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

#[derive(Clone, Copy)]
enum To {
    Stdout,
    Stderr,
    /// Collected, to be printed at the end as JSON.
    Nowhere,
    /// One JSON object for each piece.
    JsonLines,
}

/// Print a piece of a log. False once nobody reads it any more.
fn show(data: &str, deploy: i64, to: To) -> bool {
    // A colour left on would stay on if this is ended with Ctrl-C.
    let text = |terminal: bool| {
        let mut text = clean(data, terminal);
        if text.contains('\u{1b}') {
            text.push_str("\u{1b}[0m");
        }
        text
    };
    match to {
        To::Stdout => print(&text(std::io::stdout().is_terminal())),
        To::Stderr => std::io::stderr().write_all(text(std::io::stderr().is_terminal()).as_bytes()).is_ok(),
        To::JsonLines => print_json(&json!({ "deploy_id": deploy, "data": data })),
        To::Nowhere => true,
    }
}

/// Show a build log. With `follow`, until the deploy is over. Returns what was read.
async fn follow_build(server: &mut Server, project: &Project, id: i64, follow: bool, timeout: Option<Duration>, to: To) -> Result<String, Fail> {
    let (mut cursor, mut all, mut since, begun) = (String::new(), String::new(), None, Instant::now());
    let name = line(&project.name);
    loop {
        if timeout.is_some_and(|t| begun.elapsed() >= t) {
            return Err(Fail::unknown(format!("deploy {id} was not over after {} seconds. It goes on on the server: rhinoserve status {name}", begun.elapsed().as_secs())));
        }
        let page = match server.get(&format!("/api/v1/deploys/{id}/log?cursor={cursor}")).await {
            Ok(page) => page,
            Err(e) if e.exit == UNREACHABLE => {
                // Gone for good is an unknown outcome, not a failed deploy.
                wait_or_give_up(&mut since, &e).await.map_err(|e| Fail::unknown(format!("{}. Deploy {id} may still be going: check with `rhinoserve status {name}`", e.message)))?;
                continue;
            }
            Err(e) => return Err(e),
        };
        since = None;
        let data = page["data"].as_str().unwrap_or("");
        cursor = page["cursor"].as_str().unwrap_or("").to_string();
        if matches!(to, To::Nowhere) {
            all.push_str(data);
        } else if !data.is_empty() {
            // Even if the reader went away: a deploy that is being waited for is still waited for.
            show(data, id, to);
        }
        if page["done"] == json!(true) || (!follow && (data.is_empty() || cursor.is_empty())) {
            return Ok(all);
        }
        if data.is_empty() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

async fn build_log(server: &mut Server, project: &Project, deploy: Option<i64>, follow: bool, json: bool) -> Result<(), Fail> {
    let answer = server.get(&format!("/api/v1/projects/{}", project.id)).await?;
    let mut deploys = answer["deploys"].as_array().into_iter().flatten().filter_map(|d| d["id"].as_i64());
    // Only a deploy of this project, also if the token could read others.
    let id = match deploy {
        Some(wanted) => deploys.find(|id| *id == wanted),
        None => deploys.next(),
    };
    let Some(id) = id else {
        return Err(Fail::new(FAILED, "not_found", format!("{} has no such deploy. See `rhinoserve status {0}`", project.name)));
    };
    let to = match (json, follow) {
        (false, _) => To::Stdout,
        (true, true) => To::JsonLines,
        (true, false) => To::Nowhere,
    };
    let all = follow_build(server, project, id, follow, None, to).await?;
    if json && !follow {
        print_json(&json!({ "deploy_id": id, "log": all }));
    }
    Ok(())
}

/// A value in a query string.
fn encode(value: &str) -> String {
    value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn app_log(server: &mut Server, project: &Project, deploy: Option<i64>, worker: Option<String>, follow: bool, json: bool) -> Result<(), Fail> {
    let mut path = format!("/api/v1/projects/{}/logs?", project.id);
    if let Some(deploy) = deploy {
        path.push_str(&format!("deploy={deploy}&"));
    }
    if let Some(worker) = &worker {
        path.push_str(&format!("worker={}&", encode(worker)));
    }
    let to = match (json, follow) {
        (false, _) => To::Stdout,
        (true, true) => To::JsonLines,
        (true, false) => To::Nowhere,
    };
    let (mut cursor, mut showing, mut all, mut since) = (String::new(), None, String::new(), None);
    // Without --follow: what is there now, not for ever for an app that never stops writing.
    let mut pages = 0;
    loop {
        let page = match server.get(&format!("{path}cursor={cursor}")).await {
            Ok(page) => page,
            Err(e) if follow && e.exit == UNREACHABLE => {
                wait_or_give_up(&mut since, &e).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        since = None;
        let id = page["deploy_id"].as_i64();
        if showing.is_some() && id != showing {
            // Another release: its log is another file.
            note(id.map_or_else(|| "-- there is no release any more --".into(), |id| format!("-- now showing deploy {id} --")));
            showing = id;
            if !cursor.is_empty() {
                cursor.clear();
                continue;
            }
        }
        showing = id;
        let data = page["data"].as_str().unwrap_or("");
        cursor = page["cursor"].as_str().unwrap_or("").to_string();
        pages += 1;
        if matches!(to, To::Nowhere) {
            all.push_str(data);
        } else if !data.is_empty() && !show(data, id.unwrap_or_default(), to) {
            return Ok(());
        }
        if !follow && (data.is_empty() || cursor.is_empty() || pages >= 16) {
            break;
        }
        if data.is_empty() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    if json {
        print_json(&json!({ "deploy_id": showing, "log": all }));
    }
    Ok(())
}

/// The value of `name` for `env set`: typed without being shown, or all of standard input.
fn value_of(name: &str) -> Result<String, Fail> {
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password(format!("Value of {name}: ")).map_err(|e| Fail::usage(format!("the value could not be read: {e}")));
    }
    let mut value = read_stdin()?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    if value.is_empty() {
        return Err(Fail::usage(format!("there was no value on standard input. To set an empty one, put `{name}=` in a file and use --file")));
    }
    Ok(value)
}

async fn env(server: &mut Server, command: EnvCommand, json: bool) -> Result<(), Fail> {
    let short = Duration::from_secs(30);
    let (project, change) = match command {
        EnvCommand::List { project, values } => {
            let project = find(server, project.as_deref()).await?;
            let answer = server.get(&format!("/api/v1/projects/{}/env{}", project.id, if values { "?values=true" } else { "" })).await?;
            if json {
                print_json(&answer);
            } else {
                let rows = answer["variables"].as_array().into_iter().flatten().map(|v| match v["value"].as_str() {
                    Some(value) => format!("{}={}\n", line(v["name"].as_str().unwrap_or("")), line(value)),
                    None => format!("{}\n", line(v["name"].as_str().unwrap_or(""))),
                });
                print(&rows.collect::<String>());
                if answer["variables"].as_array().into_iter().flatten().filter_map(|v| v["value"].as_str()).any(|v| line(v) != v) {
                    note("a value has characters that are not shown as they are, such as a tab. Use --json for the exact values");
                }
            }
            return Ok(());
        }
        EnvCommand::Set { project, name, file } => {
            let set: std::collections::BTreeMap<String, String> = match (name.as_slice(), file) {
                ([], Some(file)) => {
                    let text = if file.as_os_str() == "-" {
                        read_stdin()?
                    } else {
                        std::fs::read_to_string(&file).map_err(|e| Fail::usage(format!("{} could not be read: {e}", file.display())))?
                    };
                    // Only the line's number: what is wrong with it may be a piece of a secret.
                    rhinoserve_core::config::parse_env(&text)
                        .map_err(|e| Fail::usage(format!("{}: {} is not NAME=value", file.display(), e.split(':').next().unwrap_or("a line"))))?
                        .into_iter()
                        .collect()
                }
                // Neither message repeats what was typed: it may be the value.
                ([name], None) if !name.contains('=') => [(name.clone(), value_of(name)?)].into(),
                _ => return Err(Fail::usage("give one variable's name and send its value on standard input, or use --file <file>. A value is never an argument")),
            };
            if set.is_empty() {
                return Err(Fail::usage("there is no NAME=VALUE line in that"));
            }
            (project, json!({ "set": set }))
        }
        EnvCommand::Unset { project, names } => (project, json!({ "unset": names })),
    };
    let project = find(server, Some(&project)).await?;
    let answer = server.call(Method::POST, &format!("/api/v1/projects/{}/env", project.id), Some(change), short).await?;
    let names = |key: &str| answer[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let changed: Vec<_> = ["added", "changed", "removed"].iter().filter(|k| !names(k).is_empty()).map(|k| format!("{k} {}", names(k))).collect();
    let text = if changed.is_empty() { "Nothing changed.".to_string() } else { format!("{}. The app gets this at its next start: rhinoserve restart {}", changed.join("; "), project.name) };
    done(json, &answer, &text);
    Ok(())
}

async fn act(server: &mut Server, project: &str, what: &str, body: Option<Value>, json: bool, say: impl Fn(&str, &Value) -> String) -> Result<(), Fail> {
    let project = find(server, Some(project)).await?;
    let answer = server.call(Method::POST, &format!("/api/v1/projects/{}/{what}", project.id), body, SLOW).await?;
    done(json, &answer, &say(&project.name, &answer));
    Ok(())
}
