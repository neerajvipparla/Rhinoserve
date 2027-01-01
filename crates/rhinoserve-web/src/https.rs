//! HTTPS from the dashboard: rhinoserve installs and runs Caddy for you, so nobody has to SSH in.
//!
//! "Turn on HTTPS" does, in order, what used to be done by hand:
//!
//! 1. gets a Caddy binary (downloaded from Caddy's GitHub release and checked against the SHA-512
//!    built in here, unless one is already there),
//! 2. builds the Caddyfile (`crate::caddy`) and has Caddy validate it,
//! 3. moves rhinoserve's own proxy off the public ports to `127.0.0.1:<internal port>`, so Caddy can
//!    have 80 and 443, and starts trusting the forwarding headers Caddy sends (loopback only),
//! 4. starts Caddy as its own service and waits until it answers,
//! 5. remembers the choice in the database, so a restart brings it all back by itself.
//!
//! Any failure puts the proxy back where it was and says why; nothing is left half-done. "Turn off"
//! reverses it. Caddy requests certificates on demand, only for names rhinoserve says it serves.
//!
//! Where Caddy runs is a [`Host`]: a systemd service on a real server (needs root, Linux), a child
//! process in `--dev` mode (so this can be tried and tested on a laptop with high ports), or a
//! recording fake in unit tests.

use crate::caddy::{self, CaddyOptions};
use crate::domaincheck::{self, Level, Outcome};
use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_proxy::{DASHBOARD, Proxy, Upstream};
use rhinoserve_run::exec::append_log;
use sha2::{Digest, Sha512};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The Caddy release rhinoserve downloads. This is the version the integration tests run against.
pub const CADDY_VERSION: &str = "2.10.0";
/// The SHA-512 of that release's archives, by system and architecture (the Mac ones are for `--dev`). Built in rather than fetched next
/// to the archive, where whoever replaced one could replace the other. Change them together with
/// the version, from `caddy_<version>_checksums.txt` on Caddy's release page.
const CADDY_SHA512: [(&str, &str); 4] = [
    ("linux_amd64", "626682d623ca04356ab3c9a93a82386cfde6d8243b11f2d0eea9e97ba630c7ada62373401e96b72c6690c98ae8dd004d61fafe477f5249690d5cb251ebbfd2d9"),
    ("linux_arm64", "6d100bfd609e8cfe6a51afe1b86066ac68f53ac56670c74a7d7537d93c643aa7f0e82b9f3083218eee1d369a427bfcdafcb445c7a730f9fc0ddf546401d95484"),
    ("mac_amd64", "2c4890f45bf750a73f5114b383e18fd77f58298cdb0cf5f67672e0f8c56e73fad938c20f18f0a154d6d03a1eba5e1835ad047edd1b6c1253d6c857b4fec539a8"),
    ("mac_arm64", "05c4d572ca0283620740ec9c188ad4c8ac36a725ee55e9b39457d7b3c11decc8588d648fafbb4116f35fdec8497d606afffafee3ab3cb367fd33505bf5aea9ba"),
];
/// Where Rhino Serve's own proxy listens (on loopback) while Caddy fronts it. Every site's requests
/// arrive here, the dashboard's sign-ins included, so it must be a port below 1024: a hosted app
/// could take a higher one while Rhino Serve restarts, and would get them all. Below 512 as well,
/// because NFS and other RPC programs pick ports from 512 to 1023 at random.
const INTERNAL_PROXY_PORT: u16 = 480;
/// `--dev` runs without root, which a port below 1024 needs.
const DEV_INTERNAL_PROXY_PORT: u16 = 8081;

pub fn internal_port(dev: bool) -> u16 {
    if dev { DEV_INTERNAL_PROXY_PORT } else { INTERNAL_PROXY_PORT }
}

// ---- what the owner chose ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Certificates from Let's Encrypt, visitors connect straight to this server.
    LetsEncrypt,
    /// Cloudflare is in front (proxied DNS): it terminates the visitor's connection.
    Cloudflare,
    /// Certificates from Caddy's own private CA: for testing and private networks.
    Internal,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::LetsEncrypt => "letsencrypt",
            Mode::Cloudflare => "cloudflare",
            Mode::Internal => "internal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "letsencrypt" => Some(Mode::LetsEncrypt),
            "cloudflare" => Some(Mode::Cloudflare),
            "internal" => Some(Mode::Internal),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::LetsEncrypt => "Let's Encrypt, visitors connect directly",
            Mode::Cloudflare => "Behind Cloudflare",
            Mode::Internal => "Private certificate authority (testing, private networks)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub mode: Mode,
    pub email: Option<String>,
}

const K_ENABLED: &str = "https.enabled";
const K_MODE: &str = "https.mode";
const K_EMAIL: &str = "https.email";
/// The name the dashboard was given with [`start_dashboard`] (empty: none).
const K_DASHBOARD: &str = "https.dashboard_host";
/// The name that was seen to work over HTTPS. Another one may be set and still wait for its certificate.
const K_DASHBOARD_WORKS: &str = "https.dashboard_works";
/// The last Cloudflare ranges that were downloaded, kept for when Cloudflare cannot be reached.
const K_CF_RANGES: &str = "https.cf_ranges";

impl Settings {
    pub fn load(db: &rhinoserve_core::db::Db) -> Settings {
        Self::try_load(db).unwrap_or(Settings { enabled: false, mode: Mode::LetsEncrypt, email: None })
    }

    /// Like [`load`](Self::load), for when "off" and "the database did not answer" must not be confused.
    fn try_load(db: &rhinoserve_core::db::Db) -> Result<Settings> {
        Ok(Settings {
            enabled: db.get_setting(K_ENABLED)?.as_deref() == Some("1"),
            mode: db.get_setting(K_MODE)?.as_deref().and_then(Mode::parse).unwrap_or(Mode::LetsEncrypt),
            email: db.get_setting(K_EMAIL)?.filter(|e| !e.is_empty()),
        })
    }

    pub fn save(&self, db: &rhinoserve_core::db::Db) -> Result<()> {
        db.set_setting(K_MODE, self.mode.as_str())?;
        db.set_setting(K_EMAIL, self.email.as_deref().unwrap_or(""))?;
        // Last, so that a save that fails halfway has not turned anything on or off.
        db.set_setting(K_ENABLED, if self.enabled { "1" } else { "0" })
    }
}

/// An email address Let's Encrypt may write to. Deliberately plain: it goes into a config file.
pub fn check_email(email: &str) -> Result<(), String> {
    let ok = email.len() <= 120
        && email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        })
        && email.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-' | '+'));
    if ok { Ok(()) } else { Err("that does not look like an email address. Use one like you@example.com, or leave it empty".into()) }
}

// ---- the setup log ----

/// Lines of progress for the dashboard to show while a job runs.
#[derive(Clone)]
pub struct Log(PathBuf);

impl Log {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn line(&self, msg: &str) {
        tracing::info!("https: {msg}");
        append_log(&self.0, msg);
    }

    /// The last `n` lines, oldest first, without the `[rhinoserve]` prefix.
    pub fn tail(&self, n: usize) -> Vec<String> {
        let text = std::fs::read_to_string(&self.0).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(n)..].iter().map(|l| l.trim_start_matches("[rhinoserve] ").to_string()).collect()
    }

    fn clear(&self) {
        let _ = std::fs::write(&self.0, "");
    }
}

// ---- Caddy download and unit file: pure helpers ----

/// The names Caddy's releases use (`x86_64` -> `amd64`), for the machines there is a checksum for.
pub fn release_arch(uname_m: &str) -> Option<&'static str> {
    match uname_m.trim() {
        "x86_64" | "amd64" => Some("amd64"),
        "aarch64" | "arm64" => Some("arm64"),
        _ => None,
    }
}

/// (URL, expected SHA-512) of the pinned release's archive, for `linux` or `mac`.
fn release(system: &str, arch: &str) -> Option<(String, &'static str)> {
    let name = format!("{system}_{arch}");
    let (_, sha512) = CADDY_SHA512.iter().find(|(n, _)| *n == name)?;
    Some((format!("https://github.com/caddyserver/caddy/releases/download/v{CADDY_VERSION}/caddy_{CADDY_VERSION}_{name}.tar.gz"), sha512))
}

pub fn sha512_hex(bytes: &[u8]) -> String {
    Sha512::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `v2.10.0 h1:abc...` -> `(2, 10, 0)`.
pub fn parse_caddy_version(out: &str) -> Option<(u32, u32, u32)> {
    let v = out.split_whitespace().next()?.trim_start_matches('v');
    let mut parts = v.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).map(|p| p.parse::<u32>().ok());
    Some((parts.next()??, parts.next()??, parts.next().flatten().unwrap_or(0)))
}

const SYSTEMD_BIN_DIR: &str = "/opt/rhinoserve";
const SYSTEMD_BIN: &str = "/opt/rhinoserve/caddy";
const SYSTEMD_ETC: &str = "/etc/rhinoserve";
const SYSTEMD_CONFIG_DIR: &str = "/etc/rhinoserve/caddy";
const SYSTEMD_CONFIG: &str = "/etc/rhinoserve/caddy/Caddyfile";
const SYSTEMD_UNIT: &str = "/etc/systemd/system/rhinoserve-caddy.service";
const SYSTEMD_NAME: &str = "rhinoserve-caddy";
/// In the unit's `RuntimeDirectory`, which only Caddy's own user (and root) can enter.
const SYSTEMD_SOCKET: &str = "/run/rhinoserve-caddy/admin.sock";

/// The service that runs Caddy. A throw-away user, no privileges but binding low ports, its own
/// state directory for certificates and runtime directory for the control socket, and a read-only
/// view of the rest of the system. No start limit: `RestartSec` already spaces out automatic
/// restarts, so the limit would only refuse the start someone asks for after fixing a problem.
/// Unlike apps, Caddy may talk to 169.254.169.254: on Google and Oracle Cloud that is also the DNS
/// server, and without DNS there are no certificates.
pub fn unit_file(bin: &str, caddyfile: &str) -> String {
    format!(
        "[Unit]\n\
         Description=Caddy, HTTPS in front of Rhino Serve (managed by Rhino Serve; do not edit)\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart={bin} run --config {caddyfile} --adapter caddyfile\n\
         ExecReload={bin} reload --config {caddyfile} --adapter caddyfile --force\n\
         DynamicUser=yes\n\
         StateDirectory=rhinoserve-caddy\n\
         StateDirectoryMode=0700\n\
         RuntimeDirectory=rhinoserve-caddy\n\
         RuntimeDirectoryMode=0700\n\
         Environment=HOME=/var/lib/rhinoserve-caddy XDG_DATA_HOME=/var/lib/rhinoserve-caddy XDG_CONFIG_HOME=/var/lib/rhinoserve-caddy/config\n\
         AmbientCapabilities=CAP_NET_BIND_SERVICE\n\
         CapabilityBoundingSet=CAP_NET_BIND_SERVICE\n\
         NoNewPrivileges=yes\n\
         ProtectSystem=strict\n\
         ProtectHome=yes\n\
         PrivateTmp=yes\n\
         PrivateDevices=yes\n\
         ProtectProc=invisible\n\
         ProtectKernelModules=yes\n\
         ProtectKernelTunables=yes\n\
         ProtectKernelLogs=yes\n\
         ProtectControlGroups=yes\n\
         ProtectClock=yes\n\
         ProtectHostname=yes\n\
         RestrictSUIDSGID=yes\n\
         RestrictRealtime=yes\n\
         RestrictNamespaces=yes\n\
         LockPersonality=yes\n\
         MemoryDenyWriteExecute=yes\n\
         RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK\n\
         SystemCallArchitectures=native\n\
         SystemCallFilter=@system-service\n\
         SystemCallErrorNumber=EPERM\n\
         UMask=0077\n\
         LimitNOFILE=1048576\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

// ---- files Caddy's own user has to reach ----

pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).with_context(|| format!("setting permissions on {}", path.display()))
}

/// Create `dir` if needed and let other users pass through it, but not list it: rhinoserve runs with
/// umask 077, so a folder it makes is closed to everyone but root, Caddy's own user included.
/// Opening a folder uncovers what is in it. Something readable that was only private because the
/// folder was closed (a database URL someone put in `/etc/rhinoserve`) is made private first.
pub(crate) fn let_through(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mode = std::fs::metadata(dir)?.permissions().mode() & 0o777;
    if mode & 0o001 == 0 {
        let could_enter = if mode & 0o010 == 0 { 0o700 } else { 0o770 };
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if !meta.is_symlink() {
                set_mode(&entry.path(), meta.permissions().mode() & could_enter)?;
            }
        }
    }
    set_mode(dir, (mode | 0o011) & !0o022)
}

/// Write a file every user may read (so: nothing secret), whatever the umask or its old permissions.
fn write_public(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    set_mode(path, 0o644)
}

/// An empty folder only root can enter, at a fixed place inside a folder only root can write to (so
/// nobody else can have put it there first, unlike in `/tmp`). Anything left from before goes.
fn fresh_private_dir(dir: &Path) -> Result<()> {
    if dir.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(dir).with_context(|| format!("clearing {}", dir.display()))?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(dir).with_context(|| format!("creating {}", dir.display()))
}

// ---- where Caddy runs ----

#[derive(Clone, Debug, Default)]
pub struct HostStatus {
    /// rhinoserve can install and run Caddy here.
    pub can_manage: bool,
    /// Why not, in a sentence.
    pub blocker: Option<String>,
    /// The version of the Caddy rhinoserve would run, if there is one.
    pub installed: Option<String>,
    /// That Caddy is running now.
    pub running: bool,
}

pub struct ChildCaddy {
    /// What `RHINOSERVE_CADDY_BIN` says. Nothing is downloaded then.
    chosen: Option<PathBuf>,
    dir: PathBuf,
    ports: (u16, u16),
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
}

impl ChildCaddy {
    /// Where a downloaded one goes.
    fn own(&self) -> PathBuf {
        self.dir.join("bin/caddy")
    }

    /// The one to run: the chosen one, the downloaded one, or else whatever `caddy` is on this computer.
    fn bin(&self) -> PathBuf {
        let own = self.own();
        self.chosen.clone().unwrap_or_else(|| if own.exists() { own } else { "caddy".into() })
    }
}

#[cfg(test)]
#[derive(Default)]
pub struct FakeHost {
    pub calls: Mutex<Vec<String>>,
    pub fail_apply: AtomicBool,
    /// No Caddy until `install`.
    pub missing: AtomicBool,
    pub running: AtomicBool,
    pub ports: (u16, u16),
    /// Another program grabs this address the moment Caddy stops.
    pub thief: Mutex<Option<SocketAddr>>,
    pub stolen: Mutex<Option<std::net::TcpListener>>,
    pub no_dns: AtomicBool,
    pub no_certificate: AtomicBool,
    pub fail_stop: AtomicBool,
    /// The public port, held by this Caddy until it is stopped.
    pub holds: Mutex<Option<std::net::TcpListener>>,
}

pub enum Host {
    /// Real servers: a systemd service, files under /opt/rhinoserve and /etc/rhinoserve.
    Systemd,
    /// `--dev`: a child process, high ports, files under the data directory.
    Child(Box<ChildCaddy>),
    #[cfg(test)]
    Fake(FakeHost),
}

async fn run(cmd: &mut Command) -> Result<(bool, String)> {
    let out = cmd.stdin(Stdio::null()).output().await.with_context(|| "starting a command")?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text))
}

/// What `systemctl <question> <unit>` answers: `is-active` or `is-enabled`, for example.
async fn systemctl(question: &str, unit: &str) -> String {
    run(Command::new("systemctl").args([question, unit])).await.map(|(_, out)| out.trim().to_string()).unwrap_or_default()
}

/// Why a Caddy someone set up by hand (`caddy.service`) is in the way, if it is. It is not ours to
/// replace, and only one of the two can have ports 80 and 443, also after the next reboot.
fn other_caddy(active: bool, enabled: bool) -> Option<String> {
    let what = match (active, enabled) {
        (true, _) => "is already running here",
        (false, true) => "is not running now, but starts again when this server does and would take ports 80 and 443",
        (false, false) => return None,
    };
    Some(format!(
        "A Caddy service (caddy.service), set up outside Rhino Serve, {what}. Rhino Serve will not touch it. \
         To use Rhino Serve's HTTPS instead, run `sudo systemctl disable --now caddy` and come back. \
         To keep that Caddy, use `rhinoserve caddy-config` to generate a Caddyfile for it."
    ))
}

async fn caddy_version(bin: &Path) -> Option<String> {
    let (ok, out) = run(Command::new(bin).arg("version")).await.ok()?;
    (ok && parse_caddy_version(&out).is_some()).then(|| out.split_whitespace().next().unwrap_or("").to_string())
}

/// Who is listening on `port`, as far as `ss` can tell (Linux).
async fn port_owner(port: u16) -> Option<String> {
    let (ok, out) = run(Command::new("ss").args(["-ltnpH"])).await.ok()?;
    if !ok {
        return None;
    }
    out.lines().find(|l| l.contains(&format!(":{port} ")) || l.contains(&format!(":{port}\t"))).and_then(|l| {
        let start = l.find("((\"")? + 3;
        Some(l[start..].split('"').next()?.to_string())
    })
}

/// Caddy needs `port` on every address: make sure nothing holds it, or say who does.
async fn must_be_free(port: u16) -> Result<()> {
    let Err(e) = listen(SocketAddr::from(([0, 0, 0, 0], port))).await else { return Ok(()) };
    if e.kind() != std::io::ErrorKind::AddrInUse {
        bail!("port {port} cannot be used: {e}");
    }
    let owner = port_owner(port).await.map_or(String::new(), |o| format!(" by `{o}`"));
    bail!("port {port} is already in use{owner}. Stop that program (or free the port), then try again")
}

impl Host {
    pub fn for_mode(dev: bool, root: &Path) -> Host {
        if dev {
            let ports = std::env::var("RHINOSERVE_DEV_CADDY_PORTS")
                .ok()
                .and_then(|v| {
                    let (h, s) = v.split_once(':')?;
                    Some((h.parse().ok()?, s.parse().ok()?))
                })
                .unwrap_or((8088, 8443));
            let chosen = std::env::var_os("RHINOSERVE_CADDY_BIN").map(PathBuf::from);
            Host::Child(Box::new(ChildCaddy { chosen, dir: root.join("caddy"), ports, child: tokio::sync::Mutex::new(None) }))
        } else {
            Host::Systemd
        }
    }

    /// The ports Caddy listens on for visitors: (HTTP, HTTPS).
    pub fn ports(&self) -> (u16, u16) {
        match self {
            Host::Systemd => (80, 443),
            Host::Child(c) => c.ports,
            #[cfg(test)]
            Host::Fake(f) => f.ports,
        }
    }

    /// Options that depend on where Caddy runs.
    fn tune(&self, o: &mut CaddyOptions) {
        let (http, https) = self.ports();
        if (http, https) != (80, 443) {
            o.http_port = Some(http);
            o.https_port = Some(https);
        }
        // Caddy offers to add its private CA to the system's trusted ones. On a laptop that is not
        // ours to touch, and as a service it has no permission to.
        o.skip_install_trust = true;
        if matches!(self, Host::Systemd) {
            o.admin_socket = Some(SYSTEMD_SOCKET.into());
        }
    }

    pub async fn status(&self) -> HostStatus {
        match self {
            Host::Systemd => {
                let mut s = HostStatus::default();
                if !cfg!(target_os = "linux") {
                    s.blocker = Some("Managed HTTPS needs a Linux server with systemd.".into());
                    return s;
                }
                let root = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0).unwrap_or(false);
                if !root {
                    s.blocker = Some("Rhino Serve must run as root (as it does on a real server) to manage Caddy.".into());
                } else if !Path::new("/run/systemd/system").is_dir() {
                    s.blocker = Some("systemd is not running on this machine.".into());
                }
                s.installed = caddy_version(Path::new(SYSTEMD_BIN)).await;
                s.running = systemctl("is-active", SYSTEMD_NAME).await == "active";
                if s.blocker.is_none() && !s.running {
                    s.blocker = other_caddy(systemctl("is-active", "caddy").await == "active", systemctl("is-enabled", "caddy").await == "enabled");
                }
                s.can_manage = s.blocker.is_none();
                s
            }
            Host::Child(c) => {
                let installed = caddy_version(&c.bin()).await;
                let blocker = c.chosen.as_ref().filter(|_| installed.is_none()).map(|bin| format!("RHINOSERVE_CADDY_BIN is set to {}, which is not a Caddy that runs here. Correct it, or remove it and Rhino Serve downloads one", bin.display()));
                let running = c.child.lock().await.as_mut().is_some_and(|ch| ch.try_wait().ok().flatten().is_none());
                HostStatus {
                    can_manage: blocker.is_none(),
                    blocker,
                    installed,
                    running,
                }
            }
            #[cfg(test)]
            Host::Fake(f) => HostStatus {
                can_manage: true,
                blocker: None,
                installed: (!f.missing.load(Ordering::Relaxed)).then(|| "v2.10.0".into()),
                running: f.running.load(Ordering::Relaxed),
            },
        }
    }

    /// Make sure there is a Caddy binary to run.
    pub async fn install(&self, log: &Log) -> Result<()> {
        match self {
            Host::Systemd => install_release(Path::new(SYSTEMD_BIN), log).await,
            Host::Child(c) => match caddy_version(&c.bin()).await {
                Some(v) => {
                    log.line(&format!("using Caddy {v} at {}", c.bin().display()));
                    Ok(())
                }
                None => install_release(&c.own(), log).await,
            },
            #[cfg(test)]
            Host::Fake(f) => {
                f.calls.lock().unwrap().push("install".into());
                f.missing.store(false, Ordering::Relaxed);
                Ok(())
            }
        }
    }

    /// Check that Caddy accepts this configuration, before anything is changed.
    pub async fn validate(&self, caddyfile: &str, log: &Log) -> Result<()> {
        let (bin, dir) = match self {
            Host::Systemd => (PathBuf::from(SYSTEMD_BIN), Path::new(SYSTEMD_BIN_DIR).join("check")),
            Host::Child(c) => (c.bin(), c.dir.join("check")),
            #[cfg(test)]
            Host::Fake(f) => {
                f.calls.lock().unwrap().push("validate".into());
                return Ok(());
            }
        };
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        fresh_private_dir(&dir)?;
        let result = async {
            let config = dir.join("Caddyfile");
            std::fs::write(&config, caddyfile)?;
            // Checking a configuration makes Caddy create its private CA: here, not in root's home.
            run(Command::new(&bin).args(["validate", "--adapter", "caddyfile", "--config"]).arg(&config).env("HOME", &dir).env("XDG_DATA_HOME", &dir).env("XDG_CONFIG_HOME", &dir)).await
        }
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        let (ok, out) = result?;
        if !ok {
            bail!("Caddy rejected the configuration: {}", out.lines().last().unwrap_or("").trim());
        }
        log.line("Caddy accepts the configuration");
        Ok(())
    }

    /// Write the configuration and (re)start Caddy with it.
    pub async fn apply(&self, caddyfile: &str, log: &Log) -> Result<()> {
        match self {
            Host::Systemd => {
                // Every time, not only the first: this also repairs what an older version left closed.
                for dir in [SYSTEMD_BIN_DIR, SYSTEMD_ETC, SYSTEMD_CONFIG_DIR] {
                    let_through(Path::new(dir))?;
                }
                set_mode(Path::new(SYSTEMD_BIN), 0o755)?;
                write_public(Path::new(SYSTEMD_CONFIG), caddyfile)?;
                let unit = unit_file(SYSTEMD_BIN, SYSTEMD_CONFIG);
                let same_unit = std::fs::read_to_string(SYSTEMD_UNIT).is_ok_and(|old| old == unit);
                write_public(Path::new(SYSTEMD_UNIT), &unit)?;
                for args in [vec!["daemon-reload"], vec!["enable", SYSTEMD_NAME]] {
                    let (ok, out) = run(Command::new("systemctl").args(&args)).await?;
                    if !ok {
                        bail!("systemctl {}: {}", args.join(" "), out.trim());
                    }
                }
                let active = run(Command::new("systemctl").args(["is-active", "--quiet", SYSTEMD_NAME])).await?.0;
                // A reload keeps the process, so a changed service needs a restart. It is also the
                // only way to a Caddy from an older version, which has no control socket yet.
                let verb = match (active, same_unit) {
                    (false, _) => "start",
                    (true, true) => "reload",
                    (true, false) => "restart",
                };
                log.line(&format!("{verb}ing Caddy"));
                let (ok, out) = run(Command::new("systemctl").args([verb, SYSTEMD_NAME])).await?;
                if !ok {
                    bail!("could not {verb} Caddy: {}{}", out.trim(), journal_tail().await);
                }
                Ok(())
            }
            Host::Child(c) => {
                std::fs::create_dir_all(&c.dir)?;
                let cfg = c.dir.join("Caddyfile");
                std::fs::write(&cfg, caddyfile)?;
                let mut slot = c.child.lock().await;
                if let Some(mut old) = slot.take() {
                    let _ = old.kill().await;
                }
                let logfile = std::fs::OpenOptions::new().create(true).append(true).open(c.dir.join("caddy.log"))?;
                let child = Command::new(c.bin())
                    .args(["run", "--adapter", "caddyfile", "--config"])
                    .arg(&cfg)
                    .env("XDG_DATA_HOME", c.dir.join("data"))
                    .env("XDG_CONFIG_HOME", c.dir.join("config"))
                    .stdin(Stdio::null())
                    .stdout(logfile.try_clone()?)
                    .stderr(logfile)
                    .kill_on_drop(true)
                    .spawn()
                    .context("starting Caddy")?;
                *slot = Some(child);
                log.line("started Caddy");
                Ok(())
            }
            #[cfg(test)]
            Host::Fake(f) => {
                f.calls.lock().unwrap().push("apply".into());
                if f.fail_apply.load(Ordering::Relaxed) {
                    bail!("simulated: Caddy could not start (port 443 is in use)");
                }
                f.running.store(true, Ordering::Relaxed);
                Ok(())
            }
        }
    }

    /// Wait until Caddy is accepting connections on both its ports, twice in a row: if another program
    /// has one of them, Caddy still opens the other for an instant before it gives up.
    pub async fn wait_ready(&self, log: &Log) -> Result<()> {
        #[cfg(test)]
        {
            if let Host::Fake(f) = self {
                f.calls.lock().unwrap().push("ready".into());
                return Ok(());
            }
        }
        let (http, tls) = self.ports();
        let open = |port| async move { tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() };
        let mut before = false;
        for _ in 0..40 {
            let now = open(http).await && open(tls).await;
            if now && before {
                log.line(&format!("Caddy is answering on ports {http} and {tls}"));
                return Ok(());
            }
            before = now;
            if let Host::Child(c) = self
                && c.child.lock().await.as_mut().is_some_and(|ch| ch.try_wait().ok().flatten().is_some()) {
                    let text = std::fs::read_to_string(c.dir.join("caddy.log")).unwrap_or_default();
                    bail!("Caddy exited right after starting: {}", text.lines().last().unwrap_or("").trim());
                }
            tokio::time::sleep(Duration::from_millis(if cfg!(test) { 50 } else { 500 })).await;
        }
        let extra = if matches!(self, Host::Systemd) { journal_tail().await } else { String::new() };
        bail!("Caddy did not start answering on ports {http} and {tls} within 20 seconds.{extra}")
    }

    pub async fn stop(&self, log: &Log) -> Result<()> {
        match self {
            Host::Systemd => {
                let (ok, out) = run(Command::new("systemctl").args(["disable", "--now", SYSTEMD_NAME])).await?;
                if !ok && !out.contains("not loaded") && !out.contains("does not exist") {
                    bail!("could not stop Caddy: {}", out.trim());
                }
            }
            Host::Child(c) => {
                if let Some(mut child) = c.child.lock().await.take() {
                    let _ = child.kill().await;
                }
            }
            #[cfg(test)]
            Host::Fake(f) => {
                f.calls.lock().unwrap().push("stop".into());
                if f.fail_stop.load(Ordering::Relaxed) {
                    bail!("could not stop Caddy: simulated");
                }
                f.running.store(false, Ordering::Relaxed);
                *f.holds.lock().unwrap() = None;
                let thief = f.thief.lock().unwrap().take();
                if let Some(addr) = thief {
                    let taken = listen(addr).await?.into_std()?;
                    *f.stolen.lock().unwrap() = Some(taken);
                }
            }
        }
        log.line("stopped Caddy");
        Ok(())
    }

    /// Whether the Caddy service runs, or will at the next boot. In `--dev` it is our own child process,
    /// which is never there at startup.
    async fn is_set_to_run(&self) -> bool {
        match self {
            Host::Systemd => systemctl("is-enabled", SYSTEMD_NAME).await == "enabled" || systemctl("is-active", SYSTEMD_NAME).await == "active",
            Host::Child(_) => false,
            #[cfg(test)]
            Host::Fake(f) => f.running.load(Ordering::Relaxed),
        }
    }

    /// Why no certificate can be had for `domain` yet, if that is already clear from its DNS.
    /// (Pointing elsewhere is not a reason here: behind NAT or with IPv6 that is hard to be sure of.)
    async fn dns_problem(&self, domain: &str) -> Option<String> {
        #[cfg(test)]
        if let Host::Fake(f) = self {
            return f.no_dns.load(Ordering::Relaxed).then(|| format!("{domain} does not resolve"));
        }
        if !domaincheck::resolve(domain).await.is_empty() {
            return None;
        }
        let here = domaincheck::public_ip().await.map_or("this server's public address".into(), |ip| ip.to_string());
        Some(format!("{domain} does not resolve yet. Add a DNS record (type A) for it pointing at {here}, wait a few minutes, then try again"))
    }

    /// The first request for `domain`, which makes Caddy get its certificate.
    async fn first_visit(&self, domain: &str, token: &str, verify: bool) -> Outcome {
        #[cfg(test)]
        if let Host::Fake(f) = self {
            f.calls.lock().unwrap().push("visit".into());
            return if f.no_certificate.load(Ordering::Relaxed) { Outcome::Tls } else { Outcome::Reached };
        }
        domaincheck::probe_here(domain, self.ports().1, token, verify).await.outcome
    }
}

async fn journal_tail() -> String {
    let journal = run(Command::new("journalctl").args(["-u", SYSTEMD_NAME, "-n", "20", "--no-pager", "-o", "cat"])).await;
    journal.ok().and_then(|(_, out)| last_error(&out).map(|e| format!(" Caddy said: {e}"))).unwrap_or_default()
}

/// The last thing that reads like a reason in Caddy's log, where most lines are notes in JSON.
fn last_error(journal: &str) -> Option<&str> {
    journal.lines().rev().map(str::trim).find(|l| l.starts_with("Error") || l.contains("\"level\":\"error\""))
}

/// Download, verify and install Caddy at `dest`, in a folder of its own or of Rhino Serve's programs.
async fn install_release(dest: &Path, log: &Log) -> Result<()> {
    let dir = dest.parent().context("Caddy needs a folder")?;
    // Also takes away anyone else's permission to write there, before anything is put in it.
    let_through(dir)?;
    if let Some(v) = caddy_version(dest).await
        && parse_caddy_version(&v).is_some_and(|(maj, min, _)| (maj, min) >= (2, 7)) {
            log.line(&format!("Caddy {v} is already installed"));
            return Ok(());
        }
    let (_, uname) = run(Command::new("uname").arg("-m")).await?;
    let (url, sha512) = release_arch(&uname).and_then(|arch| release(if cfg!(target_os = "macos") { "mac" } else { "linux" }, arch)).ok_or_else(|| anyhow!("there is no Caddy download for this CPU ({})", uname.trim()))?;
    let work = dir.join("download");
    fresh_private_dir(&work)?;
    let result = async {
        log.line(&format!("downloading {url}"));
        let archive = work.join("caddy.tar.gz");
        let (ok, out) = run(Command::new("curl").args(["--silent", "--show-error", "--fail", "--location", "--proto", "=https", "--max-time", "300", "-o"]).arg(&archive).arg(&url)).await?;
        if !ok {
            bail!("could not download {url}: {}", out.trim());
        }
        let v = install_archive(&archive, sha512, &work, dest).await?;
        log.line(&format!("the download is genuine; installed Caddy {v}"));
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Check a downloaded archive, unpack it in `work` and put its `caddy` at `dest`, in one step at the
/// very end: whatever goes wrong before that, the Caddy already at `dest` is untouched. Returns the
/// new version. `work` and `dest` must be on one file system.
async fn install_archive(archive: &Path, sha512: &str, work: &Path, dest: &Path) -> Result<String> {
    if sha512_hex(&std::fs::read(archive)?) != sha512 {
        bail!("the downloaded Caddy is not the file Rhino Serve expects (its checksum differs), so it was not installed. Try again; if it happens again, something between this server and github.com is changing downloads");
    }
    // Root's tar would keep the owner named in the archive (uid 1001), who may be a real user here
    // and could then rewrite a program root runs.
    let (ok, out) = run(Command::new("tar").args(["--no-same-owner", "-xzf"]).arg(archive).arg("-C").arg(work).arg("caddy")).await?;
    if !ok {
        bail!("could not unpack the download: {}", out.trim());
    }
    let unpacked = work.join("caddy");
    set_mode(&unpacked, 0o755)?;
    let v = caddy_version(&unpacked).await.ok_or_else(|| anyhow!("the downloaded Caddy does not run on this machine"))?;
    std::fs::rename(&unpacked, dest)?;
    Ok(v)
}

// ---- rhinoserve's own proxy, which can be moved while running ----

/// Whether two listeners on these addresses cannot both be open: the same port, and one address
/// includes the other (`[::]` takes IPv4 connections too).
fn overlap(a: SocketAddr, b: SocketAddr) -> bool {
    let covers = |x: IpAddr, y: IpAddr| x == y || (x.is_unspecified() && (x.is_ipv6() || y.is_ipv4()));
    let (x, y) = (a.ip().to_canonical(), b.ip().to_canonical());
    a.port() == b.port() && a.port() != 0 && (covers(x, y) || covers(y, x))
}

/// How long to wait for a port that was only just released (by us, or by Caddy). A program being
/// started at that moment briefly holds a copy of every open socket, so the port can look taken
/// for an instant after it was closed.
const RELEASE_WAIT: Duration = Duration::from_secs(2);

pub(crate) async fn listen(addr: SocketAddr) -> std::io::Result<TcpListener> {
    listen_within(addr, RELEASE_WAIT).await
}

/// [`listen`], for a caller that cannot wait that long.
pub(crate) async fn listen_within(addr: SocketAddr, wait: Duration) -> std::io::Result<TcpListener> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match TcpListener::bind(addr).await {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}

/// Owns the listener of rhinoserve's host-routing proxy and can move it to another address without
/// restarting rhinoserve (or take it away entirely). This is what frees ports 80 and 443 for Caddy.
pub struct ProxyControl {
    current: tokio::sync::Mutex<Option<(SocketAddr, JoinHandle<()>)>>,
    addr: Mutex<Option<SocketAddr>>,
    stop: watch::Sender<bool>,
}

impl Default for ProxyControl {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyControl {
    pub fn new() -> Self {
        Self { current: tokio::sync::Mutex::new(None), addr: Mutex::new(None), stop: watch::channel(false).0 }
    }

    /// Where the proxy listens now.
    pub fn addr(&self) -> Option<SocketAddr> {
        *self.addr.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Listen on `addr` (or nowhere, for `None`) instead of where the proxy listens now. The new
    /// address is opened before the old one is closed, so a failure changes nothing and visitors
    /// notice nothing. Only when both cannot be open at once (same port, overlapping address) does
    /// the old one close first; it is then reopened if the new one fails, and the error says so if
    /// that fails too. Returns the address actually bound (it differs from `addr` for port 0).
    pub async fn bind(&self, proxy: Arc<Proxy>, addr: Option<SocketAddr>) -> Result<Option<SocketAddr>> {
        let mut current = self.current.lock().await;
        let Some(want) = addr else {
            self.close(&mut current).await;
            return Ok(None);
        };
        if current.as_ref().is_some_and(|(a, task)| *a == want && !task.is_finished()) {
            return Ok(addr);
        }
        let in_the_way = current.as_ref().map(|(a, _)| *a).filter(|a| overlap(*a, want));
        if in_the_way.is_some() {
            self.close(&mut current).await;
        }
        let listener = match listen(want).await {
            Ok(l) => l,
            Err(e) => {
                let Some(old) = in_the_way else { bail!("cannot listen on {want}: {e}") };
                match listen(old).await {
                    Ok(l) => self.spawn(&mut current, proxy, l, old),
                    Err(back) => {
                        tracing::error!("the proxy is down: cannot listen on {want} ({e}) or go back to {old} ({back})");
                        bail!("cannot listen on {want} ({e}), and going back to {old} failed too ({back}), so visitors cannot reach your sites right now");
                    }
                }
                bail!("cannot listen on {want}: {e}");
            }
        };
        let bound = listener.local_addr()?;
        self.close(&mut current).await;
        self.spawn(&mut current, proxy, listener, bound);
        tracing::info!("proxy listening on http://{bound}");
        Ok(Some(bound))
    }

    async fn close(&self, current: &mut Option<(SocketAddr, JoinHandle<()>)>) {
        if let Some((_, handle)) = current.take() {
            // Wait for the task to be really gone: that is what releases the socket.
            handle.abort();
            let _ = handle.await;
        }
        *self.addr.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn spawn(&self, current: &mut Option<(SocketAddr, JoinHandle<()>)>, proxy: Arc<Proxy>, listener: TcpListener, addr: SocketAddr) {
        let mut rx = self.stop.subscribe();
        let handle = tokio::spawn(async move {
            let shutdown = async move {
                let _ = rx.wait_for(|s| *s).await;
            };
            if let Err(e) = proxy.serve(listener, shutdown).await {
                tracing::error!("proxy stopped: {e}");
            }
        });
        *current = Some((addr, handle));
        *self.addr.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr);
    }

    /// Ask the proxy to finish its requests and stop.
    pub fn shutdown(&self) {
        let _ = self.stop.send(true);
    }

    /// Wait until shutdown is requested, then for whichever listener is current to finish. (It must
    /// not take the listener's handle earlier: that is what [`bind`](Self::bind) uses to close it.)
    pub async fn wait(&self) {
        let mut rx = self.stop.subscribe();
        let _ = rx.wait_for(|stopped| *stopped).await;
        let handle = self.current.lock().await.take();
        if let Some((_, h)) = handle {
            let _ = h.await;
        }
    }
}

// ---- the manager ----

#[derive(Default)]
struct Job {
    running: bool,
    /// How the last job ended: a summary, or the error.
    last: Option<Result<String, String>>,
}

pub struct Https {
    pub host: Host,
    log: Log,
    /// See [`active`](Self::active).
    active: AtomicBool,
    job: Mutex<Job>,
    internal_port: u16,
}

/// How the HTTPS job that is running, or the last one that ran, is doing.
pub struct Progress {
    pub running: bool,
    /// How it ended: a summary, or what went wrong and what to do about it.
    pub last: Option<Result<String, String>>,
    /// What it has done so far, oldest first.
    pub log: Vec<String>,
}

/// What the HTTPS page shows.
pub struct View {
    pub settings: Settings,
    pub active: bool,
    pub host: HostStatus,
    pub ports: (u16, u16),
    pub running_job: bool,
    pub last: Option<Result<String, String>>,
    pub log: Vec<String>,
    /// The dashboard's own name, if it was given one here.
    pub dashboard: Option<String>,
}

impl Https {
    pub fn new(host: Host, root: &Path, internal_port: u16) -> Self {
        let dir = root.join("https");
        let _ = std::fs::create_dir_all(&dir);
        Self { host, log: Log::new(dir.join("setup.log")), active: AtomicBool::new(false), job: Mutex::new(Job::default()), internal_port }
    }

    /// HTTPS is turned on and Rhino Serve's proxy is on loopback, behind Caddy. That does not mean
    /// Caddy answers: it may have failed to start. So do not decide from this whether a cookie can be
    /// `Secure`; go by the scheme of the request.
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn internal_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.internal_port))
    }

    /// For a page to poll while a job started with one of the `start_` functions runs.
    pub fn progress(&self) -> Progress {
        let j = self.job.lock().unwrap_or_else(|e| e.into_inner());
        Progress { running: j.running, last: j.last.clone(), log: self.log.tail(40) }
    }

    pub async fn view(&self, state: &AppState) -> View {
        let Progress { running, last, log } = self.progress();
        View {
            settings: Settings::load(&state.db),
            active: self.active(),
            host: self.host.status().await,
            ports: self.host.ports(),
            running_job: running,
            last,
            log,
            dashboard: chosen_dashboard(state),
        }
    }

    pub(crate) fn begin(&self) -> Result<(), String> {
        let mut j = self.job.lock().unwrap_or_else(|e| e.into_inner());
        if j.running {
            return Err("another HTTPS change is still running; wait for it to finish".into());
        }
        j.running = true;
        j.last = None;
        self.log.clear();
        Ok(())
    }

    fn finish(&self, result: Result<String, String>) {
        let mut j = self.job.lock().unwrap_or_else(|e| e.into_inner());
        j.running = false;
        j.last = Some(result);
    }

    pub fn log(&self) -> &Log {
        &self.log
    }
}

fn caddy_options(state: &AppState, settings: &Settings, upstream: SocketAddr, cloudflare: Option<Vec<String>>) -> CaddyOptions {
    let mut o = CaddyOptions {
        // Caddy asks the dashboard for permission before getting a certificate; it is on this machine.
        dashboard: format!("127.0.0.1:{}", state.opts.dashboard_bind.port()),
        upstream: upstream.to_string(),
        email: settings.email.clone(),
        internal: settings.mode == Mode::Internal,
        cloudflare,
        ..Default::default()
    };
    state.https.host.tune(&mut o);
    o
}

/// The Cloudflare ranges to use now: freshly downloaded when possible, otherwise the last good copy.
async fn cloudflare_ranges(state: &AppState, log: &Log) -> Result<Vec<String>> {
    match domaincheck::fetch_cloudflare_ranges().await {
        Ok(ranges) => {
            let _ = state.db.set_setting(K_CF_RANGES, &ranges.join(" "));
            log.line(&format!("downloaded Cloudflare's {} address ranges", ranges.len()));
            Ok(ranges)
        }
        Err(e) => {
            let saved = state.db.get_setting(K_CF_RANGES).ok().flatten().unwrap_or_default();
            let ranges = domaincheck::parse_ranges(&saved.split_whitespace().collect::<Vec<_>>().join("\n")).unwrap_or_default();
            if ranges.is_empty() {
                return Err(e.context("Cloudflare mode needs Cloudflare's address list and it could not be downloaded"));
            }
            log.line(&format!("could not refresh Cloudflare's address list ({e}); using the last saved copy"));
            Ok(ranges)
        }
    }
}

/// Cloudflare's address ranges for classifying a domain's DNS: the saved copy, or a fresh download
/// if there is none (empty if neither works).
pub async fn known_cloudflare_ranges(state: &AppState) -> Vec<String> {
    let saved = state.db.get_setting(K_CF_RANGES).ok().flatten().unwrap_or_default();
    if let Ok(ranges) = domaincheck::parse_ranges(&saved.split_whitespace().collect::<Vec<_>>().join("\n"))
        && !ranges.is_empty() {
            return ranges;
        }
    match domaincheck::fetch_cloudflare_ranges().await {
        Ok(ranges) => {
            let _ = state.db.set_setting(K_CF_RANGES, &ranges.join(" "));
            ranges
        }
        Err(_) => Vec::new(),
    }
}

/// Caddy's configuration for these settings, forwarding to `upstream`.
async fn configuration(state: &AppState, settings: &Settings, upstream: SocketAddr, log: &Log) -> Result<String> {
    let ranges = if settings.mode == Mode::Cloudflare { Some(cloudflare_ranges(state, log).await?) } else { None };
    caddy::caddyfile(&caddy_options(state, settings, upstream, ranges)).map_err(|e| anyhow!(e))
}

/// Start Caddy with these settings (or hand them to the one that is running) and wait until it
/// answers. Rhino Serve's proxy must already be out of its way.
async fn run_caddy(state: &AppState, settings: &Settings, log: &Log) -> Result<()> {
    let host = &state.https.host;
    let upstream = state.proxy_ctl.addr().unwrap_or_else(|| state.https.internal_addr());
    let caddyfile = configuration(state, settings, upstream, log).await?;
    host.install(log).await?;
    host.apply(&caddyfile, log).await?;
    host.wait_ready(log).await
}

/// The error to report for `e`, after trying to put everything back.
fn undone(e: anyhow::Error, back: Result<()>) -> anyhow::Error {
    match back {
        Ok(()) => e,
        Err(worse) => anyhow!("{e:#}. Putting things back failed too: {worse:#}"),
    }
}

/// Put Rhino Serve's proxy on its loopback address, for Caddy to forward to. The headers Caddy sends
/// are believed from before the first connection: without that every visitor would be 127.0.0.1 over
/// plain HTTP, and the proxy picks a connection's time limits once, when it accepts it.
async fn bind_behind_caddy(state: &AppState) -> Result<()> {
    state.proxy.trust_local_forwarding(true);
    let bound = state.proxy_ctl.bind(state.proxy.clone(), Some(state.https.internal_addr())).await;
    if bound.is_err() {
        state.proxy.trust_local_forwarding(state.opts.trust_local_proxy);
    }
    bound.map(|_| ())
}

async fn enable_steps(state: &AppState, settings: &Settings, log: &Log) -> Result<String> {
    let https = &state.https;
    let host = &https.host;
    let status = host.status().await;
    if !status.can_manage {
        bail!("{}", status.blocker.unwrap_or_else(|| "Rhino Serve cannot manage Caddy here".into()));
    }

    // Everything that can be checked is checked before anything visitors depend on is touched.
    log.line("getting Caddy ready");
    host.install(log).await?;
    let internal = https.internal_addr();
    let caddyfile = configuration(state, settings, internal, log).await?;
    host.validate(&caddyfile, log).await?;
    let (http, tls) = host.ports();
    let ours = state.proxy_ctl.addr().map(|a| a.port());
    if !status.running {
        for port in [http, tls].into_iter().filter(|p| Some(*p) != ours) {
            must_be_free(port).await?;
        }
    }

    let was_on = https.active();
    if !was_on {
        log.line(&format!("moving Rhino Serve's proxy to {internal} so Caddy can have ports {http} and {tls}"));
        bind_behind_caddy(state).await.context("Rhino Serve's own proxy could not move")?;
    }
    let started = async {
        if !status.running {
            must_be_free(http).await?;
            must_be_free(tls).await?;
        }
        host.apply(&caddyfile, log).await?;
        host.wait_ready(log).await?;
        // Whether the dashboard's name worked with other settings says nothing about these.
        state.db.delete_setting(K_DASHBOARD_WORKS)?;
        Settings { enabled: true, ..settings.clone() }.save(&state.db)
    }
    .await;
    if let Err(e) = started {
        log.line("that failed; putting everything back");
        let back = if was_on {
            run_caddy(state, &Settings::load(&state.db), log).await.context("Caddy could not be started again with the previous settings")
        } else {
            let stopped = host.stop(log).await;
            state.proxy.trust_local_forwarding(state.opts.trust_local_proxy);
            match (stopped, give_back_ports(state, log).await) {
                (Err(a), Err(b)) => Err(anyhow!("{a:#}. {b:#}")),
                (stopped, back) => stopped.and(back),
            }
        };
        return Err(undone(e, back));
    }

    https.active.store(true, Ordering::Relaxed);
    log.line("HTTPS is on");
    Ok(format!("HTTPS is on ({}). Certificates are requested the first time each domain is visited.", settings.mode.label()))
}

/// Put Rhino Serve's proxy back where `--proxy-bind` says, now that Caddy is gone.
async fn give_back_ports(state: &AppState, log: &Log) -> Result<()> {
    let home = state.opts.proxy_bind;
    state.proxy_ctl.bind(state.proxy.clone(), home).await.context("Rhino Serve's proxy could not go back to its public address")?;
    log.line(&home.map_or("Rhino Serve's proxy is off again (no --proxy-bind)".into(), |a| format!("Rhino Serve's proxy is back on {a}")));
    Ok(())
}

async fn disable_steps(state: &AppState, log: &Log) -> Result<String> {
    let https = &state.https;
    let settings = Settings::load(&state.db);
    https.host.stop(log).await?;
    if let Err(e) = give_back_ports(state, log).await {
        // HTTPS stays on, as far as anyone can tell: the sites keep working if Caddy can start
        // again, and "Turn off" is still there to try again.
        log.line(&format!("{e:#}; starting Caddy again"));
        return Err(match run_caddy(state, &settings, log).await {
            Ok(()) => anyhow!("{e:#}. HTTPS is still on. Free that address, then turn HTTPS off again"),
            Err(worse) => anyhow!("{e:#}. Caddy could not be started again either ({worse:#}), so visitors cannot reach your sites right now. Free that address, then turn HTTPS off again"),
        });
    }
    Settings { enabled: false, ..settings }.save(&state.db)?;
    state.proxy.trust_local_forwarding(state.opts.trust_local_proxy);
    https.active.store(false, Ordering::Relaxed);
    Ok("HTTPS is off. Visitors reach Rhino Serve's proxy directly again.".into())
}

/// The name the dashboard was given with [`start_dashboard`].
pub fn chosen_dashboard(state: &AppState) -> Option<String> {
    state.db.get_setting(K_DASHBOARD).ok().flatten().filter(|h| !h.is_empty())
}

/// The host names the dashboard answers on through the proxy: `--dashboard-host`, and the one chosen
/// with [`start_dashboard`].
pub fn dashboard_hosts(state: &AppState) -> Vec<String> {
    let mut hosts: Vec<String> = state.opts.dashboard_host.clone().into_iter().chain(chosen_dashboard(state)).collect();
    hosts.dedup();
    hosts
}

/// The name the dashboard has over HTTPS. One chosen with [`start_dashboard`] counts only if that went
/// all the way and made sure of it: a restart can come in between, and then the name is set but nobody
/// knows whether it works. `--dashboard-host` is the owner's word.
pub fn working_dashboard(state: &AppState) -> Option<String> {
    let name = match chosen_dashboard(state) {
        None => state.opts.dashboard_host.clone(),
        Some(chosen) => state.db.get_setting(K_DASHBOARD_WORKS).ok().flatten().filter(|works| *works == chosen),
    };
    name.filter(|_| state.https.active())
}

/// Make the dashboard answer on `domain` through the proxy, now and after a restart. Empty: on none.
fn serve_dashboard_on(state: &AppState, domain: &str) -> Result<()> {
    state.db.set_setting(K_DASHBOARD, domain)?;
    state.proxy.set_upstream(DASHBOARD, Some(Upstream::new(0, state.opts.dashboard_bind.port())), None);
    crate::deploy::sync_hosts(state)
}

/// Get the certificate for the dashboard's name by asking for it, and make sure it works.
async fn first_certificate(state: &AppState, domain: &str, mode: Mode, log: &Log) -> Result<()> {
    log.line(&format!("getting a certificate for {domain} (this can take a minute)"));
    let token = rhinoserve_core::auth::new_token();
    state.proxy.register_check(&token);
    let mut outcome = Outcome::Timeout;
    // Few tries: each can cost one of the five failures an hour Let's Encrypt allows per name.
    for wait in [0, 3, 10] {
        tokio::time::sleep(Duration::from_secs(if cfg!(test) { 0 } else { wait })).await;
        outcome = state.https.host.first_visit(domain, &token, mode != Mode::Internal).await;
        if outcome == Outcome::Reached {
            break;
        }
    }
    state.proxy.unregister_check(&token);
    if outcome != Outcome::Reached {
        if mode == Mode::Internal {
            bail!("https://{domain} does not answer ({outcome:?})");
        }
        if let Some(why) = why_no_certificate(&crate::https_ui::run_check(state, domain).await) {
            bail!("no certificate could be had for {domain}. {why}");
        }
    }
    log.line(&format!("https://{domain} works"));
    Ok(())
}

/// What the check of a domain says about a missing certificate. `None`: there is one after all, it
/// only came later than we waited.
fn why_no_certificate(check: &crate::https_ui::CheckResult) -> Option<String> {
    if check.https.outcome == Outcome::Reached {
        return None;
    }
    let why: Vec<&str> = check.findings.iter().filter(|f| matches!(f.level, Level::Warn | Level::Error)).map(|f| f.text.as_str()).collect();
    if why.is_empty() {
        return Some("The domain itself looks right, so wait a few minutes and try again. If it fails again, `journalctl -u rhinoserve-caddy` on the server shows what Caddy ran into.".into());
    }
    Some(why.join(" "))
}

async fn dashboard_steps(state: &AppState, domain: &str, settings: &Settings, log: &Log) -> Result<String> {
    let https = &state.https;
    if settings.mode != Mode::Internal
        && let Some(problem) = https.host.dns_problem(domain).await {
            bail!("{problem}");
        }
    let (was_on, old) = (https.active(), Settings::load(&state.db));
    let old_name = state.db.get_setting(K_DASHBOARD)?.unwrap_or_default();
    let worked = state.db.get_setting(K_DASHBOARD_WORKS)?;
    let done = async {
        // Not before HTTPS is on: until then the name would show the sign-in page over plain HTTP.
        enable_steps(state, settings, log).await?;
        serve_dashboard_on(state, domain)?;
        first_certificate(state, domain, settings.mode, log).await?;
        state.db.set_setting(K_DASHBOARD_WORKS, domain)
    }
    .await;
    if let Err(e) = done {
        log.line(&format!("{e:#}; putting everything back"));
        let back = async {
            serve_dashboard_on(state, &old_name)?;
            if !was_on && https.active() {
                disable_steps(state, log).await?;
            } else if was_on && old != *settings {
                run_caddy(state, &old, log).await?;
                old.save(&state.db)?;
            }
            worked.map_or(Ok(()), |name| state.db.set_setting(K_DASHBOARD_WORKS, &name))
        }
        .await;
        return Err(undone(e, back));
    }
    let port = https.host.ports().1;
    Ok(format!("The dashboard is at https://{domain}{}", if port == 443 { String::new() } else { format!(":{port}") }))
}

/// Run `steps` in the background as the one HTTPS job (after [`Https::begin`]), and keep how it
/// ended for whoever asks.
fn spawn_job(state: &AppState, steps: impl Future<Output = Result<String>> + Send + 'static) {
    let state = state.clone();
    tokio::spawn(async move {
        let result = steps.await.map_err(|e| {
            let msg = format!("{e:#}");
            tracing::error!("https: {msg}");
            state.https.log.line(&format!("FAILED: {msg}"));
            msg
        });
        state.https.finish(result);
    });
}

/// Only get Caddy, in the background: nothing that visitors use changes. Turning HTTPS on does this too.
pub fn start_install(state: &AppState) -> Result<(), String> {
    state.https.begin()?;
    let s = state.clone();
    spawn_job(state, async move {
        let (host, log) = (&s.https.host, &s.https.log);
        if let Some(why) = host.status().await.blocker {
            bail!(why);
        }
        host.install(log).await?;
        let version = host.status().await.installed.context("Caddy was downloaded but does not run")?;
        Ok(format!("Caddy {version} is ready. HTTPS is still off: turn it on below."))
    });
    Ok(())
}

/// Start turning HTTPS on in the background. The page polls the log.
pub fn start_enable(state: &AppState, mode: Mode, email: Option<String>) -> Result<(), String> {
    if let Some(e) = &email {
        check_email(e)?;
    }
    state.https.begin()?;
    let s = state.clone();
    spawn_job(state, async move { enable_steps(&s, &Settings { enabled: true, mode, email }, &s.https.log).await });
    Ok(())
}

/// Put the dashboard on `https://<domain>`, in the background: turns HTTPS on (or gives a running one
/// these settings), serves it on that name, and waits for a working certificate. `Err` is a refusal
/// to show next to the form; after `Ok`, poll [`Https::progress`]. If anything fails, everything is
/// put back as it was, so the dashboard stays where the caller's visitor is looking at it now.
pub fn start_dashboard(state: &AppState, domain: &str, mode: Mode, email: Option<String>) -> Result<(), String> {
    let domain = rhinoserve_core::util::normalize_domain(domain)?;
    if !domain.contains('.') || domain.parse::<IpAddr>().is_ok() {
        return Err(format!("`{domain}` is not a full domain name. Use one like dash.example.com"));
    }
    if state.db.all_domains().map_err(|e| format!("{e:#}"))?.iter().any(|(d, _)| *d == domain) {
        return Err(format!("`{domain}` already belongs to a project. Pick another name for the dashboard"));
    }
    if let Some(e) = &email {
        check_email(e)?;
    }
    state.https.begin()?;
    let s = state.clone();
    spawn_job(state, async move { dashboard_steps(&s, &domain, &Settings { enabled: true, mode, email }, &s.https.log).await });
    Ok(())
}

/// Stop serving the dashboard on the name it was given with [`start_dashboard`].
pub fn start_remove_dashboard(state: &AppState) -> Result<(), String> {
    state.https.begin()?;
    let s = state.clone();
    spawn_job(state, async move {
        serve_dashboard_on(&s, "")?;
        s.db.delete_setting(K_DASHBOARD_WORKS)?;
        Ok(format!("The dashboard's address was removed. Rhino Serve still serves the dashboard on {}.", s.opts.dashboard_bind))
    });
    Ok(())
}

pub fn start_disable(state: &AppState) -> Result<(), String> {
    state.https.begin()?;
    let s = state.clone();
    spawn_job(state, async move { disable_steps(&s, &s.https.log).await });
    Ok(())
}

/// Open Rhino Serve's proxy when the server starts: on `--proxy-bind`, or, with HTTPS on, on loopback
/// (never briefly on a public port) with Caddy brought up to date in the background. `Err` means
/// visitors could not be served at all.
pub async fn startup(state: &AppState) -> Result<()> {
    let https = &state.https;
    let public = state.opts.proxy_bind;
    let settings = Settings::try_load(&state.db).context("could not read whether HTTPS is on")?;
    if !settings.enabled {
        // Rhino Serve was killed after starting Caddy and before saving that HTTPS is on. That Caddy
        // holds port 80, also after a reboot, and nobody could get to the dashboard to fix it.
        if https.host.is_set_to_run().await {
            https.log.line("HTTPS is off, but its Caddy was left behind; stopping it");
            if let Err(stuck) = https.host.stop(&https.log).await {
                https.log.line(&format!("{stuck:#}"));
            }
        }
        state.proxy_ctl.bind(state.proxy.clone(), public).await?;
        return Ok(());
    }

    https.begin().map_err(|e| anyhow!(e))?;
    if let Err(e) = bind_behind_caddy(state).await {
        // Serve plain HTTP rather than nothing. Caddy has the public ports, so it must go first.
        // `active` stays off: the sites are not behind Caddy now.
        let Some(addr) = public else { return Err(e) };
        if let Err(stuck) = https.host.stop(&https.log).await {
            https.log.line(&format!("{stuck:#}"));
        }
        if let Err(worse) = state.proxy_ctl.bind(state.proxy.clone(), public).await {
            bail!("{e:#}, so HTTPS cannot run. Plain HTTP does not work either: {worse:#}");
        }
        spawn_job(state, async move {
            bail!("HTTPS is set up but not running: {e:#}, and Rhino Serve needs that address for it. Sites are served over plain HTTP on {addr}. Free that port, then restart Rhino Serve")
        });
        return Ok(());
    }
    https.active.store(true, Ordering::Relaxed);
    let s = state.clone();
    spawn_job(state, async move {
        run_caddy(&s, &settings, &s.https.log).await.context("HTTPS is set up, but Caddy could not be started after a restart")?;
        Ok("HTTPS is on (Caddy is running again after a restart).".into())
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_default_to_off() {
        let db = rhinoserve_core::db::Db::open_test().unwrap();
        assert_eq!(Settings::load(&db), Settings { enabled: false, mode: Mode::LetsEncrypt, email: None });
        let s = Settings { enabled: true, mode: Mode::Cloudflare, email: Some("ops@example.com".into()) };
        s.save(&db).unwrap();
        assert_eq!(Settings::load(&db), s);
        Settings { enabled: false, mode: Mode::Internal, email: None }.save(&db).unwrap();
        assert_eq!(Settings::load(&db), Settings { enabled: false, mode: Mode::Internal, email: None });
        for m in [Mode::LetsEncrypt, Mode::Cloudflare, Mode::Internal] {
            assert_eq!(Mode::parse(m.as_str()), Some(m));
        }
        assert_eq!(Mode::parse("bogus"), None);
    }

    #[test]
    fn emails_are_checked_because_they_end_up_in_a_config_file() {
        for ok in ["ops@example.com", "a.b+c@sub.example.co.uk"] {
            assert!(check_email(ok).is_ok(), "{ok}");
        }
        for bad in ["", "no-at-sign", "@example.com", "a@b", "a b@example.com", "a@example.com\nevil", "a@exa{mple.com", "a@.com", &format!("{}@example.com", "x".repeat(200))] {
            assert!(check_email(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_supported_machine_has_a_pinned_download() {
        for (system, uname, arch) in [("linux", "x86_64\n", "amd64"), ("linux", "aarch64", "arm64"), ("mac", "x86_64", "amd64"), ("mac", "arm64\n", "arm64")] {
            assert_eq!(release_arch(uname), Some(arch));
            let (url, sha512) = release(system, arch).unwrap();
            assert_eq!(url, format!("https://github.com/caddyserver/caddy/releases/download/v{CADDY_VERSION}/caddy_{CADDY_VERSION}_{system}_{arch}.tar.gz"));
            assert!(sha512.len() == 128 && sha512.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        }
        assert_eq!(release_arch("riscv64"), None);
        assert_eq!(CADDY_VERSION, "2.10.0", "a new version needs its own checksums in CADDY_SHA512");
        assert_eq!(&sha512_hex(b"hello")[..16], "9b71d224bd62f378", "SHA-512 of `hello`");
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rhinoserve-https-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn on_a_laptop_a_chosen_caddy_comes_first_and_then_the_downloaded_one() {
        let dir = scratch("laptop");
        let caddy = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "#!/bin/sh\necho v2.10.0 h1:x\n").unwrap();
            set_mode(path, 0o755).unwrap();
        };
        let child = |chosen: Option<PathBuf>| ChildCaddy { chosen, dir: dir.join("caddy"), ports: (1, 2), child: tokio::sync::Mutex::new(None) };
        assert_eq!(child(None).bin(), Path::new("caddy"), "one that is on this computer already is used");
        caddy(&child(None).own());
        assert_eq!(child(None).bin(), dir.join("caddy/bin/caddy"));

        let mine = dir.join("mine");
        let status = Host::Child(Box::new(child(Some(mine.clone())))).status().await;
        assert!(!status.can_manage && status.blocker.unwrap().contains("RHINOSERVE_CADDY_BIN"), "a wrong choice is not replaced in silence");
        caddy(&mine);
        let status = Host::Child(Box::new(child(Some(mine)))).status().await;
        assert_eq!((status.can_manage, status.installed.as_deref()), (true, Some("v2.10.0")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn only_the_expected_archive_replaces_the_caddy_that_is_there() {
        let dir = scratch("archive");
        let (src, work, dest) = (dir.join("src"), dir.join("work"), dir.join("caddy"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(&dest, "the old one").unwrap();
        let archive = dir.join("caddy.tar.gz");
        let pack = |script: &str| {
            std::fs::write(src.join("caddy"), script).unwrap();
            assert!(std::process::Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(&src).arg("caddy").status().unwrap().success());
            sha512_hex(&std::fs::read(&archive).unwrap())
        };

        let good = pack("#!/bin/sh\necho v2.10.0 h1:x\n");
        fresh_private_dir(&work).unwrap();
        let err = install_archive(&archive, &"0".repeat(128), &work, &dest).await.unwrap_err().to_string();
        assert!(err.contains("checksum differs") && err.contains("not installed"), "{err}");
        assert!(!work.join("caddy").exists(), "a file that is not the expected one is not even unpacked");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "the old one");

        // The right file, but it does not run here: the old one stays too.
        let broken = pack("#!/bin/sh\nexit 1\n");
        assert!(install_archive(&archive, &broken, &work, &dest).await.is_err());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "the old one");

        assert_eq!(pack("#!/bin/sh\necho v2.10.0 h1:x\n").len(), good.len());
        let sha = sha512_hex(&std::fs::read(&archive).unwrap());
        fresh_private_dir(&work).unwrap();
        assert_eq!(install_archive(&archive, &sha, &work, &dest).await.unwrap(), "v2.10.0");
        assert!(std::fs::read_to_string(&dest).unwrap().contains("echo v2.10.0"));
        assert_eq!(mode(&dest), 0o755);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_reason_caddy_gives_is_found_among_its_notes() {
        // From the journal of a real server where Caddy could not read its own configuration.
        let journal = "Starting rhinoserve-caddy.service - Caddy...\n\
            {\"level\":\"info\",\"ts\":1798782657.27,\"msg\":\"maxprocs: No GOMAXPROCS change to reset\"}\n\
            Error: reading config from file: open /etc/rhinoserve/caddy/Caddyfile: permission denied\n\
            rhinoserve-caddy.service: Main process exited, code=exited, status=1/FAILURE\n";
        assert_eq!(last_error(journal), Some("Error: reading config from file: open /etc/rhinoserve/caddy/Caddyfile: permission denied"));
        assert_eq!(last_error("{\"level\":\"info\"}\n"), None);
    }

    #[test]
    fn a_private_folder_is_always_new_and_closed() {
        let dir = scratch("private");
        let work = dir.join("download");
        std::fs::create_dir(&work).unwrap();
        set_mode(&work, 0o777).unwrap();
        std::fs::write(work.join("planted"), "x").unwrap();
        fresh_private_dir(&work).unwrap();
        assert_eq!((mode(&work), std::fs::read_dir(&work).unwrap().count()), (0o700, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn caddy_gets_through_to_its_files_and_nothing_else_is_uncovered() {
        let dir = scratch("open");
        let etc = dir.join("etc");
        // As umask 077 leaves it, with a file that was only private because the folder was closed.
        for d in [etc.clone(), etc.join("caddy"), etc.join("other")] {
            std::fs::create_dir(&d).unwrap();
            set_mode(&d, 0o700).unwrap();
        }
        std::fs::write(etc.join("db-url"), "postgresql://user:password@host/db").unwrap();
        set_mode(&etc.join("db-url"), 0o644).unwrap();
        set_mode(&etc.join("other"), 0o755).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", etc.join("link")).unwrap();
        for _ in 0..2 {
            let_through(&etc).unwrap();
            let_through(&etc.join("caddy")).unwrap();
            write_public(&etc.join("caddy/Caddyfile"), "{}").unwrap();
            assert_eq!((mode(&etc), mode(&etc.join("caddy")), mode(&etc.join("caddy/Caddyfile"))), (0o711, 0o711, 0o644));
            assert_eq!((mode(&etc.join("db-url")), mode(&etc.join("other"))), (0o600, 0o700), "still private");
        }
        // A folder that was already open keeps what its owner chose, except that nobody else may write.
        set_mode(&etc, 0o777).unwrap();
        set_mode(&etc.join("other"), 0o755).unwrap();
        let_through(&etc).unwrap();
        assert_eq!((mode(&etc), mode(&etc.join("other"))), (0o755, 0o755));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Prints the unit file for inspection: `cargo test dump_unit -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_unit_file() {
        println!("{}", unit_file(SYSTEMD_BIN, "/etc/rhinoserve/caddy/Caddyfile"));
    }

    #[test]
    fn caddy_versions_are_parsed() {
        assert_eq!(parse_caddy_version("v2.10.0 h1:fonubSaQKF1YANl8TXqGcn4IbIRUDdfAkpcsfI/vX5U="), Some((2, 10, 0)));
        assert_eq!(parse_caddy_version("v2.6.2"), Some((2, 6, 2)));
        assert_eq!(parse_caddy_version("v2.11.0-beta.1 h1:x"), Some((2, 11, 0)));
        assert_eq!(parse_caddy_version("nonsense"), None);
        assert_eq!(parse_caddy_version(""), None);
    }

    #[test]
    fn the_unit_file_runs_caddy_unprivileged_with_only_what_it_needs() {
        let u = unit_file("/opt/rhinoserve/caddy", "/etc/rhinoserve/caddy/Caddyfile");
        for expected in [
            "ExecStart=/opt/rhinoserve/caddy run --config /etc/rhinoserve/caddy/Caddyfile --adapter caddyfile",
            "ExecReload=/opt/rhinoserve/caddy reload --config /etc/rhinoserve/caddy/Caddyfile --adapter caddyfile --force",
            "DynamicUser=yes",
            "StateDirectory=rhinoserve-caddy",
            "RuntimeDirectory=rhinoserve-caddy\nRuntimeDirectoryMode=0700\n",
            "SystemCallErrorNumber=EPERM",
            "AmbientCapabilities=CAP_NET_BIND_SERVICE",
            "CapabilityBoundingSet=CAP_NET_BIND_SERVICE",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "Restart=on-failure",
            "WantedBy=multi-user.target",
            "\nStartLimitIntervalSec=0\n\n[Service]\n",
        ] {
            assert!(u.contains(expected), "missing {expected}:\n{u}");
        }
        assert!(!u.contains("IPAddressDeny"), "169.254.169.254 is the DNS server on Google and Oracle Cloud");
    }

    // ---- the flow, with a fake Caddy and a real proxy listener ----

    use crate::state::{build_test_state, closes, test_port, test_state_with_host};
    use std::sync::atomic::Ordering::Relaxed;

    fn fake_state() -> AppState {
        test_state_with_host(Host::Fake(FakeHost { ports: (0, 0), ..Default::default() }))
    }

    fn free() -> SocketAddr {
        ([127, 0, 0, 1], test_port()).into()
    }

    /// A server whose proxy is listening on its `--proxy-bind` address, as after a normal start.
    async fn serving_state() -> (AppState, SocketAddr) {
        let original = free();
        let state = build_test_state(Some(original), Host::Fake(FakeHost { ports: (0, 0), ..Default::default() }), 0);
        state.proxy_ctl.bind(state.proxy.clone(), Some(original)).await.unwrap();
        (state, original)
    }

    async fn answers(addr: SocketAddr) -> bool {
        tokio::net::TcpStream::connect(addr).await.is_ok()
    }

    fn fake(state: &AppState) -> &FakeHost {
        match &state.https.host {
            Host::Fake(f) => f,
            _ => unreachable!(),
        }
    }

    async fn wait_job(state: &AppState) -> Result<String, String> {
        for _ in 0..200 {
            let (running, last) = {
                let j = state.https.job.lock().unwrap();
                (j.running, j.last.clone())
            };
            if !running {
                return last.expect("a finished job has a result");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the job did not finish");
    }

    #[tokio::test]
    async fn turning_https_on_moves_the_proxy_trusts_the_headers_and_remembers_it() {
        // rhinoserve's proxy starts where --proxy-bind put it.
        let (state, original) = serving_state().await;
        assert_eq!(state.proxy_ctl.addr(), Some(original));
        assert!(answers(original).await);

        start_enable(&state, Mode::Internal, Some("ops@example.com".into())).unwrap();
        let done = wait_job(&state).await.expect("enabling works");
        assert!(done.contains("HTTPS is on"), "{done}");

        // Caddy was prepared in order, and started once.
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["install", "validate", "apply", "ready"]);
        // rhinoserve's proxy left its public address for loopback, and the old port is closed.
        let now = state.proxy_ctl.addr().unwrap();
        assert!(now.ip().is_loopback() && now != original, "{now}");
        assert!(closes(original.port()).await, "the public port was released for Caddy");
        assert!(tokio::net::TcpStream::connect(now).await.is_ok());
        assert!(state.https.active() && state.proxy.is_trusting_local_forwarding(), "visitor headers are believed once Caddy is in front");
        assert_eq!(Settings::load(&state.db), Settings { enabled: true, mode: Mode::Internal, email: Some("ops@example.com".into()) });
        assert!(state.https.log.tail(20).iter().any(|l| l.contains("HTTPS is on")));

        // Turning it off puts everything back.
        start_disable(&state).unwrap();
        assert!(wait_job(&state).await.unwrap().contains("HTTPS is off"));
        assert!(fake(&state).calls.lock().unwrap().contains(&"stop".to_string()));
        assert!(!state.https.active() && !Settings::load(&state.db).enabled);
        assert_eq!(state.proxy_ctl.addr(), Some(original), "the proxy is back on --proxy-bind");
        assert!(answers(original).await && closes(now.port()).await);
        assert!(!state.proxy.is_trusting_local_forwarding());
    }

    #[tokio::test]
    async fn a_failed_start_puts_the_proxy_back_and_says_why() {
        let (state, original) = serving_state().await;
        fake(&state).fail_apply.store(true, Relaxed);

        start_enable(&state, Mode::LetsEncrypt, None).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains("port 443 is in use"), "{err}");
        assert_eq!(state.proxy_ctl.addr(), Some(original), "rhinoserve's proxy is where it was");
        assert!(tokio::net::TcpStream::connect(original).await.is_ok(), "and still answering");
        assert!(!state.https.active() && !Settings::load(&state.db).enabled, "nothing was remembered");
        assert!(fake(&state).calls.lock().unwrap().contains(&"stop".to_string()), "a half-started Caddy is stopped");
        assert!(state.https.log.tail(20).iter().any(|l| l.contains("FAILED") && l.contains("port 443")));
        assert!(!state.proxy.is_trusting_local_forwarding(), "the headers are not trusted unless HTTPS is on");
    }

    #[tokio::test]
    async fn a_failed_start_that_cannot_be_undone_says_that_too_and_can_be_tried_again() {
        let (state, original) = serving_state().await;
        fake(&state).fail_apply.store(true, Relaxed);
        *fake(&state).thief.lock().unwrap() = Some(original);
        start_enable(&state, Mode::Internal, None).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains("port 443 is in use") && err.contains("Putting things back failed too") && err.contains(&original.to_string()), "{err}");
        assert!(!state.https.active());

        // The same again once the address is free: this time everything is put back properly, even
        // though the proxy was left on loopback by the first failure.
        *fake(&state).stolen.lock().unwrap() = None;
        start_enable(&state, Mode::Internal, None).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(!err.contains("Putting things back failed"), "{err}");
        assert_eq!(state.proxy_ctl.addr(), Some(original));
        assert!(answers(original).await);
    }

    #[tokio::test]
    async fn turning_https_off_fails_out_loud_when_the_public_port_is_gone_and_can_be_tried_again() {
        let (state, original) = serving_state().await;
        start_enable(&state, Mode::Internal, None).unwrap();
        wait_job(&state).await.unwrap();
        fake(&state).calls.lock().unwrap().clear();
        *fake(&state).thief.lock().unwrap() = Some(original);

        start_disable(&state).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains(&original.to_string()) && err.contains("HTTPS is still on") && err.contains("turn HTTPS off again"), "{err}");
        assert!(state.https.active() && Settings::load(&state.db).enabled, "it does not claim to be off");
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["stop", "install", "apply", "ready"], "Caddy is brought back so the sites stay up");
        assert!(answers(state.proxy_ctl.addr().unwrap()).await, "and the proxy behind it still answers");

        *fake(&state).stolen.lock().unwrap() = None;
        start_disable(&state).unwrap();
        assert!(wait_job(&state).await.unwrap().contains("HTTPS is off"));
        assert!(!state.https.active() && !Settings::load(&state.db).enabled);
        assert_eq!(state.proxy_ctl.addr(), Some(original));
        assert!(answers(original).await);
    }

    #[tokio::test]
    async fn the_dashboard_gets_its_own_https_address_and_keeps_it() {
        let (state, _) = serving_state().await;
        start_dashboard(&state, " Dash.Example.com ", Mode::Internal, None).unwrap();
        assert_eq!(wait_job(&state).await.unwrap(), "The dashboard is at https://dash.example.com:0");
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["install", "validate", "apply", "ready", "visit"]);
        assert!(state.https.active() && state.proxy.knows_host("dash.example.com"));
        assert_eq!(state.proxy.upstream_of(DASHBOARD).unwrap().port, state.opts.dashboard_bind.port());
        assert_eq!(dashboard_hosts(&state), vec!["dash.example.com"], "remembered for the next start");
        let p = state.https.progress();
        assert!(!p.running && p.last.unwrap().is_ok() && p.log.iter().any(|l| l.contains("getting a certificate for dash.example.com")));
        // Turning HTTPS off later leaves the name alone.
        start_disable(&state).unwrap();
        wait_job(&state).await.unwrap();
        assert!(state.proxy.knows_host("dash.example.com"));
        // Until it is taken away.
        start_remove_dashboard(&state).unwrap();
        assert!(wait_job(&state).await.unwrap().contains("address was removed"));
        assert!(!state.proxy.knows_host("dash.example.com") && dashboard_hosts(&state).is_empty());
    }

    #[tokio::test]
    async fn no_certificate_for_the_dashboard_puts_everything_back() {
        let (state, original) = serving_state().await;
        fake(&state).no_certificate.store(true, Relaxed);
        start_dashboard(&state, "dash.example.com", Mode::Internal, None).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains("https://dash.example.com does not answer") && !err.contains("failed too"), "{err}");
        assert!(!state.https.active() && !Settings::load(&state.db).enabled, "HTTPS was off before, so it is off again");
        assert!(!state.proxy.knows_host("dash.example.com") && dashboard_hosts(&state).is_empty());
        assert_eq!(state.proxy_ctl.addr(), Some(original));

        // With HTTPS already on for the sites, it stays on, with the settings it had.
        start_enable(&state, Mode::Internal, Some("ops@example.com".into())).unwrap();
        wait_job(&state).await.unwrap();
        start_dashboard(&state, "dash.example.com", Mode::Internal, None).unwrap();
        wait_job(&state).await.unwrap_err();
        assert!(state.https.active() && answers(state.proxy_ctl.addr().unwrap()).await);
        assert_eq!(Settings::load(&state.db), Settings { enabled: true, mode: Mode::Internal, email: Some("ops@example.com".into()) });

        // And a name that worked before still counts as one that works.
        fake(&state).no_certificate.store(false, Relaxed);
        start_dashboard(&state, "dash.example.com", Mode::Internal, None).unwrap();
        wait_job(&state).await.unwrap();
        fake(&state).no_certificate.store(true, Relaxed);
        start_dashboard(&state, "panel.example.com", Mode::Internal, Some("ops@example.com".into())).unwrap();
        wait_job(&state).await.unwrap_err();
        assert_eq!(working_dashboard(&state).as_deref(), Some("dash.example.com"));
    }

    #[tokio::test]
    async fn a_dashboard_name_that_cannot_work_is_refused_before_anything_changes() {
        let (state, _) = serving_state().await;
        let id = state.db.create_project("api", "/r", "main").unwrap();
        state.db.set_project_domains(id, &["app.example.com".into()]).unwrap();
        for (bad, why) in [("localhost", "full domain name"), ("203.0.113.9", "full domain name"), ("a b.com", "not a valid"), ("", "not a valid"), ("APP.example.com", "belongs to a project")] {
            let err = start_dashboard(&state, bad, Mode::Internal, None).unwrap_err();
            assert!(err.contains(why), "{bad}: {err}");
        }
        assert!(start_dashboard(&state, "dash.example.com", Mode::LetsEncrypt, Some("nope".into())).is_err());
        assert!(!state.https.progress().running);
        // No DNS record: Let's Encrypt would only count it as a failure against the name.
        fake(&state).no_dns.store(true, Relaxed);
        start_dashboard(&state, "dash.example.com", Mode::LetsEncrypt, None).unwrap();
        assert!(wait_job(&state).await.unwrap_err().contains("does not resolve"));
        assert!(fake(&state).calls.lock().unwrap().is_empty() && dashboard_hosts(&state).is_empty());
    }

    #[tokio::test]
    async fn a_busy_port_stops_the_change_before_the_proxy_is_touched() {
        let held = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let busy = held.local_addr().unwrap().port();
        let original = free();
        let state = build_test_state(Some(original), Host::Fake(FakeHost { ports: (original.port(), busy), ..Default::default() }), 0);
        state.proxy_ctl.bind(state.proxy.clone(), Some(original)).await.unwrap();
        start_enable(&state, Mode::Internal, None).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains(&format!("port {busy} is already in use")), "{err}");
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["install", "validate"], "Caddy was never started or stopped");
        assert!(!state.https.log.tail(20).iter().any(|l| l.contains("moving")), "and the proxy never moved");
        assert_eq!(state.proxy_ctl.addr(), Some(original));
    }

    #[tokio::test]
    async fn only_one_change_runs_at_a_time_and_bad_input_is_refused_up_front() {
        let state = fake_state();
        assert!(start_enable(&state, Mode::LetsEncrypt, Some("nope".into())).is_err(), "bad email");
        assert!(!state.https.job.lock().unwrap().running, "a refused request starts nothing");
        start_enable(&state, Mode::Internal, None).unwrap();
        let second = start_disable(&state).unwrap_err();
        assert!(second.contains("still running"), "{second}");
        let _ = wait_job(&state).await;
        // A new job can start once the first is over.
        assert!(start_disable(&state).is_ok());
        let _ = wait_job(&state).await;
    }

    #[tokio::test]
    async fn the_proxy_listener_moves_and_a_failed_move_restores_the_old_one() {
        let state = fake_state();
        let (a, b) = (free(), free());
        state.proxy_ctl.bind(state.proxy.clone(), Some(a)).await.unwrap();
        state.proxy_ctl.bind(state.proxy.clone(), Some(b)).await.unwrap();
        assert!(closes(a.port()).await && tokio::net::TcpStream::connect(b).await.is_ok());
        // Moving onto a port something else holds fails, and b keeps serving.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let err = state.proxy_ctl.bind(state.proxy.clone(), Some(held.local_addr().unwrap())).await.unwrap_err();
        assert!(err.to_string().contains("cannot listen"), "{err}");
        assert_eq!(state.proxy_ctl.addr(), Some(b));
        assert!(tokio::net::TcpStream::connect(b).await.is_ok());
        // Somewhere that needs the same port: the old one has to go first, and comes back if the
        // new one cannot be had (192.0.2.1 is an example address no machine has).
        let same_port = |ip: &str| SocketAddr::new(ip.parse().unwrap(), b.port());
        state.proxy_ctl.bind(state.proxy.clone(), Some(same_port("0.0.0.0"))).await.unwrap();
        assert!(answers(b).await);
        assert!(state.proxy_ctl.bind(state.proxy.clone(), Some(same_port("192.0.2.1"))).await.is_err());
        assert_eq!(state.proxy_ctl.addr(), Some(same_port("0.0.0.0")));
        assert!(answers(b).await);
        // Taking it away closes it.
        state.proxy_ctl.bind(state.proxy.clone(), None).await.unwrap();
        assert_eq!(state.proxy_ctl.addr(), None);
        assert!(closes(b.port()).await);
    }

    #[tokio::test]
    async fn the_old_address_keeps_answering_while_the_new_one_cannot_be_opened() {
        let (state, original) = serving_state().await;
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (s, busy) = (state.clone(), held.local_addr().unwrap());
        let moving = tokio::spawn(async move { s.proxy_ctl.bind(s.proxy.clone(), Some(busy)).await });
        let mut tries = 0;
        while !moving.is_finished() {
            assert!(answers(original).await, "closed while the new address was still being tried");
            tries += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(moving.await.unwrap().is_err() && tries > 1);
        assert_eq!(state.proxy_ctl.addr(), Some(original));
    }

    #[tokio::test]
    async fn an_address_that_was_only_just_released_is_waited_for() {
        let state = fake_state();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        assert_eq!(state.proxy_ctl.bind(state.proxy.clone(), Some(addr)).await.unwrap(), Some(addr));
    }

    #[test]
    fn only_the_same_port_on_overlapping_addresses_gets_in_the_way() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        for (x, y) in [("127.0.0.1:80", "127.0.0.1:80"), ("0.0.0.0:80", "127.0.0.1:80"), ("[::]:80", "0.0.0.0:80"), ("[::]:80", "192.0.2.1:80"), ("[::ffff:192.0.2.1]:80", "192.0.2.1:80")] {
            assert!(overlap(a(x), a(y)) && overlap(a(y), a(x)), "{x} {y}");
        }
        for (x, y) in [("127.0.0.1:80", "127.0.0.1:81"), ("0.0.0.0:80", "127.0.0.1:8081"), ("192.0.2.1:80", "127.0.0.1:80"), ("0.0.0.0:80", "[::1]:80"), ("0.0.0.0:0", "0.0.0.0:0")] {
            assert!(!overlap(a(x), a(y)) && !overlap(a(y), a(x)), "{x} {y}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn moving_the_proxy_releases_the_old_port_on_a_multi_threaded_runtime_too() {
        let state = fake_state();
        let (a, b) = (free(), free());
        state.proxy_ctl.bind(state.proxy.clone(), Some(a)).await.unwrap();
        // serve() waits on the control for shutdown the whole time the server runs; that wait must not
        // get in the way of moving the listener (it once took the handle, so the old port stayed open).
        let waiter = { let s = state.clone(); tokio::spawn(async move { s.proxy_ctl.wait().await }) };
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Use the first listener like a real client would, so connection tasks exist too.
        let mut s = tokio::net::TcpStream::connect(a).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut s, b"GET / HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\n\r\n").await.unwrap();
        let mut buf = [0u8; 256];
        let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await.unwrap();
        state.proxy_ctl.bind(state.proxy.clone(), Some(b)).await.unwrap();
        assert!(closes(a.port()).await, "the old listening socket must be closed even with a keep-alive connection open");
        assert!(std::net::TcpStream::connect(b).is_ok());
        // And shutting down still ends the wait.
        state.proxy_ctl.shutdown();
        tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("wait() returns after shutdown").unwrap();
    }

    /// A server that is about to start: nothing is bound yet. Returns `--proxy-bind`'s address and the
    /// loopback one.
    fn starting_state(https_on: bool, caddy: FakeHost) -> (AppState, SocketAddr, SocketAddr) {
        let (public, internal) = (free(), free());
        let state = build_test_state(Some(public), Host::Fake(caddy), internal.port());
        Settings { enabled: https_on, mode: Mode::Internal, email: None }.save(&state.db).unwrap();
        (state, public, internal)
    }

    #[test]
    fn a_hosted_app_cannot_open_the_port_every_request_arrives_on() {
        assert!(internal_port(false) < 512, "only root can open it, and RPC programs do not pick it");
        assert!(internal_port(true) >= 1024, "--dev does not run as root");
    }

    #[tokio::test]
    async fn a_caddy_left_behind_by_a_killed_turn_on_gives_its_port_back_at_the_next_start() {
        // Killed between starting Caddy and saving that HTTPS is on: "off", but Caddy has the port.
        let (state, public, _) = starting_state(false, FakeHost { running: AtomicBool::new(true), ..Default::default() });
        *fake(&state).holds.lock().unwrap() = Some(listen(public).await.unwrap().into_std().unwrap());
        startup(&state).await.expect("the dashboard must be reachable again");
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["stop"]);
        assert_eq!(state.proxy_ctl.addr(), Some(public));
        assert!(answers(public).await && !state.https.active());
        // Nothing left behind, nothing to stop.
        let (state, public, _) = starting_state(false, FakeHost::default());
        startup(&state).await.unwrap();
        assert!(fake(&state).calls.lock().unwrap().is_empty() && answers(public).await);
    }

    #[tokio::test]
    async fn a_database_that_does_not_answer_is_not_taken_for_https_being_off() {
        let (state, _, _) = starting_state(true, FakeHost { running: AtomicBool::new(true), ..Default::default() });
        state.db.with(|c| Ok(c.execute("ALTER TABLE settings RENAME TO settings_gone", ())?)).unwrap();
        let err = startup(&state).await.unwrap_err();
        assert!(err.to_string().contains("could not read whether HTTPS is on"), "{err:#}");
        assert!(fake(&state).calls.lock().unwrap().is_empty(), "Caddy is left alone");
    }

    #[tokio::test]
    async fn when_the_loopback_port_is_taken_caddy_makes_way_for_plain_http() {
        let (state, public, internal) = starting_state(true, FakeHost { running: AtomicBool::new(true), ..Default::default() });
        // As on a real server: Caddy is running and has the public port.
        *fake(&state).holds.lock().unwrap() = Some(listen(public).await.unwrap().into_std().unwrap());
        let _other_program = listen(internal).await.unwrap();
        startup(&state).await.expect("plain HTTP is better than nothing");
        assert_eq!(state.proxy_ctl.addr(), Some(public));
        assert!(answers(public).await);
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["stop"]);
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains(&internal.to_string()) && err.contains("already in use") && err.contains(&format!("plain HTTP on {public}")), "{err}");
        assert!(!state.https.active() && !state.proxy.is_trusting_local_forwarding(), "the sites are not behind Caddy");
        assert!(Settings::load(&state.db).enabled, "the choice is kept for the next start");
    }

    #[tokio::test]
    async fn after_a_restart_https_comes_back_with_the_proxy_on_loopback() {
        let (state, _, internal) = starting_state(true, FakeHost::default());
        // The port is free a moment later, so there is time to look at what comes first.
        let held = listen(internal).await.unwrap();
        let s = state.clone();
        let starting = tokio::spawn(async move { startup(&s).await });
        while !starting.is_finished() && !state.proxy.is_trusting_local_forwarding() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!starting.is_finished(), "Caddy's headers are believed before the first connection can arrive");
        drop(held);
        starting.await.unwrap().unwrap();
        assert!(wait_job(&state).await.unwrap().contains("after a restart"));
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["install", "apply", "ready"], "Caddy is brought back up");
        assert_eq!(state.proxy_ctl.addr(), Some(internal), "on loopback, not on --proxy-bind");
        assert!(state.https.active() && state.proxy.is_trusting_local_forwarding());
    }

    #[tokio::test]
    async fn turning_https_on_believes_caddy_first_and_shows_the_dashboard_last() {
        let (state, public, internal) = starting_state(false, FakeHost { ports: (0, 0), ..Default::default() });
        startup(&state).await.unwrap();
        // The move has to wait for the loopback port, so there is time to look.
        let held = listen(internal).await.unwrap();
        start_dashboard(&state, "dash.example.com", Mode::Internal, None).unwrap();
        while state.https.progress().running && !state.https.log.tail(20).iter().any(|l| l.contains("moving")) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(state.https.progress().running && answers(public).await, "the proxy has not moved yet");
        assert!(state.proxy.is_trusting_local_forwarding(), "Caddy's headers are believed before the first connection can arrive");
        assert!(dashboard_hosts(&state).is_empty() && !state.proxy.knows_host("dash.example.com"), "no sign-in page over plain HTTP");
        drop(held);
        wait_job(&state).await.unwrap();
        assert_eq!(state.proxy_ctl.addr(), Some(internal));
        assert!(state.proxy.knows_host("dash.example.com"));

        // If the port never becomes free, the headers are not believed afterwards.
        let (state, public, internal) = starting_state(false, FakeHost { ports: (0, 0), ..Default::default() });
        startup(&state).await.unwrap();
        let _held = listen(internal).await.unwrap();
        start_enable(&state, Mode::Internal, None).unwrap();
        assert!(wait_job(&state).await.unwrap_err().contains("could not move"));
        assert!(!state.proxy.is_trusting_local_forwarding() && answers(public).await);
    }

    #[tokio::test]
    async fn a_caddy_that_cannot_be_stopped_is_part_of_the_error() {
        let (state, _) = serving_state().await;
        fake(&state).fail_apply.store(true, Relaxed);
        fake(&state).fail_stop.store(true, Relaxed);
        start_enable(&state, Mode::Internal, None).unwrap();
        let err = wait_job(&state).await.unwrap_err();
        assert!(err.contains("port 443 is in use") && err.contains("Putting things back failed too: could not stop Caddy"), "{err}");
    }

    #[tokio::test]
    async fn a_caddy_that_only_gets_one_of_its_ports_is_not_taken_for_a_working_one() {
        let (http, tls) = (free(), free());
        let dir = scratch("ready");
        let host = Host::Child(Box::new(ChildCaddy { chosen: None, dir: dir.clone(), ports: (http.port(), tls.port()), child: tokio::sync::Mutex::new(None) }));
        let log = Log::new(dir.join("setup.log"));
        // Another program has the HTTP port; Caddy opens the other one and gives up a moment later.
        let _other = listen(http).await.unwrap();
        let brief = listen(tls).await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            drop(brief);
        });
        assert!(host.wait_ready(&log).await.unwrap_err().to_string().contains("did not start answering"));
        let _stays = listen(tls).await.unwrap();
        host.wait_ready(&log).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_certificate_always_gets_a_reason_unless_the_site_works_after_all() {
        use crate::domaincheck::{Dns, Finding, Probe};
        let check = |outcome, findings: &[(Level, &str)]| crate::https_ui::CheckResult {
            domain: "dash.example.com".into(),
            dns: Dns::ThisServer,
            https: Probe { outcome, server: None, preview_error: false },
            findings: findings.iter().map(|(level, text)| Finding { level: *level, text: (*text).into() }).collect(),
        };
        assert_eq!(why_no_certificate(&check(Outcome::Reached, &[(Level::Warn, "slow")])), None);
        let found = [(Level::Ok, "DNS is right."), (Level::Error, "Port 443 is closed."), (Level::Warn, "No IPv6.")];
        assert_eq!(why_no_certificate(&check(Outcome::NoConnection, &found)).unwrap(), "Port 443 is closed. No IPv6.");
        assert!(why_no_certificate(&check(Outcome::Tls, &[(Level::Ok, "DNS is right.")])).unwrap().contains("journalctl -u rhinoserve-caddy"));
    }

    #[test]
    fn a_caddy_that_is_not_ours_is_reported_also_when_it_only_starts_at_boot() {
        assert_eq!(other_caddy(false, false), None);
        for (active, enabled, what) in [(true, true, "already running"), (true, false, "already running"), (false, true, "starts again when this server does")] {
            let why = other_caddy(active, enabled).unwrap();
            assert!(why.contains(what) && why.contains("sudo systemctl disable --now caddy"), "{why}");
        }
    }
}
