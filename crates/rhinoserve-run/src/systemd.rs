//! Runs each release as a transient systemd service (`systemd-run`), one unit per deploy.
//!
//! * **Apps outlive rhinoserve.** systemd owns the processes, so restarting rhinoserve does not touch
//!   them; on startup rhinoserve *adopts* units that are still active instead of relaunching.
//! * **Builds are units too**, one per step (`rhinoserve-build-<deploy id>`). A process can leave its
//!   parent's process group but not its unit, so when a step ends, fails, is cancelled or runs out
//!   of time or memory, nothing it started is left.
//! * **So is fetching a repository or unpacking an upload** (`rhinoserve-fetch-<name>`), which reads
//!   what strangers wrote. It runs as a user that exists only for as long as it takes, sees nothing
//!   of the data directory but its own folder, and is the only one that gets the project's SSH key.
//! * **Workers and jobs are units of their own** (`rhinoserve-worker-…`, `rhinoserve-job-…`), and so is the
//!   command before a deploy, which takes the place of a build step. Together with the app they are
//!   in the project's slice (`rhinoserve-<project id>.slice`), which holds them to one memory limit.
//! * **One unprivileged user per project** (`sv-<project id>`). Builds and the app both run as
//!   it, and its units are sandboxed (read-only system, private /tmp and /dev, no capabilities,
//!   a syscall filter, no access to the cloud metadata address).
//! * **Nothing else runs things for that user.** A unit only holds what it starts itself, so the
//!   ways to have some other service start a process are closed: units do not see the system's
//!   D-Bus (logind would start the user's own systemd), and the account has expired, which SSH and
//!   everything else that uses PAM respects.
//! * **Secrets stay out of argv.** Variables go in a root-only `EnvironmentFile`, which
//!   systemd reads itself; `ps` and `systemctl show` never see the values.
//! * **Static sites are units too**, running `rhinoserve static-server` as the project user, so a
//!   symlink in a repo can never make root serve `/etc/shadow`.
//!
//! Needs Linux, systemd as init, and root. The pure parts (unit arguments, env-file escaping,
//! passwd parsing) are unit-tested everywhere; the rest is exercised by `scripts/smoke.sh` and
//! `scripts/e2e/engine.sh` on a real systemd.

use crate::exec::{append_log, hand_over, lchown, write_private};
use crate::fetch::Rights;
use crate::{BuildStep, FetchStep, ProcessSpec, ProcessState, ProcessStatus, Runner, Sandbox, StartSpec, Started, StepEnd, ToolStep};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rhinoserve_core::models::RunKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;

/// Seconds systemd waits after SIGTERM before SIGKILL (`TimeoutStopSec`).
const STOP_TIMEOUT_SECS: u64 = 15;
const CTL_TIMEOUT: Duration = Duration::from_secs(60);

/// `PATH` in every unit, unless the project sets its own. Units never see rhinoserve's environment.
pub const SANDBOX_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Hardening applied to every unit, apps and builds alike. Deliberately conservative: `MemoryDenyWriteExecute` is
/// absent because JIT runtimes (Node, the JVM) need writable+executable memory, and
/// `@resources` stays allowed because runtimes adjust their own limits.
const HARDENING: &[&str] = &[
    "NoNewPrivileges=yes",
    "PrivateTmp=yes",
    "PrivateDevices=yes",
    "ProtectSystem=strict",
    "ProtectHome=yes",
    "ProtectProc=invisible",
    "ProtectKernelModules=yes",
    "ProtectKernelTunables=yes",
    "ProtectKernelLogs=yes",
    "ProtectControlGroups=yes",
    "ProtectClock=yes",
    "ProtectHostname=yes",
    "RestrictSUIDSGID=yes",
    "RestrictRealtime=yes",
    "RestrictNamespaces=yes",
    "LockPersonality=yes",
    "SystemCallArchitectures=native",
    "CapabilityBoundingSet=",
    "AmbientCapabilities=",
    "UMask=0077",
    // Everything an ordinary service needs, minus mounts, swap, reboot, kernel modules, raw
    // I/O, obsolete calls, CPU emulation and debugging; plus io_uring, which has a long
    // history of sandbox escapes.
    "SystemCallFilter=@system-service",
    "SystemCallFilter=~@mount @swap @reboot @module @raw-io @obsolete @cpu-emulation @debug",
    "SystemCallFilter=~io_uring_setup io_uring_enter io_uring_register",
    // Refuse a blocked call instead of killing the app. Programs probe for features at startup and
    // fall back when told no: Node tries io_uring, and under systemd's default it died on the spot.
    "SystemCallErrorNumber=EPERM",
    // Services that do things for whoever asks: logind and everything else on D-Bus, snapd. (`ProtectHome`
    // covers `/run/user`.)
    "InaccessiblePaths=-/run/dbus -/run/snapd.socket -/run/snapd-snap.socket",
    // systemd's own sockets, whatever a later version adds. Only DNS (`/etc/resolv.conf` is often a
    // link into `resolve`) and logging are put back.
    "TemporaryFileSystem=/run/systemd:ro",
    "BindReadOnlyPaths=-/run/systemd/resolve -/run/systemd/journal",
    // The cloud metadata service hands out instance credentials; apps must not reach it.
    "IPAddressDeny=169.254.169.254",
];

/// On top of [`HARDENING`] for what serves traffic.
const APP_HARDENING: &[&str] = &["ProcSubset=pid", "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX"];

/// On top of [`HARDENING`] for builds. Build tools size themselves from `/proc/cpuinfo` and
/// `/proc/meminfo`, which `ProcSubset=pid` hides, and list network interfaces through netlink.
const BUILD_HARDENING: &[&str] = &["RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK"];

/// Node.js, Python and Go for the apps that need them. Outside the data directory: it is no data,
/// and like Caddy it can be downloaded again.
const TOOLS_DIR: &str = "/opt/rhinoserve/tools";
/// Installs them. No app runs as this user and no app can write to what it owns.
const TOOLS_USER: &str = "rhinoserve-tools";
/// Plenty for unpacking an archive.
const TOOLS_MEMORY_MB: u32 = 512;

pub struct SystemdRunner {
    root: PathBuf,
    exe: PathBuf,
    build_memory_mb: Option<u32>,
    /// Previous (time, cumulative `usage_usec`) per instance, to turn readings into rates.
    last_cpu: std::sync::Mutex<std::collections::HashMap<i64, (std::time::Instant, u64)>>,
    /// Each instance's cgroup directory, found once with `systemctl show` and reused, so
    /// sampling does not spawn a process per app per tick.
    cgroups: std::sync::Mutex<std::collections::HashMap<i64, PathBuf>>,
}

const BUS: &str = "/run/dbus/system_bus_socket";

/// `systemd-run --wait`, which runs the builds, hears about their end over D-Bus. Nothing else does.
fn check_bus(socket: &Path) -> Result<()> {
    if !socket.exists() {
        bail!(
            "the D-Bus system bus is not running, and builds need it. Install and start it \
             (on Debian and Ubuntu: the `dbus` package), then deploy again"
        );
    }
    Ok(())
}

pub fn unit_name(instance: i64) -> String {
    format!("rhinoserve-{instance}")
}

/// Not a number after `rhinoserve-`, so a build can never be taken for an app's unit.
pub fn build_unit_name(deploy: i64) -> String {
    format!("rhinoserve-build-{deploy}")
}

/// Holds everything of a project but its builds. systemd makes it when the first unit asks for it.
pub fn slice_name(project: i64) -> String {
    format!("rhinoserve-{project}.slice")
}

/// Like [`build_unit_name`], never a number. Also the name of the user it runs as, which has room for
/// 31 characters.
fn fetch_unit_name(name: &str) -> String {
    format!("rhinoserve-fetch-{name}")
}

fn build_env_name(deploy: i64) -> String {
    format!("build-{deploy}.env")
}

pub fn project_user(project: i64) -> String {
    format!("sv-{project}")
}

impl SystemdRunner {
    /// Check the host can run this, and make the data root traversable (but not listable) so
    /// project users can reach their own directories underneath it. `build_memory_mb` is the most
    /// memory a build may use; half of the machine's when not given.
    pub fn new(root: PathBuf, build_memory_mb: Option<u32>) -> Result<Self> {
        if !cfg!(target_os = "linux") {
            bail!("the systemd runner only works on Linux; use --dev for local development");
        }
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            bail!(
                "running apps under systemd needs root (rhinoserve creates users and units); \
                 run as root, or use --dev"
            );
        }
        if !Path::new("/run/systemd/system").is_dir() {
            bail!("systemd is not running as init on this machine; use --dev");
        }
        for tool in ["systemd-run", "systemctl", "useradd"] {
            let ok = std::process::Command::new(tool)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok();
            if !ok {
                bail!("`{tool}` was not found on PATH");
            }
        }
        // Not worth keeping every site offline for: only new versions need it.
        if let Err(e) = check_bus(Path::new(BUS)) {
            tracing::warn!("{e}. Until then every deploy that has something to build fails. Apps that are live are not affected");
        }
        if root.to_string_lossy().contains(char::is_whitespace) {
            bail!("the data directory must not contain whitespace when running under systemd");
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o711))
            .with_context(|| format!("setting permissions on {}", root.display()))?;
        let build_memory_mb = build_memory_mb.or_else(|| {
            let total = crate::stats::parse_total_memory_mb(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
            Some((total / 2).max(1))
        });
        if build_memory_mb.is_none() {
            tracing::warn!("the size of this machine's memory is unknown, so builds run without a memory limit");
        }
        Ok(Self { root, exe: std::env::current_exe()?, build_memory_mb, last_cpu: Default::default(), cgroups: Default::default() })
    }

    fn project_dir(&self, project: i64) -> PathBuf {
        self.root.join("projects").join(project.to_string())
    }

    fn env_dir(&self) -> PathBuf {
        self.root.join("env")
    }

    /// Write a unit's variables where only root can read them. The directory is closed too, so even
    /// the file names stay private.
    fn write_env_file(&self, name: &str, env: &[(String, String)], port: Option<u16>) -> Result<PathBuf> {
        if let Some((key, _)) = env.iter().find(|(_, v)| v.contains('\0')) {
            bail!("the variable {key} contains a NUL character, which no environment variable can hold");
        }
        let dir = self.env_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let path = dir.join(name);
        write_private(&path, env_file_contents(env, port).as_bytes())?;
        Ok(path)
    }

    /// Delete the files with variables and keys that `which` picks by name.
    fn forget_env(&self, which: impl Fn(&str) -> bool) {
        for file in std::fs::read_dir(self.env_dir()).into_iter().flatten().flatten() {
            if which(&file.file_name().to_string_lossy()) {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }

    fn sandbox_for(&self, project: i64) -> Result<Sandbox> {
        account(project_user(project), self.project_dir(project).join("home"))
    }
}

fn account(user: String, home: PathBuf) -> Result<Sandbox> {
    let passwd = std::fs::read_to_string("/etc/passwd")?;
    let (uid, gid) = parse_passwd(&passwd, &user)
        .with_context(|| format!("user {user} does not exist; the project was not prepared"))?;
    Ok(Sandbox { user, uid, gid, home })
}

/// Make a user that units can run as and nobody can log in as, if there is none yet.
async fn ensure_user(user: &str, home: &Path) -> Result<()> {
    let passwd = std::fs::read_to_string("/etc/passwd")?;
    if parse_passwd(&passwd, user).is_none() {
        let home = home.to_string_lossy();
        let args = ["--system", "--user-group", "--no-create-home", "--home-dir", &home, "--shell", "/usr/sbin/nologin", user];
        let out = ctl("useradd", &args).await?;
        if !out.status.success() {
            bail!("creating user {user}: {}", stderr_of(&out));
        }
    }
    // Builds can write an SSH key to log in with into the home, and a login makes logind start the
    // user's own systemd, outside every limit. PAM turns an expired account away. Units that
    // systemd starts for rhinoserve do not ask PAM. Every time, for users made by older versions.
    let out = ctl("usermod", &["--expiredate", "1", user]).await?;
    if !out.status.success() {
        bail!("closing the account {user} for logins: {}", stderr_of(&out));
    }
    Ok(())
}

/// `name:x:uid:gid:...` -> (uid, gid)
pub fn parse_passwd(text: &str, name: &str) -> Option<(u32, u32)> {
    text.lines().find_map(|line| {
        let mut f = line.split(':');
        (f.next()? == name).then_some(())?;
        f.next()?;
        Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
    })
}

/// Contents of an `EnvironmentFile`. Inside double quotes systemd reads values the way a shell does:
/// a backslash before `"`, `\`, `` ` `` or `$` gives that character, and everything else is taken as it
/// is, line breaks included. (`\n` is *not* a line break there: it stays a backslash and an `n`.)
/// `PORT` is last so rhinoserve's value always wins.
pub fn env_file_contents(env: &[(String, String)], port: Option<u16>) -> String {
    let mut out = String::new();
    for (key, value) in env.iter().filter(|(k, _)| port.is_none() || k != "PORT") {
        out.push_str(key);
        out.push_str("=\"");
        for c in value.chars() {
            if matches!(c, '"' | '\\' | '`' | '$') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push_str("\"\n");
    }
    if let Some(port) = port {
        out.push_str(&format!("PORT={port}\n"));
    }
    out
}

/// A unit that runs one command as a project's user. Apps and build steps differ in `flags`,
/// `props` and `writable`; who they run as, their variables, log, limits and sandbox are set here.
pub struct Unit<'a> {
    /// Without `.service`.
    pub name: String,
    pub description: String,
    pub sandbox: &'a Sandbox,
    pub cwd: &'a Path,
    /// From [`SystemdRunner::write_env_file`].
    pub env_file: &'a Path,
    /// Output is appended here.
    pub log: &'a Path,
    pub memory_mb: Option<u32>,
    /// The only places it can write, besides a private `/tmp`. systemd resolves these as root, so
    /// each must sit in a directory the project's user cannot change.
    pub writable: &'a [&'a Path],
    /// Options for `systemd-run` itself.
    pub flags: &'a [&'a str],
    pub props: Vec<String>,
    /// The program (an absolute path) and its arguments, passed on exactly as they are.
    pub command: Vec<String>,
}

impl Unit<'_> {
    /// The complete `systemd-run` argument list.
    pub fn args(&self) -> Vec<String> {
        let sb = self.sandbox;
        let mut props = vec![
            format!("User={}", sb.user),
            format!("Group={}", sb.user),
            format!("WorkingDirectory={}", self.cwd.display()),
            format!("EnvironmentFile={}", self.env_file.display()),
            format!("Environment=PATH={SANDBOX_PATH}"),
            format!("Environment=HOME={}", sb.home.display()),
            "Environment=LANG=C.UTF-8".to_string(),
            format!("StandardOutput=append:{}", self.log.display()),
            "StandardError=inherit".to_string(),
            "TasksMax=4096".to_string(),
        ];
        if let Some(mb) = self.memory_mb {
            // Swap is capped as well. Without that a leak would fill all of it, and slow everything
            // else down, before the limit ended it.
            props.extend([format!("MemoryMax={mb}M"), format!("MemorySwapMax={mb}M")]);
        }
        if !self.writable.is_empty() {
            let paths: Vec<String> = self.writable.iter().map(|p| p.display().to_string()).collect();
            props.push(format!("ReadWritePaths={}", paths.join(" ")));
        }
        props.extend(HARDENING.iter().map(|p| p.to_string()));
        props.extend(self.props.iter().cloned());

        let mut args: Vec<String> = vec!["--quiet".into()];
        args.extend(self.flags.iter().map(|f| f.to_string()));
        args.push(format!("--unit={}", self.name));
        args.push(format!("--description={}", self.description));
        args.extend(props.into_iter().flat_map(|p| ["-p".to_string(), p]));
        args.push("--".into());
        // systemd replaces `$NAME` and `${NAME}` in a command itself; `$$` is a plain `$`.
        args.extend(self.command.iter().map(|a| a.replace('$', "$$")));
        args
    }
}

fn shell(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), script.into()]
}

/// Runs after an app stops for any reason, and explains in the app's log if it was out of memory.
/// systemd then restarts the app, so without this line nobody would know why it went away.
fn explain_out_of_memory(what: &str, memory_mb: Option<u32>) -> String {
    // Inside single and double quotes: no quotes, backslashes, `$` or `%` in these.
    let why = match memory_mb {
        Some(mb) => format!(
            "Either it reached its limit of {mb} MB, which an app shares with its workers and jobs, or the server itself had none left. \
             If the server has memory to spare, raise the limit in Settings on the project page, then deploy again. If not, stop something else that runs on it."
        ),
        None => "It has no limit of its own, so the server itself was out of memory.".to_string(),
    };
    format!(
        "ExecStopPost=-/bin/sh -c 'if [ \"$$SERVICE_RESULT\" = oom-kill ]; then echo \"[rhinoserve] {what} ran out of memory and was stopped. {why}\"; fi'"
    )
}

/// The `systemd-run` argument list for one release.
pub fn app_args(spec: &StartSpec, port: u16, sb: &Sandbox, env_file: &Path, exe: &Path) -> Vec<String> {
    let mut props = vec![
        "Type=exec".to_string(),
        "Restart=on-failure".to_string(),
        "RestartSec=2".to_string(),
        format!("TimeoutStopSec={STOP_TIMEOUT_SECS}"),
        explain_out_of_memory("the app", spec.memory_mb),
        format!("Slice={}", slice_name(spec.project)),
    ];
    props.extend(APP_HARDENING.iter().map(|p| p.to_string()));
    let (command, writable) = match &spec.kind {
        // Apps may write inside their own release, home and kept folders, and nowhere else.
        RunKind::Command { cmd } => (shell(cmd), writable(&spec.cwd, sb, &spec.kept)),
        RunKind::Static { dir, spa } => {
            let mut command = vec![
                exe.display().to_string(),
                "static-server".into(),
                "--dir".into(),
                spec.cwd.join(dir).display().to_string(),
                "--port".into(),
                port.to_string(),
            ];
            if *spa {
                command.push("--spa".into());
            }
            (command, vec![])
        }
    };
    Unit {
        name: unit_name(spec.instance),
        description: format!("rhinoserve deploy {} (project {})", spec.instance, spec.project),
        sandbox: sb,
        cwd: &spec.cwd,
        env_file,
        log: &spec.log,
        memory_mb: spec.memory_mb,
        writable: &writable,
        flags: &["--collect"],
        props,
        command,
    }
    .args()
}

fn writable<'a>(release: &'a Path, sb: &'a Sandbox, kept: &'a [PathBuf]) -> Vec<&'a Path> {
    [release, &sb.home].into_iter().chain(kept.iter().map(PathBuf::as_path)).collect()
}

/// For what may be lost when memory runs short: builds, jobs, and the command before a deploy. The kernel
/// ends the process with the highest sum of its memory and this many thousandths of the limit. With all
/// of them, that is always more than the app can have, which has none.
const EXPENDABLE: &str = "OOMScoreAdjust=1000";
/// For workers: a little less, so that a build of the same size goes first if the whole server is full.
/// Much less would no longer protect an app that uses nearly all of the limit.
const WORKER_EXPENDABLE: &str = "OOMScoreAdjust=999";

/// The `systemd-run` argument list for a worker or one run of a job. If memory runs short, those go
/// before the app, whatever their size.
pub fn process_args(spec: &ProcessSpec, sb: &Sandbox, env_file: &Path) -> Vec<String> {
    let (flags, mut props): (&[&str], _) = match spec.timeout {
        None => (
            &["--collect"],
            vec![
                "Type=exec".to_string(),
                "Restart=always".to_string(),
                "RestartSec=5".to_string(),
                // Time to finish the piece of work it has taken.
                "TimeoutStopSec=30".to_string(),
                WORKER_EXPENDABLE.to_string(),
                explain_out_of_memory("this worker", spec.memory_mb),
            ],
        ),
        // Not waited for, and it stays after its end, whatever that was, until someone has read it. What
        // it leaves running ends then, too.
        Some(timeout) => (
            &["--no-block"],
            vec![
                "Type=oneshot".to_string(),
                "RemainAfterExit=yes".to_string(),
                format!("TimeoutStartSec={}", timeout.as_secs().max(1)),
                "TimeoutStopSec=10".to_string(),
                EXPENDABLE.to_string(),
            ],
        ),
    };
    props.push(format!("Slice={}", slice_name(spec.project)));
    props.extend(APP_HARDENING.iter().map(|p| p.to_string()));
    Unit {
        name: format!("rhinoserve-{}", spec.name),
        description: format!("rhinoserve {} (project {})", spec.name, spec.project),
        sandbox: sb,
        cwd: &spec.cwd,
        env_file,
        log: &spec.log,
        memory_mb: spec.memory_mb,
        writable: &writable(&spec.cwd, sb, &spec.kept),
        flags,
        props,
        command: shell(&spec.script),
    }
    .args()
}

/// The `systemd-run` argument list for the command before a deploy. It has the name of a build step,
/// so everything that stops a build stops it too.
pub fn before_args(step: &BuildStep, kept: &[PathBuf], sb: &Sandbox, env_file: &Path, memory_mb: Option<u32>) -> Vec<String> {
    let mut props = vec![
        "Type=oneshot".to_string(),
        format!("TimeoutStartSec={}", step.timeout.as_secs().max(1)),
        // Unlike a build it may be changing a database, so it is asked to stop first.
        "TimeoutStopSec=30".to_string(),
        EXPENDABLE.to_string(),
        "Environment=TERM=dumb".to_string(),
        format!("Slice={}", slice_name(step.project)),
    ];
    props.extend(BUILD_HARDENING.iter().map(|p| p.to_string()));
    Unit {
        name: build_unit_name(step.deploy),
        description: format!("rhinoserve command before deploy {} (project {})", step.deploy, step.project),
        sandbox: sb,
        cwd: &step.cwd,
        env_file,
        log: &step.log,
        memory_mb,
        writable: &writable(&step.cwd, sb, kept),
        flags: &["--wait"],
        props,
        command: shell(&step.script),
    }
    .args()
}

/// For a unit that runs once while we wait for it: a build step, or the tool installer.
fn run_once_props(timeout: Duration, tmp: &Path) -> Vec<String> {
    vec![
        "Type=oneshot".to_string(),
        // 0 would mean no limit at all.
        format!("TimeoutStartSec={}", timeout.as_secs().max(1)),
        // A build has nothing to tidy up, so when it ends or is stopped the rest goes at once.
        "KillSignal=SIGKILL".to_string(),
        "TimeoutStopSec=10".to_string(),
        // If memory runs out anywhere, a build is what the kernel should end, and all of it.
        "OOMPolicy=kill".to_string(),
        EXPENDABLE.to_string(),
        format!("Environment=TMPDIR={}", tmp.display()),
        "Environment=TERM=dumb".to_string(),
    ]
}

/// The `systemd-run` argument list for one run of the tool installer.
pub fn tool_args(step: &ToolStep, sb: &Sandbox, env_file: &Path) -> Vec<String> {
    let mut props = run_once_props(step.timeout, &sb.home.join("tmp"));
    props.extend(BUILD_HARDENING.iter().map(|p| p.to_string()));
    // After the sandbox's own: every app has to be able to read and run what this installs.
    props.push("UMask=0022".into());
    Unit {
        name: build_unit_name(step.deploy),
        description: format!("rhinoserve tools for deploy {}", step.deploy),
        sandbox: sb,
        cwd: Path::new("/"),
        env_file,
        log: &step.log,
        memory_mb: Some(TOOLS_MEMORY_MB),
        writable: &[&step.dir],
        flags: &["--wait"],
        props,
        command: step.command.clone(),
    }
    .args()
}

/// The `systemd-run` argument list for one build step.
pub fn build_args(step: &BuildStep, sb: &Sandbox, env_file: &Path, memory_mb: Option<u32>) -> Vec<String> {
    let tmp = sb.home.join("tmp");
    let mut props = run_once_props(step.timeout, &tmp);
    // `/tmp` can be a small RAM disk. Emptied and created by the project's user, not by root: the
    // home belongs to that user, who could have put a link there.
    if step.first {
        props.push(format!("ExecStartPre=-/bin/rm -rf {}", tmp.display()));
    }
    props.push(format!("ExecStartPre=-/bin/mkdir -p {}", tmp.display()));
    props.extend(BUILD_HARDENING.iter().map(|p| p.to_string()));
    Unit {
        name: build_unit_name(step.deploy),
        description: format!("rhinoserve build for deploy {} (project {})", step.deploy, step.project),
        sandbox: sb,
        cwd: &step.cwd,
        env_file,
        log: &step.log,
        memory_mb,
        writable: &[&step.cwd, &sb.home],
        // No `--collect`: a unit that failed has to stay until we have read why.
        flags: &["--wait"],
        props,
        command: shell(&step.script),
    }
    .args()
}

/// The `systemd-run` argument list for [`fetch::work`](crate::fetch::work). `key_file` is only read
/// by systemd, which shows the key to this unit's user and nobody else.
pub fn fetch_args(step: &FetchStep, root: &Path, env_file: &Path, key_file: Option<&Path>, exe: &Path, memory_mb: Option<u32>) -> Vec<String> {
    let name = fetch_unit_name(&step.name);
    let mut props = vec![
        "Type=oneshot".to_string(),
        format!("TimeoutStartSec={}", step.timeout.as_secs().max(1)),
        "KillSignal=SIGKILL".to_string(),
        "TimeoutStopSec=10".to_string(),
        "OOMPolicy=kill".to_string(),
        EXPENDABLE.to_string(),
        // A crashed `ssh` must not leave the key in a core dump.
        "LimitCORE=0".to_string(),
        // The pack file with the repository. Unpacked files have a limit of their own.
        "LimitFSIZE=2G".to_string(),
        // Projects that are polled would fill the journal with starts and stops.
        "LogLevelMax=notice".to_string(),
        // Of the data directory it sees its own folder and nothing else: no database, no secrets, no
        // other project.
        format!("TemporaryFileSystem={}:ro", root.display()),
        format!("BindPaths={}", step.dir.display()),
        "InaccessiblePaths=-/etc/rhinoserve".to_string(),
    ];
    let (user, home) = match step.rights {
        Rights::Nobody => {
            props.push("DynamicUser=yes".to_string());
            // `ssh` refuses to start for a user it cannot look up, and only systemd knows this one.
            // [`HARDENING`] hides all of systemd's sockets; this one answers nothing but such questions.
            props.push("BindReadOnlyPaths=-/run/systemd/userdb/io.systemd.DynamicUser".to_string());
            (name.as_str(), &*step.dir)
        }
        // The keys in root's home belong to root, so only root can use them. No capabilities, and not
        // one file it could change outside its folder. It can still read what root owns.
        Rights::Server => {
            props.push("ProtectHome=read-only".to_string());
            ("root", Path::new("/root"))
        }
        // Someone else's folder is unreadable without the capability. There is no network to send what
        // was read to.
        Rights::LocalFolder => {
            props.extend(["ProtectHome=read-only", "PrivateTmp=no", "PrivateNetwork=yes", "CapabilityBoundingSet=CAP_DAC_READ_SEARCH"].map(String::from));
            ("root", Path::new("/root"))
        }
    };
    if let Some(key) = key_file {
        props.push(format!("LoadCredential=key:{}", key.display()));
    }
    props.extend(BUILD_HARDENING.iter().map(|p| p.to_string()));
    if step.rights != Rights::Nobody {
        // Services such as databases and Docker do what user number 0 asks, whatever else it may do, and
        // being without a network does not keep it from sockets that are files.
        props.push("RestrictAddressFamilies=~AF_UNIX".to_string());
    }
    Unit {
        description: format!("rhinoserve fetch {}", step.name),
        name: name.clone(),
        sandbox: &Sandbox { user: user.to_string(), uid: 0, gid: 0, home: home.to_path_buf() },
        cwd: &step.dir,
        env_file,
        log: &step.log,
        memory_mb: step.memory_mb.into_iter().chain(memory_mb).min(),
        writable: &[&step.dir],
        flags: &["--wait"],
        props,
        command: vec![exe.display().to_string(), "fetch-worker".into(), step.dir.display().to_string()],
    }
    .args()
}

/// How a unit that did not succeed ended, from `systemctl show -p Result -p ExecMainStatus`. `None`
/// if it never got as far as running its command.
fn parse_end(show: &str) -> Option<StepEnd> {
    let get = |key: &str| show.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    let status = || get("ExecMainStatus")?.parse().ok();
    match get("Result")? {
        "oom-kill" => Some(StepEnd::OutOfMemory),
        "timeout" => Some(StepEnd::TimedOut),
        "exit-code" => status().map(StepEnd::Exited),
        "signal" | "core-dump" => status().map(StepEnd::Killed),
        _ => None,
    }
}

const PROCESS_PROPS: [&str; 14] =
    ["-p", "Id", "-p", "ActiveState", "-p", "SubState", "-p", "Job", "-p", "Result", "-p", "ExecMainStatus", "-p", "NRestarts"];

/// Reads `systemctl show` with [`PROCESS_PROPS`] for any number of units.
fn parse_processes(show: &str) -> Vec<ProcessStatus> {
    show.split("\n\n")
        .filter_map(|unit| {
            let get = |key: &str| unit.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
            let name = get("Id")?.strip_prefix("rhinoserve-")?.strip_suffix(".service")?.to_string();
            let state = match (get("ActiveState")?, get("SubState")?) {
                // Asked to start, but systemd did not get round to it yet.
                ("inactive", _) if get("Job").is_some_and(|job| !matches!(job, "" | "0")) => ProcessState::Running,
                ("inactive", _) => return None,
                (_, sub) if sub.starts_with("auto-restart") => ProcessState::Restarting,
                ("active", "exited") => ProcessState::Ended(StepEnd::Success),
                ("failed", _) => parse_end(unit).map_or(ProcessState::NotStarted, ProcessState::Ended),
                _ => ProcessState::Running,
            };
            Some(ProcessStatus { name, state, restarts: get("NRestarts").and_then(|n| n.parse().ok()).unwrap_or(0) })
        })
        .collect()
}

/// The limit for a slice, as systemd takes it: that of the apps in it together, and of a release that is
/// about to start in it, if any. From `systemctl show -p Slice -p MemoryMax -p ActiveState`.
fn slice_limit(show: &str, slice: &str, starting: Option<Option<u32>>) -> String {
    let in_slice = show.split("\n\n").filter_map(|unit| {
        let get = |key: &str| unit.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
        let runs = get("Slice")? == slice && !all_stopped(get("ActiveState")?);
        runs.then(|| get("MemoryMax")?.parse::<u64>().ok())
    });
    // `None` is a release without a limit, and then there is none for all of them either.
    let limits = in_slice.chain(starting.map(|mb| Some(u64::from(mb?) * 1024 * 1024)));
    let total = limits.collect::<Option<Vec<u64>>>().filter(|l| !l.is_empty()).map(|l| l.iter().sum::<u64>());
    total.map_or_else(|| "infinity".into(), |bytes| bytes.to_string())
}

/// Set a slice's memory limit. Each unit in it has its own as well, so going on without this one is
/// better than keeping a site offline.
async fn fit_slice(project: i64, starting: Option<Option<u32>>) {
    let slice = slice_name(project);
    let result = async {
        let show = ctl("systemctl", &["show", "-p", "Slice", "-p", "MemoryMax", "-p", "ActiveState", "rhinoserve-[0-9]*.service"]).await?;
        let limit = slice_limit(&String::from_utf8_lossy(&show.stdout), &slice, starting);
        let out = ctl("systemctl", &["set-property", "--runtime", &slice, &format!("MemoryMax={limit}"), &format!("MemorySwapMax={limit}")]).await?;
        if !out.status.success() {
            bail!(stderr_of(&out));
        }
        Ok(())
    };
    if let Err(e) = result.await {
        tracing::error!("setting the memory limit that the app, workers and jobs of project {project} share: {e:#}");
    }
}

/// Run a `--wait` unit to its end. When this returns, systemd has ended everything the unit
/// started. Dropping it leaves the unit running.
async fn run_to_end(name: &str, args: &[String], timeout: Duration) -> Result<StepEnd> {
    check_bus(Path::new(BUS))?;
    let unit = format!("{name}.service");
    let mut tries = 0;
    let out = loop {
        let run = Command::new("systemd-run")
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        // systemd keeps the time itself; this is for a systemd that stopped answering.
        let Ok(out) = tokio::time::timeout(timeout + CTL_TIMEOUT, run).await else {
            let _ = ctl("systemctl", &["stop", &unit]).await;
            return Ok(StepEnd::TimedOut);
        };
        let out = out.context("running `systemd-run`")?;
        // The previous step had the same name, and systemd can take a moment to forget it.
        if !out.status.success() && tries < 20 && stderr_of(&out).contains("was already loaded") {
            tries += 1;
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        break out;
    };
    if out.status.success() {
        return Ok(StepEnd::Success);
    }
    let show = ctl("systemctl", &["show", "-p", "Result", "-p", "ExecMainStatus", &unit]).await?;
    let _ = ctl("systemctl", &["reset-failed", &unit]).await;
    parse_end(&String::from_utf8_lossy(&show.stdout)).with_context(|| format!("systemd could not run it: {}", stderr_of(&out)))
}

async fn ctl(program: &str, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    output_of(cmd, program).await
}

async fn output_of(mut cmd: Command, program: &str) -> Result<Output> {
    let fut = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    tokio::time::timeout(CTL_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow::anyhow!("`{program}` timed out"))?
        .with_context(|| format!("running `{program}`"))
}

/// Run the unit of a build step, or of what takes its place, and remove its variables.
async fn run_build_unit(deploy: i64, args: &[String], env_file: &Path, timeout: Duration) -> Result<StepEnd> {
    let end = run_to_end(&build_unit_name(deploy), args, timeout).await;
    let _ = std::fs::remove_file(env_file);
    if !matches!(end, Ok(StepEnd::Success)) && machine_is_stopping().await {
        // Not the build's fault, and the next one would end the same way. Rhino Serve is about to be
        // told to stop as well; the next start sorts it out.
        std::future::pending::<()>().await;
    }
    end
}

/// Stop the units with these names or patterns and make sure that they did stop.
async fn stop_units(patterns: &[&str]) -> Result<()> {
    // Fails for a unit that does not exist as well, so the state is what counts.
    let stop = ctl("systemctl", &[&["stop"], patterns].concat()).await;
    let show = ctl("systemctl", &[&["show", "-p", "ActiveState", "--value"], patterns].concat()).await?;
    if !show.status.success() || !all_stopped(&String::from_utf8_lossy(&show.stdout)) {
        let why = stop.map_or_else(|e| format!("{e:#}"), |o| stderr_of(&o));
        bail!("systemd did not stop {}: {why}", patterns.join(", "));
    }
    let _ = ctl("systemctl", &[&["reset-failed"], patterns].concat()).await;
    Ok(())
}

/// Reads `systemctl show -p ActiveState --value` for any number of units.
fn all_stopped(show: &str) -> bool {
    show.lines().all(|state| matches!(state.trim(), "" | "inactive" | "failed"))
}

/// While the machine shuts down, systemd ends builds itself and refuses to start anything.
async fn machine_is_stopping() -> bool {
    ctl("systemctl", &["is-system-running"]).await.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "stopping")
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

#[async_trait]
impl Runner for SystemdRunner {
    async fn start(&self, spec: StartSpec) -> Result<Started> {
        let sb = self.sandbox_for(spec.project)?;
        let port = spec.port.port();
        let unit = unit_name(spec.instance);

        let env_file = self.write_env_file(&format!("{}.env", spec.instance), &spec.env, Some(port))?;

        fit_slice(spec.project, Some(spec.memory_mb)).await;
        append_log(&spec.log, &format!("starting unit {unit}.service on port {port}"));
        let mut run = Command::new("systemd-run");
        // If the deploy is cancelled now, this must not start the app later on.
        run.args(app_args(&spec, port, &sb, &env_file, &self.exe)).kill_on_drop(true);
        // Hold the port until the last moment; the unit binds it as soon as it starts.
        spec.port.release();
        let out = output_of(run, "systemd-run").await;
        match out {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let _ = std::fs::remove_file(&env_file);
                bail!("systemd-run failed: {}", stderr_of(&out));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&env_file);
                return Err(e);
            }
        }
        let pid = ctl("systemctl", &["show", "-p", "MainPID", "--value", &format!("{unit}.service")])
            .await
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().ok())
            .filter(|p| *p != 0);
        Ok(Started { pid })
    }

    async fn stats(&self, instance: i64) -> Option<crate::InstanceStats> {
        // The unit's cgroup covers every process it started, children included.
        let cached = self.cgroups.lock().unwrap().get(&instance).cloned();
        let dir = match cached {
            Some(dir) => dir,
            None => {
                let unit = format!("{}.service", unit_name(instance));
                let out = ctl("systemctl", &["show", "-p", "ControlGroup", "--value", &unit]).await.ok()?;
                let cgroup = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if cgroup.is_empty() {
                    return None;
                }
                let dir = PathBuf::from("/sys/fs/cgroup").join(cgroup.trim_start_matches('/'));
                self.cgroups.lock().unwrap().insert(instance, dir.clone());
                dir
            }
        };
        let mem_bytes = crate::stats::cgroup_memory(&dir)?;
        let usec = crate::stats::parse_cpu_stat(&std::fs::read_to_string(dir.join("cpu.stat")).ok()?)?;
        let now = std::time::Instant::now();
        let previous = self.last_cpu.lock().unwrap().insert(instance, (now, usec));
        let cpu_percent = previous.and_then(|(then, prev)| {
            crate::stats::cpu_percent(prev as f64 / 1e6, usec as f64 / 1e6, now.duration_since(then).as_secs_f64())
        });
        Some(crate::InstanceStats { cpu_percent, mem_bytes })
    }

    async fn stop(&self, instance: i64, _grace: Duration) {
        self.last_cpu.lock().unwrap().remove(&instance);
        self.cgroups.lock().unwrap().remove(&instance);
        // `TimeoutStopSec` set at start bounds how long systemd waits before SIGKILL.
        let unit = format!("{}.service", unit_name(instance));
        let _ = ctl("systemctl", &["stop", &unit]).await;
        let _ = ctl("systemctl", &["reset-failed", &unit]).await;
        let _ = std::fs::remove_file(self.env_dir().join(format!("{instance}.env")));
        // A deploy cancelled while starting its app may have had a request on its way to systemd. If it
        // came after the first stop, the unit now waits to be restarted, over and over, for want of
        // the file just removed. Such a unit is not active, so there is no point in asking first.
        let _ = ctl("systemctl", &["stop", &unit]).await;
    }

    async fn run_build_step(&self, step: BuildStep) -> Result<StepEnd> {
        let sb = self.sandbox_for(step.project)?;
        let env_file = self.write_env_file(&build_env_name(step.deploy), &step.env, None)?;
        let args = build_args(&step, &sb, &env_file, self.build_memory_mb);
        run_build_unit(step.deploy, &args, &env_file, step.timeout).await
    }

    async fn run_fetch(&self, step: FetchStep) -> Result<StepEnd> {
        let name = format!("fetch-{}", step.name);
        let env_file = self.write_env_file(&format!("{name}.env"), &[], None)?;
        let key_file = step.key.as_ref().map(|key| {
            let path = self.env_dir().join(format!("{name}.key"));
            write_private(&path, key.as_bytes()).map(|()| path)
        });
        let end = match key_file.transpose() {
            Ok(key_file) => {
                let args = fetch_args(&step, &self.root, &env_file, key_file.as_deref(), &self.exe, self.build_memory_mb);
                run_to_end(&fetch_unit_name(&step.name), &args, step.timeout).await
            }
            Err(e) => Err(e),
        };
        self.forget_env(|file| file.starts_with(&format!("{name}.")));
        if !matches!(end, Ok(StepEnd::Success)) && machine_is_stopping().await {
            std::future::pending::<()>().await; // as for a build step
        }
        end
    }

    async fn run_before_deploy(&self, step: BuildStep, kept: Vec<PathBuf>, memory_mb: Option<u32>) -> Result<StepEnd> {
        let sb = self.sandbox_for(step.project)?;
        let env_file = self.write_env_file(&build_env_name(step.deploy), &step.env, None)?;
        fit_slice(step.project, Some(memory_mb)).await;
        let args = before_args(&step, &kept, &sb, &env_file, memory_mb);
        run_build_unit(step.deploy, &args, &env_file, step.timeout).await
    }

    async fn start_process(&self, spec: ProcessSpec) -> Result<()> {
        let sb = self.sandbox_for(spec.project)?;
        let env_file = self.write_env_file(&format!("{}.env", spec.name), &spec.env, None)?;
        let mut run = Command::new("systemd-run");
        run.args(process_args(&spec, &sb, &env_file)).kill_on_drop(true);
        let problem = match output_of(run, "systemd-run").await {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => anyhow::anyhow!("systemd-run failed: {}", stderr_of(&out)),
            Err(e) => e,
        };
        // It may be there all the same, trying again and again.
        let _ = self.stop_processes(&[spec.name]).await;
        Err(problem)
    }

    async fn processes(&self, prefix: &str) -> Result<Vec<ProcessStatus>> {
        let show = ctl("systemctl", &[&["show"], &PROCESS_PROPS[..], &[&format!("rhinoserve-{prefix}*.service")]].concat()).await?;
        if !show.status.success() {
            bail!("asking systemd about {prefix}*: {}", stderr_of(&show));
        }
        let found = parse_processes(&String::from_utf8_lossy(&show.stdout));
        let failed = |p: &ProcessStatus| !matches!(p.state, ProcessState::Running | ProcessState::Ended(StepEnd::Success));
        if found.iter().any(failed) && machine_is_stopping().await {
            bail!("the machine is shutting down, which ends everything"); // and is nobody's failure
        }
        Ok(found)
    }

    async fn stop_processes(&self, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        // As for builds, the file goes first.
        for name in names {
            let _ = std::fs::remove_file(self.env_dir().join(format!("{name}.env")));
        }
        let units: Vec<String> = names.iter().map(|name| format!("rhinoserve-{name}.service")).collect();
        stop_units(&units.iter().map(String::as_str).collect::<Vec<_>>()).await
    }

    async fn stop_other_processes(&self, keep: &[String]) -> Result<()> {
        let mut others = self.processes("worker-").await?;
        others.extend(self.processes("job-").await?);
        let others: Vec<String> = others.into_iter().map(|p| p.name).filter(|name| !keep.contains(name)).collect();
        for name in &others {
            tracing::warn!("stopping orphaned process {name}");
        }
        self.forget_env(|file| (file.starts_with("worker-") || file.starts_with("job-")) && !keep.iter().any(|k| file.strip_suffix(".env") == Some(k)));
        self.stop_processes(&others).await
    }

    async fn fit_memory(&self, project: i64) {
        fit_slice(project, None).await;
    }

    fn tools_dir(&self) -> Option<PathBuf> {
        Some(TOOLS_DIR.into())
    }

    async fn run_tool_step(&self, step: ToolStep) -> Result<StepEnd> {
        let home = step.dir.join("work");
        ensure_user(TOOLS_USER, Path::new("/nonexistent")).await?;
        let sb = account(TOOLS_USER.into(), home.clone())?;
        std::fs::create_dir_all(home.join("tmp"))?;
        hand_over(&step.dir, sb.uid, sb.gid)?;
        let env_file = self.write_env_file(&build_env_name(step.deploy), &step.env, None)?;
        run_build_unit(step.deploy, &tool_args(&step, &sb, &env_file), &env_file, step.timeout).await
    }

    async fn stop_build(&self, deploy: i64) -> Result<()> {
        // The file goes first. Without it a start request still on its way to systemd fails, so
        // the build either is there to be stopped or never runs.
        let (build, fetch) = (build_env_name(deploy), crate::fetch_name(deploy));
        self.forget_env(|file| file == build || file.starts_with(&format!("fetch-{fetch}.")));
        stop_units(&[&format!("{}.service", build_unit_name(deploy)), &format!("{}.service", fetch_unit_name(&fetch))]).await
    }

    async fn stop_all_builds(&self) -> Result<()> {
        self.forget_env(|file| file.starts_with("build-") || file.starts_with("fetch-"));
        stop_units(&["rhinoserve-build-*.service", "rhinoserve-fetch-*.service"]).await
    }

    fn build_memory_mb(&self) -> Option<u32> {
        self.build_memory_mb
    }

    fn project_memory(&self, project: i64) -> Option<crate::ProjectMemory> {
        // Where systemd puts a slice follows from its name, so nobody has to be asked.
        slice_memory(&Path::new("/sys/fs/cgroup/rhinoserve.slice").join(slice_name(project)))
    }

    fn build_memory(&self, deploy: i64) -> Option<u64> {
        // Builds name no slice, and systemd then puts them here.
        crate::stats::cgroup_memory(&Path::new("/sys/fs/cgroup/system.slice").join(format!("{}.service", build_unit_name(deploy))))
    }

    async fn ran_out_of_memory(&self, instance: i64) -> bool {
        let unit = format!("{}.service", unit_name(instance));
        ctl("systemctl", &["show", "-p", "Result", "--value", &unit])
            .await
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "oom-kill")
    }

    async fn is_running(&self, instance: i64) -> bool {
        let unit = format!("{}.service", unit_name(instance));
        ctl("systemctl", &["is-active", "--quiet", &unit])
            .await
            .is_ok_and(|o| o.status.success())
    }

    async fn stop_all(&self) {
        for instance in self.running_instances().await {
            self.stop(instance, Duration::from_secs(STOP_TIMEOUT_SECS)).await;
        }
    }

    fn survives_restart(&self) -> bool {
        true
    }

    async fn adopt(&self, instance: i64) -> bool {
        self.is_running(instance).await
    }

    async fn running_instances(&self) -> Vec<i64> {
        let Ok(out) = ctl(
            "systemctl",
            &["list-units", "--plain", "--no-legend", "--no-pager", "--type=service", "rhinoserve-*.service"],
        )
        .await
        else {
            return Vec::new();
        };
        parse_unit_list(&String::from_utf8_lossy(&out.stdout))
    }

    async fn prepare_project(&self, project: i64) -> Result<Option<Sandbox>> {
        let user = project_user(project);
        let pdir = self.project_dir(project);
        let home = pdir.join("home");
        ensure_user(&user, &home).await?;
        let sb = self.sandbox_for(project)?;
        // Traverse-only for everyone, so the project user can reach its own subdirectories
        // without being able to list the others.
        for dir in [self.root.join("projects"), pdir.clone(), pdir.join("releases")] {
            std::fs::create_dir_all(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o711))?;
        }
        std::fs::create_dir_all(&home)?;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
        lchown(&home, sb.uid, sb.gid)?;
        Ok(Some(sb))
    }

    async fn end_processes(&self, project: i64) {
        let (slice, of) = (slice_name(project), [format!("worker-{project}-"), format!("job-{project}-")]);
        self.forget_env(|name| of.iter().any(|prefix| name.starts_with(prefix)));
        // Everything in the slice stops with it. What is left here would also limit the next project that
        // gets this number.
        let _ = ctl("systemctl", &["stop", &slice]).await;
        let _ = ctl("systemctl", &["reset-failed", &format!("rhinoserve-worker-{project}-*"), &format!("rhinoserve-job-{project}-*")]).await;
        let _ = std::fs::remove_dir_all(Path::new("/run/systemd/system.control").join(format!("{slice}.d")));
        let Ok(sb) = self.sandbox_for(project) else {
            return; // never deployed, so there is no user
        };
        // Would bring the user's own systemd back at the next boot.
        let _ = std::fs::remove_file(Path::new("/var/lib/systemd/linger").join(&sb.user));
        if sb.uid == 0 {
            return; // as root the next line would end everything on the machine
        }
        // -1 is every process this user may signal. It is a single system call, so unlike a list of
        // processes it cannot be outrun by starting new ones.
        let mut kill = Command::new("/bin/sh");
        kill.args(["-c", "kill -KILL -1"]).uid(sb.uid).gid(sb.gid);
        let _ = output_of(kill, "kill").await;
    }

    async fn release_project(&self, project: i64) -> Result<()> {
        let user = project_user(project);
        // A project that was never deployed has no user.
        if parse_passwd(&std::fs::read_to_string("/etc/passwd")?, &user).is_none() {
            return Ok(());
        }
        let mut tries = 0;
        loop {
            self.end_processes(project).await;
            let out = ctl("userdel", &[&user]).await?;
            if out.status.success() {
                return Ok(());
            }
            // 8: it still has processes. They were just ended, which can take a moment.
            tries += 1;
            if out.status.code() != Some(8) || tries == 20 {
                bail!("removing the system user {user}: {}", stderr_of(&out));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn slice_memory(dir: &Path) -> Option<crate::ProjectMemory> {
    let units: Vec<String> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let is = |unit: &str, kinds: &[&str]| kinds.iter().any(|kind| unit.starts_with(&format!("rhinoserve-{kind}-")));
    Some(crate::ProjectMemory {
        bytes: crate::stats::cgroup_memory(dir)?,
        background: units.iter().filter(|u| is(u, &["worker", "job"])).filter_map(|u| crate::stats::cgroup_memory(&dir.join(u))).sum(),
        deploying: parse_unit_list(&units.join("\n")).len() > 1 || units.iter().any(|u| is(u, &["build"])),
    })
}

/// The app instances in a listing of `rhinoserve-*` units. Builds and the Caddy service have no number
/// right after `rhinoserve-` and are left out.
fn parse_unit_list(text: &str) -> Vec<i64> {
    text.lines()
        .filter_map(|line| {
            let name = line.split_whitespace().next()?;
            name.strip_prefix("rhinoserve-")?.strip_suffix(".service")?.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc_port;

    #[test]
    fn a_project_is_its_app_workers_and_jobs_and_a_deploy_is_noticed() {
        let slice = tempfile::tempdir().unwrap();
        let unit = |name: &str, bytes: u64| {
            let dir = slice.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("memory.current"), bytes.to_string()).unwrap();
            std::fs::write(dir.join("memory.stat"), "active_file 1\n").unwrap();
        };
        let seen = || slice_memory(slice.path()).unwrap();
        unit("", 1001);
        unit("rhinoserve-42.service", 101);
        unit("rhinoserve-worker-7-42-queue.service", 301);
        unit("rhinoserve-job-7-3-nightly.service", 51);
        assert_eq!(seen(), crate::ProjectMemory { bytes: 1000, background: 350, deploying: false });
        unit("rhinoserve-build-43.service", 201);
        assert_eq!(seen(), crate::ProjectMemory { bytes: 1000, background: 350, deploying: true }, "the command before a deploy");
        std::fs::remove_dir_all(slice.path().join("rhinoserve-build-43.service")).unwrap();
        unit("rhinoserve-43.service", 101);
        assert!(seen().deploying, "two releases");
    }

    fn spec(kind: RunKind) -> StartSpec {
        StartSpec {
            instance: 42,
            project: 7,
            cwd: PathBuf::from("/srv/rhinoserve/projects/7/releases/42"),
            port: alloc_port().unwrap(),
            env: vec![],
            kind,
            log: PathBuf::from("/srv/rhinoserve/projects/7/logs/app-42.log"),
            memory_mb: Some(512),
            kept: vec![PathBuf::from("/srv/rhinoserve/projects/7/keep/uploads")],
        }
    }

    fn process(timeout: Option<u64>) -> ProcessSpec {
        ProcessSpec {
            name: if timeout.is_some() { "job-7-3-nightly" } else { "worker-7-42-queue" }.into(),
            project: 7,
            cwd: PathBuf::from("/srv/rhinoserve/projects/7/releases/42"),
            script: "node w.js $X".into(),
            env: vec![("TOKEN".into(), "hunter2".into())],
            kept: vec![PathBuf::from("/srv/rhinoserve/projects/7/keep/uploads")],
            log: PathBuf::from("/srv/rhinoserve/projects/7/logs/x.log"),
            memory_mb: Some(512),
            timeout: timeout.map(Duration::from_secs),
        }
    }

    #[test]
    fn workers_jobs_and_the_command_before_a_deploy_have_the_apps_sandbox_and_slice() {
        let env = Path::new("/srv/rhinoserve/env/x.env");
        let (worker, job) = (process_args(&process(None), &sandbox(), env), process_args(&process(Some(90)), &sandbox(), env));
        let before = before_args(&step("migrate $X"), &[PathBuf::from("/srv/rhinoserve/projects/7/keep/uploads")], &sandbox(), env, Some(512));
        let app = app_args(&spec(RunKind::Command { cmd: "x".into() }), 1, &sandbox(), env, Path::new("/b"));
        for args in [&worker, &job, &before, &app] {
            let p = props(args);
            for want in HARDENING.iter().chain(&[
                "User=sv-7",
                "Slice=rhinoserve-7.slice",
                "MemoryMax=512M",
                "ReadWritePaths=/srv/rhinoserve/projects/7/releases/42 /srv/rhinoserve/projects/7/home /srv/rhinoserve/projects/7/keep/uploads",
            ]) {
                assert!(p.contains(want), "missing {want}\n{p:#?}");
            }
            assert!(!args.iter().any(|a| a.contains("hunter2")), "values stay out of the command line");
        }
        let has = |args: &[String], wants: &[&str]| wants.iter().for_each(|w| assert!(args.iter().any(|a| a == w), "missing {w}\n{args:#?}"));
        has(&worker, &["--unit=rhinoserve-worker-7-42-queue", "--collect", "Type=exec", "Restart=always", "node w.js $$X"]);
        has(&job, &["--unit=rhinoserve-job-7-3-nightly", "--no-block", "Type=oneshot", "RemainAfterExit=yes", "TimeoutStartSec=90"]);
        has(&before, &["--unit=rhinoserve-build-42", "--wait", "TimeoutStartSec=90", "migrate $$X"]);
        assert!(!job.contains(&"--collect".to_string()), "how it ended has to stay until it was read");
        assert!(!props(&build_args(&step("x"), &sandbox(), env, None)).iter().any(|p| p.contains("keep") || p.starts_with("Slice")), "a build has its own limit and cannot touch kept files");
    }

    #[test]
    fn the_app_is_the_last_to_go_when_memory_runs_short() {
        let env = Path::new("/srv/rhinoserve/env/x.env");
        let score = |args: &[String]| props(args).iter().find_map(|p| p.strip_prefix("OOMScoreAdjust=")?.parse::<f64>().ok()).unwrap_or(0.0) / 1000.0;
        let app = score(&app_args(&spec(RunKind::Command { cmd: "x".into() }), 1, &sandbox(), env, Path::new("/b")));
        let before = score(&before_args(&step("x"), &[], &sandbox(), env, Some(512)));
        for other in [score(&process_args(&process(None), &sandbox(), env)), score(&process_args(&process(Some(90)), &sandbox(), env)), before] {
            // The kernel ends whoever has the most: its share of the limit plus its score. The limit is
            // reached, so the app has what the other one has not.
            for share in [0.01, 0.2, 0.5, 0.9] {
                assert!(other + share > app + (1.0 - share), "at {share} of the limit the app would be ended instead");
            }
        }
    }

    #[test]
    fn what_systemd_says_about_workers_and_jobs_is_understood() {
        let unit = |name: &str, rest: &str| format!("Id=rhinoserve-{name}.service\n{rest}\n");
        let show = [
            unit("worker-7-42-a", "NRestarts=3\nResult=success\nExecMainStatus=0\nActiveState=active\nSubState=running"),
            unit("worker-7-42-b", "NRestarts=9\nResult=exit-code\nExecMainStatus=1\nActiveState=activating\nSubState=auto-restart"),
            unit("job-7-1-a", "NRestarts=0\nResult=success\nExecMainStatus=0\nActiveState=activating\nSubState=start"),
            unit("job-7-2-b", "NRestarts=0\nResult=success\nExecMainStatus=0\nActiveState=active\nSubState=exited"),
            unit("job-7-3-c", "NRestarts=0\nResult=exit-code\nExecMainStatus=3\nActiveState=failed\nSubState=failed"),
            unit("job-7-4-d", "NRestarts=0\nResult=timeout\nExecMainStatus=15\nActiveState=failed\nSubState=failed"),
            unit("job-7-5-e", "NRestarts=0\nResult=resources\nExecMainStatus=0\nActiveState=failed\nSubState=failed"),
            unit("job-7-6-f", "NRestarts=0\nResult=success\nExecMainStatus=0\nActiveState=inactive\nSubState=dead\nJob=812"),
            unit("job-7-7-g", "NRestarts=0\nResult=success\nExecMainStatus=0\nActiveState=inactive\nSubState=dead"),
        ]
        .join("\n");
        let found: Vec<(String, ProcessState, u32)> = parse_processes(&show).into_iter().map(|p| (p.name, p.state, p.restarts)).collect();
        use ProcessState::{Ended, NotStarted, Restarting, Running};
        let want = [
            ("worker-7-42-a", Running, 3),
            ("worker-7-42-b", Restarting, 9),
            ("job-7-1-a", Running, 0),
            ("job-7-2-b", Ended(StepEnd::Success), 0),
            ("job-7-3-c", Ended(StepEnd::Exited(3)), 0),
            ("job-7-4-d", Ended(StepEnd::TimedOut), 0),
            ("job-7-5-e", NotStarted, 0),
            ("job-7-6-f", Running, 0),
        ];
        assert_eq!(found, want.map(|(n, s, r)| (n.to_string(), s, r)));
        assert!(parse_processes("").is_empty());
    }

    #[test]
    fn a_slice_has_room_for_both_releases_during_a_deploy_and_only_then() {
        let unit = |slice: &str, max: &str, state: &str| format!("Slice={slice}\nMemoryMax={max}\nActiveState={state}\n");
        let mb = |n: u64| (n * 1024 * 1024).to_string();
        let live = unit("rhinoserve-7.slice", &mb(256), "active");
        let others = [unit("rhinoserve-77.slice", &mb(999), "active"), unit("system.slice", &mb(999), "active"), unit("rhinoserve-7.slice", &mb(999), "failed")].join("\n");
        let limit = |units: &[&str], starting| slice_limit(&units.join("\n"), "rhinoserve-7.slice", starting);
        assert_eq!(limit(&[&live, &others], None), mb(256));
        assert_eq!(limit(&[&others, &live], Some(Some(100))), mb(356));
        assert_eq!(limit(&[&others], Some(Some(100))), mb(100), "the first release");
        assert_eq!(limit(&[&live], Some(None)), "infinity", "one of them has no limit");
        assert_eq!(limit(&[&unit("rhinoserve-7.slice", "infinity", "active")], Some(Some(100))), "infinity");
        assert_eq!(limit(&[""], None), "infinity");
    }

    fn step(script: &str) -> BuildStep {
        BuildStep {
            deploy: 42,
            project: 7,
            cwd: PathBuf::from("/srv/rhinoserve/projects/7/releases/42"),
            script: script.into(),
            first: true,
            env: vec![("TOKEN".into(), "hunter2".into())],
            log: PathBuf::from("/srv/rhinoserve/projects/7/logs/build-42.log"),
            timeout: Duration::from_secs(90),
        }
    }

    fn command(args: &[String]) -> &[String] {
        &args[args.iter().position(|a| a == "--").unwrap() + 1..]
    }

    fn sandbox() -> Sandbox {
        Sandbox {
            user: "sv-7".into(),
            uid: 990,
            gid: 989,
            home: PathBuf::from("/srv/rhinoserve/projects/7/home"),
        }
    }

    fn props(args: &[String]) -> Vec<&str> {
        args.windows(2).filter(|w| w[0] == "-p").map(|w| w[1].as_str()).collect()
    }

    #[test]
    fn command_unit_is_sandboxed_and_secret_free() {
        let s = spec(RunKind::Command { cmd: "node server.js; echo $HOME".into() });
        let args = app_args(&s, 4000, &sandbox(), Path::new("/srv/rhinoserve/env/42.env"), Path::new("/usr/local/bin/rhinoserve"));
        let p = props(&args);
        assert!(args.contains(&"--unit=rhinoserve-42".to_string()));
        assert!(args.contains(&"--collect".to_string()));
        for want in [
            "User=sv-7",
            "Group=sv-7",
            "Type=exec",
            "WorkingDirectory=/srv/rhinoserve/projects/7/releases/42",
            "EnvironmentFile=/srv/rhinoserve/env/42.env",
            "StandardOutput=append:/srv/rhinoserve/projects/7/logs/app-42.log",
            "ProtectSystem=strict",
            "NoNewPrivileges=yes",
            "CapabilityBoundingSet=",
            "IPAddressDeny=169.254.169.254",
            "InaccessiblePaths=-/run/dbus -/run/snapd.socket -/run/snapd-snap.socket",
            "TemporaryFileSystem=/run/systemd:ro",
            "ReadWritePaths=/srv/rhinoserve/projects/7/releases/42 /srv/rhinoserve/projects/7/home /srv/rhinoserve/projects/7/keep/uploads",
            "ProcSubset=pid",
            "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
            "SystemCallErrorNumber=EPERM",
            "MemoryMax=512M",
            "MemorySwapMax=512M",
        ] {
            assert!(p.contains(&want), "missing {want}\n{p:#?}");
        }
        assert!(p.iter().any(|x| x.starts_with("SystemCallFilter=~io_uring")));
        // The command is passed as one argv element after `--`, never through a shell string. `$$`
        // reaches the shell as `$`: systemd would otherwise fill in variables itself.
        assert_eq!(command(&args), ["/bin/sh", "-c", "node server.js; echo $$HOME"]);
        // No variable values and no port in argv (those live in the env file).
        assert!(!args.iter().any(|a| a.contains("PORT")));
    }

    #[test]
    fn static_unit_runs_the_helper_with_no_writable_paths() {
        let s = spec(RunKind::Static { dir: "public".into(), spa: true });
        let args = app_args(&s, 4001, &sandbox(), Path::new("/e"), Path::new("/usr/local/bin/rhinoserve"));
        assert!(!props(&args).iter().any(|p| p.starts_with("ReadWritePaths")));
        assert_eq!(
            command(&args),
            [
                "/usr/local/bin/rhinoserve",
                "static-server",
                "--dir",
                "/srv/rhinoserve/projects/7/releases/42/public",
                "--port",
                "4001",
                "--spa"
            ]
        );
    }

    #[test]
    fn a_build_step_is_a_waited_for_unit_with_the_app_sandbox_and_its_own_limits() {
        let args = build_args(&step("npm ci && echo $HOME ${X} $$"), &sandbox(), Path::new("/srv/rhinoserve/env/build-42.env"), Some(1024));
        let p = props(&args);
        assert!(args.contains(&"--unit=rhinoserve-build-42".to_string()) && args.contains(&"--wait".to_string()));
        assert!(!args.contains(&"--collect".to_string()), "a failed unit must stay until its result was read");
        for want in [
            "Type=oneshot",
            "TimeoutStartSec=90",
            "User=sv-7",
            "EnvironmentFile=/srv/rhinoserve/env/build-42.env",
            "StandardOutput=append:/srv/rhinoserve/projects/7/logs/build-42.log",
            "Environment=TMPDIR=/srv/rhinoserve/projects/7/home/tmp",
            "ReadWritePaths=/srv/rhinoserve/projects/7/releases/42 /srv/rhinoserve/projects/7/home",
            "MemoryMax=1024M",
            "MemorySwapMax=1024M",
            "OOMScoreAdjust=1000",
            "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK",
            "SystemCallErrorNumber=EPERM",
        ] {
            assert!(p.contains(&want), "missing {want}\n{p:#?}");
        }
        for shared in HARDENING {
            assert!(p.contains(shared), "builds lack {shared}");
        }
        assert!(!p.iter().any(|x| x.starts_with("ProcSubset")), "build tools read /proc/meminfo");
        assert_eq!(command(&args), ["/bin/sh", "-c", "npm ci && echo $$HOME $${X} $$$$"]);
        assert!(!args.iter().any(|a| a.contains("hunter2")), "values stay out of the command line");

        // Temporary files last for the whole build, so only its first step clears them.
        let before = |args: &[String]| args.iter().filter_map(|a| a.strip_prefix("ExecStartPre=-").map(str::to_string)).collect::<Vec<_>>();
        let (clear, make) = ("/bin/rm -rf /srv/rhinoserve/projects/7/home/tmp", "/bin/mkdir -p /srv/rhinoserve/projects/7/home/tmp");
        assert_eq!(before(&args), [clear, make]);
        let second = build_args(&BuildStep { first: false, ..step("x") }, &sandbox(), Path::new("/e"), None);
        assert_eq!(before(&second), [make]);

        let unlimited = build_args(&BuildStep { timeout: Duration::from_millis(3), ..step("x") }, &sandbox(), Path::new("/e"), None);
        assert!(!unlimited.iter().any(|a| a.starts_with("Memory")));
        assert!(unlimited.contains(&"TimeoutStartSec=1".to_string()), "0 would switch the time limit off");
    }

    #[test]
    fn a_build_without_d_bus_says_what_to_install() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("system_bus_socket");
        let why = check_bus(&socket).unwrap_err().to_string();
        assert!(why.contains("the D-Bus system bus is not running") && why.contains("`dbus` package"), "{why}");
        std::fs::write(&socket, "").unwrap();
        check_bus(&socket).unwrap();
    }

    #[test]
    fn a_fetch_is_a_unit_of_nobody_that_sees_its_own_folder_and_keeps_the_key_out_of_its_arguments() {
        let step = |rights, key: Option<&str>| FetchStep {
            name: crate::fetch_name(7),
            dir: "/srv/rhinoserve/fetch/d7".into(),
            rights,
            key: key.map(String::from),
            log: "/srv/rhinoserve/projects/3/logs/7-build.log".into(),
            timeout: Duration::from_secs(330),
            memory_mb: None,
        };
        let args = |rights, key: Option<&str>| {
            fetch_args(&step(rights, key), Path::new("/srv/rhinoserve"), Path::new("/e"), key.map(|_| Path::new("/srv/rhinoserve/env/fetch-d7.key")), Path::new("/usr/local/bin/rhinoserve"), Some(512))
        };
        let nobody = args(Rights::Nobody, Some("PRIVATE-HALF"));
        for p in [
            "DynamicUser=yes", "User=rhinoserve-fetch-d7", "TemporaryFileSystem=/srv/rhinoserve:ro", "BindPaths=/srv/rhinoserve/fetch/d7",
            "LoadCredential=key:/srv/rhinoserve/env/fetch-d7.key", "CapabilityBoundingSet=", "NoNewPrivileges=yes", "ProtectHome=yes",
            "TimeoutStartSec=330", "MemoryMax=512M", "LimitCORE=0", "ReadWritePaths=/srv/rhinoserve/fetch/d7",
            "BindReadOnlyPaths=-/run/systemd/userdb/io.systemd.DynamicUser",
        ] {
            assert!(nobody.iter().any(|a| a == p), "{p} in {nobody:?}");
        }
        assert!(!nobody.join(" ").contains("PRIVATE"));
        assert_eq!(nobody[nobody.len() - 3..], ["/usr/local/bin/rhinoserve", "fetch-worker", "/srv/rhinoserve/fetch/d7"]);

        // The last of two values for one setting counts.
        let last = |args: &[String], key: &str| args.iter().rfind(|a| a.starts_with(key)).cloned().unwrap();
        let server = args(Rights::Server, None);
        assert_eq!((last(&server, "User="), last(&server, "ProtectHome="), last(&server, "CapabilityBoundingSet=")), ("User=root".into(), "ProtectHome=read-only".into(), "CapabilityBoundingSet=".into()));
        assert!(!server.iter().any(|a| a.starts_with("LoadCredential") || a == "DynamicUser=yes" || a == "PrivateNetwork=yes"));
        let local = args(Rights::LocalFolder, None);
        assert!(local.iter().any(|a| a == "PrivateNetwork=yes") && last(&local, "CapabilityBoundingSet=") == "CapabilityBoundingSet=CAP_DAC_READ_SEARCH");
        // Root without rights is still root to a service that asks who is at the other end of its socket.
        for (args, sockets) in [(&server, "~AF_UNIX"), (&local, "~AF_UNIX"), (&nobody, "AF_INET AF_INET6 AF_UNIX AF_NETLINK")] {
            assert_eq!(last(args, "RestrictAddressFamilies="), format!("RestrictAddressFamilies={sockets}"));
        }
        for (own, build, most) in [(Some(256), Some(512), "256M"), (Some(256), Some(128), "128M"), (Some(256), None, "256M")] {
            let step = FetchStep { memory_mb: own, ..step(Rights::Nobody, None) };
            let args = fetch_args(&step, Path::new("/d"), Path::new("/e"), None, Path::new("/x"), build);
            assert_eq!(last(&args, "MemoryMax="), format!("MemoryMax={most}"));
        }
    }

    #[test]
    fn the_tool_installer_runs_sandboxed_as_its_own_user_and_writes_to_one_folder() {
        let step = ToolStep {
            deploy: 7,
            dir: "/opt/t/node-1".into(),
            command: vec!["/opt/t/mise".into(), "install-into".into(), "node@$(id)".into()],
            env: vec![],
            log: "/b.log".into(),
            timeout: Duration::from_secs(60),
        };
        let sb = Sandbox { user: TOOLS_USER.into(), uid: 1, gid: 1, home: "/opt/t/node-1/work".into() };
        let args = tool_args(&step, &sb, Path::new("/env"));
        let p = props(&args);
        assert!(p.contains(&"User=rhinoserve-tools") && p.contains(&"ReadWritePaths=/opt/t/node-1"), "{p:?}");
        assert!(HARDENING.iter().all(|h| p.contains(h)));
        assert!(p.contains(&"MemoryMax=512M") && p.contains(&"TimeoutStartSec=60") && p.contains(&"Environment=TMPDIR=/opt/t/node-1/work/tmp"));
        assert_eq!(p.iter().rfind(|p| p.starts_with("UMask=")), Some(&"UMask=0022"), "the last one counts");
        assert!(args.contains(&"--unit=rhinoserve-build-7".to_string()), "stopped like any other step");
        assert_eq!(command(&args), ["/opt/t/mise", "install-into", "node@$$(id)"], "no shell");
    }

    #[test]
    fn a_units_result_says_how_it_ended() {
        let end = |result: &str, status: &str| parse_end(&format!("Result={result}\nExecMainStatus={status}\n"));
        assert_eq!(end("oom-kill", "9"), Some(StepEnd::OutOfMemory));
        assert_eq!(end("timeout", "9"), Some(StepEnd::TimedOut));
        assert_eq!(end("exit-code", "3"), Some(StepEnd::Exited(3)));
        assert_eq!(end("signal", "9"), Some(StepEnd::Killed(9)));
        assert_eq!(end("core-dump", "6"), Some(StepEnd::Killed(6)));
        // What systemd says about a unit it never ran, or does not know.
        assert_eq!(end("success", "0"), None);
        assert_eq!(end("resources", "0"), None);
        assert_eq!(parse_end(""), None);
    }

    #[test]
    fn only_units_that_ended_count_as_stopped() {
        assert!(all_stopped("inactive\n") && all_stopped("") && all_stopped("inactive\n\nfailed\n"));
        for state in ["active", "activating", "deactivating", "reloading"] {
            assert!(!all_stopped(&format!("inactive\n\n{state}\n")), "{state}");
        }
    }

    #[test]
    fn the_out_of_memory_note_names_the_limit_and_survives_its_quoting() {
        for (limit, want) in [(Some(512), "the app ran out of memory and was stopped. Either it reached its limit of 512 MB, which an app shares with its workers and jobs, or the server itself had none left"), (None, "no limit of its own")] {
            let prop = explain_out_of_memory("the app", limit);
            let script = prop.strip_prefix("ExecStopPost=-/bin/sh -c '").unwrap().strip_suffix('\'').unwrap();
            assert!(!script.contains(['\'', '\\', '%']), "{script}");
            // Run it as systemd would, after turning `$$` into `$`.
            let run = |result: &str| {
                let out = std::process::Command::new("sh").args(["-c", &script.replace("$$", "$")]).env("SERVICE_RESULT", result).output().unwrap();
                assert!(out.status.success());
                String::from_utf8(out.stdout).unwrap()
            };
            assert!(run("oom-kill").contains(want), "{}", run("oom-kill"));
            assert_eq!(run("success"), "");
        }
    }

    #[test]
    fn env_file_quotes_values_and_pins_the_port() {
        let env = vec![
            ("A".to_string(), "plain".to_string()),
            ("B".to_string(), "has \"quotes\" and \\ and $dollar `tick` # hash".to_string()),
            ("PORT".to_string(), "1".to_string()),
            ("C".to_string(), "two\nlines".to_string()),
        ];
        assert_eq!(
            env_file_contents(&env, Some(4242)),
            "A=\"plain\"\nB=\"has \\\"quotes\\\" and \\\\ and \\$dollar \\`tick\\` # hash\"\nC=\"two\nlines\"\nPORT=4242\n"
        );
        assert!(env_file_contents(&env, None).contains("PORT=\"1\"\n"), "a build keeps the project's own PORT");
    }

    /// systemd's `EnvironmentFile` rules for double-quoted values (`parse_env_file_internal`), which
    /// it documents as those of a POSIX shell. `scripts/e2e/engine.sh` repeats this on the real one.
    fn read_back(text: &str) -> Vec<(String, String)> {
        let (mut out, mut rest) = (Vec::new(), text);
        while let Some((key, tail)) = rest.split_once("=\"") {
            let (mut value, mut chars) = (String::new(), tail.char_indices());
            let end = loop {
                match chars.next().expect("a closing quote") {
                    (i, '"') => break i,
                    (_, '\\') => match chars.next().unwrap().1 {
                        '\n' => {}
                        c if "\"\\`$".contains(c) => value.push(c),
                        c => value.extend(['\\', c]),
                    },
                    (_, c) => value.push(c),
                }
            };
            out.push((key.to_string(), value));
            rest = tail[end + 1..].strip_prefix('\n').expect("one assignment per line");
        }
        out
    }

    #[test]
    fn secrets_with_line_breaks_and_quotes_survive_the_env_file() {
        let env: Vec<(String, String)> = [
            "-----BEGIN PRIVATE KEY-----\nMIIE+/=\nabc==\n-----END PRIVATE KEY-----\n",
            r#"{"a":"b\nc","d":"\\"}"#,
            "a\\\nb",
            "$HOME ${HOME} $$ `id` \\$x",
            "# not a comment; 'single' \"double\"",
            "  spaces \t tab \r\n crlf  ",
            "\nEVIL=1\n",
            "ends in a backslash\\",
            "",
        ]
        .iter()
        .enumerate()
        .map(|(i, v)| (format!("V{i}"), v.to_string()))
        .collect();
        assert_eq!(read_back(&env_file_contents(&env, None)), env);
    }

    #[test]
    fn parses_passwd_and_unit_lists() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\nsv-7:x:990:989::/srv/x:/usr/sbin/nologin\nsv-70:x:991:990::/y:/n\n";
        assert_eq!(parse_passwd(passwd, "sv-7"), Some((990, 989)));
        assert_eq!(parse_passwd(passwd, "sv-70"), Some((991, 990)));
        assert_eq!(parse_passwd(passwd, "sv-8"), None);
        assert_eq!(parse_passwd(passwd, "sv"), None);

        let listing = "rhinoserve-12.service loaded active running rhinoserve deploy 12\n\
                       rhinoserve-9.service  loaded active running rhinoserve deploy 9\n\
                       rhinoserve-build-13.service loaded activating start rhinoserve build\n\
                       rhinoserve-caddy.service loaded active running Caddy\n\
                       rhinoserve-x.service  loaded active running junk\n";
        assert_eq!(parse_unit_list(listing), vec![12, 9], "builds are not app instances");
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(unit_name(5), "rhinoserve-5");
        assert_eq!(build_unit_name(5), "rhinoserve-build-5");
        assert_eq!(project_user(5), "sv-5");
    }
}
