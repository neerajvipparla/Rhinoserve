//! A pretend server for the tests of `install`, `update`, `uninstall` and the move from serveit: a
//! temporary directory as `/`, and stand-ins for the system's tools that record how they were
//! called. Files, permissions and databases are real.

use crate::service::Release;
use crate::sys::{BIN, Sys};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// One at a time: while one test writes a program, a process started by another would hold it open,
/// and Linux refuses to run a file that is open for writing.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

pub struct Server {
    pub sys: Sys,
    tools: PathBuf,
    dir: tempfile::TempDir,
    _turn: MutexGuard<'static, ()>,
}

/// Every tool is this script under another name. Units are files in `/active` and `/enabled`.
const TOOLS: &str = r#"#!/bin/sh
tool=${0##*/}; R=$FAKE_ROOT
echo "$tool $*" >>"$R/calls"
if [ -e "$R/filming" ]; then case "$tool $1" in "systemctl st"*|"systemctl re"*|"systemctl d"*|"systemctl en"*|usermod*)
  n=$(ls "$R/../moments" | wc -l); cp -a "$R" "$R/../moments/$(printf %03d $n)";;
esac; fi
if [ -e "$R/fail/$tool" ]; then echo "$tool: simulated failure" >&2; exit 1; fi
last=; for last; do :; done
case "$tool" in
systemctl)
  verb=$1; shift
  case "$verb" in
  --version) echo "systemd 255 (255.4-1ubuntu8)";;
  start|restart|stop|enable|disable)
    now=; units=
    for a; do case "$a" in --now) now=1;; --*) ;; *) units="$units $a";; esac; done
    for u in $units; do
      if [ "$verb" = stop ] && [ -L "$R/etc/systemd/system/multi-user.target.wants/$u" ] && [ ! -e "$R/active/$u" ]; then
        echo "Failed to stop $u: Unit $u not loaded." >&2; exit 5
      fi
      case "$verb" in enable) : >"$R/enabled/$u";; disable) rm -f "$R/enabled/$u";; esac
      case "$verb$now" in
      start|restart|enable1)
        rm -f "$R/crashed/$u"; : >"$R/active/$u"
        program=$R/usr/local/bin/${u%.service}
        if [ -e "$program" ]; then "$program" serve || : >"$R/crashed/$u"; fi;;
      stop|disable1)
        rm -f "$R/active/$u" "$R/crashed/$u"
        # A deploy that was under way while the service was being stopped.
        if [ "$u" = rhinoserve.service ] && [ -e "$R/late-unit" ]; then : >"$R/active/$(cat "$R/late-unit")"; fi;;
      esac
    done;;
  daemon-reload) cat "$R/etc/fstab" >"$R/fstab-at-last-reload" 2>/dev/null; true;;
  is-active) [ -e "$R/active/$last" ];;
  is-enabled) [ -e "$R/enabled/$last" ];;
  cat) [ -e "$R/etc/systemd/system/$last" ];;
  show)
    # As in real systemd, the count outlives a stop of a unit that is waiting to be restarted.
    n=$(cat "$R/restarts" 2>/dev/null || echo 0)
    if [ -e "$R/crashed/$1" ]; then n=$((n + 1)); echo $n >"$R/restarts"; state=activating
    elif [ -e "$R/active/$1" ]; then state=active
    else state=inactive; fi
    echo NRestarts=$n; echo ActiveState=$state; echo MainPID=42;;
  list-units)
    cd "$R/active" && for u in $last*; do case "$u" in *"*"*) ;; *) echo "$u loaded active running x";; esac; done
    # A link that enables a unit whose file is gone: real systemd lists its name, and cannot stop it.
    case " $* " in *" --all "*) cd "$R/etc/systemd/system/multi-user.target.wants" 2>/dev/null && for u in $last*; do
      if [ -L "$u" ] && [ ! -e "$u" ] && [ ! -e "$R/active/$u" ]; then echo "$u not-found inactive dead $u"; fi
    done; true;; esac;;
  esac;;
curl)
  out=; prev=
  for a; do [ "$prev" = --output ] && out=$a; prev=$a; done
  case "$last" in
  */healthz) for u in rhinoserve serveit deploys; do [ -e "$R/active/$u.service" ] && [ ! -e "$R/crashed/$u.service" ] && exit 0; done; exit 7;;
  */latest) cat "$R/releases/latest";;
  *) cp "$R/releases/${last##*/releases/}" "$out";;
  esac;;
ss) cat "$R/ss" 2>/dev/null; true;;
stat) echo ext2/ext3;;
fallocate) : >"$last";;
groupadd|useradd)
  uid=990; gid=990; home=/x; own=; prev=
  for a; do case "$prev" in --uid) uid=$a;; --gid) gid=$a;; --home-dir) home=$a;; esac; [ "$a" = --user-group ] && own=1; prev=$a; done
  case "$gid" in *[!0-9]*) gid=$(sed -n "s/^$gid:[^:]*:\([0-9]*\):.*/\1/p" "$R/etc/group");; esac
  if [ "$tool" = groupadd ] || [ "$own" ]; then
    if grep -q "^$last:" "$R/etc/group"; then echo "$tool: group '$last' already exists" >&2; exit 9; fi
    echo "$last:x:$gid:" >>"$R/etc/group"
  fi
  if [ "$tool" = useradd ]; then echo "$last:x:$uid:$gid::$home:/usr/sbin/nologin" >>"$R/etc/passwd"; fi;;
usermod) sed "s|^\($last:[^:]*:[^:]*:[^:]*:[^:]*:\)[^:]*|\1$2|" "$R/etc/passwd" >"$R/p" && mv "$R/p" "$R/etc/passwd";;
userdel) for f in passwd group; do sed "/^$last:/d" "$R/etc/$f" >"$R/p" && mv "$R/p" "$R/etc/$f"; done;;
journalctl) echo "the last thing it logged";;
esac
"#;

impl Server {
    pub fn new() -> Self {
        let turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (root, tools) = (dir.path().join("root"), dir.path().join("tools"));
        for d in ["run", "usr/local/bin", "etc/systemd/system", "srv", "proc", "opt", "var/lib/private", "active", "enabled", "crashed", "fail", "releases"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::create_dir(&tools).unwrap();
        program(&tools.join("tool"), TOOLS);
        for name in ["systemctl", "curl", "ss", "stat", "fallocate", "mkswap", "swapon", "swapoff", "useradd", "userdel", "usermod", "groupadd", "chown", "journalctl", "git", "systemd-run"] {
            std::os::unix::fs::symlink("tool", tools.join(name)).unwrap();
        }
        let server = Self { sys: Sys::fake(&root, &tools), tools, dir, _turn: turn };
        server.write(crate::install::DBUS, "");
        server.write("/etc/passwd", "root:x:0:0:root:/root:/bin/bash\n");
        server.write("/etc/group", "root:x:0:\n");
        server.write("/etc/os-release", "ID=ubuntu\nVERSION_ID=\"24.04\"\n");
        server
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.sys.path(path)
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.path(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    pub fn exists(&self, path: &str) -> bool {
        std::fs::symlink_metadata(self.path(path)).is_ok()
    }

    pub fn mode(&self, path: &str) -> u32 {
        std::fs::metadata(self.path(path)).unwrap().permissions().mode() & 0o777
    }

    /// How a tool was called, in order.
    pub fn calls(&self, tool: &str) -> Vec<String> {
        let all = std::fs::read_to_string(self.path("/calls")).unwrap_or_default();
        all.lines().filter_map(|l| l.strip_prefix(tool)?.strip_prefix(' ')).map(str::to_string).collect()
    }

    pub fn active(&self, unit: &str) -> bool {
        self.exists(&format!("/active/{unit}"))
    }

    /// From now on, keep what is on the disk each time a tool is going to change something.
    pub fn film(&self) {
        std::fs::create_dir_all(self.dir.path().join("moments")).unwrap();
        self.write("/filming", "");
    }

    /// The same, and each time a file is going to be renamed or removed too. That is slower.
    pub fn film_files(&self) {
        self.film();
        self.write("/filming", "files");
    }

    /// The moments filmed, in order. Ends the filming.
    pub fn moments(&self) -> Vec<PathBuf> {
        std::fs::remove_file(self.path("/filming")).unwrap();
        let mut all: Vec<PathBuf> = std::fs::read_dir(self.dir.path().join("moments")).unwrap().map(|e| e.unwrap().path()).collect();
        all.sort();
        all
    }

    /// Carry on as if the power had been cut at that moment and come back: the files are as they
    /// were, and only what is enabled is running.
    pub fn power_cut_at(&mut self, moment: &Path) {
        let root = self.dir.path().join("after-power-cut");
        let _ = std::fs::remove_dir_all(&root);
        assert!(std::process::Command::new("cp").arg("-a").arg(moment).arg(&root).status().unwrap().success());
        self.sys = Sys::fake(&root, &self.tools);
        std::fs::remove_file(self.path("/filming")).unwrap();
        for dir in ["/active", "/crashed"] {
            std::fs::remove_dir_all(self.path(dir)).unwrap();
            std::fs::create_dir(self.path(dir)).unwrap();
        }
        // Full paths lead into the pretend root they were made in.
        if let Ok(to) = std::fs::read_link(self.path("/srv/serveit")) {
            std::fs::remove_file(self.path("/srv/serveit")).unwrap();
            std::os::unix::fs::symlink(self.path("/srv").join(to.file_name().unwrap()), self.path("/srv/serveit")).unwrap();
        }
        for unit in std::fs::read_dir(self.path("/enabled")).unwrap() {
            self.sys.run("systemctl", &["start", &unit.unwrap().file_name().to_string_lossy()]).unwrap();
        }
    }

    /// A rhinoserve of some version, outside the pretend root. `on_start` is shell, run when the
    /// service starts, with the root in $FAKE_ROOT; if it fails, the service keeps crashing.
    pub fn program(&self, version: &str, schema: (i64, i64), on_start: &str) -> PathBuf {
        let path = self.dir.path().join(format!("rhinoserve-{version}"));
        let unit = format!("[Service]\nExecStart={BIN} serve # {version}\n");
        let info = Release { version: version.into(), schema, unit }.describe();
        program(&path, &format!("#!/bin/sh\n# {version}\ncase \"$1\" in\nrelease-info) cat <<'END'\n{info}END\n;;\nserve) R=$FAKE_ROOT\n{on_start}\n;;\nesac\n"));
        path
    }

    /// The version whose program is installed.
    pub fn installed(&self) -> String {
        Release::of(&self.sys, &self.path(BIN)).unwrap().version
    }
}

/// Called before a file is renamed or removed, for [`Server::film_files`].
pub fn moment(path: &Path) {
    let filmed = |root: &&Path| std::fs::read(root.join("filming")).is_ok_and(|what| what == b"files");
    let Some(root) = path.ancestors().find(filmed).filter(|_| path.exists()) else { return };
    let moments = root.with_file_name("moments");
    let n = std::fs::read_dir(&moments).unwrap().count();
    assert!(std::process::Command::new("cp").arg("-a").arg(root).arg(moments.join(format!("{n:03}"))).status().unwrap().success());
}

fn program(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
