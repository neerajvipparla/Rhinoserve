//! Where a release's files come from: a repository, or an upload.
//!
//! Both are hostile input, so the work itself is done by [`rhinoserve_run::fetch`], away from
//! everything else. This module decides what it may use (which key, which host keys, whose rights),
//! turns what Git says into words, and takes the files over once nothing can change them any more.

use crate::deploy::remove_dirs;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use rhinoserve_core::models::Project;
use rhinoserve_core::ssh;
use rhinoserve_core::util::redact_url;
use rhinoserve_run::exec::{append_log, private_dir};
use rhinoserve_run::fetch::{self, Failure, Job, Limits, Repo, Report, Rights, Task};
use rhinoserve_run::{FetchStep, StepEnd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How long asking a repository's server for a branch may take.
const LOOK_SECS: u64 = 30;
/// And how much memory. It is done all the time, also while something is being built.
const LOOK_MEMORY_MB: u32 = 256;
pub const NO_REPO: &str = "this project has no repository. Add its address on the project page, or upload a build";
/// More hosts than one repository can need.
const MAX_SAVED_HOSTS: usize = 10;

/// What a look at the repository found.
pub struct Look {
    /// `None`: it has no such branch.
    pub commit: Option<String>,
    /// Hosts that were trusted for the first time, with their fingerprints.
    pub trusted: Vec<String>,
}

/// The project as it is now, if it is still the same one. SQLite gives the number of a deleted project
/// to the next one, so whoever kept a number while waiting for something has to ask before using it.
pub fn still_there(state: &AppState, project: &Project) -> Result<Option<Project>> {
    Ok(state.db.find_project(project.id)?.filter(|p| (p.created_at, &p.name) == (project.created_at, &project.name)))
}

/// The project that holds the key and the trusted hosts. A preview fetches the same repository, so it
/// uses its parent's.
fn owner_of(state: &AppState, project: &Project) -> Result<Project> {
    let id = project.parent_id.unwrap_or(project.id);
    state.db.get_project(id)?.context("the project is gone")
}

/// How to get at a project's repository, and the key to do it with.
fn access(owner: &Project, branch: &str) -> (Repo, Option<String>) {
    let url = owner.repo_url.clone();
    let host = ssh::address(&url).map(|(host, port)| ssh::known_name(&host, port));
    let key = owner.deploy_key.clone().filter(|_| host.is_some());
    let rights = match &host {
        Some(_) if key.is_some() => Rights::Nobody,
        Some(_) => Rights::Server,
        None if url.starts_with('/') || url.starts_with("file:") => Rights::LocalFolder,
        None if root_has_git_credentials() => Rights::Server,
        None => Rights::Nobody,
    };
    let known_hosts = format!("{}{}", ssh::PUBLISHED, owner.repo_host_keys.as_deref().unwrap_or_default());
    // A host that is known must show one of its known keys. With `accept-new`, `ssh` would also take a
    // new one of another kind.
    let strict = host.is_some_and(|name| ssh::lines_for(&known_hosts, &name).next().is_some());
    (Repo { url, branch: branch.to_string(), rights, known_hosts, strict }, key)
}

/// Did the server's owner set up Git for root, with a password or another way to reach a host? Then an
/// `https://` repository may need that.
fn root_has_git_credentials() -> bool {
    // systemd does not tell a service of root's where that is.
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/root"), PathBuf::from);
    let says_how = |file: &str| {
        std::fs::read_to_string(home.join(file)).is_ok_and(|text| {
            let text = text.to_lowercase();
            ["[credential", "insteadof", "[http", "[include"].iter().any(|setting| text.contains(setting))
        })
    };
    let files = [".gitconfig", ".config/git/config", "/etc/gitconfig"]; // `join` leaves the last one as it is
    home.join(".git-credentials").exists() || home.join(".netrc").exists() || files.into_iter().any(says_how)
}

/// Ask the repository's server which commit the project's branch is at.
pub async fn look(state: &AppState, project: &Project) -> Result<Look> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let owner = owner_of(state, project)?;
    let (repo, key) = access(&owner, &project.branch);
    let report = work(
        state,
        Work {
            // Never the same name twice: the poller and someone on the project page may look at once.
            name: format!("c{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            log: Path::new("/dev/null"),
            task: Task::Look(repo.clone()),
            key: key.clone(),
            secs: LOOK_SECS,
            memory_mb: Some(LOOK_MEMORY_MB),
            upload: None,
            release: None,
        },
    )
    .await?;
    let trusted = remember_hosts(state, &owner, &repo, &report)?;
    match report.failure {
        Some(Failure::Git(said)) => bail!(explain(&said, &repo, key.is_some())),
        Some(Failure::Plain(why)) => bail!("the repository could not be reached: {why}"),
        None => Ok(Look { commit: report.commit, trusted }),
    }
}

/// Get the newest commit of the project's branch into the release directory of a deploy. Returns the
/// commit and the first line of its message.
pub async fn fetch(state: &AppState, project: &Project, deploy_id: i64, log: &Path) -> Result<(String, Option<String>)> {
    if !project.has_repo() {
        bail!(NO_REPO);
    }
    let owner = owner_of(state, project)?;
    let (repo, key) = access(&owner, &project.branch);
    let report = work(
        state,
        Work {
            name: rhinoserve_run::fetch_name(deploy_id),
            log,
            task: Task::Fetch(repo.clone()),
            key: key.clone(),
            secs: Limits::default().secs,
            memory_mb: None,
            upload: None,
            release: Some(state.paths.release_dir(project.id, deploy_id)),
        },
    )
    .await?;
    for host in remember_hosts(state, &owner, &repo, &report)? {
        append_log(log, &format!("connected to {host} for the first time, and will only accept this key from now on"));
    }
    match (report.failure, report.commit) {
        (Some(Failure::Git(said)), _) => bail!(explain(&said, &repo, key.is_some())),
        (Some(Failure::Plain(why)), _) => bail!("fetching the repository failed: {why}"),
        // What this says is not ours, and it ends up in the database and on pages.
        (None, Some(commit)) if commit.len() >= 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok((commit, report.message.map(|m| fetch::one_line(&m)).filter(|m| !m.is_empty())))
        }
        _ => bail!("fetching the repository ended without a commit"),
    }
}

/// Unpack a deploy's upload into its release directory.
pub async fn unpack(state: &AppState, project: &Project, deploy_id: i64, log: &Path) -> Result<()> {
    let upload = state.paths.upload(deploy_id);
    if !upload.exists() {
        bail!("the uploaded file is no longer there. Upload it again");
    }
    let report = work(
        state,
        Work {
            name: rhinoserve_run::fetch_name(deploy_id),
            log,
            task: Task::Unpack,
            key: None,
            secs: Limits::default().secs,
            memory_mb: None,
            upload: Some(upload),
            release: Some(state.paths.release_dir(project.id, deploy_id)),
        },
    )
    .await?;
    match report.failure {
        Some(Failure::Git(why) | Failure::Plain(why)) => bail!(why),
        None => Ok(()),
    }
}

/// Everything a deploy can leave behind in the data directory, besides its logs.
pub fn files_of(state: &AppState, project_id: i64, deploy_id: i64) -> Vec<PathBuf> {
    vec![
        state.paths.release_dir(project_id, deploy_id),
        state.paths.fetch_dir().join(rhinoserve_run::fetch_name(deploy_id)),
        state.paths.upload(deploy_id),
    ]
}

/// What fetches and uploads from before a restart left behind: everything but the uploads that are
/// still waiting to be deployed.
pub fn left_over(state: &AppState, waiting: &[rhinoserve_core::models::Deploy]) -> Vec<PathBuf> {
    let keep: Vec<PathBuf> = waiting.iter().map(|d| state.paths.upload(d.id)).collect();
    [state.paths.fetch_dir(), state.paths.uploads_dir()]
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .filter(|path| !keep.contains(path))
        .collect()
}

struct Work<'a> {
    name: String,
    log: &'a Path,
    task: Task,
    key: Option<String>,
    secs: u64,
    /// If it may not use as much as a build.
    memory_mb: Option<u32>,
    /// The archive, for [`Task::Unpack`]. It is moved, not copied.
    upload: Option<PathBuf>,
    /// Where the unpacked files go.
    release: Option<PathBuf>,
}

/// Do one job in a directory of its own, which is gone afterwards.
async fn work(state: &AppState, work: Work<'_>) -> Result<Report> {
    let dir = state.paths.fetch_dir().join(&work.name);
    let result = work_in(state, work, &dir).await;
    remove_dirs(vec![dir]).await;
    result
}

/// A program wrote more to one file than it may.
const SIGXFSZ: i32 = 25;

async fn work_in(state: &AppState, work: Work<'_>, dir: &Path) -> Result<Report> {
    let mode = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).with_context(|| format!("setting permissions on {}", path.display()));
    let parent = state.paths.fetch_dir();
    std::fs::create_dir_all(&parent)?;
    // Nobody gets in here: whoever does the work is shown its own folder by systemd.
    mode(&parent, 0o700)?;
    private_dir(dir)?;
    let tree = dir.join(fetch::TREE);
    std::fs::create_dir(&tree)?;
    if let Some(upload) = &work.upload {
        let archive = dir.join(fetch::ARCHIVE);
        std::fs::rename(upload, &archive).context("taking the upload")?;
        mode(&archive, 0o644)?;
    }
    let limits = Limits { secs: work.secs, ..Limits::default() };
    let rights = match &work.task {
        Task::Look(repo) | Task::Fetch(repo) => repo.rights,
        Task::Unpack => Rights::Nobody,
    };
    std::fs::write(dir.join(fetch::JOB), serde_json::to_string(&Job { task: work.task, limits })?)?;
    mode(&dir.join(fetch::JOB), 0o644)?;
    if rights == Rights::Nobody {
        // Its user does not exist yet, so the folder is open to all who can reach it. Sticky: what we
        // put there cannot be renamed or replaced.
        mode(&tree, 0o777)?;
        mode(dir, 0o1777)?;
    }

    let run = state.runner.run_fetch(FetchStep {
        name: work.name,
        dir: dir.to_path_buf(),
        rights,
        key: work.key,
        log: work.log.to_path_buf(),
        // The worker keeps the time itself and can say more about it. This is for one that hangs.
        timeout: Duration::from_secs(work.secs + 30),
        memory_mb: work.memory_mb,
    });
    let end = if work.release.is_some() { crate::logs::capped(work.log, run).await? } else { run.await? };
    match end {
        StepEnd::Success => {}
        StepEnd::OutOfMemory => match work.memory_mb.into_iter().chain(state.runner.build_memory_mb()).min() {
            Some(mb) => bail!("it ran out of memory: either it reached the {mb} MB it may use on this server, or the server itself had none left"),
            None => bail!("it ran out of memory: the whole server had none left"),
        },
        StepEnd::TimedOut => bail!("it took longer than {} seconds", work.secs),
        StepEnd::Killed(SIGXFSZ) => bail!("a file in it is larger than 2 GB, which is the limit"),
        StepEnd::Exited(n) | StepEnd::Killed(n) => bail!("the program that fetches and unpacks files stopped unexpectedly ({n})"),
    }
    let report = fetch::read_report(dir)?;
    if let Some(release) = work.release.filter(|_| report.failure.is_none()) {
        // The work is over and nothing of it is left running, so this cannot change any more.
        let meta = std::fs::symlink_metadata(&tree)?;
        if !meta.is_dir() || meta.uid() != std::fs::metadata(&parent)?.uid() {
            bail!("the folder with the unpacked files was replaced; nothing of it was used");
        }
        mode(&tree, 0o700)?;
        private_dir(&release)?;
        std::fs::rename(&tree, &release).context("moving the files to the release")?;
    }
    Ok(report)
}

/// Keep the keys of hosts that were trusted just now, so that from the next time on they have to show
/// the same. Returns their names and fingerprints.
fn remember_hosts(state: &AppState, owner: &Project, repo: &Repo, report: &Report) -> Result<Vec<String>> {
    let host = ssh::address(&repo.url).map(|(host, port)| ssh::known_name(&host, port));
    // Under another name only if the server's own SSH settings gave it one.
    let expected = |line: &str| repo.rights == Rights::Server || host.as_deref().is_some_and(|name| ssh::lines_for(line, name).next().is_some());
    let all: Vec<&str> = report.new_hosts.iter().map(String::as_str).filter(|l| !repo.strict && ssh::is_host_line(l)).collect();
    let mut new: Vec<&str> = all.iter().copied().filter(|l| expected(l)).take(MAX_SAVED_HOSTS).collect();
    // Not to be ignored: its key would never be saved, and so never be checked.
    if let (Some(other), true) = (all.first(), new.is_empty()) {
        bail!("SSH connected to {}, which is not the host Rhino Serve reads from the repository address, so nothing of it was used. Write the address as git@host:owner/repo.git, or with a port as ssh://git@host:2222/owner/repo.git", describe_host(other));
    }
    let Some(project) = still_there(state, owner)? else { return Ok(Vec::new()) };
    let saved = project.repo_host_keys.as_deref().unwrap_or_default();
    // Another first connection may have ended before this one. Only one of them can be the first, and
    // both must have been shown the same key.
    let known = |l: &str| l.split([' ', ',']).next().is_some_and(|name| ssh::lines_for(saved, name).next().is_some());
    if let Some(other) = new.iter().find(|l| known(l) && !saved.lines().any(|s| s == **l)) {
        bail!("{} showed two different host keys at almost the same time. Somebody may be pretending to be this host, so nothing of this was used. Check access again, and compare the fingerprint with the one the host publishes", describe_host(other));
    }
    new.retain(|l| !known(l));
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let mut lines: Vec<&str> = saved.lines().chain(new.iter().copied()).collect();
    if lines.len() > MAX_SAVED_HOSTS {
        lines.drain(..lines.len() - MAX_SAVED_HOSTS);
    }
    state.db.set_repo_host_keys(owner.id, Some(&(lines.join("\n") + "\n")))?;
    let trusted: Vec<String> = new.iter().map(|l| describe_host(l)).collect();
    state.audit("system", "", "project.host_trusted", &project.name, &trusted.join(", "));
    Ok(trusted)
}

/// `host (SHA256:...)`, from a `known_hosts` line.
pub fn describe_host(line: &str) -> String {
    format!("{} ({})", line.split([' ', ',']).next().unwrap_or_default(), ssh::fingerprint(line).unwrap_or_default())
}

/// Why Git could not get at a repository, and what to do about it. Claims no more than what `git` and
/// `ssh` said, which is in the log as well.
fn explain(said: &str, repo: &Repo, has_key: bool) -> String {
    let says = |texts: &[&str]| texts.iter().any(|t| said.contains(t));
    let url = redact_url(&repo.url);
    let host = ssh::address(&repo.url).map(|(host, port)| ssh::known_name(&host, port));
    let name = host.clone().unwrap_or_else(|| url.clone());

    if let Some(host) = &host {
        let unknown = said.lines().find_map(|l| l.split_once("host key is known for ")?.1.split_once(" and you have requested").map(|(name, _)| name));
        if let Some(other) = unknown.filter(|other| other != host) {
            return format!("SSH does not know the host key of {other}, where the server's SSH settings send {host}. Connect there once as root with `ssh`, compare the fingerprint it shows with the one the host publishes, then try again");
        }
        if unknown.is_some() || says(&["REMOTE HOST IDENTIFICATION HAS CHANGED"]) {
            let new = said.split_whitespace().find(|w| w.starts_with("SHA256:")).map(|f| format!(" It is now {}.", f.trim_end_matches('.'))).unwrap_or_default();
            let what_next = if ssh::lines_for(ssh::PUBLISHED, host).next().is_some() {
                "Rhino Serve comes with the keys this host publishes. If it has published new ones, update Rhino Serve".to_string()
            } else if ssh::lines_for(&repo.known_hosts, host).next().is_some() {
                "If the host's owner says that the key was replaced, choose \"Forget the saved host key\" on the project page, then check access again".to_string()
            } else {
                format!("If the host's owner says that the key was replaced, remove the old one as root with: ssh-keygen -R '{host}'")
            };
            return format!("{host} did not show the host key we know it by.{new} Somebody may be pretending to be this host, so nothing was fetched from it. {what_next}");
        }
        if says(&["Permission denied", "Too many authentication failures"]) {
            return if has_key {
                format!("{host} does not accept this project's key. Add the public key from the project page there, with read access, then try again")
            } else {
                format!("{host} does not accept the SSH keys of this server. Create a key for this project on the project page and add it there, with read access")
            };
        }
        if says(&["No user exists for uid"]) {
            return "SSH cannot look up the temporary user it runs as. Install the package libnss-systemd (on Debian and Ubuntu: apt install libnss-systemd), then try again".into();
        }
    }
    if says(&["Could not resolve host"]) {
        return format!("the server cannot find {name}: there is no such name, or its DNS does not answer. Check the repository address");
    }
    if says(&["Connection refused", "onnection timed out", "Operation timed out", "No route to host", "Network is unreachable", "Failed to connect", "Connection reset", "Connection closed"]) {
        return format!("the server cannot connect to {name}. Check the address and port, and whether a firewall is in between");
    }
    if says(&["could not read Username", "could not read Password", "Authentication failed", "terminal prompts disabled", "error: 401", "error: 403"]) {
        let ssh_address = ssh::from_web_address(&repo.url).map(|a| format!(" ({a})")).unwrap_or_default();
        return format!("{url} asks for a password, so it is private, or does not exist. For a private repository use its SSH address{ssh_address}, and create a key for it on the project page");
    }
    if says(&["not found in upstream", "couldn't find remote ref"]) {
        return format!("branch `{}` not found in the repository", repo.branch);
    }
    if says(&["dubious ownership"]) {
        return format!("the folder {url} belongs to another user of this server, and Git refuses to read it as root. To allow it, run as root: git config --system --add safe.directory '{url}'");
    }
    if says(&["epository not found", "could not be found", "does not exist", "not appear to be a git repository", "annot find repository", "not find repository", "error: 404"]) {
        return match (&host, has_key) {
            (None, _) => format!("there is no Git repository at {url}"),
            (Some(host), true) => format!("{host} found no such repository. Check the address. Some hosts, such as GitHub, also say this when a repository does not accept the key: add the public key from the project page to this repository"),
            (Some(host), false) => format!("{host} found no such repository. Check the address. Some hosts, such as GitHub, also say this when the key has no access: create a key for this project on the project page and add it there"),
        };
    }
    let last = said.lines().rev().find(|l| !l.trim().is_empty()).map(fetch::one_line).unwrap_or_else(|| "it gave no reason".into());
    format!("Git could not read {url}: {last}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_state;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

    fn project(state: &AppState, url: &str, key: bool, hosts: Option<&str>) -> Project {
        let id = state.db.create_project(&format!("p{}", state.db.project_count().unwrap()), url, "main").unwrap();
        state.db.set_deploy_key(id, key.then_some(("PRIVATE", "public"))).unwrap();
        state.db.set_repo_host_keys(id, hosts).unwrap();
        state.db.get_project(id).unwrap().unwrap()
    }

    #[test]
    fn each_repository_gets_the_least_that_it_needs() {
        let state = test_state();
        let saved = format!("git.example.com {KEY}\n");
        for (url, key, hosts, rights, uses_key, strict) in [
            ("git@github.com:a/b.git", true, None, Rights::Nobody, true, true),
            ("git@github.com:a/b.git", false, None, Rights::Server, false, true),
            ("git@git.example.com:a/b.git", true, None, Rights::Nobody, true, false),
            ("git@git.example.com:a/b.git", true, Some(saved.as_str()), Rights::Nobody, true, true),
            ("ssh://git@git.example.com:2222/a", true, Some(saved.as_str()), Rights::Nobody, true, false),
            ("git@GIT.example.com:a/b.git", false, Some(saved.as_str()), Rights::Server, false, true),
            // A key is of no use here, so it is not handed out.
            ("git://host/a", true, None, Rights::Nobody, false, false),
            ("/srv/repos/a", true, None, Rights::LocalFolder, false, false),
            ("file:///srv/repos/a", false, None, Rights::LocalFolder, false, false),
        ] {
            let (repo, got) = access(&project(&state, url, key, hosts), "main");
            // `git://` depends on whether this machine's owner has Git credentials.
            let rights_fit = repo.rights == rights || (url.starts_with("git:") && root_has_git_credentials());
            assert!(rights_fit && (got.is_some(), repo.strict) == (uses_key, strict), "{url} {key} {hosts:?}: {repo:?}");
            assert!(repo.known_hosts.contains("github.com"));
        }
    }

    #[test]
    fn a_preview_uses_its_parents_key() {
        let state = test_state();
        let parent = project(&state, "git@github.com:a/b.git", true, None);
        let preview = state.db.create_preview(parent.id, "x", "git@github.com:a/b.git", "x").unwrap();
        let preview = state.db.get_project(preview).unwrap().unwrap();
        assert!(preview.deploy_key.is_none());
        assert!(access(&owner_of(&state, &preview).unwrap(), &preview.branch).1.is_some());
    }

    #[test]
    fn only_the_repositorys_own_host_is_remembered_and_only_the_first_time() {
        let state = test_state();
        let p = project(&state, "ssh://git@git.example.com:2222/a", true, None);
        let (repo, _) = access(&p, "main");
        let report = |lines: &[&str]| Report { new_hosts: lines.iter().map(|l| format!("{l} {KEY}")).collect(), ..Default::default() };
        let first = p.clone();
        let trusted = remember_hosts(&state, &p, &repo, &report(&["[git.example.com]:2222", "github.com", "@cert-authority *", "git.example.com"])).unwrap();
        assert_eq!(trusted, ["[git.example.com]:2222 (SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU)"]);
        let saved = || state.db.get_project(p.id).unwrap().unwrap().repo_host_keys;
        assert_eq!(saved().unwrap(), format!("[git.example.com]:2222 {KEY}\n"));
        assert!(state.db.recent_audit(1, None).unwrap()[0].action == "project.host_trusted");

        // From now on the host is known, so nothing it says adds another key.
        let (repo, _) = access(&state.db.get_project(p.id).unwrap().unwrap(), "main");
        assert!(repo.strict && remember_hosts(&state, &p, &repo, &report(&["[git.example.com]:2222"])).unwrap().is_empty());
        assert_eq!(saved().unwrap().lines().count(), 1);

        // Nor does a connection that began before it was known, and was shown another key.
        let (repo, _) = access(&first, "main");
        let other = Report { new_hosts: vec![ssh::lines_for(ssh::PUBLISHED, "gitlab.com").next().unwrap().replace("gitlab.com", "[git.example.com]:2222")], ..Default::default() };
        assert!(!repo.strict && ssh::is_host_line(&other.new_hosts[0]));
        assert!(remember_hosts(&state, &first, &repo, &other).unwrap_err().to_string().contains("two different host keys"), "and nothing of it is used");
        assert_eq!(saved().unwrap(), format!("[git.example.com]:2222 {KEY}\n"));
        assert!(remember_hosts(&state, &first, &repo, &report(&["[git.example.com]:2222"])).unwrap().is_empty(), "the same key twice is fine");

        // And a host that is not the one in the address is an error, not something to leave out.
        let p = project(&state, "git@git.example.com:a", true, None);
        let (repo, _) = access(&p, "main");
        let error = remember_hosts(&state, &p, &repo, &report(&["[git.example.com]:2222"])).unwrap_err().to_string();
        assert!(error.contains("connected to [git.example.com]:2222 (SHA256:"), "{error}");

        // Deleted meanwhile: what has its number now is another project.
        let (repo, _) = access(&p, "main");
        state.db.delete_project(p.id).unwrap();
        let next = state.db.create_project("next", "", "main").unwrap();
        assert!(remember_hosts(&state, &p, &repo, &report(&["git.example.com"])).unwrap().is_empty());
        assert!(state.db.get_project(next).unwrap().unwrap().repo_host_keys.is_none());
    }

    #[test]
    fn what_git_says_is_explained() {
        let repo = |url: &str, rights, hosts: &str| Repo { url: url.into(), branch: "main".into(), rights, known_hosts: format!("{}{hosts}", ssh::PUBLISHED), strict: true };
        let (github, own, web) = ("git@github.com:a/b.git", "git@git.example.com:a/b.git", "https://github.com/a/b.git");
        let changed = "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nThe fingerprint for the ED25519 key sent by the remote host is\nSHA256:abc.\nHost key verification failed.\nfatal: Could not read from remote repository.";
        let saved = format!("git.example.com {KEY}\n");
        for (url, rights, key, hosts, said, expected) in [
            (own, Rights::Nobody, true, saved.as_str(), changed, &["git.example.com did not show the host key", "SHA256:abc.", "nothing was fetched", "Forget the saved host key"][..]),
            (github, Rights::Nobody, true, "", changed, &["comes with the keys this host publishes"]),
            (own, Rights::Server, false, "", changed, &["ssh-keygen -R 'git.example.com'"]),
            (own, Rights::Nobody, true, saved.as_str(), "No RSA host key is known for git.example.com and you have requested strict checking.\nHost key verification failed.", &["did not show the host key"]),
            (github, Rights::Server, false, "", "No ED25519 host key is known for [alt.example.com]:443 and you have requested strict checking.", &["[alt.example.com]:443", "as root"]),
            (github, Rights::Nobody, true, "", "git@github.com: Permission denied (publickey).", &["does not accept this project's key"]),
            (github, Rights::Server, false, "", "git@github.com: Permission denied (publickey).", &["Create a key for this project"]),
            (github, Rights::Nobody, true, "", "ERROR: Repository not found.\nfatal: Could not read from remote repository.", &["found no such repository", "add the public key"]),
            (own, Rights::Nobody, true, "", "ssh: Could not resolve hostname git.example.com: Name or service not known", &["cannot find git.example.com"]),
            (own, Rights::Nobody, true, "", "ssh: connect to host git.example.com port 22: Connection refused", &["cannot connect to git.example.com", "firewall"]),
            (own, Rights::Nobody, true, "", "No user exists for uid 61234", &["libnss-systemd"]),
            (web, Rights::Nobody, false, "", "fatal: could not read Username for 'https://github.com': terminal prompts disabled", &["asks for a password", "git@github.com:a/b.git"]),
            (web, Rights::Nobody, false, "", "warning: Could not find remote branch main to clone.\nfatal: Remote branch main not found in upstream origin", &["branch `main` not found in the repository"]),
            ("/srv/a", Rights::LocalFolder, false, "", "fatal: '/srv/a' does not appear to be a git repository", &["no Git repository at /srv/a"]),
            ("/srv/a", Rights::LocalFolder, false, "", "fatal: detected dubious ownership in repository at '/srv/a'", &["safe.directory '/srv/a'"]),
            (web, Rights::Nobody, false, "", "something new\n\nfatal: odd \u{1b}[2J\n", &["Git could not read https://github.com/a/b.git: fatal: odd [2J"]),
            (web, Rights::Nobody, false, "", "", &["it gave no reason"]),
        ] {
            let text = explain(said, &repo(url, rights, hosts), key);
            for part in expected {
                assert!(text.contains(part), "`{part}` is not in: {text}");
            }
        }
    }
}
