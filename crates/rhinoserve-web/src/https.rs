//! HTTPS from the dashboard: rhinoserve installs and runs Caddy for you, so nobody has to SSH in.
//!
//! "Turn on HTTPS" does, in order, what used to be done by hand:
//!
//! 1. gets a Caddy binary (downloaded from Caddy's GitHub release and checked against the
//!    release's published SHA-512, unless one is already there),
//! 2. writes the Caddyfile (`crate::caddy`), validates it,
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
use crate::state::AppState;
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_proxy::Proxy;
use rhinoserve_run::exec::append_log;
use sha2::{Digest, Sha512};
use std::net::SocketAddr;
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
/// Where rhinoserve's own proxy listens while Caddy fronts it.
pub const INTERNAL_PROXY_PORT: u16 = 8081;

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
/// The last Cloudflare ranges that were downloaded, kept for when Cloudflare cannot be reached.
const K_CF_RANGES: &str = "https.cf_ranges";

impl Settings {
    pub fn load(db: &rhinoserve_core::db::Db) -> Settings {
        let get = |k: &str| db.get_setting(k).ok().flatten();
        Settings {
            enabled: get(K_ENABLED).as_deref() == Some("1"),
            mode: get(K_MODE).as_deref().and_then(Mode::parse).unwrap_or(Mode::LetsEncrypt),
            email: get(K_EMAIL).filter(|e| !e.is_empty()),
        }
    }

    pub fn save(&self, db: &rhinoserve_core::db::Db) -> Result<()> {
        db.set_setting(K_ENABLED, if self.enabled { "1" } else { "0" })?;
        db.set_setting(K_MODE, self.mode.as_str())?;
        db.set_setting(K_EMAIL, self.email.as_deref().unwrap_or(""))?;
        Ok(())
    }
}

/// An email address Let's Encrypt may write to. Deliberately plain: it goes into a config file.
pub fn check_email(email: &str) -> Result<(), String> {
    let ok = email.len() <= 120
        && email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        })
        && email.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-' | '+'));
    if ok { Ok(()) } else { Err("that does not look like an email address".into()) }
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

/// `x86_64` -> `amd64`, `aarch64` -> `arm64`: the names Caddy's releases use.
pub fn release_arch(uname_m: &str) -> Option<&'static str> {
    match uname_m.trim() {
        "x86_64" | "amd64" => Some("amd64"),
        "aarch64" | "arm64" => Some("arm64"),
        _ => None,
    }
}

/// (tarball URL, checksums URL, tarball file name) for a Linux release.
pub fn release_urls(version: &str, arch: &str) -> (String, String, String) {
    let file = format!("caddy_{version}_linux_{arch}.tar.gz");
    let base = format!("https://github.com/caddyserver/caddy/releases/download/v{version}");
    (format!("{base}/{file}"), format!("{base}/caddy_{version}_checksums.txt"), file)
}

/// The SHA-512 listed for `file` in a `<hash>  <file>` checksums text.
pub fn find_checksum(text: &str, file: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (hash, name) = l.split_once(char::is_whitespace)?;
        (name.trim().trim_start_matches('*') == file && hash.len() == 128 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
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

const SYSTEMD_BIN: &str = "/opt/rhinoserve/caddy";
const SYSTEMD_CONFIG_DIR: &str = "/etc/rhinoserve/caddy";
const SYSTEMD_UNIT: &str = "/etc/systemd/system/rhinoserve-caddy.service";
const SYSTEMD_NAME: &str = "rhinoserve-caddy";

/// The service that runs Caddy. A throw-away user, no privileges but binding low ports, its own
/// state directory for certificates, and a read-only view of the rest of the system.
pub fn unit_file(bin: &str, caddyfile: &str) -> String {
    format!(
        "[Unit]\n\
         Description=Caddy, HTTPS in front of rhinoserve (managed by rhinoserve; do not edit)\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart={bin} run --config {caddyfile} --adapter caddyfile\n\
         ExecReload={bin} reload --config {caddyfile} --adapter caddyfile --force\n\
         DynamicUser=yes\n\
         StateDirectory=rhinoserve-caddy\n\
         Environment=HOME=/var/lib/rhinoserve-caddy XDG_DATA_HOME=/var/lib/rhinoserve-caddy XDG_CONFIG_HOME=/var/lib/rhinoserve-caddy/config\n\
         AmbientCapabilities=CAP_NET_BIND_SERVICE\n\
         CapabilityBoundingSet=CAP_NET_BIND_SERVICE\n\
         NoNewPrivileges=yes\n\
         ProtectSystem=strict\n\
         ProtectHome=yes\n\
         PrivateTmp=yes\n\
         LimitNOFILE=1048576\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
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
    bin: PathBuf,
    dir: PathBuf,
    ports: (u16, u16),
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
}

#[cfg(test)]
#[derive(Default)]
pub struct FakeHost {
    pub calls: Mutex<Vec<String>>,
    pub fail_apply: AtomicBool,
    pub running: AtomicBool,
    pub ports: (u16, u16),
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

async fn caddy_version(bin: &Path) -> Option<String> {
    let (ok, out) = run(Command::new(bin).arg("version")).await.ok()?;
    (ok && parse_caddy_version(&out).is_some()).then(|| out.split_whitespace().next().unwrap_or("").to_string())
}

/// Is `port` free to listen on (on every address)?
pub fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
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
            let bin = std::env::var_os("RHINOSERVE_CADDY_BIN").map_or_else(|| PathBuf::from("caddy"), PathBuf::from);
            Host::Child(Box::new(ChildCaddy { bin, dir: root.join("caddy"), ports, child: tokio::sync::Mutex::new(None) }))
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
        if matches!(self, Host::Child(_)) {
            // A laptop: never touch the trust store, and restart rather than reload.
            o.skip_install_trust = true;
            o.admin_off = true;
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
                    s.blocker = Some("rhinoserve must run as root (as it does on a real server) to manage Caddy.".into());
                } else if !Path::new("/run/systemd/system").is_dir() {
                    s.blocker = Some("systemd is not running on this machine.".into());
                }
                s.installed = caddy_version(Path::new(SYSTEMD_BIN)).await;
                s.running = run(Command::new("systemctl").args(["is-active", "--quiet", SYSTEMD_NAME])).await.is_ok_and(|(ok, _)| ok);
                // A Caddy someone set up by hand is not ours to replace.
                let other = run(Command::new("systemctl").args(["is-active", "--quiet", "caddy"])).await.is_ok_and(|(ok, _)| ok);
                if other && s.blocker.is_none() && !s.running {
                    s.blocker = Some(
                        "A Caddy service (caddy.service) is already running here, set up outside rhinoserve. rhinoserve will not touch it. \
                         Use `rhinoserve caddy-config` to generate a Caddyfile for it, or stop it first and come back."
                            .into(),
                    );
                }
                s.can_manage = s.blocker.is_none();
                s
            }
            Host::Child(c) => {
                let installed = caddy_version(&c.bin).await;
                let running = c.child.lock().await.as_mut().is_some_and(|ch| ch.try_wait().ok().flatten().is_none());
                HostStatus {
                    can_manage: installed.is_some(),
                    blocker: installed.is_none().then(|| format!("no Caddy found: set RHINOSERVE_CADDY_BIN to a caddy binary ({} is not one)", c.bin.display())),
                    installed,
                    running,
                }
            }
            #[cfg(test)]
            Host::Fake(f) => HostStatus {
                can_manage: true,
                blocker: None,
                installed: Some("v2.10.0".into()),
                running: f.running.load(Ordering::Relaxed),
            },
        }
    }

    /// Make sure there is a Caddy binary to run.
    pub async fn install(&self, log: &Log) -> Result<()> {
        match self {
            Host::Systemd => install_release(log).await,
            Host::Child(c) => match caddy_version(&c.bin).await {
                Some(v) => {
                    log.line(&format!("using Caddy {v} at {}", c.bin.display()));
                    Ok(())
                }
                None => bail!("no Caddy binary at {} (dev mode does not download one)", c.bin.display()),
            },
            #[cfg(test)]
            Host::Fake(f) => {
                f.calls.lock().unwrap().push("install".into());
                Ok(())
            }
        }
    }

    /// Check that Caddy accepts this configuration, before anything is changed.
    pub async fn validate(&self, caddyfile: &str, log: &Log) -> Result<()> {
        let (bin, dir) = match self {
            Host::Systemd => (PathBuf::from(SYSTEMD_BIN), std::env::temp_dir()),
            Host::Child(c) => (c.bin.clone(), c.dir.clone()),
            #[cfg(test)]
            Host::Fake(f) => {
                f.calls.lock().unwrap().push("validate".into());
                return Ok(());
            }
        };
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("Caddyfile.check-{}", std::process::id()));
        std::fs::write(&tmp, caddyfile)?;
        let result = run(Command::new(&bin).args(["validate", "--adapter", "caddyfile", "--config"]).arg(&tmp)).await;
        let _ = std::fs::remove_file(&tmp);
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
                std::fs::create_dir_all(SYSTEMD_CONFIG_DIR)?;
                let cfg = format!("{SYSTEMD_CONFIG_DIR}/Caddyfile");
                std::fs::write(&cfg, caddyfile)?;
                std::fs::write(SYSTEMD_UNIT, unit_file(SYSTEMD_BIN, &cfg))?;
                for args in [vec!["daemon-reload"], vec!["enable", SYSTEMD_NAME]] {
                    let (ok, out) = run(Command::new("systemctl").args(&args)).await?;
                    if !ok {
                        bail!("systemctl {}: {}", args.join(" "), out.trim());
                    }
                }
                let active = run(Command::new("systemctl").args(["is-active", "--quiet", SYSTEMD_NAME])).await?.0;
                let verb = if active { "reload" } else { "start" };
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
                let child = Command::new(&c.bin)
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

    /// Wait until Caddy is accepting connections on its HTTP port.
    pub async fn wait_ready(&self, log: &Log) -> Result<()> {
        #[cfg(test)]
        {
            if let Host::Fake(f) = self {
                f.calls.lock().unwrap().push("ready".into());
                return Ok(());
            }
        }
        let (http, _) = self.ports();
        for _ in 0..40 {
            if tokio::net::TcpStream::connect(("127.0.0.1", http)).await.is_ok() {
                log.line(&format!("Caddy is answering on port {http}"));
                return Ok(());
            }
            if let Host::Child(c) = self
                && c.child.lock().await.as_mut().is_some_and(|ch| ch.try_wait().ok().flatten().is_some()) {
                    let text = std::fs::read_to_string(c.dir.join("caddy.log")).unwrap_or_default();
                    bail!("Caddy exited right after starting: {}", text.lines().last().unwrap_or("").trim());
                }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let extra = if matches!(self, Host::Systemd) { journal_tail().await } else { String::new() };
        bail!("Caddy did not start answering on port {http} within 20 seconds.{extra}")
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
                f.running.store(false, Ordering::Relaxed);
            }
        }
        log.line("stopped Caddy");
        Ok(())
    }
}

async fn journal_tail() -> String {
    match run(Command::new("journalctl").args(["-u", SYSTEMD_NAME, "-n", "6", "--no-pager", "-o", "cat"])).await {
        Ok((_, out)) if !out.trim().is_empty() => format!(" Caddy said: {}", out.trim().replace('\n', " | ")),
        _ => String::new(),
    }
}

/// Download, verify and install Caddy under /opt/rhinoserve.
async fn install_release(log: &Log) -> Result<()> {
    if let Some(v) = caddy_version(Path::new(SYSTEMD_BIN)).await
        && parse_caddy_version(&v).is_some_and(|(maj, min, _)| (maj, min) >= (2, 7)) {
            log.line(&format!("Caddy {v} is already installed"));
            return Ok(());
        }
    let (_, uname) = run(Command::new("uname").arg("-m")).await?;
    let arch = release_arch(&uname).ok_or_else(|| anyhow!("no Caddy release for this CPU ({})", uname.trim()))?;
    let (tar_url, sums_url, file) = release_urls(CADDY_VERSION, arch);
    let work = std::env::temp_dir().join(format!("rhinoserve-caddy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let result = async {
        log.line(&format!("downloading Caddy {CADDY_VERSION} ({arch})"));
        let tarball = work.join(&file);
        let sums = work.join("checksums.txt");
        for (url, dest) in [(&tar_url, &tarball), (&sums_url, &sums)] {
            let (ok, out) = run(Command::new("curl").args(["--silent", "--show-error", "--fail", "--location", "--proto", "=https", "--max-time", "300", "-o"]).arg(dest).arg(url)).await?;
            if !ok {
                bail!("could not download {url}: {}", out.trim());
            }
        }
        let expected = find_checksum(&std::fs::read_to_string(&sums)?, &file).ok_or_else(|| anyhow!("{file} is not in Caddy's checksum list"))?;
        let actual = sha512_hex(&std::fs::read(&tarball)?);
        if actual != expected {
            bail!("the downloaded file does not match Caddy's published checksum; not installing it");
        }
        log.line("checksum verified");
        let (ok, out) = run(Command::new("tar").args(["-xzf"]).arg(&tarball).arg("-C").arg(&work).arg("caddy")).await?;
        if !ok {
            bail!("could not unpack the download: {}", out.trim());
        }
        std::fs::create_dir_all("/opt/rhinoserve")?;
        let staged = "/opt/rhinoserve/caddy.new";
        std::fs::copy(work.join("caddy"), staged)?;
        std::fs::set_permissions(staged, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        std::fs::rename(staged, SYSTEMD_BIN)?;
        let v = caddy_version(Path::new(SYSTEMD_BIN)).await.ok_or_else(|| anyhow!("the installed Caddy does not run"))?;
        log.line(&format!("installed Caddy {v}"));
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&work);
    result
}

// ---- rhinoserve's own proxy, which can be moved while running ----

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

    /// Listen on `addr` (or nowhere, for `None`), closing the previous listener first. If the new
    /// address cannot be bound the previous one is restored and the error returned. Returns the
    /// address actually bound (it differs from `addr` for port 0).
    pub async fn bind(&self, proxy: Arc<Proxy>, addr: Option<SocketAddr>) -> Result<Option<SocketAddr>> {
        let mut current = self.current.lock().await;
        let previous = current.as_ref().map(|(a, _)| *a);
        if let Some((_, handle)) = current.take() {
            // Wait for the task to be really gone: that is what releases the socket.
            handle.abort();
            let _ = handle.await;
        }
        *self.addr.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let Some(want) = addr else { return Ok(None) };
        let listener = match crate::ports::bind(want).await {
            Ok(l) => l,
            Err(e) => {
                if let Some(old) = previous
                    && let Ok(l) = crate::ports::bind(old).await {
                        self.spawn(&mut current, proxy, l, old);
                    }
                return Err(anyhow!("cannot listen on {want}: {e}"));
            }
        };
        let bound = listener.local_addr()?;
        self.spawn(&mut current, proxy, listener, bound);
        tracing::info!("proxy listening on http://{bound}");
        Ok(Some(bound))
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
    /// HTTPS through Caddy is on: rhinoserve's proxy is on loopback and Caddy holds 80/443.
    active: AtomicBool,
    job: Mutex<Job>,
    internal_port: u16,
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
}

impl Https {
    pub fn new(host: Host, root: &Path, internal_port: u16) -> Self {
        let dir = root.join("https");
        let _ = std::fs::create_dir_all(&dir);
        Self { host, log: Log::new(dir.join("setup.log")), active: AtomicBool::new(false), job: Mutex::new(Job::default()), internal_port }
    }

    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn internal_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.internal_port))
    }

    pub async fn view(&self, state: &AppState) -> View {
        let (running_job, last) = {
            let j = self.job.lock().unwrap_or_else(|e| e.into_inner());
            (j.running, j.last.clone())
        };
        View {
            settings: Settings::load(&state.db),
            active: self.active(),
            host: self.host.status().await,
            ports: self.host.ports(),
            running_job,
            last,
            log: self.log.tail(40),
        }
    }

    fn begin(&self) -> Result<(), String> {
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
    match crate::domaincheck::fetch_cloudflare_ranges().await {
        Ok(ranges) => {
            let _ = state.db.set_setting(K_CF_RANGES, &ranges.join(" "));
            log.line(&format!("downloaded Cloudflare's {} address ranges", ranges.len()));
            Ok(ranges)
        }
        Err(e) => {
            let saved = state.db.get_setting(K_CF_RANGES).ok().flatten().unwrap_or_default();
            let ranges = crate::domaincheck::parse_ranges(&saved.split_whitespace().collect::<Vec<_>>().join("\n")).unwrap_or_default();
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
    if let Ok(ranges) = crate::domaincheck::parse_ranges(&saved.split_whitespace().collect::<Vec<_>>().join("\n"))
        && !ranges.is_empty() {
            return ranges;
        }
    match crate::domaincheck::fetch_cloudflare_ranges().await {
        Ok(ranges) => {
            let _ = state.db.set_setting(K_CF_RANGES, &ranges.join(" "));
            ranges
        }
        Err(_) => Vec::new(),
    }
}

async fn restore_proxy(state: &AppState, previous: Option<SocketAddr>, log: &Log) {
    match state.proxy_ctl.bind(state.proxy.clone(), previous).await {
        Ok(_) => log.line(&format!("put rhinoserve's proxy back{}", previous.map_or(String::new(), |a| format!(" on {a}")))),
        Err(e) => log.line(&format!("WARNING: could not put rhinoserve's proxy back: {e:#}")),
    }
}

async fn enable_steps(state: &AppState, settings: &Settings, log: &Log) -> Result<String> {
    let https = &state.https;
    let host = &https.host;
    let status = host.status().await;
    if !status.can_manage {
        bail!("{}", status.blocker.unwrap_or_else(|| "rhinoserve cannot manage Caddy here".into()));
    }

    log.line("getting Caddy ready");
    host.install(log).await?;

    let ranges = if settings.mode == Mode::Cloudflare { Some(cloudflare_ranges(state, log).await?) } else { None };

    // Where rhinoserve's own proxy will listen. If it is already there (re-applying), that is fine.
    let mut internal = https.internal_addr();
    let previous = state.proxy_ctl.addr();
    if previous != Some(internal) || internal.port() == 0 {
        // Validate against the real address: port 0 (tests) is resolved by binding first.
        log.line(&format!("moving rhinoserve's proxy to {internal} so Caddy can have ports {} and {}", host.ports().0, host.ports().1));
        match state.proxy_ctl.bind(state.proxy.clone(), Some(internal)).await {
            Ok(Some(bound)) => internal = bound,
            Ok(None) => {}
            Err(e) => return Err(e.context(format!("rhinoserve's own proxy could not move to {internal}"))),
        }
    }
    let caddyfile = match caddy::caddyfile(&caddy_options(state, settings, internal, ranges)).map_err(|e| anyhow!(e)) {
        Ok(text) => text,
        Err(e) => {
            restore_proxy(state, previous, log).await;
            return Err(e);
        }
    };
    if let Err(e) = host.validate(&caddyfile, log).await {
        restore_proxy(state, previous, log).await;
        return Err(e);
    }

    // The public ports must be free for Caddy (unless it is our own Caddy being re-applied).
    if !status.running {
        let (http, tls) = host.ports();
        for port in [http, tls] {
            if !port_free(port) {
                let owner = port_owner(port).await.map_or(String::new(), |o| format!(" by `{o}`"));
                restore_proxy(state, previous, log).await;
                bail!("port {port} is already in use{owner}. Stop that program (or free the port), then try again");
            }
        }
    }

    let started = async {
        host.apply(&caddyfile, log).await?;
        host.wait_ready(log).await
    }
    .await;
    if let Err(e) = started {
        let _ = host.stop(log).await;
        restore_proxy(state, previous, log).await;
        return Err(e);
    }

    state.proxy.trust_local_forwarding(true);
    https.active.store(true, Ordering::Relaxed);
    Settings { enabled: true, ..settings.clone() }.save(&state.db)?;
    log.line("HTTPS is on");
    Ok(format!("HTTPS is on ({}). Certificates are requested the first time each domain is visited.", settings.mode.label()))
}

async fn disable_steps(state: &AppState, log: &Log) -> Result<String> {
    let https = &state.https;
    https.host.stop(log).await?;
    let original = state.opts.proxy_bind;
    match state.proxy_ctl.bind(state.proxy.clone(), original).await {
        Ok(_) => log.line(&match original {
            Some(a) => format!("rhinoserve's proxy is back on {a}"),
            None => "rhinoserve's proxy is off again (it was not enabled before)".to_string(),
        }),
        Err(e) => {
            log.line(&format!("WARNING: {e:#}. Restart rhinoserve to bring the proxy back."));
        }
    }
    state.proxy.trust_local_forwarding(state.opts.trust_local_proxy);
    https.active.store(false, Ordering::Relaxed);
    let current = Settings::load(&state.db);
    Settings { enabled: false, ..current }.save(&state.db)?;
    Ok("HTTPS is off. Visitors reach rhinoserve's proxy directly again.".into())
}

/// Start turning HTTPS on in the background. The page polls the log.
pub fn start_enable(state: &AppState, mode: Mode, email: Option<String>) -> Result<(), String> {
    if let Some(e) = &email {
        check_email(e)?;
    }
    state.https.begin()?;
    let state = state.clone();
    tokio::spawn(async move {
        let settings = Settings { enabled: true, mode, email };
        let log = state.https.log.clone();
        let result = enable_steps(&state, &settings, &log).await.map_err(|e| {
            let msg = format!("{e:#}");
            log.line(&format!("FAILED: {msg}"));
            msg
        });
        state.https.finish(result);
    });
    Ok(())
}

pub fn start_disable(state: &AppState) -> Result<(), String> {
    state.https.begin()?;
    let state = state.clone();
    tokio::spawn(async move {
        let log = state.https.log.clone();
        let result = disable_steps(&state, &log).await.map_err(|e| {
            let msg = format!("{e:#}");
            log.line(&format!("FAILED: {msg}"));
            msg
        });
        state.https.finish(result);
    });
    Ok(())
}

/// Where rhinoserve's proxy should listen at startup: loopback if HTTPS is on, otherwise `--proxy-bind`.
pub fn startup_proxy_addr(state: &AppState) -> Option<SocketAddr> {
    if Settings::load(&state.db).enabled { Some(state.https.internal_addr()) } else { state.opts.proxy_bind }
}

/// After a restart: HTTPS stays on. rhinoserve's proxy is already on loopback (see
/// [`startup_proxy_addr`]); this makes sure Caddy is running with the current configuration.
pub async fn startup(state: &AppState) {
    let settings = Settings::load(&state.db);
    if !settings.enabled {
        return;
    }
    let https = &state.https;
    https.active.store(true, Ordering::Relaxed);
    state.proxy.trust_local_forwarding(true);
    let state = state.clone();
    tokio::spawn(async move {
        let log = state.https.log.clone();
        let internal = state.proxy_ctl.addr().unwrap_or_else(|| state.https.internal_addr());
        let ranges = if settings.mode == Mode::Cloudflare { cloudflare_ranges(&state, &log).await.ok() } else { None };
        if settings.mode == Mode::Cloudflare && ranges.is_none() {
            log.line("could not get Cloudflare's address list; Caddy was not reconfigured");
            return;
        }
        let text = match caddy::caddyfile(&caddy_options(&state, &settings, internal, ranges)) {
            Ok(t) => t,
            Err(e) => return log.line(&format!("could not build Caddy's configuration: {e}")),
        };
        let result = async {
            state.https.host.install(&log).await?;
            state.https.host.apply(&text, &log).await?;
            state.https.host.wait_ready(&log).await
        }
        .await;
        match result {
            Ok(()) => log.line("Caddy is running (restored after restart)"),
            Err(e) => log.line(&format!("FAILED to start Caddy after restart: {e:#}")),
        }
    });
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
    fn release_files_and_checksums_are_found_and_verified() {
        assert_eq!(release_arch("x86_64\n"), Some("amd64"));
        assert_eq!(release_arch("aarch64"), Some("arm64"));
        assert_eq!(release_arch("riscv64"), None);
        let (tar, sums, file) = release_urls("2.10.0", "amd64");
        assert_eq!(file, "caddy_2.10.0_linux_amd64.tar.gz");
        assert_eq!(tar, "https://github.com/caddyserver/caddy/releases/download/v2.10.0/caddy_2.10.0_linux_amd64.tar.gz");
        assert_eq!(sums, "https://github.com/caddyserver/caddy/releases/download/v2.10.0/caddy_2.10.0_checksums.txt");
        let hash = sha512_hex(b"hello");
        assert_eq!(hash.len(), 128);
        assert_eq!(&hash[..16], "9b71d224bd62f378", "SHA-512 of `hello`");
        let text = format!("{} caddy_2.10.0_linux_amd64.tar.gz\n{} caddy_2.10.0_linux_arm64.tar.gz\nshort  caddy_2.10.0_mac_arm64.tar.gz\n", hash, "0".repeat(128));
        assert_eq!(find_checksum(&text, "caddy_2.10.0_linux_amd64.tar.gz"), Some(hash.clone()));
        assert_eq!(find_checksum(&text, "caddy_2.10.0_linux_arm64.tar.gz"), Some("0".repeat(128)));
        assert_eq!(find_checksum(&text, "caddy_2.10.0_mac_arm64.tar.gz"), None, "a malformed hash is not accepted");
        assert_eq!(find_checksum(&text, "other.tar.gz"), None);
        assert_ne!(sha512_hex(b"hellp"), hash, "a changed file does not match");
    }

    /// Real lines from Caddy {CADDY_VERSION}'s published checksum file (and the real download was
    /// checked against the first one by hand): the format the installer depends on.
    #[test]
    fn the_real_caddy_checksum_file_format_is_understood() {
        let real = "626682d623ca04356ab3c9a93a82386cfde6d8243b11f2d0eea9e97ba630c7ada62373401e96b72c6690c98ae8dd004d61fafe477f5249690d5cb251ebbfd2d9  caddy_2.10.0_linux_amd64.tar.gz\n6d100bfd609e8cfe6a51afe1b86066ac68f53ac56670c74a7d7537d93c643aa7f0e82b9f3083218eee1d369a427bfcdafcb445c7a730f9fc0ddf546401d95484  caddy_2.10.0_linux_arm64.tar.gz\n";
        assert_eq!(CADDY_VERSION, "2.10.0", "update these fixtures together with the pinned version");
        assert_eq!(find_checksum(real, "caddy_2.10.0_linux_amd64.tar.gz").as_deref(), Some("626682d623ca04356ab3c9a93a82386cfde6d8243b11f2d0eea9e97ba630c7ada62373401e96b72c6690c98ae8dd004d61fafe477f5249690d5cb251ebbfd2d9"));
        assert_eq!(find_checksum(real, "caddy_2.10.0_linux_arm64.tar.gz").as_deref(), Some("6d100bfd609e8cfe6a51afe1b86066ac68f53ac56670c74a7d7537d93c643aa7f0e82b9f3083218eee1d369a427bfcdafcb445c7a730f9fc0ddf546401d95484"));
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
            "AmbientCapabilities=CAP_NET_BIND_SERVICE",
            "CapabilityBoundingSet=CAP_NET_BIND_SERVICE",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "Restart=on-failure",
            "WantedBy=multi-user.target",
        ] {
            assert!(u.contains(expected), "missing {expected}:\n{u}");
        }
    }

    // ---- the flow, with a fake Caddy and a real proxy listener ----

    use crate::state::{closes, test_port, test_state_with_host};
    use std::sync::atomic::Ordering::Relaxed;

    fn fake_state() -> AppState {
        test_state_with_host(Host::Fake(FakeHost { ports: (0, 0), ..Default::default() }))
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
        let state = fake_state();
        // rhinoserve's proxy starts where --proxy-bind put it.
        let original: SocketAddr = ([127, 0, 0, 1], test_port()).into();
        state.proxy_ctl.bind(state.proxy.clone(), Some(original)).await.unwrap();
        assert_eq!(state.proxy_ctl.addr(), Some(original));
        assert!(tokio::net::TcpStream::connect(original).await.is_ok());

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
        assert_eq!(state.proxy_ctl.addr(), None, "this test state has no --proxy-bind, so the proxy goes away again");
    }

    #[tokio::test]
    async fn a_failed_start_puts_the_proxy_back_and_says_why() {
        let state = fake_state();
        let original: SocketAddr = ([127, 0, 0, 1], test_port()).into();
        state.proxy_ctl.bind(state.proxy.clone(), Some(original)).await.unwrap();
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
    async fn the_proxy_comes_back_although_its_old_port_is_held_for_a_moment() {
        let state = fake_state();
        let b = SocketAddr::from(([127, 0, 0, 1], test_port()));
        state.proxy_ctl.bind(state.proxy.clone(), Some(b)).await.unwrap();
        // A copy of the listening socket, as a child process that is being started has one.
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = busy.local_addr().unwrap();
        std::thread::spawn(move || {
            // Takes the old port as soon as it is closed, and lets it go again a little later.
            let held = loop {
                if let Ok(l) = std::net::TcpListener::bind(b) {
                    break l;
                }
            };
            std::thread::sleep(Duration::from_millis(250));
            drop(held);
        });
        assert!(state.proxy_ctl.bind(state.proxy.clone(), Some(taken)).await.is_err());
        assert_eq!(state.proxy_ctl.addr(), Some(b));
        assert!(tokio::net::TcpStream::connect(b).await.is_ok());
    }

    #[tokio::test]
    async fn the_proxy_listener_moves_and_a_failed_move_restores_the_old_one() {
        let state = fake_state();
        let free = || SocketAddr::from(([127, 0, 0, 1], test_port()));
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
        // Taking it away closes it.
        state.proxy_ctl.bind(state.proxy.clone(), None).await.unwrap();
        assert_eq!(state.proxy_ctl.addr(), None);
        assert!(closes(b.port()).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn moving_the_proxy_releases_the_old_port_on_a_multi_threaded_runtime_too() {
        let state = fake_state();
        let free = || SocketAddr::from(([127, 0, 0, 1], test_port()));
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

    #[tokio::test]
    async fn after_a_restart_https_comes_back_with_the_proxy_on_loopback() {
        let state = fake_state();
        Settings { enabled: true, mode: Mode::Internal, email: None }.save(&state.db).unwrap();
        assert_eq!(startup_proxy_addr(&state), Some(state.https.internal_addr()), "the proxy starts on loopback, not on --proxy-bind");
        startup(&state).await;
        for _ in 0..100 {
            if fake(&state).calls.lock().unwrap().contains(&"ready".to_string()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*fake(&state).calls.lock().unwrap(), vec!["install", "apply", "ready"], "Caddy is brought back up");
        assert!(state.https.active());
        // With HTTPS off, startup does nothing and the proxy uses --proxy-bind.
        let off = fake_state();
        assert_eq!(startup_proxy_addr(&off), off.opts.proxy_bind);
        startup(&off).await;
        assert!(fake(&off).calls.lock().unwrap().is_empty());
    }
}
