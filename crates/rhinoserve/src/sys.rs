//! What `install`, `update`, `uninstall` and the move from serveit share: where things live,
//! running system tools, writing files so that a crash never leaves half of one, asking questions,
//! and undoing what was done.

use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const BIN: &str = "/usr/local/bin/rhinoserve";
pub const SERVICE: &str = "rhinoserve.service";
pub const UNIT: &str = "/etc/systemd/system/rhinoserve.service";
pub const CONFIG_DIR: &str = "/etc/rhinoserve";
pub const ENV_FILE: &str = "/etc/rhinoserve/rhinoserve.env";
/// Programs Rhino Serve downloads for itself (Caddy).
pub const OPT_DIR: &str = "/opt/rhinoserve";
pub const DEFAULT_DATA_DIR: &str = "/srv/rhinoserve";

/// The machine being changed. Every path and every command goes through this, so tests can run the
/// real code against a temporary directory and stand-ins for `systemctl` and friends.
pub struct Sys {
    root: PathBuf,
    /// Tests only: where the stand-in commands are. Nothing else but /usr/bin and /bin is searched.
    tools: Option<PathBuf>,
    /// How long a service gets to become healthy, and the pause between looks.
    pub patience: Duration,
    pub pause: Duration,
    /// Tests only: pretend that this much disk space is free.
    pub free: Option<u64>,
}

impl Sys {
    pub fn real() -> Self {
        Self { root: "/".into(), tools: None, patience: Duration::from_secs(90), pause: Duration::from_secs(1), free: None }
    }

    #[cfg(test)]
    pub fn fake(root: &Path, tools: &Path) -> Self {
        Self { root: root.into(), tools: Some(tools.into()), patience: Duration::from_secs(2), pause: Duration::from_millis(5), free: None }
    }

    /// Where an absolute path really is (the same place, except in tests). A relative one, such as
    /// `--data-dir ./data`, is left alone.
    pub fn path(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        path.strip_prefix("/").map_or_else(|_| path.to_path_buf(), |inside| self.root.join(inside))
    }

    /// Where a path leads once links are followed. The part that does not exist yet is kept as given.
    pub fn resolve(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = self.path(path);
        let root = self.root.canonicalize().unwrap_or_else(|_| self.root.clone());
        let found = path.ancestors().find_map(|a| Some(a.canonicalize().ok()?.join(path.strip_prefix(a).ok()?))).unwrap_or(path);
        // `components` drops the slash that joining with an empty rest leaves at the end.
        found.strip_prefix(&root).map_or(found.clone(), |inside| Path::new("/").join(inside)).components().collect()
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.stdin(Stdio::null());
        match &self.tools {
            Some(tools) => cmd.env("PATH", format!("{}:/usr/bin:/bin", tools.display())).env("FAKE_ROOT", &self.root),
            None => cmd.env("PATH", search_path(&std::env::var("PATH").unwrap_or_default())),
        };
        cmd
    }

    /// Run a program and return what it printed. Anything but success is an error with its message.
    pub fn run<S: AsRef<std::ffi::OsStr>>(&self, program: impl AsRef<std::ffi::OsStr>, args: &[S]) -> Result<String> {
        let program = program.as_ref();
        let name = program.to_string_lossy().into_owned();
        let out = self.command(program).args(args).output().with_context(|| format!("running {name}"))?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let action = args.first().map(|a| format!(" {}", a.as_ref().to_string_lossy())).filter(|a| !a.starts_with(" -")).unwrap_or_default();
            bail!("`{name}{action}` failed: {}", if said.is_empty() { out.status.to_string() } else { said });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Did it run and succeed?
    pub fn ok(&self, program: &str, args: &[&str]) -> bool {
        self.command(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    /// Is this program installed? (Some, like `useradd`, have no `--version` but do start.)
    pub fn has(&self, program: &str) -> bool {
        self.command(program).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
    }

    /// From here until the program ends, a closed terminal, Ctrl-C or `kill` must not stop it
    /// halfway: the service is down and only this process is going to bring it back.
    pub fn hold_signals(&self) {
        if self.tools.is_none() {
            // SAFETY: ignoring a signal has no preconditions.
            unsafe {
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
                    libc::signal(signal, libc::SIG_IGN);
                }
            }
        }
    }
}

/// The folders to look for programs in. A shell from `su` (without `-`) on Debian is root's but has
/// the PATH of the user before, without the folders where `useradd` and `swapon` are.
fn search_path(path: &str) -> String {
    let mut dirs: Vec<&str> = path.split(':').filter(|d| !d.is_empty()).collect();
    for dir in ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"] {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.join(":")
}

/// Tell the person what happened. Unlike `println!` this does not panic when the terminal has gone.
pub fn say(line: impl AsRef<str>) {
    let _ = writeln!(std::io::stdout(), "{}", line.as_ref());
}

/// Ask a yes/no question. `None` means there is nobody to ask.
pub fn ask(question: &str, default: bool) -> Option<bool> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    print!("{question} {} ", if default { "[Y/n]" } else { "[y/N]" });
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).ok()?;
    Some(match answer.trim().to_ascii_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        _ => false,
    })
}

/// Only one of these commands at a time. The lock goes away with the returned file.
pub fn lock(sys: &Sys) -> Result<std::fs::File> {
    let path = sys.path("/run/rhinoserve-install.lock");
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&path).with_context(|| format!("opening {}", path.display()))?;
    if file.try_lock().is_err() {
        bail!("another rhinoserve install, update or uninstall is running; wait for it to finish");
    }
    Ok(file)
}

// ---- files ----

/// Create a directory with exactly these permissions, whatever the umask. Missing parents are made
/// 0755: project users have to be able to pass through them.
pub fn make_dir(path: &Path, mode: u32) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.exists() {
            make_dir(parent, 0o755)?;
        }
    if !path.is_dir() {
        std::fs::create_dir(path).with_context(|| format!("creating {}", path.display()))?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).with_context(|| format!("setting permissions on {}", path.display()))
}

/// Rename over `to`, and make the rename itself survive a power cut where the file system can.
pub fn rename(from: &Path, to: &Path) -> Result<()> {
    #[cfg(test)]
    crate::testing::moment(from);
    std::fs::rename(from, to).with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
    if let Some(dir) = to.parent() {
        sync_dir(dir);
    }
    Ok(())
}

/// Have the disk remember which files are in this folder.
pub fn sync_dir(dir: &Path) {
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
}

/// Write a file in full or not at all: a temporary file next to it, then a rename over it.
fn replace_file(path: &Path, mode: u32, fill: impl FnOnce(&mut std::fs::File) -> Result<()>) -> Result<()> {
    let name = path.file_name().context("not a file path")?.to_string_lossy();
    let staged = path.with_file_name(format!(".{name}.new"));
    let _ = std::fs::remove_file(&staged);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&staged)?;
        fill(&mut file)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        rename(&staged, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

pub fn write_file(path: &Path, contents: impl AsRef<[u8]>, mode: u32) -> Result<()> {
    replace_file(path, mode, |f| Ok(f.write_all(contents.as_ref())?))
}

pub fn copy_file(from: &Path, to: &Path, mode: u32) -> Result<()> {
    let mut source = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
    replace_file(to, mode, |f| {
        std::io::copy(&mut source, f)?;
        Ok(())
    })
}

pub fn remove_if_there(path: &Path) -> Result<()> {
    #[cfg(test)]
    crate::testing::moment(path);
    let result = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => return Ok(()),
    };
    result.with_context(|| format!("deleting {}", path.display()))
}

pub fn same_contents(a: &Path, b: &Path) -> bool {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    size(a).is_some() && size(a) == size(b) && matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
}

/// The database file and the two SQLite may keep next to it. The main file comes last: whoever
/// moves them in this order never leaves it without its write-ahead log.
pub fn db_files(db: &Path) -> [PathBuf; 3] {
    ["-wal", "-shm", ""].map(|suffix| {
        let mut name = db.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    })
}

/// Bytes free on the file system holding `path`.
pub fn free_bytes(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c` is a NUL-terminated path and `stat` is a valid place to write the answer.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut stat) != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("checking free space at {}", path.display()));
        }
        stat
    };
    #[allow(clippy::unnecessary_cast)] // the field types differ between platforms
    Ok(stat.f_bavail as u64 * stat.f_frsize as u64)
}

pub fn human(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b => format!("{} MB", b.div_ceil(1 << 20)),
    }
}

// ---- settings ----

/// `/etc/rhinoserve/rhinoserve.env`: what systemd gives the service.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings(pub Vec<(String, String)>);

impl Settings {
    /// Reads what systemd reads: `KEY=value` lines, optionally quoted, with `#` and `;` comments.
    pub fn parse(text: &str) -> Self {
        Self(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with(['#', ';']))
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.trim().to_string(), unquote(v.trim())))
                .collect(),
        )
    }

    pub fn load(sys: &Sys) -> Result<Option<Self>> {
        let path = sys.path(ENV_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(Self::parse(&text))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// The value that counts (the last one), if it is not empty.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }

    pub fn data_dir(&self) -> PathBuf {
        self.get("RHINOSERVE_DATA_DIR").unwrap_or(DEFAULT_DATA_DIR).into()
    }

    pub fn uses_postgres(&self) -> bool {
        self.get("RHINOSERVE_DATABASE_URL").is_some() || self.get("RHINOSERVE_DATABASE_URL_FILE").is_some()
    }

    pub fn bind(&self) -> Result<SocketAddr> {
        self.address("RHINOSERVE_BIND").map(|a| a.unwrap_or(SocketAddr::from(([127, 0, 0, 1], 8080))))
    }

    pub fn proxy_bind(&self) -> Result<Option<SocketAddr>> {
        self.address("RHINOSERVE_PROXY_BIND")
    }

    fn address(&self, key: &str) -> Result<Option<SocketAddr>> {
        self.get(key).map(|v| v.parse().with_context(|| format!("{key}={v} in {ENV_FILE} is not an address such as 127.0.0.1:8080"))).transpose()
    }

    pub fn lines(&self) -> String {
        self.0.iter().map(|(k, v)| format!("{k}=\"{}\"\n", v.replace('\\', "\\\\").replace('"', "\\\""))).collect()
    }
}

fn unquote(v: &str) -> String {
    let inner = |q: char| v.strip_prefix(q).and_then(|v| v.strip_suffix(q));
    if let Some(v) = inner('\'') {
        return v.to_string();
    }
    let Some(v) = inner('"') else { return v.to_string() };
    let mut out = String::new();
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        // systemd drops a backslash only in front of these.
        match (c, chars.clone().next()) {
            ('\\', Some(next)) if "\"\\`$".contains(next) => {
                out.push(next);
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

// ---- undo ----

type Step<'a> = Box<dyn FnOnce() -> Result<()> + 'a>;

/// How to take back what has been done so far, newest first.
#[derive(Default)]
pub struct Undo<'a>(Vec<(String, Step<'a>)>);

impl<'a> Undo<'a> {
    /// Register before doing the thing: a step that failed halfway has to be taken back too.
    pub fn push(&mut self, what: impl Into<String>, step: impl FnOnce() -> Result<()> + 'a) {
        self.0.push((what.into(), Box::new(step)));
    }

    /// Take everything back. One failure does not stop the rest; what failed is returned.
    pub fn run(self) -> Vec<String> {
        self.0
            .into_iter()
            .rev()
            .filter_map(|(what, step)| match step() {
                Ok(()) => {
                    say(format!("  {what}"));
                    None
                }
                Err(e) => Some(format!("{what}: {e:#}")),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_being_written_and_read_back() {
        let s = Settings(vec![("A".into(), "plain".into()), ("URL".into(), r#"postgres://u:p"a\s#$@h/db"#.into())]);
        assert_eq!(Settings::parse(&s.lines()), s);
        let hand_written = Settings::parse("# comment\n; also\n\nRHINOSERVE_BIND = 0.0.0.0:9000\nX='a \"b\"'\nY=\"a\\nb\"\nEMPTY=\nRHINOSERVE_BIND=127.0.0.1:9001\n");
        assert_eq!(hand_written.bind().unwrap().port(), 9001, "the last one counts, as it does for systemd");
        assert_eq!(hand_written.get("X"), Some("a \"b\""));
        assert_eq!(hand_written.get("Y"), Some("a\\nb"));
        assert_eq!(hand_written.get("EMPTY"), None);
        assert_eq!(hand_written.data_dir(), Path::new(DEFAULT_DATA_DIR));
        assert!(!hand_written.uses_postgres());
        assert!(Settings::parse("RHINOSERVE_BIND=nonsense").bind().unwrap_err().to_string().contains("nonsense"));
    }

    #[test]
    fn a_relative_folder_is_not_mistaken_for_one_at_the_top_of_the_disk() {
        let sys = Sys::real();
        assert_eq!(sys.path("data"), Path::new("data"));
        assert_eq!(sys.path("./.rhinoserve"), Path::new("./.rhinoserve"));
        assert_eq!(sys.path("/srv/x"), Path::new("/srv/x"));
    }

    #[test]
    fn programs_for_root_are_found_from_a_shell_that_su_gives_on_debian() {
        let path = search_path("/usr/local/bin:/usr/bin:/bin:/usr/local/games:/usr/games");
        assert!(path.starts_with("/usr/local/bin:/usr/bin:/bin:/usr/local/games:/usr/games:"), "the person's own order counts first");
        assert!(["/usr/sbin", "/sbin", "/usr/local/sbin"].iter().all(|d| path.split(':').any(|p| p == *d)), "{path}");
        assert_eq!(search_path(&path), path, "nothing is added twice");
        // No folder is ever "", which would mean the current one.
        assert!(!search_path("").split(':').any(str::is_empty) && !search_path("/a::/b:").split(':').any(str::is_empty));
        // And commands really get it. `/usr/sbin` is on every system this test runs on.
        assert!(Sys::real().run("sh", &["-c", "echo $PATH"]).unwrap().contains("/usr/sbin"));
    }

    #[test]
    fn links_are_followed_to_where_they_lead() {
        let dir = tempfile::tempdir().unwrap();
        let sys = Sys::fake(dir.path(), dir.path());
        std::fs::create_dir_all(sys.path("/mnt/disk")).unwrap();
        std::fs::create_dir_all(sys.path("/srv")).unwrap();
        std::os::unix::fs::symlink(sys.path("/mnt/disk"), sys.path("/srv/data")).unwrap();
        assert_eq!(sys.resolve("/srv/data"), Path::new("/mnt/disk"));
        assert_eq!(sys.resolve("/srv/data/not/there/yet"), Path::new("/mnt/disk/not/there/yet"));
        assert_eq!(sys.resolve("/srv/other"), Path::new("/srv/other"));
    }

    #[test]
    fn files_are_replaced_whole_with_explicit_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a/b/f");
        make_dir(file.parent().unwrap(), 0o700).unwrap();
        write_file(&file, "one", 0o644).unwrap();
        write_file(&file, "two", 0o600).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((std::fs::read_to_string(&file).unwrap().as_str(), mode(&file)), ("two", 0o600));
        assert_eq!((mode(&dir.path().join("a")), mode(&dir.path().join("a/b"))), (0o755, 0o700));
        // A failed write leaves the old file and no litter.
        assert!(copy_file(&dir.path().join("missing"), &file, 0o600).is_err());
        assert!(replace_file(&file, 0o600, |_| bail!("disk full")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn undo_runs_newest_first_and_carries_on_after_a_failure() {
        let order = std::cell::RefCell::new(Vec::new());
        let mut undo = Undo::default();
        undo.push("first", || { order.borrow_mut().push(1); Ok(()) });
        undo.push("second", || { order.borrow_mut().push(2); bail!("no") });
        undo.push("third", || { order.borrow_mut().push(3); Ok(()) });
        assert_eq!(undo.run(), ["second: no"]);
        assert_eq!(*order.borrow(), [3, 2, 1]);
    }
}
