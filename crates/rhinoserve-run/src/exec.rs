//! Run a command to completion with its output appended to a log file.

use anyhow::{Context, Result, bail};
use std::fs::OpenOptions;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::Command;

/// Every child gets its own process group so that stopping `npm start` also stops the `node`
/// it spawned, instead of orphaning it on the port.
pub fn kill_group(pgid: i32, signal: i32) -> bool {
    // SAFETY: plain libc call with integer arguments.
    unsafe { libc::killpg(pgid, signal) == 0 }
}

/// Kills a command's whole process group when dropped. A task that is cancelled (dropped at an
/// await) would otherwise leave the build running: tokio's `kill_on_drop` only reaches the
/// direct child, not the `npm` or `cargo` it started.
struct GroupGuard(Option<i32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            kill_group(pgid, libc::SIGKILL);
        }
    }
}

pub fn append_log(log: &Path, msg: &str) {
    use std::io::Write;
    // The first line of a project's very first deploy is written before anything else has made
    // the logs directory.
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "[rhinoserve] {msg}");
    }
}

fn open_log(log: &Path) -> Result<std::fs::File> {
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))
}

/// Run `sh -c <script>` in `cwd` as rhinoserve's own user (dev mode; under systemd a build step is
/// a unit, see [`crate::systemd`]).
pub async fn run_shell(
    script: &str,
    cwd: &Path,
    env: &[(String, String)],
    log: &Path,
    timeout: Duration,
) -> Result<ExitStatus> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script).current_dir(cwd).envs(env.iter().cloned());
    run_logged(cmd, log, timeout).await
}

/// `lchown`: changes a symlink itself, never what it points to.
pub fn lchown(path: &Path, uid: u32, gid: u32) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    if unsafe { libc::lchown(c.as_ptr(), uid, gid) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("chown {}", path.display()));
    }
    Ok(())
}

/// A new, empty directory that only rhinoserve's own user can enter, replacing whatever was there.
/// A release is filled in and read here before [`hand_over`] gives it to the project.
pub fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    remove_dir(dir)?;
    std::fs::DirBuilder::new().mode(0o700).create(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Delete a directory with everything in it, if it is there. Blocks: it can take a while.
///
/// With `rm`, because the standard library keeps a file open for every level it goes down. A build
/// that nests a thousand directories would make that fail for good, and leave the whole server
/// without files to open while it tries. `rm` does not follow links either.
pub fn remove_dir(dir: &Path) -> Result<()> {
    if matches!(std::fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(());
    }
    let mut tries = 0;
    loop {
        let out = std::process::Command::new("rm").args(["-rf", "--"]).arg(dir).stdin(Stdio::null()).output().context("running `rm`")?;
        if out.status.success() {
            return Ok(());
        }
        tries += 1;
        if tries == 5 {
            let why = String::from_utf8_lossy(&out.stderr);
            bail!("deleting {}: {}", dir.display(), why.lines().next().unwrap_or("`rm` failed"));
        }
        // A `git` or `tar` that was killed just now may still finish its last write in there, and then
        // the directory is not empty.
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Give a release to the project's user.
///
/// That user may already have processes running: the live release, or something an earlier build
/// left behind. If one of them could change the tree while root walks it, it could put a link where
/// a directory was and have root hand it files anywhere on the machine. So `root` must be a
/// directory nobody else can enter (see [`private_dir`]), links are never followed, and `root`
/// itself is given away last: until then nothing below it can be reached, whoever owns it.
/// Root must not walk, read or change anything in the tree afterwards.
pub fn hand_over(root: &Path, uid: u32, gid: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(root).with_context(|| format!("reading {}", root.display()))?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != me || meta.mode() & 0o077 != 0 {
        bail!("refusing to hand over {}: other users could change it meanwhile", root.display());
    }
    each_entry_root_last(root, &mut |path| lchown(path, uid, gid))
}

/// Is there a directory at `inside` in `root`, in a tree that belongs to an app? It goes there level by
/// level and never through a link, not even one that the app puts there at this moment.
pub fn has_dir(root: &Path, inside: &str) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let Ok(root) = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(root) else {
        return false;
    };
    let mut at = OwnedFd::from(root);
    inside.split('/').all(|part| {
        let Ok(part) = std::ffi::CString::new(part) else { return false };
        if matches!(part.as_bytes(), b"" | b"." | b"..") {
            return false;
        }
        // SAFETY: `at` is open and `part` ends with a zero; both outlive the call.
        let fd = unsafe { libc::openat(at.as_raw_fd(), part.as_ptr(), flags | libc::O_RDONLY) };
        if fd < 0 {
            return false;
        }
        // SAFETY: just opened, and nobody else has it.
        at = unsafe { OwnedFd::from_raw_fd(fd) };
        true
    })
}

/// Call `f` on everything under `root` and then on `root`, without following links.
fn each_entry_root_last(root: &Path, f: &mut dyn FnMut(&Path) -> Result<()>) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            f(&path)?;
            // `file_type()` does not follow symlinks, so links are never descended into.
            if entry.file_type()?.is_dir() {
                stack.push(path);
            }
        }
    }
    f(root)
}

/// Run a prepared command with stdout/stderr appended to `log`. The whole process group is
/// killed on timeout.
pub async fn run_logged(cmd: Command, log: &Path, timeout: Duration) -> Result<ExitStatus> {
    let out = open_log(log)?;
    run_to(cmd, out.try_clone()?.into(), out.into(), timeout).await
}

/// [`run_logged`] for git. Its messages can quote the repository's address, and one saved by an
/// older version may have a password in it: that is removed on the way to the log.
pub async fn run_git(cmd: Command, log: &Path, timeout: Duration) -> Result<ExitStatus> {
    use std::io::{BufRead, BufReader, Read, Write};
    let mut log = open_log(log)?;
    let (out, into) = std::io::pipe()?;
    let copy = tokio::task::spawn_blocking(move || {
        let (mut out, mut line) = (BufReader::new(out), Vec::new());
        // Line by line, but without keeping an endless one in memory.
        while out.by_ref().take(64 * 1024).read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let _ = log.write_all(rhinoserve_core::util::redact_urls(&String::from_utf8_lossy(&line)).as_bytes());
            line.clear();
        }
    });
    let status = run_to(cmd, into.try_clone()?.into(), into.into(), timeout).await;
    // Ends when everything that could write has; do not wait for long if something got away.
    let _ = tokio::time::timeout(Duration::from_secs(5), copy).await;
    status
}

async fn run_to(mut cmd: Command, stdout: Stdio, stderr: Stdio, timeout: Duration) -> Result<ExitStatus> {
    cmd.stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("spawning command")?;
    drop(cmd); // and with it our own copies of stdout and stderr
    let pgid = child.id().map(|p| p as i32);
    let mut guard = GroupGuard(pgid);
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => {
            let status = status?;
            // Reap anything the command left behind (backgrounded helpers, etc.).
            guard.0 = None;
            if let Some(pgid) = pgid {
                kill_group(pgid, libc::SIGKILL);
            }
            Ok(status)
        }
        Err(_) => {
            guard.0 = None;
            if let Some(pgid) = pgid {
                kill_group(pgid, libc::SIGKILL);
            }
            let _ = child.wait().await;
            bail!("timed out after {}s", timeout.as_secs())
        }
    }
}

/// Run a command and capture its stdout (used for `git rev-parse`). stderr is appended to `log`.
pub async fn run_capture(mut cmd: Command, log: &Path, timeout: Duration) -> Result<String> {
    let err = open_log(log)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(err))
        .process_group(0)
        .kill_on_drop(true);
    let child = cmd.spawn().context("spawning command")?;
    let mut guard = GroupGuard(child.id().map(|p| p as i32));
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {}s", timeout.as_secs()))??;
    guard.0 = None;
    if !output.status.success() {
        bail!("command exited with {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_output_and_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let ok = run_shell("echo hi; echo err >&2", dir.path(), &[], &log, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(ok.success());
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("hi") && text.contains("err"));

        let bad = run_shell("exit 3", dir.path(), &[], &log, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(bad.code(), Some(3));
    }

    #[tokio::test]
    async fn timeout_kills_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let err = run_shell("sleep 30 & sleep 30", dir.path(), &[], &log, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
    }

    #[tokio::test]
    async fn cancelling_the_task_kills_everything_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let pidfile = dir.path().join("bg.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let (d, l) = (dir.path().to_path_buf(), log.clone());
        let task = tokio::spawn(async move { run_shell(&script, &d, &[], &l, Duration::from_secs(60)).await });
        let mut pid = None;
        for _ in 0..100 {
            if let Some(p) = std::fs::read_to_string(&pidfile).ok().and_then(|s| s.trim().parse::<i32>().ok()) {
                pid = Some(p);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = pid.expect("the command started");
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);

        task.abort();
        let _ = task.await;
        for _ in 0..100 {
            // SAFETY: as above.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the background process outlived its cancelled task");
    }

    #[test]
    fn a_release_is_handed_over_from_the_inside_out_and_links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (release, outside) = (dir.path().join("release"), dir.path().join("outside"));
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), "x").unwrap();
        private_dir(&release).unwrap();
        std::fs::create_dir_all(release.join("a/b")).unwrap();
        std::fs::write(release.join("a/b/f"), "x").unwrap();
        // A link out of the tree, one back up it (following it would never finish), a dangling one.
        std::os::unix::fs::symlink(&outside, release.join("a/out")).unwrap();
        std::os::unix::fs::symlink("..", release.join("a/b/loop")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", release.join("dangling")).unwrap();

        let mut seen = Vec::new();
        each_entry_root_last(&release, &mut |p| {
            seen.push(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        // The top comes last: once it changes owner, the project's processes can reach the rest.
        assert_eq!(seen.last(), Some(&release));
        assert_eq!(seen.iter().filter(|p| **p == release).count(), 1);
        let mut rest: Vec<_> = seen[..seen.len() - 1].iter().map(|p| p.strip_prefix(&release).unwrap().to_str().unwrap()).collect();
        rest.sort_unstable();
        assert_eq!(rest, ["a", "a/b", "a/b/f", "a/b/loop", "a/out", "dangling"], "nothing outside, and links themselves only");
    }

    #[test]
    fn a_directory_is_only_found_without_a_link_on_the_way() {
        let (tree, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir_all(tree.path().join("public/media")).unwrap();
        std::fs::create_dir(outside.path().join("media")).unwrap();
        std::fs::write(tree.path().join("file"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.path().join("link")).unwrap();
        assert!(has_dir(tree.path(), "public") && has_dir(tree.path(), "public/media"));
        for not in ["link", "link/media", "file", "file/x", "none", "public/none", "..", "public/../public", ""] {
            assert!(!has_dir(tree.path(), not), "{not}");
        }
        assert!(!has_dir(&tree.path().join("link"), "media"));
    }

    #[test]
    fn a_directory_others_can_enter_is_not_handed_over() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        private_dir(&release).unwrap();
        std::fs::write(release.join("f"), "x").unwrap();
        let me = std::fs::metadata(&release).unwrap();
        hand_over(&release, me.uid(), me.gid()).unwrap();

        std::fs::set_permissions(&release, std::fs::Permissions::from_mode(0o711)).unwrap();
        let err = hand_over(&release, me.uid(), me.gid()).unwrap_err().to_string();
        assert!(err.contains("refusing"), "{err}");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&release, &link).unwrap();
        assert!(hand_over(&link, me.uid(), me.gid()).is_err(), "nor is a link to one");
        assert!(hand_over(&dir.path().join("missing"), me.uid(), me.gid()).is_err());
    }

    #[test]
    fn a_private_dir_starts_empty_and_closed_to_others() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (release, outside) = (dir.path().join("releases/7"), dir.path().join("outside"));
        std::fs::create_dir_all(&release).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::write(release.join("left-over"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, release.join("link")).unwrap();
        private_dir(&release).unwrap();
        assert_eq!(std::fs::read_dir(&release).unwrap().count(), 0);
        assert_eq!(std::fs::metadata(&release).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(outside.join("keep").exists(), "clearing it does not follow links");
    }

    #[test]
    fn a_very_deep_tree_is_deleted_with_few_files_open() {
        // Runs itself again with a small limit, which would otherwise apply to every other test too.
        if let Some(deep) = std::env::var_os("RHINOSERVE_TEST_DEEP_DIR") {
            return remove_dir(Path::new(&deep)).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        // From the inside out, as the full path of the innermost one is too long to use.
        let (deep, next) = (dir.path().join("deep"), dir.path().join("next"));
        std::fs::create_dir(&deep).unwrap();
        for _ in 0..600 {
            std::fs::create_dir(&next).unwrap();
            std::fs::rename(&deep, next.join("d")).unwrap();
            std::fs::rename(&next, &deep).unwrap();
        }
        let status = std::process::Command::new("sh")
            .args(["-c", r#"ulimit -n 256; exec "$0" --exact exec::tests::a_very_deep_tree_is_deleted_with_few_files_open"#])
            .arg(std::env::current_exe().unwrap())
            .env("RHINOSERVE_TEST_DEEP_DIR", &deep)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success() && !deep.exists());
        remove_dir(&deep).unwrap(); // one that is not there is fine
    }

    #[test]
    fn a_directory_that_cannot_be_deleted_at_once_is_tried_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let busy = dir.path().join("busy");
        std::fs::create_dir(&busy).unwrap();
        std::fs::write(busy.join("FETCH_HEAD"), "").unwrap();
        let mode = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        mode(&busy, 0o500);
        let later = busy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            mode(&later, 0o700);
        });
        remove_dir(&busy).unwrap();
        assert!(!busy.exists());
    }

    #[tokio::test]
    async fn passes_env() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let env = vec![("FOO".to_string(), "bar baz".to_string())];
        run_shell("echo \"$FOO\"", dir.path(), &env, &log, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(std::fs::read_to_string(&log).unwrap().contains("bar baz"));
    }
}
