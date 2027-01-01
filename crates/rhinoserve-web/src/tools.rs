//! Node.js, Python, Go, pnpm, Yarn and uv for apps that need them, in the version each release asks for.
//!
//! [`mise`](https://mise.jdx.dev) does the downloading, in a pinned version whose checksum is built in.
//! It never sees a repository: `rhinoserve-build` reads the version, and mise gets it as an argument. It
//! runs as a user of its own, in the sandbox builds have, and can write to one new folder only.
//!
//! Every version gets a folder in [`Runner::tools_dir`], such as `node-24.24.0`. While it is being
//! filled it belongs to the installer's user and is closed. The last thing that happens to it is that
//! root takes it and opens it, so a folder that is root's and open is complete, and anything else is
//! what an interrupted installation left. A release's `Plan::path` names the folders it was built with:
//! they stay for as long as that release can be started.
//!
//! [`Runner::tools_dir`]: rhinoserve_run::Runner::tools_dir

use crate::background::Stored;
use crate::https::{let_through, release_arch, set_mode};
use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_build::{Want, resolve, runs, satisfies, stable};
use rhinoserve_core::models::{Plan, status};
use rhinoserve_run::exec::{append_log, private_dir, remove_dir, run_logged};
use rhinoserve_run::{BuildStep, StepEnd, ToolStep, stats};
use sha2::{Digest, Sha512};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;

const MISE_VERSION: &str = "2026.12.21";
/// The SHA-512 of that release's Linux archives, by the names Rust and mise use for the CPU. Change
/// them together with the version, from `SHASUMS512.txt` on mise's release page, after checking the
/// archives with `gh attestation verify <archive> --repo jdx/mise`. Nothing older than 2026.12.17: it
/// trusted a key that Node.js had revoked (GHSA-6mpx-394w-6p3x).
const MISE_SHA512: [(&str, &str, &str); 2] = [
    ("amd64", "x64", "005eda20865e7a3e69192aa49becd8b05cedb70798d6816b57f2041ed0331ad97194df0e860fd1a89d6e54cfa82b996c993226f24fafdddd4e00af790b8135c2"),
    ("arm64", "arm64", "19531bf9788744214f2c78248abe1b30131805f8a80c10934c9c0c8791c8d6348855d9047c9fb4c9fdd54c6b59ec4aa2796ae502525d8ddb7509ce22f2a74fa3"),
];

/// Go is the largest: a 70 MB archive that unpacks to 270 MB. mise itself is 80 and 250 MB.
const NEEDS_MB: u64 = 600;
const INSTALL_TIMEOUT: Duration = Duration::from_secs(600);
const ASK_TIMEOUT: Duration = Duration::from_secs(60);
/// From here on Node.js does not start without the system library `libatomic.so.1`.
const NODE_NEEDS_LIBATOMIC: u64 = 25;

/// Install what this release needs and the server does not have, and write down in its plan where it is.
///
/// The plan is saved before the lock goes, so [`prune`] never sees a tool that nothing seems to use.
pub async fn provide(
    state: &AppState,
    project_id: i64,
    deploy_id: i64,
    release: &mut Stored,
    wants: &[Want],
    env: &[(String, String)],
    log: &Path,
) -> Result<()> {
    let Some(base) = state.runner.tools_dir() else {
        for w in wants {
            if let Some(file) = &w.named_in {
                append_log(log, &format!("{file} asks for {} {}. In dev mode, Rhino Serve uses what is installed on this computer", w.name(), w.asked()));
            }
        }
        return Ok(());
    };
    // An owner who builds it elsewhere has commands that only fetch the result.
    let rust = release.plan.stack == "rust" && runs(&release.plan, &["cargo"]);
    if wants.is_empty() && !rust {
        return Ok(());
    }
    let _only_one = state.tools_lock.lock().await;
    let base = base.as_path();
    if let Some(ours) = base.parent() {
        let_through(ours)?;
    }
    std::fs::create_dir_all(base)?;
    set_mode(base, 0o755)?;
    let job = Job { state, base, deploy: deploy_id, log };

    let mut programs: Vec<&str> = wants.iter().filter(|w| w.system.is_some()).map(|w| w.program()).collect();
    programs.extend(rust.then_some("cargo"));
    let have = job.on_this_server(project_id, &programs, env).await?;
    if rust && !have.contains_key("cargo") {
        bail!(
            "this is a Rust app, and Rust is not installed on this server. We recommend building it somewhere else, such as in GitHub Actions, \
             and deploying the result: compiling Rust takes more memory than a small server has. To build here anyway, install Rust for all users, then deploy again"
        );
    }
    for w in wants {
        match (have.get(w.program()), &w.system) {
            (Some(v), Some(range)) if satisfies(w.tool, range, v) => {
                append_log(log, &format!("{} {v}, which is installed on this server ({})", w.name(), why(w)));
            }
            _ => {
                release.plan.path.push(job.get(w).await?);
                // After each one: if the next one fails, this one is still there for the next try.
                state.db.set_deploy_plan(deploy_id, &serde_json::to_string(release)?)?;
            }
        }
    }
    Ok(())
}

/// What may help when installing packages failed.
pub fn hint(state: &AppState, wants: &[Want], step: &str) -> Option<&'static str> {
    let our_choice = wants.iter().any(|w| w.tool == "python" && w.named_in.is_none()) && state.runner.tools_dir().is_some();
    (our_choice && (step.contains("install") || step.contains("uv sync"))).then_some(
        "Nothing in the repository asks for a Python version. Older releases of some packages only have ready-made files for an older Python, \
         and have to be compiled for a newer one. If that is what went wrong, write 3.12 in a file named .python-version, then push again",
    )
}

/// The variables a release is built and run with: `env`, with the release's own tools first on the `PATH`.
pub fn environment(state: &AppState, plan: &Plan, release: &Path, mut env: Vec<(String, String)>) -> Result<Vec<(String, String)>> {
    let theirs = env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone());
    let mut set = |key: &str, value: String| {
        env.retain(|(k, _)| k != key);
        env.push((key.into(), value));
    };
    if !plan.path.is_empty() {
        // `join` leaves an absolute path as it is.
        let mut dirs: Vec<PathBuf> = plan.path.iter().map(|p| release.join(p)).collect();
        if let Some(gone) = dirs.iter().find(|d| !d.starts_with(release) && !d.is_dir()) {
            bail!("the tools this release was built with are missing: {} does not exist. Deploy again to install them", gone.display());
        }
        let rest = theirs.unwrap_or_else(|| match std::env::var("PATH") {
            Ok(path) if state.runner.tools_dir().is_none() => path,
            _ => rhinoserve_run::systemd::SANDBOX_PATH.into(),
        });
        dirs.extend(std::env::split_paths(&rest));
        set("PATH", std::env::join_paths(dirs)?.to_string_lossy().into_owned());
    }
    if plan.stack == "python" {
        // Without this, what an app prints stays in a buffer and its log looks empty.
        set("PYTHONUNBUFFERED", "1".into());
        // uv would put a Python of its own in the project's home.
        set("UV_PYTHON_DOWNLOADS", "never".into());
    }
    Ok(env)
}

/// Delete every version that neither a release which can still be started nor a project's newest deploy
/// was built with, and what interrupted installations left.
pub async fn prune(state: &AppState) {
    let Some(base) = state.runner.tools_dir() else {
        return;
    };
    // Something is being installed right now. The deploy it is for clears up when it is done.
    let Ok(_only_one) = state.tools_lock.try_lock() else {
        return;
    };
    let state = state.clone();
    let done = tokio::task::spawn_blocking(move || prune_now(&state, &base)).await;
    if let Ok(Err(e)) = done {
        tracing::warn!("clearing out unused tools: {e:#}");
    }
}

/// Anything that goes wrong while finding out what is in use ends this before anything is deleted.
fn prune_now(state: &AppState, base: &Path) -> Result<()> {
    let mut deploys = state.db.unfinished_deploys()?;
    let mut try_again = false;
    for project in state.db.list_projects()? {
        // One that failed is usually tried again, and should not have to download everything again.
        let newest = state.db.list_deploys(project.id, 1)?;
        try_again |= newest.iter().any(|d| d.status == status::FAILED);
        deploys.extend(newest);
        deploys.extend(state.db.get_deploy(project.current_deploy_id.unwrap_or_default())?);
        // The list goes back further than the releases that are kept.
        let kept = state.db.runnable_deploys(project.id)?;
        deploys.extend(kept.into_iter().filter(|d| state.paths.release_dir(project.id, d.id).exists()));
    }
    let mut used = HashSet::new();
    for plan in deploys.iter().filter_map(|d| d.plan.as_deref()) {
        let plan: Plan = serde_json::from_str(plan)?;
        used.extend(plan.path.iter().filter_map(|p| Some(Path::new(p).strip_prefix(base).ok()?.components().next()?.as_os_str().to_owned())));
    }
    if !used.is_empty() || try_again {
        used.insert(mise_folder().into());
    }
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        if !used.contains(&entry.file_name()) {
            remove_dir(&entry.path())?;
        }
    }
    Ok(())
}

fn mise_folder() -> String {
    format!("mise-{MISE_VERSION}")
}

/// Who decided on the version.
fn why(w: &Want) -> String {
    match &w.named_in {
        Some(file) => format!("{file} asks for {}", w.asked()),
        None => "nothing in the repository asks for a version".into(),
    }
}

/// Where mise gets a tool from.
fn source(w: &Want) -> &'static str {
    match w.tool {
        "pnpm" => "npm:pnpm",
        // Yarn 2 and later have another package name.
        "yarn" if w.range.trim_start_matches('v').starts_with("1") => "npm:yarn",
        "yarn" => "npm:@yarnpkg/cli-dist",
        other => other,
    }
}

/// Complete, as the module's text explains: open, and owned like the folder it is in, by root.
fn is_complete(folder: &Path) -> bool {
    let owner = folder.parent().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.uid());
    std::fs::symlink_metadata(folder).is_ok_and(|m| m.is_dir() && Some(m.uid()) == owner && m.mode() & 0o777 == 0o755)
}

/// The versions in mise's list, and nothing else it may have printed. They become part of a path and of a
/// command.
fn versions_in(text: &str) -> Vec<String> {
    let fine = |v: &&str| v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c));
    text.lines().map(str::trim).filter(fine).map(Into::into).collect()
}

/// `node=v20.11.1`, `go=go version go1.24.1 linux/amd64` -> the program and its version. One that is not
/// there, or does not work, has nothing after the `=`.
fn parse_found(text: &str) -> HashMap<String, String> {
    let version = |words: &str| {
        words.split_whitespace().map(|w| w.trim_start_matches("go").trim_start_matches('v')).find(|w| stable(w).is_some()).map(String::from)
    };
    text.lines().filter_map(|l| l.split_once('=')).filter_map(|(name, said)| Some((name.to_string(), version(said)?))).collect()
}

/// The tools for one deploy. Exists while the lock is held.
struct Job<'a> {
    state: &'a AppState,
    base: &'a Path,
    deploy: i64,
    log: &'a Path,
}

impl Job<'_> {
    /// What the last command printed, when it is for us rather than for the build log.
    fn output(&self) -> PathBuf {
        self.base.join("output")
    }

    fn read_output(&self) -> Result<String> {
        let mut text = Vec::new();
        std::fs::File::open(self.output())?.take(1 << 20).read_to_end(&mut text)?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// The versions of these programs that the project's own user can run. Asked as that user, because what
    /// root finds may be in root's home, and because nothing found there should run as root.
    async fn on_this_server(&self, project: i64, programs: &[&str], env: &[(String, String)]) -> Result<HashMap<String, String>> {
        if programs.is_empty() {
            return Ok(HashMap::new());
        }
        // Not in the release: there, `go` and `pnpm` would switch to the version it names.
        let ask = |p: &&str| format!("echo \"{p}=$({p} {} 2>/dev/null </dev/null)\"", if *p == "go" { "version" } else { "--version" });
        let script = format!("cd / && {}", programs.iter().map(ask).collect::<Vec<_>>().join(" && "));
        remove_dir(&self.output())?;
        let step = BuildStep {
            deploy: self.deploy,
            project,
            cwd: self.state.paths.release_dir(project, self.deploy),
            script,
            first: true,
            env: [env, &[("CI".into(), "1".into()), ("GOTOOLCHAIN".into(), "local".into())]].concat(),
            log: self.output(),
            timeout: ASK_TIMEOUT,
        };
        self.state.runner.run_build_step(step).await.context("looking for installed tools")?;
        Ok(parse_found(&self.read_output()?))
    }

    /// Make sure one tool is there. Returns the folder its programs are in.
    async fn get(&self, w: &Want) -> Result<String> {
        let version = self.pick(w).await?;
        append_log(self.log, &format!("{} {version} ({})", w.name(), why(w)));
        let folder = self.base.join(format!("{}-{version}", w.tool));
        if !is_complete(&folder) {
            if w.tool == "node" && needs_libatomic(&version) {
                self.libatomic(&version).await?;
            }
            self.mise_is_there().await?;
            append_log(self.log, &format!("downloading and installing {} {version}", w.name()));
            self.new_folder(&folder)?;
            let (what, into) = (format!("{}@{version}", source(w)), folder.join("tool").to_string_lossy().into_owned());
            let args = ["install-into", &what, &into];
            let end = self.mise(&folder, &args, self.log, INSTALL_TIMEOUT, "0s");
            let end = crate::logs::capped(self.log, end).await?;
            let problem = match end {
                StepEnd::Success => programs_in(&folder, w.program()).is_none().then(|| "the download does not contain it".to_string()),
                StepEnd::TimedOut => Some(format!("it took longer than {} minutes", INSTALL_TIMEOUT.as_secs() / 60)),
                _ => Some("the lines above say why".into()),
            };
            if let Some(problem) = problem {
                remove_dir(&folder)?;
                bail!("{} {version} could not be installed: {problem}. Check that this server can reach the internet, then deploy again", w.name());
            }
            self.complete(&folder).await?;
        }
        let bin = programs_in(&folder, w.program()).ok_or_else(|| anyhow!("{} has no `{}` in it. Delete that folder, then deploy again", folder.display(), w.program()))?;
        Ok(bin.to_string_lossy().into_owned())
    }

    /// The exact version to use.
    async fn pick(&self, w: &Want) -> Result<String> {
        let prefix = format!("{}-", w.tool);
        let installed: Vec<String> = std::fs::read_dir(self.base)?
            .flatten()
            .filter(|e| is_complete(&e.path()))
            .filter_map(|e| Some(e.file_name().to_str()?.strip_prefix(&prefix)?.to_string()))
            .collect();
        let exact = w.range.trim_start_matches('v');
        if installed.iter().any(|v| v == exact) {
            return Ok(exact.into());
        }
        match self.list(w).await {
            Ok(list) => resolve(w, &list),
            // Their servers being down is no reason to fail when something here fits.
            Err(e) => {
                let v = resolve(w, &installed).map_err(|_| e)?;
                append_log(self.log, &format!("the list of {} versions could not be fetched, so this uses the newest suitable one that is already here", w.name()));
                Ok(v)
            }
        }
    }

    async fn list(&self, w: &Want) -> Result<Vec<String>> {
        self.mise_is_there().await?;
        let folder = self.base.join("list");
        self.new_folder(&folder)?;
        remove_dir(&self.output())?;
        // A version that is named exactly may be from today. For a range, mise leaves out what was
        // published in the last day: a hijacked package is usually noticed by then.
        let age = if stable(w.range.trim_start_matches('v')).is_some() { "0s" } else { "24h" };
        let end = self.mise(&folder, &["ls-remote", source(w)], &self.output(), ASK_TIMEOUT, age).await?;
        remove_dir(&folder)?;
        let text = self.read_output()?;
        let versions = versions_in(&text);
        if end != StepEnd::Success || versions.is_empty() {
            append_log(self.log, text.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n").as_str());
            bail!("the list of {} versions could not be fetched. Check that this server can reach the internet, then deploy again", w.name());
        }
        Ok(versions)
    }

    async fn mise(&self, folder: &Path, args: &[&str], log: &Path, timeout: Duration, minimum_age: &str) -> Result<StepEnd> {
        let mut command = vec![self.base.join(mise_folder()).join("mise").to_string_lossy().into_owned()];
        command.extend(args.iter().map(|a| a.to_string()));
        let env = [
            // Not even the system's: a configuration can name commands to run.
            ("MISE_NO_CONFIG", "1"),
            ("MISE_YES", "1"),
            ("MISE_MINIMUM_RELEASE_AGE", minimum_age),
            // Finished builds only. Compiling takes longer than any build, and needs a compiler.
            ("MISE_NODE_COMPILE", "false"),
            ("MISE_PYTHON_COMPILE", "false"),
            // Or `npm` is a script that calls mise after each global install.
            ("MISE_NODE_NPM_SHIM", "false"),
            ("MISE_DISABLE_UPDATE_WARNING", "1"),
            ("NO_COLOR", "1"),
        ];
        let step = ToolStep {
            deploy: self.deploy,
            dir: folder.into(),
            command,
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            log: log.into(),
            timeout,
        };
        self.state.runner.run_tool_step(step).await.context("running the tool installer")
    }

    /// An empty folder that is not complete, in place of whatever is there.
    fn new_folder(&self, folder: &Path) -> Result<()> {
        if let Some(free) = stats::disk_free_bytes(self.base).map(|b| b / (1024 * 1024)).filter(|mb| *mb < NEEDS_MB) {
            bail!("the disk is almost full: {free} MB is free, and installing tools needs at least {NEEDS_MB} MB. Delete files you no longer need, then deploy again");
        }
        private_dir(folder)
    }

    /// Everything is there. What is on its way to the disk goes first, or a power cut could leave a folder
    /// that looks complete with empty files in it.
    async fn complete(&self, folder: &Path) -> Result<()> {
        remove_dir(&folder.join("work"))?;
        // Root's, but closed: not complete yet, whatever mode the installer gave it.
        set_mode(folder, 0o700)?;
        let root = std::fs::metadata(self.base)?;
        let root = format!("{}:{}", root.uid(), root.gid());
        // Only root may change a tool, whatever mise made of its files. Neither follows links, and nothing of
        // the installer's runs any more.
        for (program, options) in [("chown", ["-R", "-h", &root].as_slice()), ("chmod", &["-R", "go-w"]), ("sync", &["-f"])] {
            let done = Command::new(program).args(options).arg(folder).kill_on_drop(true).status().await.with_context(|| format!("running `{program}`"))?;
            if !done.success() {
                bail!("`{program}` failed on {}", folder.display());
            }
        }
        set_mode(folder, 0o755)
    }

    /// Download mise itself, check it against the built-in checksum and unpack it.
    async fn mise_is_there(&self) -> Result<()> {
        let folder = self.base.join(mise_folder());
        if is_complete(&folder) {
            return Ok(());
        }
        let uname = Command::new("uname").arg("-m").kill_on_drop(true).output().await?;
        let cpu = String::from_utf8_lossy(&uname.stdout).trim().to_string();
        let (_, arch, sha512) = release_arch(&cpu).and_then(|a| MISE_SHA512.iter().find(|(name, ..)| *name == a)).ok_or_else(|| {
            anyhow!("Rhino Serve can install tools on 64-bit Intel, AMD and ARM servers, and this one is {cpu}. Install what the app needs yourself, then deploy again")
        })?;
        let url = format!("https://github.com/jdx/mise/releases/download/v{MISE_VERSION}/mise-v{MISE_VERSION}-linux-{arch}.tar.gz");
        append_log(self.log, &format!("downloading mise {MISE_VERSION}, which installs the tools apps need (once, 80 MB)"));
        self.new_folder(&folder)?;
        let (work, archive) = (folder.join("work"), folder.join("work/mise.tar.gz"));
        private_dir(&work)?;
        let mut curl = Command::new("curl");
        curl.args(["--silent", "--show-error", "--fail", "--location", "--proto", "=https", "--max-time", "600", "-o"]).arg(&archive).arg(&url);
        if !run_logged(curl, self.log, INSTALL_TIMEOUT).await?.success() {
            bail!("could not download {url}. Check that this server can reach the internet, then deploy again");
        }
        let file = archive.clone();
        if tokio::task::spawn_blocking(move || sha512_of(&file)).await?? != *sha512 {
            bail!("the downloaded mise is not the file Rhino Serve expects (its checksum differs), so it was not installed. Try again; if it happens again, something between this server and github.com is changing downloads");
        }
        let mut tar = Command::new("tar");
        tar.args(["--no-same-owner", "-xzf"]).arg(&archive).arg("-C").arg(&work).arg("mise/bin/mise");
        if !run_logged(tar, self.log, INSTALL_TIMEOUT).await?.success() {
            bail!("could not unpack the downloaded mise");
        }
        std::fs::rename(work.join("mise/bin/mise"), folder.join("mise"))?;
        set_mode(&folder.join("mise"), 0o755)?;
        self.complete(&folder).await
    }

    /// Node.js 25 and later need a small library that a fresh Debian 12 or Ubuntu 24.04 does not have. It comes
    /// from the system's own packages.
    async fn libatomic(&self, version: &str) -> Result<()> {
        const UNIT: &str = "rhinoserve-apt-libatomic1";
        let there = async || {
            let known = Command::new("ldconfig").arg("-p").kill_on_drop(true).output().await;
            known.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("libatomic.so.1"))
        };
        if there().await {
            return Ok(());
        }
        append_log(self.log, &format!("Node.js {version} needs the system library libatomic1; installing it with apt-get"));
        // The one that an earlier deploy started may still be at it, and there can be only one.
        let started = Instant::now();
        while started.elapsed() < INSTALL_TIMEOUT
            && Command::new("systemctl").args(["is-active", "--quiet", UNIT]).kill_on_drop(true).status().await.is_ok_and(|s| s.success())
        {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if there().await {
            return Ok(());
        }
        // In a unit of its own: a deploy that is cancelled must not end a package installation halfway.
        // Another one may be going on, such as the updates a new server starts with. One broken package
        // source makes `update` fail, and this package rarely comes from that one. The time limit is for one
        // that hangs: it is longer than both waits for the lock together. needrestart would restart services.
        let script = "apt-get -q -o DPkg::Lock::Timeout=300 update; apt-get -q -y -o DPkg::Lock::Timeout=300 install --no-install-recommends libatomic1";
        let mut apt = Command::new("systemd-run");
        apt.args(["--quiet", "--wait", "--collect", "--unit", UNIT, "-p", "RuntimeMaxSec=1800"])
            .args(["-p", "Environment=DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1", "-p"])
            .arg(format!("StandardOutput=append:{}", self.log.display()))
            .args(["-p", "StandardError=inherit", "--", "/bin/sh", "-c", script]);
        if !run_logged(apt, self.log, INSTALL_TIMEOUT).await.is_ok_and(|s| s.success()) {
            bail!("Node.js {version} needs the system library libatomic, and it could not be installed. Install it yourself (the package is `libatomic1` on Debian and Ubuntu, `libatomic` on most others), then deploy again");
        }
        Ok(())
    }
}

/// Also for a version that is not finished, such as `27.0.0-alpha.1`.
fn needs_libatomic(node: &str) -> bool {
    node.split('.').next().and_then(|major| major.parse::<u64>().ok()).is_some_and(|major| major >= NODE_NEEDS_LIBATOMIC)
}

/// Where in an installed tool's folder this program is. mise keeps the layout of each download.
fn programs_in(folder: &Path, program: &str) -> Option<PathBuf> {
    let tool = folder.join("tool");
    let mut places = vec![tool.join("bin"), tool.join("node_modules/.bin"), tool.clone()];
    places.extend(std::fs::read_dir(&tool).into_iter().flatten().flatten().map(|e| e.path()));
    places.into_iter().find(|p| p.join(program).is_file())
}

fn sha512_of(file: &Path) -> Result<String> {
    let mut hash = Sha512::new();
    std::io::copy(&mut std::fs::File::open(file)?, &mut hash)?;
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::state::test_state_with_runner;
    use rhinoserve_core::models::RunKind;
    use rhinoserve_run::{ProcessSpec, ProcessStatus, Runner, StartSpec, Started};
    use std::sync::{Arc, Mutex};

    /// Stands in for mise: has a list of versions, and "installs" a program that prints its version.
    pub(crate) struct FakeMise {
        dev: rhinoserve_run::DevRunner,
        dir: tempfile::TempDir,
        pub(crate) ran: Mutex<Vec<String>>,
        offline: Mutex<bool>,
    }

    impl FakeMise {
        pub(crate) fn new() -> Arc<Self> {
            let fake = Self { dev: Default::default(), dir: tempfile::tempdir().unwrap(), ran: Default::default(), offline: Default::default() };
            folder(&fake.base(), &mise_folder(), 0o755);
            Arc::new(fake)
        }
        pub(crate) fn base(&self) -> PathBuf {
            self.dir.path().join("opt/tools")
        }
        fn folders(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(self.base()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.retain(|n| !n.starts_with("mise-") && n != "output");
            names.sort();
            names
        }
    }

    fn folder(base: &Path, name: &str, mode: u32) -> PathBuf {
        let dir = base.join(name);
        std::fs::create_dir_all(dir.join("tool/bin")).unwrap();
        set_mode(&dir, mode).unwrap();
        dir
    }

    #[async_trait::async_trait]
    impl Runner for FakeMise {
        async fn start(&self, spec: StartSpec) -> Result<Started> {
            self.dev.start(spec).await
        }
        async fn stop(&self, instance: i64, grace: Duration) {
            self.dev.stop(instance, grace).await;
        }
        async fn is_running(&self, instance: i64) -> bool {
            self.dev.is_running(instance).await
        }
        async fn stop_all(&self) {
            self.dev.stop_all().await;
        }
        async fn run_build_step(&self, step: BuildStep) -> Result<StepEnd> {
            self.dev.run_build_step(step).await
        }
        async fn run_before_deploy(&self, step: BuildStep, kept: Vec<PathBuf>, memory_mb: Option<u32>) -> Result<StepEnd> {
            self.dev.run_before_deploy(step, kept, memory_mb).await
        }
        async fn start_process(&self, spec: ProcessSpec) -> Result<()> {
            self.dev.start_process(spec).await
        }
        async fn processes(&self, prefix: &str) -> Result<Vec<ProcessStatus>> {
            self.dev.processes(prefix).await
        }
        async fn stop_processes(&self, names: &[String]) -> Result<()> {
            self.dev.stop_processes(names).await
        }
        fn tools_dir(&self) -> Option<PathBuf> {
            Some(self.base())
        }
        async fn run_tool_step(&self, step: ToolStep) -> Result<StepEnd> {
            assert!(!is_complete(&step.dir), "not complete before it is done");
            self.ran.lock().unwrap().push(step.command[1..].join(" "));
            if *self.offline.lock().unwrap() {
                std::fs::write(step.log, "mise ERROR could not resolve host\n")?;
                return Ok(StepEnd::Exited(1));
            }
            if step.command[1] == "ls-remote" {
                std::fs::write(step.log, "mise WARN 3 versions are hidden\n1.1.0\n1.1.1\n1.2.0\n$(id)\n2.0.0-rc1\n")?;
                return Ok(StepEnd::Success);
            }
            let (tool, version) = step.command[2].split_once('@').unwrap();
            let program = if tool == "python" { "python3" } else { tool };
            let bin = Path::new(&step.command[3]).join("bin");
            std::fs::create_dir_all(&bin)?;
            if version == "1.1.1" {
                std::fs::write(bin.join("half"), "")?;
                return Ok(StepEnd::Killed(9));
            }
            std::fs::create_dir_all(step.dir.join("work/cache"))?;
            std::fs::write(bin.join(program), format!("#!/bin/sh\necho fake {version}\n"))?;
            set_mode(&bin.join(program), 0o777)?;
            Ok(StepEnd::Success)
        }
    }

    fn node(range: &str) -> Want {
        Want { tool: "node", range: range.into(), named_in: Some(".nvmrc".into()), system: Some(range.into()) }
    }

    fn plan() -> Plan {
        Plan { stack: "node".into(), install: None, build: vec![], run: RunKind::Command { cmd: "node x".into() }, health: None, rate_limit: None, memory_mb: None, path: vec![] }
    }

    fn stored(plan: Plan) -> Stored {
        Stored { plan, background: Default::default(), background_file: Default::default() }
    }

    struct Server {
        state: AppState,
        fake: Arc<FakeMise>,
        project: i64,
    }

    impl Server {
        fn new() -> Self {
            let fake = FakeMise::new();
            let state = test_state_with_runner(fake.clone());
            let project = state.db.create_project("api", "/r", "main").unwrap();
            Self { state, fake, project }
        }
        /// A deploy that is being built and asks for this Node.js. Returns its plan or the error, and its log.
        async fn deploy(&self, range: &str) -> (i64, Result<Plan>, String) {
            let (state, db) = (&self.state, &self.state.db);
            let id = db.create_deploy(self.project, "main", "test").unwrap();
            db.set_deploy_status(id, status::BUILDING).unwrap();
            std::fs::create_dir_all(state.paths.release_dir(self.project, id)).unwrap();
            let log = state.paths.build_log(self.project, id);
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            let mut release = stored(plan());
            let result = provide(state, self.project, id, &mut release, &[node(range)], &[], &log).await;
            (id, result.map(|()| release.plan), std::fs::read_to_string(log).unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn two_versions_live_side_by_side_until_no_release_needs_them() {
        let s = Server::new();
        let (a, plan_a, log) = s.deploy("1.1.0").await;
        let plan_a = plan_a.unwrap();
        assert!(log.contains("Node.js 1.1.0 (.nvmrc asks for 1.1.0)") && log.contains("downloading and installing Node.js 1.1.0"), "{log}");
        let dir = s.fake.base().join("node-1.1.0");
        assert_eq!(plan_a.path, [dir.join("tool/bin").to_string_lossy()]);
        assert!(is_complete(&dir) && !dir.join("work").exists(), "open to everyone, and the download is gone");
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!(mode(dir.join("tool/bin/node")), 0o755, "nobody else can change it, whatever mise made of it");
        s.state.db.promote_deploy(s.project, a).unwrap();
        let (b, plan_b, _) = s.deploy("^1.1").await;
        assert!(plan_b.unwrap().path[0].contains("node-1.2.0"), "the newest that fits");
        prune(&s.state).await;
        assert_eq!(s.fake.folders(), ["node-1.1.0", "node-1.2.0"], "one is live, one is being built");

        // The same version again: nothing to ask and nothing to download.
        s.fake.ran.lock().unwrap().clear();
        s.deploy("v1.1.0").await.1.unwrap();
        assert!(s.fake.ran.lock().unwrap().is_empty());

        // B goes live. A can still be rolled back to, until its files are deleted.
        for d in s.state.db.unfinished_deploys().unwrap() {
            s.state.db.set_deploy_status(d.id, status::FAILED).unwrap();
        }
        s.state.db.promote_deploy(s.project, b).unwrap();
        prune(&s.state).await;
        assert_eq!(s.fake.folders(), ["node-1.1.0", "node-1.2.0"]);
        remove_dir(&s.state.paths.release_dir(s.project, a)).unwrap();
        // The newest deploy asked for it too, until there is a newer one.
        let newest = s.state.db.create_deploy(s.project, "main", "test").unwrap();
        s.state.db.set_deploy_status(newest, status::FAILED).unwrap();
        prune(&s.state).await;
        assert_eq!(s.fake.folders(), ["node-1.2.0"]);
        assert!(s.fake.base().join(mise_folder()).exists());
        s.state.db.delete_project(s.project).unwrap();
        prune(&s.state).await;
        assert_eq!(std::fs::read_dir(s.fake.base()).unwrap().count(), 0, "nothing uses any of it, mise included");
    }

    #[tokio::test]
    async fn what_a_failed_deploy_downloaded_is_kept_for_the_next_try() {
        let s = Server::new();
        let mise = s.fake.base().join(mise_folder());
        let fail = |id| s.state.db.set_deploy_status(id, status::FAILED).unwrap();
        // Its build failed.
        fail(s.deploy("1.1.0").await.0);
        prune(&s.state).await;
        assert!(s.fake.folders() == ["node-1.1.0"] && mise.exists());
        // Only mise got that far.
        fail(s.deploy("9").await.0);
        prune(&s.state).await;
        assert!(s.fake.folders().is_empty() && mise.exists());
        // The second of two tools did not install.
        let log = s.state.paths.build_log(s.project, 1);
        let id = s.state.db.create_deploy(s.project, "main", "test").unwrap();
        std::fs::create_dir_all(s.state.paths.release_dir(s.project, id)).unwrap();
        provide(&s.state, s.project, id, &mut stored(plan()), &[node("1.1.0"), node("1.1.1")], &[], &log).await.unwrap_err();
        fail(id);
        prune(&s.state).await;
        assert_eq!(s.fake.folders(), ["node-1.1.0"]);
    }

    #[tokio::test]
    async fn a_rust_app_needs_rust_only_when_a_command_runs_cargo() {
        let s = Server::new();
        let id = s.state.db.create_deploy(s.project, "main", "test").unwrap();
        std::fs::create_dir_all(s.state.paths.release_dir(s.project, id)).unwrap();
        let log = s.state.paths.build_log(s.project, id);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let no_cargo = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/bin/sh", no_cargo.path().join("sh")).unwrap();
        let env = [("PATH".to_string(), no_cargo.path().display().to_string())];
        let provide = async |build: &str| {
            let plan = Plan { stack: "rust".into(), build: vec![build.into()], run: RunKind::Command { cmd: "./app".into() }, ..plan() };
            provide(&s.state, s.project, id, &mut stored(plan), &[], &env, &log).await
        };
        provide("curl -fLo app https://example.com/cargo/app").await.unwrap();
        let e = provide("cd api && cargo build --release").await.unwrap_err().to_string();
        assert!(e.contains("GitHub Actions"), "{e}");
    }

    #[tokio::test]
    async fn an_interrupted_installation_never_looks_finished() {
        let s = Server::new();
        let (_, result, _) = s.deploy("1.1.1").await;
        let e = result.unwrap_err().to_string();
        assert!(e.contains("Node.js 1.1.1 could not be installed: the lines above say why"), "{e}");
        assert!(s.fake.folders().is_empty());
        // Rhino Serve itself was killed halfway, or the machine lost power.
        let half = folder(&s.fake.base(), "node-1.1.0", 0o700);
        std::fs::write(half.join("tool/bin/node"), "half").unwrap();
        prune(&s.state).await;
        assert!(!half.exists(), "cleared out");
        folder(&s.fake.base(), &mise_folder(), 0o755); // went as well, because nothing needs it
        std::fs::write(folder(&s.fake.base(), "node-1.1.0", 0o700).join("tool/bin/node"), "half").unwrap();
        s.deploy("1.1.0").await.1.unwrap();
        assert!(std::fs::read_to_string(half.join("tool/bin/node")).unwrap().contains("fake 1.1.0"), "installed again");
    }

    #[tokio::test]
    async fn a_version_that_does_not_exist_and_a_server_that_is_offline_say_so() {
        let s = Server::new();
        let e = s.deploy("9").await.1.unwrap_err().to_string();
        assert!(e.contains(".nvmrc asks for Node.js 9, and there is no such version"), "{e}");
        s.deploy("1.1.0").await.1.unwrap();
        *s.fake.offline.lock().unwrap() = true;
        let (_, plan, log) = s.deploy("1.1").await;
        assert!(plan.unwrap().path[0].contains("node-1.1.0") && log.contains("could not be fetched"), "what is here will do: {log}");
        let (_, result, log) = s.deploy("1.2").await;
        assert!(result.unwrap_err().to_string().contains("could not be fetched. Check that this server can reach the internet"));
        assert!(log.contains("could not resolve host"), "{log}");
    }

    #[tokio::test]
    async fn clearing_out_waits_for_an_installation_and_stops_when_it_cannot_read_a_plan() {
        let s = Server::new();
        let dir = folder(&s.fake.base(), "node-1.1.0", 0o755);
        let busy = s.state.tools_lock.lock().await;
        prune(&s.state).await;
        assert!(dir.exists());
        drop(busy);
        let d = s.state.db.create_deploy(s.project, "main", "test").unwrap();
        s.state.db.set_deploy_plan(d, "{").unwrap();
        prune(&s.state).await;
        assert!(dir.exists(), "it could be the one that release needs");
        s.state.db.set_deploy_plan(d, "{}").unwrap();
    }

    #[test]
    fn a_releases_tools_come_first_on_the_path_and_missing_ones_are_named() {
        let fake = FakeMise::new();
        let state = test_state_with_runner(fake.clone());
        let bin = folder(&fake.base(), "python-3.1", 0o755).join("tool/bin");
        let path = |env: &[(String, String)]| env.iter().filter(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).collect::<Vec<_>>();
        let mut p = plan();
        assert_eq!(environment(&state, &p, Path::new("/r"), vec![]).unwrap(), [], "plans from before this existed");
        p.stack = "python".into();
        p.path = vec![".venv/bin".into(), bin.to_string_lossy().into_owned()];
        let env = environment(&state, &p, Path::new("/r"), vec![]).unwrap();
        assert_eq!(path(&env), [format!("/r/.venv/bin:{}:{}", bin.display(), rhinoserve_run::systemd::SANDBOX_PATH)]);
        assert!(env.contains(&("PYTHONUNBUFFERED".into(), "1".into())));
        let env = environment(&state, &p, Path::new("/r"), vec![("PATH".into(), "/mine".into())]).unwrap();
        assert_eq!(path(&env), [format!("/r/.venv/bin:{}:/mine", bin.display())]);
        remove_dir(&fake.base().join("python-3.1")).unwrap();
        let e = environment(&state, &p, Path::new("/r"), vec![]).unwrap_err().to_string();
        assert!(e.contains("python-3.1") && e.contains("Deploy again"), "{e}");
    }

    #[test]
    fn unfinished_versions_of_node_need_the_library_too() {
        assert!(needs_libatomic("27.0.0-alpha.0.6.0") && needs_libatomic("25.0.0") && !needs_libatomic("24.24.0"));
    }

    #[test]
    fn reads_what_the_programs_say() {
        let found = parse_found("node=v20.11.1\npnpm=\ngo=go version go1.24.1 linux/amd64\npython3=Python 3.12.3\nuv=uv 0.14.0 (abc 2026-12-17)\ncargo=error: no toolchain\n");
        let get = |k: &str| found.get(k).map(String::as_str);
        assert_eq!([get("node"), get("go"), get("python3"), get("uv")], [Some("20.11.1"), Some("1.24.1"), Some("3.12.3"), Some("0.14.0")]);
        assert_eq!([get("pnpm"), get("cargo")], [None, None]);
        assert_eq!(versions_in("mise WARN x\n1.2.3\n../../etc\n-rf\n3.14.0rc1\n"), ["1.2.3", "3.14.0rc1"]);
    }
}
