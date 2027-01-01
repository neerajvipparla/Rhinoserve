//! Fetching a repository and unpacking files: the work that reads what strangers wrote.
//!
//! The repository, the server it comes from and an uploaded archive are all hostile input. So this
//! runs as a process of its own (`rhinoserve fetch-worker`, in a unit under systemd) with hardly any
//! rights, a limit on its time and memory, and one directory to work in. It reads [`JOB`] there and
//! leaves [`REPORT`] and the files in [`TREE`]. Whoever started it looks at them after it has ended,
//! when nothing can change them any more.
//!
//! In dev mode the same code runs on a thread of Rhino Serve itself.

use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_core::util::{read_regular, redact_urls};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// What to do, as JSON.
pub const JOB: &str = "job.json";
/// How it went, as JSON.
pub const REPORT: &str = "report.json";
/// The files of the release. Made by whoever starts the work, who also owns it.
pub const TREE: &str = "tree";
/// The uploaded archive, for [`Task::Unpack`].
pub const ARCHIVE: &str = "upload.tar.gz";

#[derive(Debug, Serialize, Deserialize)]
pub struct Job {
    pub task: Task,
    pub limits: Limits,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Task {
    /// Which commit is the branch at?
    Look(Repo),
    /// Get the branch's newest commit and unpack its files.
    Fetch(Repo),
    /// Unpack [`ARCHIVE`].
    Unpack,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Repo {
    pub url: String,
    pub branch: String,
    pub rights: Rights,
    /// `known_hosts` lines to trust.
    pub known_hosts: String,
    /// The host's key must be one of them. If not, a host that is not among them is trusted, and its
    /// key ends up in [`Report::new_hosts`].
    pub strict: bool,
}

/// Whose rights a fetch needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rights {
    /// Nobody's: a public repository, one with a key of its own, or an upload.
    Nobody,
    /// The SSH keys or Git credentials that the server's owner set up for root.
    Server,
    /// Root's view of the files on this machine, and no network: the repository is a local folder.
    LocalFolder,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Limits {
    /// All files together, unpacked.
    pub bytes: u64,
    /// Files, folders and links.
    pub entries: u64,
    /// Stop before the disk has less than this left.
    pub min_free: u64,
    pub secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { bytes: 2 << 30, entries: 200_000, min_free: 256 << 20, secs: 300 }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Report {
    /// `None` without a failure: the repository has no such branch.
    pub commit: Option<String>,
    /// The first line of the commit's message.
    pub message: Option<String>,
    /// `known_hosts` lines of hosts that were not known before.
    pub new_hosts: Vec<String>,
    pub failure: Option<Failure>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Failure {
    /// Git (or `ssh`) failed, and this is the end of what it said.
    Git(String),
    /// A sentence for the user.
    Plain(String),
}

/// The report of work that has ended. Anything could be in it, if what it read took it over.
/// Whoever wrote it may have been taken over by what it fetched, so nothing in it is believed.
pub fn read_report(dir: &Path) -> Result<Report> {
    let text = read_regular(&dir.join(REPORT)).context("reading what the fetch reported")?;
    let mut report: Report = serde_json::from_str(&text).context("reading what the fetch reported")?;
    if report.commit.as_ref().is_some_and(|c| !matches!(c.len(), 40 | 64) || !c.bytes().all(|b| b.is_ascii_hexdigit())) {
        bail!("what the fetch reported as the commit is not a commit id");
    }
    report.message = report.message.as_deref().map(one_line);
    report.failure = report.failure.map(|f| match f {
        Failure::Git(said) => Failure::Git(tail(&said)),
        Failure::Plain(why) => Failure::Plain(tail(&why)),
    });
    Ok(report)
}

/// `rhinoserve fetch-worker <dir>`: systemd hands over the key, if there is one, as a credential.
pub fn main(dir: &Path) -> Result<()> {
    // Set for every unit that is given a key. On a server that is a container itself and shares no mounts,
    // the folder is empty, and `ssh` would say that the host refused the key.
    let key = std::env::var_os("CREDENTIALS_DIRECTORY").map(|d| PathBuf::from(d).join("key"));
    if key.as_ref().is_some_and(|k| !k.exists()) {
        let why = "systemd could not hand the project's key to the fetch. This happens on servers that are containers themselves, such as LXC and OpenVZ. Run `mount --make-rshared /` as root on the server, then try again. It has to be run after each start of the server";
        let report = Report { failure: Some(Failure::Plain(why.into())), ..Report::default() };
        return std::fs::write(dir.join(REPORT), serde_json::to_string(&report)?).context("writing the report");
    }
    work(dir, key.as_deref(), &mut std::io::stdout(), &AtomicBool::new(false))
}

/// [`work`] on a thread of this process. Dropping it ends the work soon after.
pub async fn on_a_thread(step: crate::FetchStep) -> Result<()> {
    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = StopOnDrop(Arc::default());
    let stopped = stop.0.clone();
    tokio::task::spawn_blocking(move || {
        let mut log = OpenOptions::new().create(true).append(true).open(&step.log)?;
        let key = step.key.map(|key| (step.dir.join("key"), key));
        if let Some((path, key)) = &key {
            crate::exec::write_private(path, key.as_bytes())?;
        }
        work(&step.dir, key.as_ref().map(|(path, _)| path.as_path()), &mut log, &stopped)
    })
    .await?
}

/// Do the job in `dir`. An error means that there is no report. Setting `stop` ends it early.
pub fn work(dir: &Path, key: Option<&Path>, log: &mut dyn Write, stop: &AtomicBool) -> Result<()> {
    let job: Job = serde_json::from_str(&read_regular(&dir.join(JOB))?)?;
    let deadline = Instant::now() + Duration::from_secs(job.limits.secs);
    let mut worker = Worker { dir, key, log, stop, deadline, limits: job.limits };
    let mut report = Report::default();
    let done = match &job.task {
        Task::Look(repo) => worker.look(repo, &mut report),
        Task::Fetch(repo) => worker.fetch(repo, &mut report),
        Task::Unpack => worker.unpack_upload(),
    };
    if let Err(e) = done {
        report.failure = Some(match e.downcast::<GitFailed>() {
            Ok(GitFailed(said)) => Failure::Git(said),
            Err(e) => Failure::Plain(format!("{e:#}")),
        });
    }
    std::fs::write(dir.join(REPORT), serde_json::to_string(&report)?).context("writing the report")
}

#[derive(Debug)]
struct GitFailed(String);

impl std::fmt::Display for GitFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GitFailed {}

/// Settings for every `git` that talks to a repository's server. They keep its memory use down on a
/// small machine and leave nothing to hooks, submodules or maintenance in the background.
const GIT_SETTINGS: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
    "protocol.ext.allow=never",
    // One pack file, which the limit on the size of a file then covers.
    "transfer.unpackLimit=1",
    "pack.threads=1",
    "core.bigFileThreshold=16m",
    "core.deltaBaseCacheLimit=32m",
    "gc.auto=0",
    "maintenance.auto=false",
    // A server that stops sending.
    "http.lowSpeedLimit=1000",
    "http.lowSpeedTime=60",
];

struct Worker<'a> {
    dir: &'a Path,
    key: Option<&'a Path>,
    log: &'a mut dyn Write,
    stop: &'a AtomicBool,
    deadline: Instant,
    limits: Limits,
}

impl Worker<'_> {
    fn say(&mut self, text: &str) {
        let _ = writeln!(self.log, "[rhinoserve] {text}");
    }

    fn look(&mut self, repo: &Repo, report: &mut Report) -> Result<()> {
        let wanted = format!("refs/heads/{}", repo.branch);
        // Into a file, so that a server with endless branches fills that and not our memory.
        let answer = self.dir.join("refs");
        let mut git = self.git_to(repo)?;
        git.args(["ls-remote", "--heads", "--", &repo.url, &wanted]);
        let out = File::create(&answer)?;
        let done = self.run(git, out.into());
        report.new_hosts = self.new_hosts(repo);
        done?;
        report.commit = parse_ls_remote(&read_regular(&answer)?, &wanted);
        Ok(())
    }

    fn fetch(&mut self, repo: &Repo, report: &mut Report) -> Result<()> {
        let bare = self.dir.join("repo.git");
        let done = self.clone(repo, &bare, true).or_else(|e| {
            // Files on a plain web server, without Git behind it.
            if e.to_string().contains("does not support shallow capabilities") { self.clone(repo, &bare, false) } else { Err(e) }
        });
        report.new_hosts = self.new_hosts(repo);
        done?;

        let commit = self.ask(&bare, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{}^{{commit}}", repo.branch)])?;
        if commit.len() < 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("git did not name a commit for branch `{}`", repo.branch);
        }
        report.message = Some(one_line(&self.ask(&bare, &["log", "-1", "--no-show-signature", "--format=%s", &commit])?)).filter(|m| !m.is_empty());

        // `git archive` and not a checkout: there is no working copy for a hook or filter to act on.
        let mut git = local_git(&bare);
        git.args(["archive", "--format=tar", &commit]);
        let mut child = git.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("running `git`")?;
        let tar = child.stdout.take().expect("piped");
        let unpacked = self.unpack(tar, false);
        if unpacked.is_err() {
            let _ = child.kill();
        }
        let ended = child.wait_with_output()?;
        unpacked?;
        if !ended.status.success() {
            return Err(GitFailed(tail(&String::from_utf8_lossy(&ended.stderr))).into());
        }
        report.commit = Some(commit);

        let tree = self.dir.join(TREE);
        if tree.join(".gitmodules").is_file() {
            self.say("note: this repository has submodules, and Rhino Serve does not fetch them. Their folders are empty");
        }
        if read_regular(&tree.join(".gitattributes")).is_ok_and(|t| t.contains("filter=lfs")) {
            self.say("note: this repository keeps files in Git LFS, and Rhino Serve does not fetch them. In their place are small text files that start with `version https://git-lfs`");
        }
        Ok(())
    }

    fn clone(&mut self, repo: &Repo, into: &Path, shallow: bool) -> Result<()> {
        let mut git = self.git_to(repo)?;
        git.args(["clone", "--quiet", "--bare", "--single-branch", "--no-tags", "--no-local", "--template="]);
        if shallow {
            git.arg("--depth=1");
        }
        git.arg(format!("--branch={}", repo.branch)).args(["--", &repo.url]).arg(into);
        self.run(git, Stdio::null())
    }

    /// A `git` that may use the network, set up for this repository.
    fn git_to(&mut self, repo: &Repo) -> Result<Command> {
        let mut git = Command::new("git");
        for setting in GIT_SETTINGS {
            git.args(["-c", setting]);
        }
        let schemes = match (repo.rights, repo.url.split_once("://")) {
            // Never on to plain http, where anyone on the way could change the code.
            (Rights::Server, Some(("https", _))) => "https:ssh",
            // The owner's settings may send one kind of address to another.
            (Rights::Server, _) => "git:http:https:ssh",
            (Rights::LocalFolder, _) => "file",
            (_, Some(("https", _))) => "https",
            (_, Some(("http", _))) => "http:https",
            (_, Some(("git", _))) => "git",
            _ => "ssh",
        };
        // Git passes this to a shell, so it holds no path itself.
        git.env("GIT_SSH_COMMAND", r#"exec ssh -F "$RHINOSERVE_SSH_CONFIG""#)
            .env("RHINOSERVE_SSH_CONFIG", self.ssh_config(repo)?)
            // Or Git tries it out first, and if that fails it does not say why.
            .env("GIT_SSH_VARIANT", "ssh")
            .env("GIT_ALLOW_PROTOCOL", schemes)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .current_dir(self.dir);
        if repo.rights == Rights::Nobody {
            git.env("GIT_CONFIG_GLOBAL", "/dev/null");
        }
        Ok(git)
    }

    fn known_hosts(&self) -> PathBuf {
        self.dir.join("known_hosts")
    }

    fn ssh_config(&self, repo: &Repo) -> Result<PathBuf> {
        std::fs::write(self.known_hosts(), format!("{}\n", repo.known_hosts.trim_end()))?;
        let quoted = |path: &Path| -> Result<String> {
            let path = path.to_str().filter(|p| !p.contains(['"', '\\', '%', '$', '\n'])).context("the data directory has a name that `ssh` cannot use")?;
            Ok(format!("\"{path}\""))
        };
        let mut hosts = quoted(&self.known_hosts())?;
        let rest = match (self.key, repo.rights) {
            (Some(key), _) => format!(
                "IdentityFile {}\nIdentitiesOnly yes\nIdentityAgent none\nPreferredAuthentications publickey\nGlobalKnownHostsFile /dev/null\n",
                quoted(key)?
            ),
            (None, Rights::Server) => {
                hosts.push_str(" ~/.ssh/known_hosts ~/.ssh/known_hosts2");
                // Of two values for a setting the first one counts.
                "Include ~/.ssh/config\nInclude /etc/ssh/ssh_config\n".to_string()
            }
            (None, _) => "IdentityFile none\nIdentityAgent none\nGlobalKnownHostsFile /dev/null\n".to_string(),
        };
        let strict = if repo.strict { "yes" } else { "accept-new" };
        let path = self.dir.join("ssh_config");
        std::fs::write(
            &path,
            format!(
                "BatchMode yes\nConnectTimeout 20\nServerAliveInterval 15\nServerAliveCountMax 4\n\
                 StrictHostKeyChecking {strict}\nUserKnownHostsFile {hosts}\nHashKnownHosts no\nUpdateHostKeys no\nCheckHostIP no\n\
                 ForwardAgent no\nForwardX11 no\nPermitLocalCommand no\nControlMaster no\nControlPath none\n{rest}"
            ),
        )?;
        Ok(path)
    }

    /// What `ssh` added to the hosts it was told to trust.
    fn new_hosts(&self, repo: &Repo) -> Vec<String> {
        let now = read_regular(&self.known_hosts()).unwrap_or_default();
        now.lines().filter(|l| !l.is_empty() && !repo.known_hosts.lines().any(|known| known == *l)).map(str::to_string).collect()
    }

    /// Run a `git` and pass on what it says, without passwords, to the log.
    fn run(&mut self, mut git: Command, stdout: Stdio) -> Result<()> {
        let (from, into) = std::io::pipe()?;
        let mut child = git.stdin(Stdio::null()).stdout(stdout).stderr(into).process_group(0).spawn().context("running `git`")?;
        drop(git); // and with it our own copy of the pipe
        let (tx, rx) = mpsc::sync_channel(64);
        std::thread::spawn(move || {
            let (mut from, mut line) = (BufReader::new(from), Vec::new());
            // Line by line, but without keeping an endless one in memory.
            while from.by_ref().take(4096).read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                if tx.send(redact_urls(String::from_utf8_lossy(&line).trim_end())).is_err() {
                    return;
                }
                line.clear();
            }
        });
        let (mut said, mut lines, mut ended) = (Vec::<String>::new(), 0, None);
        let trouble = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    lines += 1;
                    if lines <= 1000 {
                        let _ = writeln!(self.log, "{line}");
                    }
                    if said.len() == 20 {
                        said.remove(0);
                    }
                    said.push(line);
                }
                // Nobody is left that could say anything, or the one that matters has ended.
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if ended.is_some() {
                        break None;
                    }
                    ended = child.try_wait()?;
                }
            }
            if let Err(e) = self.check() {
                break Some(e);
            }
        };
        if trouble.is_some() {
            crate::exec::kill_group(child.id() as i32, libc::SIGKILL);
        }
        let status = child.wait()?;
        crate::exec::kill_group(child.id() as i32, libc::SIGKILL);
        match trouble {
            Some(e) => Err(e),
            None if status.success() => Ok(()),
            None => Err(GitFailed(tail(&said.join("\n"))).into()),
        }
    }

    /// The answer of a `git` that only reads what was fetched.
    fn ask(&self, repo: &Path, args: &[&str]) -> Result<String> {
        let out = local_git(repo).args(args).stdin(Stdio::null()).output().context("running `git`")?;
        if !out.status.success() {
            return Err(GitFailed(tail(&String::from_utf8_lossy(&out.stderr))).into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Is there a reason to stop?
    fn check(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            bail!("it was stopped");
        }
        if Instant::now() >= self.deadline {
            bail!("it took longer than {} seconds", self.limits.secs);
        }
        self.room_for(0)
    }

    fn room_for(&self, bytes: u64) -> Result<()> {
        match crate::stats::disk_free_bytes(self.dir) {
            Some(free) if free < self.limits.min_free.saturating_add(bytes) => {
                bail!("there is not enough room on the disk: {} MB is free, and {} MB has to stay free. Delete files you no longer need, then try again", free >> 20, self.limits.min_free >> 20)
            }
            _ => Ok(()),
        }
    }

    fn unpack_upload(&mut self) -> Result<()> {
        const DAMAGED: &str = "the archive is damaged or was cut off; nothing of it was used";
        let mut file = File::open(self.dir.join(ARCHIVE)).context("opening the upload")?;
        let mut magic = [0; 2];
        if file.read_exact(&mut magic).is_err() || magic != [0x1f, 0x8b] {
            bail!("this is not a .tar.gz file. Make one with: tar -czf app.tar.gz -C <folder> .");
        }
        std::io::Seek::rewind(&mut file)?;
        let mut gzip = Command::new("gzip")
            .arg("-dc")
            .stdin(file)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("running `gzip`")?;
        let mut tar = gzip.stdout.take().expect("piped");
        let unpacked = self.unpack(&mut tar, true).and_then(|n| {
            // Empty blocks follow the last file, and only when `gzip` has written them all does it say
            // whether the file was whole.
            let rest = std::io::copy(&mut tar.by_ref().take(16 << 20), &mut std::io::sink())?;
            if rest == 16 << 20 {
                bail!("the archive goes on after its end");
            }
            Ok(n)
        });
        drop(tar);
        let whole = gzip.wait()?;
        match unpacked {
            // Cut off where `gzip` noticed it, which is the better explanation.
            _ if whole.code().is_some_and(|c| c != 0) => bail!(DAMAGED),
            Err(e) => Err(e),
            Ok(_) if !whole.success() => bail!(DAMAGED),
            Ok(0) => bail!("the archive is empty"),
            Ok(n) => {
                self.say(&format!("unpacked {n} files and folders"));
                Ok(())
            }
        }
    }

    /// Unpack a tar stream into [`TREE`] and count what was in it. Nothing is ever replaced, and
    /// nothing is written through a link, so a name can only lead to where it says.
    ///
    /// With `upload`, links that leave the tree and setuid files are refused. A repository may have
    /// them: whoever can push to it can make them in the build as well, and root follows none.
    fn unpack(&mut self, input: impl Read, upload: bool) -> Result<u64> {
        let mut tree = Tree { root: self.dir.join(TREE), folders: HashSet::from([PathBuf::new()]), entries: 0, limit: self.limits.entries };
        let mut bytes = 0u64;
        let mut archive = tar::Archive::new(input);
        // Without the parser's own words: those quote the bytes it could not read.
        let damaged = |_: std::io::Error| anyhow!("the archive is damaged, or what is packed in it is not a tar file");
        for entry in archive.entries().map_err(damaged)? {
            let mut entry = entry.map_err(damaged)?;
            self.check()?;
            let kind = entry.header().entry_type();
            if kind.is_pax_global_extensions() {
                continue;
            }
            let raw = entry.path_bytes().into_owned();
            let shown = one_line(&String::from_utf8_lossy(&raw));
            let path = inside(&raw).map_err(|why| anyhow!("the archive was refused: `{shown}` {why}"))?;
            let refuse = |why: &str| anyhow!("the archive was refused: `{shown}` {why}");
            if kind.is_dir() {
                tree.folder(&path).map_err(|e| refuse(&format!("{e:#}")))?;
                continue;
            }
            if path.as_os_str().is_empty() {
                return Err(refuse("has no name"));
            }
            tree.folder(path.parent().unwrap_or(Path::new(""))).map_err(|e| refuse(&format!("{e:#}")))?;
            tree.count()?;
            let target = tree.root.join(&path);
            let place = |e: std::io::Error| match e.kind() {
                std::io::ErrorKind::AlreadyExists => refuse("is in it twice"),
                _ => refuse(&format!("could not be written: {e}")),
            };
            if kind.is_file() || kind.is_contiguous() {
                let mode = entry.header().mode().map_err(damaged)?;
                if upload && mode & 0o6000 != 0 {
                    return Err(refuse("is a setuid or setgid file. Remove that with `chmod a-s`"));
                }
                // The data then starts with a list of the holes, which would end up in the file.
                let sparse = entry.pax_extensions().map_err(damaged)?.is_some_and(|all| all.flatten().any(|x| x.key_bytes().starts_with(b"GNU.sparse")));
                if sparse {
                    return Err(refuse("is stored as a sparse file, which is not supported. On a Mac, add `--no-read-sparse` to the tar command"));
                }
                let size = entry.size();
                bytes = bytes.saturating_add(size);
                if bytes > self.limits.bytes {
                    bail!("the files are larger than {} MB unpacked, which is the limit", self.limits.bytes >> 20);
                }
                self.room_for(size)?;
                let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&target).map_err(place)?;
                let mut buffer = vec![0; 128 * 1024];
                let mut written = 0;
                loop {
                    let n = entry.read(&mut buffer).map_err(damaged)?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buffer[..n]).with_context(|| format!("writing `{shown}`"))?;
                    written += n as u64;
                    if self.stop.load(Ordering::Relaxed) || Instant::now() >= self.deadline {
                        self.check()?;
                    }
                }
                if written != size {
                    bail!("the archive was cut off in the middle of `{shown}`; nothing of it was used");
                }
                file.set_permissions(std::fs::Permissions::from_mode(if mode & 0o111 != 0 { 0o755 } else { 0o644 }))?;
            } else if kind.is_symlink() {
                let to = entry.link_name_bytes().ok_or_else(|| refuse("is a link to nowhere"))?.into_owned();
                let depth = path.components().count() - 1;
                if upload && !stays_inside(&to, depth) {
                    return Err(refuse(&format!("is a link that points outside the archive, to `{}`", one_line(&String::from_utf8_lossy(&to)))));
                }
                std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&to), &target).map_err(place)?;
            } else if kind.is_hard_link() {
                let to = entry.link_name_bytes().ok_or_else(|| refuse("is a link to nowhere"))?.into_owned();
                let first = inside(&to).ok().filter(|p| tree.folders.contains(p.parent().unwrap_or(Path::new("")))).map(|p| tree.root.join(p));
                match first {
                    Some(first) if std::fs::symlink_metadata(&first).is_ok_and(|m| m.is_file()) => std::fs::hard_link(first, &target).map_err(place)?,
                    _ => return Err(refuse("is a second name for a file that is not in the archive before it")),
                }
            } else {
                return Err(refuse("is not a file, folder or link (devices and pipes are refused)"));
            }
        }
        Ok(tree.entries)
    }
}

/// `git` on a repository that is already here. It reads no settings but that repository's own, which
/// only we write: a setting could name a program to run on files that ask for it.
fn local_git(repo: &Path) -> Command {
    let mut git = Command::new("git");
    // A file larger than this is passed on in pieces, not held in memory.
    git.args(["-c", "core.bigFileThreshold=16m"]);
    git.arg("--git-dir").arg(repo).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("LC_ALL", "C");
    git
}

struct Tree {
    root: PathBuf,
    /// The folders made so far. As nothing is ever replaced, they stay folders.
    folders: HashSet<PathBuf>,
    entries: u64,
    limit: u64,
}

impl Tree {
    fn count(&mut self) -> Result<()> {
        self.entries += 1;
        if self.entries > self.limit {
            bail!("there are more than {} files and folders, which is the limit", self.limit);
        }
        Ok(())
    }

    /// Make sure that this is a folder, with everything above it.
    fn folder(&mut self, path: &Path) -> Result<()> {
        if self.folders.contains(path) {
            return Ok(());
        }
        let mut so_far = PathBuf::new();
        for part in path.components() {
            so_far.push(part);
            if self.folders.contains(&so_far) {
                continue;
            }
            self.count()?;
            let full = self.root.join(&so_far);
            std::fs::create_dir(&full).map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => anyhow!("goes through `{}`, which is not a folder", one_line(&so_far.to_string_lossy())),
                _ => anyhow!("could not be made: {e}"),
            })?;
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(0o755))?;
            self.folders.insert(so_far.clone());
        }
        Ok(())
    }
}

/// A name from an archive as a path below its top, or why it is not one.
fn inside(raw: &[u8]) -> Result<PathBuf, &'static str> {
    let mut path = PathBuf::new();
    for part in Path::new(std::ffi::OsStr::from_bytes(raw)).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            Component::ParentDir => return Err("has `..` in its name"),
            Component::RootDir | Component::Prefix(_) => return Err("has an absolute path"),
        }
    }
    Ok(path)
}

/// Does a link `depth` folders down lead to a place in the tree? `..` only counts at the start,
/// where the folders above are known to be real ones: after a name, which may be a link itself, it
/// could lead anywhere.
fn stays_inside(target: &[u8], depth: usize) -> bool {
    let (mut up, mut named) = (0, false);
    for part in Path::new(std::ffi::OsStr::from_bytes(target)).components() {
        match part {
            Component::ParentDir if named => return false,
            Component::ParentDir => up += 1,
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    up <= depth && !target.is_empty()
}

/// Text from outside on one line of reasonable length.
pub fn one_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().chars().filter(|c| !c.is_control()).take(200).collect()
}

/// The end of a longer text, which is where the reason is.
fn tail(text: &str) -> String {
    let start = text.len().saturating_sub(3000);
    text[(start..=text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(0)..].trim().to_string()
}

fn parse_ls_remote(output: &str, reference: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == reference && sha.len() >= 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then(|| sha.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    struct Place(tempfile::TempDir);

    impl Place {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(TREE)).unwrap();
            Self(dir)
        }

        fn at(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        /// Do a job and return its report and log.
        fn run(&self, task: Task, limits: Limits) -> (Report, String) {
            std::fs::write(self.at(JOB), serde_json::to_string(&Job { task, limits }).unwrap()).unwrap();
            let mut log = Vec::new();
            work(self.0.path(), None, &mut log, &AtomicBool::new(false)).unwrap();
            (read_report(self.0.path()).unwrap(), String::from_utf8(log).unwrap())
        }

        fn files(&self) -> Vec<String> {
            fn walk(dir: &Path, top: &Path, out: &mut Vec<String>) {
                for e in std::fs::read_dir(dir).unwrap().flatten() {
                    out.push(e.path().strip_prefix(top).unwrap().display().to_string());
                    if e.file_type().unwrap().is_dir() {
                        walk(&e.path(), top, out);
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.at(TREE), &self.at(TREE), &mut out);
            out.sort();
            out
        }
    }

    fn sh(dir: &Path, script: &str) {
        let out = Command::new("sh").arg("-ec").arg(script).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn repository(script: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh(dir.path(), &format!("git init -q -b main . && git config user.email t@example.com && git config user.name t && git config commit.gpgsign false && {script}"));
        dir
    }

    fn local(dir: &tempfile::TempDir, branch: &str) -> Repo {
        Repo { url: dir.path().display().to_string(), branch: branch.into(), rights: Rights::LocalFolder, known_hosts: String::new(), strict: false }
    }

    fn failure(report: &Report) -> String {
        match &report.failure {
            Some(Failure::Git(said)) => format!("git: {said}"),
            Some(Failure::Plain(why)) => why.clone(),
            None => panic!("it did not fail: {report:?}"),
        }
    }

    #[test]
    fn a_branch_is_fetched_and_unpacked_with_its_commit_and_without_its_history() {
        let repo = repository(
            "echo old >a && git add . && git commit -qm old && mkdir -p bin && echo new >a && echo '#!/bin/sh' >bin/run && chmod +x bin/run && ln -s ../a bin/link \
             && printf '[submodule \"x\"]\\n' >.gitmodules && echo '*.psd filter=lfs' >.gitattributes && git add . && git commit -qm 'Fix login

             More about it' && git branch other",
        );
        let place = Place::new();
        let (report, log) = place.run(Task::Fetch(local(&repo, "main")), Limits::default());
        assert!(report.failure.is_none(), "{report:?}");
        let head = Command::new("git").arg("-C").arg(repo.path()).args(["rev-parse", "HEAD"]).output().unwrap();
        assert_eq!(report.commit.as_deref(), Some(String::from_utf8_lossy(&head.stdout).trim()));
        assert_eq!(report.message.as_deref(), Some("Fix login"));
        assert_eq!(place.files(), [".gitattributes", ".gitmodules", "a", "bin", "bin/link", "bin/run"]);
        assert_eq!(std::fs::read_to_string(place.at("tree/a")).unwrap(), "new\n");
        let mode = |f: &str| std::fs::symlink_metadata(place.at(f)).unwrap().mode() & 0o777;
        assert_eq!((mode("tree/a"), mode("tree/bin/run"), mode("tree/bin")), (0o644, 0o755, 0o755));
        assert!(log.contains("does not fetch them. Their folders are empty") && log.contains("Git LFS"), "{log}");
        let commits = Command::new("git").arg("--git-dir").arg(place.at("repo.git")).args(["rev-list", "--all", "--count"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&commits.stdout).trim(), "1", "only the newest commit was transferred");
    }

    #[test]
    fn looking_finds_the_commit_of_one_branch_and_says_when_there_is_no_such_branch() {
        let repo = repository("echo a >a && git add . && git commit -qm a && git branch feature/main");
        let (report, _) = Place::new().run(Task::Look(local(&repo, "main")), Limits::default());
        assert_eq!(report.commit.map(|c| c.len()), Some(40));
        let (report, _) = Place::new().run(Task::Look(local(&repo, "mai")), Limits::default());
        assert!(report.commit.is_none() && report.failure.is_none(), "{report:?}");
        let (report, _) = Place::new().run(Task::Fetch(local(&repo, "mai")), Limits::default());
        assert!(failure(&report).contains("mai not found"), "{report:?}");
    }

    #[test]
    fn neither_an_address_nor_a_branch_can_be_an_option_or_run_a_program() {
        let mark = tempfile::tempdir().unwrap();
        let hit = mark.path().join("hit");
        let repo = repository("echo a >a && git add . && git commit -qm a");
        for (url, branch) in [
            (format!("ext::sh -c touch% {}", hit.display()), "main".to_string()),
            (format!("--upload-pack=touch {};", hit.display()), "main".to_string()),
            (format!("fd::17/{}", hit.display()), "main".to_string()),
            (repo.path().display().to_string(), format!("--upload-pack=touch {};", hit.display())),
        ] {
            for rights in [Rights::Nobody, Rights::Server, Rights::LocalFolder] {
                let task = |repo| if rights == Rights::Nobody { Task::Look(repo) } else { Task::Fetch(repo) };
                let (report, _) = Place::new().run(task(Repo { url: url.clone(), branch: branch.clone(), rights, known_hosts: String::new(), strict: true }), Limits::default());
                assert!(report.commit.is_none(), "{url} {branch}");
                assert!(!hit.exists(), "{url} {branch} ran a program");
            }
        }
    }

    #[test]
    fn a_repository_with_rights_to_nothing_cannot_name_a_folder_on_this_machine() {
        let repo = repository("echo a >a && git add . && git commit -qm a");
        for url in [repo.path().display().to_string(), format!("file://{}", repo.path().display())] {
            let (report, _) = Place::new().run(Task::Fetch(Repo { url, rights: Rights::Nobody, ..local(&repo, "main") }), Limits::default());
            assert!(failure(&report).contains("not allowed"), "{report:?}");
        }
    }

    #[test]
    fn an_encrypted_address_is_never_left_for_a_plain_one() {
        let place = Place::new();
        for (url, rights, allowed) in [
            ("https://example.com/a", Rights::Nobody, "https"),
            ("https://example.com/a", Rights::Server, "https:ssh"),
            ("http://example.com/a", Rights::Nobody, "http:https"),
        ] {
            let (mut log, stop) = (Vec::new(), AtomicBool::new(false));
            let mut worker = Worker { dir: place.0.path(), key: None, log: &mut log, stop: &stop, deadline: Instant::now(), limits: Limits::default() };
            let git = worker.git_to(&Repo { url: url.into(), branch: "main".into(), rights, known_hosts: String::new(), strict: false }).unwrap();
            let got = git.get_envs().find(|(name, _)| *name == "GIT_ALLOW_PROTOCOL").unwrap().1.unwrap();
            assert_eq!(got, allowed, "{url} {rights:?}");
        }
    }

    #[test]
    fn a_server_that_never_answers_is_given_up_on() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let repo = Repo {
            url: format!("git://{}/a", server.local_addr().unwrap()),
            branch: "main".into(),
            rights: Rights::Nobody,
            known_hosts: String::new(),
            strict: true,
        };
        let started = Instant::now();
        let (report, _) = Place::new().run(Task::Fetch(repo), Limits { secs: 1, ..Limits::default() });
        assert!(failure(&report).contains("longer than 1 seconds"), "{report:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_repository_too_large_for_the_limits_is_refused() {
        let repo = repository("head -c 3000000 /dev/zero >big && for i in 1 2 3; do echo $i >$i; done && git add . && git commit -qm a");
        let fetch = |limits| failure(&Place::new().run(Task::Fetch(local(&repo, "main")), limits).0);
        assert!(fetch(Limits { bytes: 2 << 20, ..Limits::default() }).contains("larger than 2 MB unpacked"));
        assert!(fetch(Limits { entries: 3, ..Limits::default() }).contains("more than 3 files"));
        assert!(fetch(Limits { min_free: 1 << 60, ..Limits::default() }).contains("not enough room on the disk"));
    }

    #[test]
    fn ssh_trusts_only_what_it_is_told_to_and_a_project_key_stands_alone() {
        let place = Place::new();
        let config = |key: Option<&Path>, rights, strict| {
            let (mut log, stop) = (Vec::new(), AtomicBool::new(false));
            let worker = Worker { dir: place.0.path(), key, log: &mut log, stop: &stop, deadline: Instant::now(), limits: Limits::default() };
            let repo = Repo { url: "git@example.com:a/b".into(), branch: "main".into(), rights, known_hosts: "example.com ssh-ed25519 AAAA".into(), strict };
            std::fs::read_to_string(worker.ssh_config(&repo).unwrap()).unwrap()
        };
        let own = config(Some(Path::new("/run/credentials/u/key")), Rights::Nobody, true);
        for line in ["StrictHostKeyChecking yes", "IdentityFile \"/run/credentials/u/key\"", "IdentitiesOnly yes", "IdentityAgent none", "GlobalKnownHostsFile /dev/null", "BatchMode yes"] {
            assert!(own.lines().any(|l| l == line), "{line} in {own}");
        }
        assert!(!own.contains("~/.ssh") && !own.contains("Include"), "{own}");
        let servers = config(None, Rights::Server, false);
        assert!(servers.contains("StrictHostKeyChecking accept-new") && servers.contains("~/.ssh/known_hosts") && servers.ends_with("Include ~/.ssh/config\nInclude /etc/ssh/ssh_config\n"), "{servers}");
        for c in [own, servers] {
            // Not with the settings of whoever runs this.
            std::fs::write(place.at("c"), c.replace("~/.ssh", &place.at("ssh").display().to_string())).unwrap();
            let out = Command::new("ssh").arg("-G").arg("-F").arg(place.at("c")).arg("example.com").output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    // ---- archives ----

    enum Is<'a> {
        File(&'a str, u32),
        Folder,
        Link(&'a str),
        HardLink(&'a str),
        Kind(u8),
    }

    /// An archive with exactly these names in it: the library would refuse to write some of them.
    fn archive(entries: &[(&str, Is)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, is) in entries {
            let mut h = tar::Header::new_ustar();
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            let (kind, mode, to, body) = match is {
                Is::File(body, mode) => (b'0', *mode, "", *body),
                Is::Folder => (b'5', 0o755, "", ""),
                Is::Link(to) => (b'2', 0o777, *to, ""),
                Is::HardLink(to) => (b'1', 0o644, *to, ""),
                Is::Kind(kind) => (*kind, 0o644, "", ""),
            };
            h.as_old_mut().linkname[..to.len()].copy_from_slice(to.as_bytes());
            h.set_entry_type(tar::EntryType::new(kind));
            h.set_mode(mode);
            h.set_size(body.len() as u64);
            h.set_cksum();
            tar.extend(h.as_bytes());
            tar.extend(body.as_bytes());
            tar.resize(tar.len().next_multiple_of(512), 0);
        }
        tar.extend([0; 1024]);
        tar
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x"), data).unwrap();
        Command::new("gzip").arg("-c").arg(dir.path().join("x")).output().unwrap().stdout
    }

    fn upload(packed: &[u8], limits: Limits) -> (Place, Report) {
        let place = Place::new();
        std::fs::write(place.at(ARCHIVE), packed).unwrap();
        let (report, _) = place.run(Task::Unpack, limits);
        (place, report)
    }

    #[test]
    fn an_upload_is_unpacked_with_links_that_stay_inside() {
        let (place, report) = upload(
            &gzip(&archive(&[
                ("./", Is::Folder),
                ("./app", Is::File("binary", 0o755)),
                ("./deep/er/file", Is::File("x", 0o600)),
                ("./deep/er/up", Is::Link("../../app")),
                ("./.bin", Is::Link("deep/er")),
                ("./again", Is::HardLink("./app")),
            ])),
            Limits::default(),
        );
        assert!(report.failure.is_none(), "{report:?}");
        assert_eq!(place.files(), [".bin", "again", "app", "deep", "deep/er", "deep/er/file", "deep/er/up"]);
        assert_eq!(std::fs::read_to_string(place.at("tree/deep/er/up")).unwrap(), "binary");
        assert_eq!(std::fs::metadata(place.at("tree/again")).unwrap().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(place.at("tree/deep/er/file")).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn a_report_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let read = |report: &str| {
            std::fs::write(dir.path().join(REPORT), report).unwrap();
            read_report(dir.path())
        };
        let report = |commit: &str| format!(r#"{{"commit":"{commit}","message":"a\nb","new_hosts":[],"failure":null}}"#);
        assert_eq!(read(&report(&"a1".repeat(20))).unwrap().message.as_deref(), Some("a"));
        for commit in ["", "abc", "é".repeat(20).as_str(), "../".repeat(20).as_str()] {
            assert!(read(&report(commit)).is_err(), "{commit}");
        }
    }

    #[test]
    fn an_archive_made_by_the_systems_tar_works() {
        let from = tempfile::tempdir().unwrap();
        let long = "n".repeat(150);
        sh(from.path(), &format!("mkdir -p src/{long} && echo hi >src/{long}/{long} && echo x >src/é && tar -czf out.tgz -C src ."));
        let (place, report) = upload(&std::fs::read(from.path().join("out.tgz")).unwrap(), Limits::default());
        assert!(report.failure.is_none(), "{report:?}");
        assert_eq!(std::fs::read_to_string(place.at(&format!("tree/{long}/{long}"))).unwrap(), "hi\n");
    }

    #[test]
    fn archives_that_reach_outside_or_hold_more_than_files_are_refused() {
        let outside = tempfile::tempdir().unwrap();
        let out = outside.path().to_str().unwrap();
        let absolute = format!("{out}/planted");
        for (what, entries, why) in [
            ("absolute", vec![(absolute.as_str(), Is::File("x", 0o644))], "absolute path"),
            ("dots", vec![("../planted", Is::File("x", 0o644))], "`..`"),
            ("dots inside", vec![("a/../../planted", Is::File("x", 0o644))], "`..`"),
            ("dots in a folder", vec![("a/../..", Is::Folder)], "`..`"),
            ("link to an absolute path", vec![("l", Is::Link("/etc/passwd"))], "points outside"),
            ("link up", vec![("a/l", Is::Link("../../x"))], "points outside"),
            ("link up through a link", vec![("up", Is::Link(".")), ("l", Is::Link("up/up/up/../../x"))], "points outside"),
            ("empty link", vec![("l", Is::Link(""))], "link"),
            ("file through a link", vec![("d", Is::Link("e")), ("e", Is::Folder), ("d/planted", Is::File("x", 0o644))], "not a folder"),
            ("folder over a link", vec![("d", Is::Link("e")), ("d", Is::Folder)], "not a folder"),
            ("file below a file", vec![("f", Is::File("x", 0o644)), ("f/g", Is::File("x", 0o644))], "not a folder"),
            ("the same file twice", vec![("f", Is::File("x", 0o644)), ("f", Is::File("y", 0o644))], "twice"),
            ("file over a link", vec![("f", Is::Link("g")), ("f", Is::File("y", 0o644))], "twice"),
            ("hard link outside", vec![("h", Is::HardLink("/etc/passwd"))], "not in the archive"),
            ("hard link up", vec![("h", Is::HardLink("../../etc/passwd"))], "not in the archive"),
            ("hard link to a link", vec![("l", Is::Link("x")), ("h", Is::HardLink("l"))], "not in the archive"),
            ("setuid", vec![("s", Is::File("x", 0o4755))], "setuid"),
            ("setgid", vec![("s", Is::File("x", 0o2755))], "setuid or setgid"),
            ("character device", vec![("n", Is::Kind(b'3'))], "devices"),
            ("block device", vec![("n", Is::Kind(b'4'))], "devices"),
            ("pipe", vec![("n", Is::Kind(b'6'))], "pipes"),
            ("sparse", vec![("n", Is::Kind(b'S'))], ""),
            ("nothing", vec![], "empty"),
        ] {
            let (place, report) = upload(&gzip(&archive(&entries)), Limits::default());
            let said = failure(&report);
            assert!(said.contains(why), "{what}: {said}");
            assert!(!said.chars().any(char::is_control), "{what}: {said}");
            assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none(), "{what} wrote outside");
            assert!(!place.at("planted").exists() && !place.at("tree/e/planted").exists(), "{what} wrote through a link");
        }
    }

    #[test]
    fn a_sparse_file_from_a_mac_is_refused_and_not_unpacked_wrongly() {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append_pax_extensions([("GNU.sparse.major", b"1".as_slice())]).unwrap();
        let mut h = tar::Header::new_ustar();
        h.set_size(1);
        h.set_mode(0o644);
        tar.append_data(&mut h, "app", b"x".as_slice()).unwrap();
        let (_, report) = upload(&gzip(&tar.into_inner().unwrap()), Limits::default());
        assert!(failure(&report).contains("sparse"), "{report:?}");
    }

    #[test]
    fn a_damaged_or_cut_off_archive_is_noticed_wherever_it_ends() {
        let noise: String = (0..200_000u32).map(|i| char::from(b'a' + (i.wrapping_mul(2654435761) >> 27) as u8 % 26)).collect();
        let whole = archive(&[("a", Is::File(&noise, 0o644)), ("b", Is::File("x", 0o644))]);
        let packed = gzip(&whole);
        for cut in [10, packed.len() / 2, packed.len() - 9, packed.len() - 1] {
            let (_, report) = upload(&packed[..cut], Limits::default());
            assert!(failure(&report).contains("cut off"), "{cut}: {report:?}");
        }
        // Whole as far as gzip can tell.
        let (_, report) = upload(&gzip(&whole[..100_000]), Limits::default());
        assert!(failure(&report).contains("cut off") || failure(&report).contains("damaged"), "{report:?}");
        for not_one in [&b"PK\x03\x04 a zip"[..], b"", b"\x1f"] {
            assert!(failure(&upload(not_one, Limits::default()).1).contains("not a .tar.gz"), "{not_one:?}");
        }
        assert!(failure(&upload(&gzip(&[b'x'; 5000]), Limits::default()).1).contains("damaged"));
    }

    #[test]
    fn a_small_archive_cannot_unpack_to_more_than_the_limits() {
        let zeros = "0".repeat(3 << 20);
        let bomb = gzip(&archive(&[("a", Is::File(&zeros, 0o644))]));
        assert!(bomb.len() < 10_000);
        let (place, report) = upload(&bomb, Limits { bytes: 1 << 20, ..Limits::default() });
        assert!(failure(&report).contains("larger than 1 MB unpacked"), "{report:?}");
        assert!(place.files().is_empty(), "refused before it was written");
        // Folders that are only implied count as well.
        let (_, report) = upload(&gzip(&archive(&[("a/b/c/d/e/f", Is::File("x", 0o644))])), Limits { entries: 5, ..Limits::default() });
        assert!(failure(&report).contains("more than 5 files"), "{report:?}");
        let mut endless = archive(&[("a", Is::File("x", 0o644))]);
        endless.resize(endless.len() + (17 << 20), 0);
        assert!(failure(&upload(&gzip(&endless), Limits::default()).1).contains("after its end"));
    }

    #[test]
    fn a_report_is_read_as_the_untrusted_text_it_is() {
        let place = Place::new();
        assert!(read_report(place.0.path()).is_err(), "none was written");
        std::os::unix::fs::symlink("/etc/passwd", place.at(REPORT)).unwrap();
        assert!(format!("{:#}", read_report(place.0.path()).unwrap_err()).contains("regular file"));
    }
}
