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

pub fn append_log(log: &Path, msg: &str) {
    use std::io::Write;
    // The first line of a project's very first deploy is written before anything else has made
    // the logs directory.
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log) {
        let _ = writeln!(f, "[serveit] {msg}");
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

/// Run `sh -c <script>` in `cwd` as serveit's own user.
pub async fn run_shell(
    script: &str,
    cwd: &Path,
    env: &[(String, String)],
    log: &Path,
    timeout: Duration,
) -> Result<ExitStatus> {
    run_shell_as(script, cwd, env, log, timeout, None).await
}

/// The only environment a sandboxed build sees (plus the project's own variables), so it
/// cannot read serveit's own environment.
pub const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Like [`run_shell`], but as the project's unprivileged user when `sandbox` is given: uid and
/// gid are dropped (Rust's `Command` also clears root's supplementary groups when it changes
/// uid), and the environment is rebuilt from scratch.
pub async fn run_shell_as(
    script: &str,
    cwd: &Path,
    env: &[(String, String)],
    log: &Path,
    timeout: Duration,
    sandbox: Option<&crate::Sandbox>,
) -> Result<ExitStatus> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script).current_dir(cwd);
    match sandbox {
        None => {
            cmd.envs(env.iter().cloned());
        }
        Some(sb) => {
            let tmp = sb.home.join("tmp");
            std::fs::create_dir_all(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
            lchown(&tmp, sb.uid, sb.gid)?;
            cmd.env_clear()
                .env("PATH", SANDBOX_PATH)
                .env("HOME", &sb.home)
                .env("TMPDIR", &tmp)
                .env("USER", &sb.user)
                .env("LOGNAME", &sb.user)
                .env("LANG", "C.UTF-8")
                .env("TERM", "dumb")
                .envs(env.iter().cloned())
                .uid(sb.uid)
                .gid(sb.gid);
        }
    }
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

/// Give a whole tree to `uid:gid` without ever following a symlink. A repo can contain a
/// symlink to `/etc/passwd`; `chown -R` semantics around symlinks are easy to get wrong, so
/// this walks the tree itself and uses `lchown` on every entry.
pub fn chown_tree(root: &Path, uid: u32, gid: u32) -> Result<()> {
    lchown(root, uid, gid)?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            lchown(&path, uid, gid)?;
            // `file_type()` does not follow symlinks, so links are never descended into.
            if entry.file_type()?.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Run a prepared command with stdout/stderr appended to `log`. The whole process group is
/// killed on timeout.
pub async fn run_logged(mut cmd: Command, log: &Path, timeout: Duration) -> Result<ExitStatus> {
    let out = open_log(log)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out.try_clone()?))
        .stderr(Stdio::from(out))
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("spawning command")?;
    let pgid = child.id().map(|p| p as i32);
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => {
            let status = status?;
            // Reap anything the command left behind (backgrounded helpers, etc.).
            if let Some(pgid) = pgid {
                kill_group(pgid, libc::SIGKILL);
            }
            Ok(status)
        }
        Err(_) => {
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
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {}s", timeout.as_secs()))??;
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

    #[test]
    fn chown_tree_handles_links_without_following_them() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/f"), "x").unwrap();
        // A link back up the tree: a walker that followed it would never finish.
        std::os::unix::fs::symlink("..", dir.path().join("a/b/loop")).unwrap();
        // A dangling link: `chown` (which dereferences) fails on it with ENOENT, `lchown` does not.
        std::os::unix::fs::symlink("/nonexistent/target", dir.path().join("dangling")).unwrap();

        let me = std::fs::metadata(dir.path()).unwrap();
        chown_tree(dir.path(), me.uid(), me.gid()).unwrap();
        assert!(chown_tree(&dir.path().join("missing"), me.uid(), me.gid()).is_err());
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
