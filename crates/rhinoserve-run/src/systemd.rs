//! Runs each release as a transient systemd service (`systemd-run`), one unit per deploy.
//!
//! * **Apps outlive rhinoserve.** systemd owns the processes, so restarting rhinoserve does not touch
//!   them; on startup rhinoserve *adopts* units that are still active instead of relaunching.
//! * **One unprivileged user per project** (`sv-<project id>`). Builds and the app both run as
//!   it, and its units are sandboxed (read-only system, private /tmp and /dev, no capabilities,
//!   a syscall filter, no access to the cloud metadata address).
//! * **Secrets stay out of argv.** Variables go in a root-only `EnvironmentFile`, which
//!   systemd reads itself; `ps` and `systemctl show` never see the values.
//! * **Static sites are units too**, running `rhinoserve static-server` as the project user, so a
//!   symlink in a repo can never make root serve `/etc/shadow`.
//!
//! Needs Linux, systemd as init, and root. The pure parts (unit arguments, env-file escaping,
//! passwd parsing) are unit-tested everywhere; the rest is exercised by `scripts/test-systemd.sh`.

use crate::exec::{SANDBOX_PATH, append_log, chown_tree, lchown};
use crate::{Runner, Sandbox, StartSpec, Started};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rhinoserve_core::models::RunKind;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::process::Command;

/// Seconds systemd waits after SIGTERM before SIGKILL (`TimeoutStopSec`).
const STOP_TIMEOUT_SECS: u64 = 15;
const CTL_TIMEOUT: Duration = Duration::from_secs(60);

/// Hardening applied to every unit. Deliberately conservative: `MemoryDenyWriteExecute` is
/// absent because JIT runtimes (Node, the JVM) need writable+executable memory, and
/// `@resources` stays allowed because runtimes adjust their own limits.
const HARDENING: &[&str] = &[
    "NoNewPrivileges=yes",
    "PrivateTmp=yes",
    "PrivateDevices=yes",
    "ProtectSystem=strict",
    "ProtectHome=yes",
    "ProtectProc=invisible",
    "ProcSubset=pid",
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
    "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX",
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
    // The cloud metadata service hands out instance credentials; apps must not reach it.
    "IPAddressDeny=169.254.169.254",
];

pub struct SystemdRunner {
    root: PathBuf,
    exe: PathBuf,
    /// Previous (time, cumulative `usage_usec`) per instance, to turn readings into rates.
    last_cpu: std::sync::Mutex<std::collections::HashMap<i64, (std::time::Instant, u64)>>,
    /// Each instance's cgroup directory, found once with `systemctl show` and reused, so
    /// sampling does not spawn a process per app per tick.
    cgroups: std::sync::Mutex<std::collections::HashMap<i64, PathBuf>>,
}

pub fn unit_name(instance: i64) -> String {
    format!("rhinoserve-{instance}")
}

pub fn project_user(project: i64) -> String {
    format!("sv-{project}")
}

impl SystemdRunner {
    /// Check the host can run this, and make the data root traversable (but not listable) so
    /// project users can reach their own directories underneath it.
    pub fn new(root: PathBuf) -> Result<Self> {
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
        if root.to_string_lossy().contains(char::is_whitespace) {
            bail!("the data directory must not contain whitespace when running under systemd");
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o711))
            .with_context(|| format!("setting permissions on {}", root.display()))?;
        Ok(Self { root, exe: std::env::current_exe()?, last_cpu: Default::default(), cgroups: Default::default() })
    }

    fn project_dir(&self, project: i64) -> PathBuf {
        self.root.join("projects").join(project.to_string())
    }

    fn env_dir(&self) -> PathBuf {
        self.root.join("env")
    }

    fn sandbox_for(&self, project: i64) -> Result<Sandbox> {
        let user = project_user(project);
        let passwd = std::fs::read_to_string("/etc/passwd")?;
        let (uid, gid) = parse_passwd(&passwd, &user)
            .with_context(|| format!("user {user} does not exist; the project was not prepared"))?;
        Ok(Sandbox { user, uid, gid, home: self.project_dir(project).join("home") })
    }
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

/// Contents of the `EnvironmentFile`. systemd expands nothing here (that is only for
/// `ExecStart`), but double quotes and backslashes are significant, so values are quoted.
/// `PORT` is last so rhinoserve's value always wins.
pub fn env_file_contents(env: &[(String, String)], port: u16) -> String {
    let mut out = String::new();
    for (key, value) in env.iter().filter(|(k, _)| k != "PORT") {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r");
        out.push_str(&format!("{key}=\"{escaped}\"\n"));
    }
    out.push_str(&format!("PORT={port}\n"));
    out
}

fn push_prop(args: &mut Vec<String>, prop: impl Into<String>) {
    args.push("-p".into());
    args.push(prop.into());
}

/// The complete `systemd-run` argument list for one release.
pub fn unit_args(spec: &StartSpec, port: u16, sb: &Sandbox, env_file: &Path, exe: &Path) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={}", unit_name(spec.instance)),
        format!("--description=rhinoserve deploy {} (project {})", spec.instance, spec.project),
    ];
    for p in [
        "Type=exec".to_string(),
        format!("User={}", sb.user),
        format!("Group={}", sb.user),
        format!("WorkingDirectory={}", spec.cwd.display()),
        format!("EnvironmentFile={}", env_file.display()),
        format!("Environment=PATH={SANDBOX_PATH}"),
        format!("Environment=HOME={}", sb.home.display()),
        "Environment=LANG=C.UTF-8".to_string(),
        format!("StandardOutput=append:{}", spec.log.display()),
        "StandardError=inherit".to_string(),
        "Restart=on-failure".to_string(),
        "RestartSec=2".to_string(),
        format!("TimeoutStopSec={STOP_TIMEOUT_SECS}"),
        "TasksMax=4096".to_string(),
    ] {
        push_prop(&mut a, p);
    }
    for p in HARDENING {
        push_prop(&mut a, *p);
    }
    a.push("--".into());
    match &spec.kind {
        RunKind::Command { cmd } => {
            // Apps may write inside their own release and home, and nowhere else.
            push_before_separator(
                &mut a,
                format!("ReadWritePaths={} {}", spec.cwd.display(), sb.home.display()),
            );
            a.extend(["/bin/sh".into(), "-c".into(), cmd.clone()]);
        }
        RunKind::Static { dir, spa } => {
            a.push(exe.display().to_string());
            a.extend([
                "static-server".into(),
                "--dir".into(),
                spec.cwd.join(dir).display().to_string(),
                "--port".into(),
                port.to_string(),
            ]);
            if *spa {
                a.push("--spa".into());
            }
        }
    }
    a
}

fn push_before_separator(args: &mut Vec<String>, prop: String) {
    let at = args.iter().rposition(|a| a == "--").unwrap_or(args.len());
    args.splice(at..at, ["-p".to_string(), prop]);
}

async fn ctl(program: &str, args: &[&str]) -> Result<Output> {
    let fut = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    tokio::time::timeout(CTL_TIMEOUT, fut)
        .await
        .map_err(|_| anyhow::anyhow!("`{program}` timed out"))?
        .with_context(|| format!("running `{program}`"))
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

        // The env file is root-only; the directory is too, so even its names stay private.
        let dir = self.env_dir();
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let env_file = dir.join(format!("{}.env", spec.instance));
        let _ = std::fs::remove_file(&env_file);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&env_file)?
            .write_all(env_file_contents(&spec.env, port).as_bytes())?;

        append_log(&spec.log, &format!("starting unit {unit}.service on port {port}"));
        let args = unit_args(&spec, port, &sb, &env_file, &self.exe);
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        // Hold the port until the last moment; the unit binds it as soon as it starts.
        spec.port.release();
        let out = ctl("systemd-run", &argv).await;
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
        let mem_bytes: u64 = std::fs::read_to_string(dir.join("memory.current")).ok()?.trim().parse().ok()?;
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
        let passwd = std::fs::read_to_string("/etc/passwd")?;
        if parse_passwd(&passwd, &user).is_none() {
            std::fs::create_dir_all(&pdir)?;
            let out = ctl(
                "useradd",
                &[
                    "--system",
                    "--user-group",
                    "--no-create-home",
                    "--home-dir",
                    &home.to_string_lossy(),
                    "--shell",
                    "/usr/sbin/nologin",
                    &user,
                ],
            )
            .await?;
            if !out.status.success() {
                bail!("creating user {user}: {}", stderr_of(&out));
            }
        }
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

    async fn release_project(&self, project: i64) {
        let user = project_user(project);
        let _ = ctl("userdel", &[&user]).await;
    }
}

/// Give a freshly extracted release to the project user.
pub fn hand_over_release(release: &Path, sb: &Sandbox) -> Result<()> {
    chown_tree(release, sb.uid, sb.gid)
}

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

    fn spec(kind: RunKind) -> StartSpec {
        StartSpec {
            instance: 42,
            project: 7,
            cwd: PathBuf::from("/srv/rhinoserve/projects/7/releases/42"),
            port: alloc_port().unwrap(),
            env: vec![],
            kind,
            log: PathBuf::from("/srv/rhinoserve/projects/7/logs/app-42.log"),
        }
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
        let args = unit_args(&s, 4000, &sandbox(), Path::new("/srv/rhinoserve/env/42.env"), Path::new("/usr/local/bin/rhinoserve"));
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
            "ReadWritePaths=/srv/rhinoserve/projects/7/releases/42 /srv/rhinoserve/projects/7/home",
        ] {
            assert!(p.contains(&want), "missing {want}\n{p:#?}");
        }
        assert!(p.iter().any(|x| x.starts_with("SystemCallFilter=~io_uring")));
        // The command is passed as one argv element after `--`, never through a shell string.
        let tail = &args[args.iter().position(|a| a == "--").unwrap() + 1..];
        assert_eq!(tail, ["/bin/sh", "-c", "node server.js; echo $HOME"]);
        // No variable values and no port in argv (those live in the env file).
        assert!(!args.iter().any(|a| a.contains("PORT")));
    }

    #[test]
    fn static_unit_runs_the_helper_with_no_writable_paths() {
        let s = spec(RunKind::Static { dir: "public".into(), spa: true });
        let args = unit_args(&s, 4001, &sandbox(), Path::new("/e"), Path::new("/usr/local/bin/rhinoserve"));
        assert!(!props(&args).iter().any(|p| p.starts_with("ReadWritePaths")));
        let tail = &args[args.iter().position(|a| a == "--").unwrap() + 1..];
        assert_eq!(
            tail,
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
    fn env_file_quotes_values_and_pins_the_port() {
        let env = vec![
            ("A".to_string(), "plain".to_string()),
            ("B".to_string(), "has \"quotes\" and \\ and $dollar".to_string()),
            ("PORT".to_string(), "1".to_string()),
            ("C".to_string(), "two\nlines".to_string()),
        ];
        let text = env_file_contents(&env, 4242);
        assert_eq!(
            text,
            "A=\"plain\"\nB=\"has \\\"quotes\\\" and \\\\ and $dollar\"\nC=\"two\\nlines\"\nPORT=4242\n"
        );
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
                       rhinoserve-x.service  loaded active running junk\n";
        assert_eq!(parse_unit_list(listing), vec![12, 9]);
    }

    #[test]
    fn names_are_stable() {
        assert_eq!(unit_name(5), "rhinoserve-5");
        assert_eq!(project_user(5), "sv-5");
    }
}
