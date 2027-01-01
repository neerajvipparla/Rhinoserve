//! `rhinoserve install`: turn a fresh server into one that runs Rhino Serve as a service. Safe to
//! run again: it repairs what is missing and leaves settings, data and a healthy service alone.

use crate::service::{self, Release};
use crate::sys::{self, BIN, CONFIG_DIR, ENV_FILE, OPT_DIR, SERVICE, Settings, Sys, UNIT, make_dir, same_contents, say, write_file};
use crate::{owner, serveit, swap};
use anyhow::{Context, Result, bail};
use rhinoserve_core::db::Db;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(clap::Args, Default)]
pub struct Args {
    /// Where the dashboard listens [default: 127.0.0.1:8080, which only this server can reach].
    #[arg(long)]
    pub bind: Option<SocketAddr>,
    /// Where visitors reach your apps [default: 0.0.0.0:80].
    #[arg(long)]
    pub proxy_bind: Option<SocketAddr>,
    /// Also serve the dashboard to visitors of this domain.
    #[arg(long)]
    pub dashboard_host: Option<String>,
    /// Add a swap file of this size, e.g. 2G, if the server has no swap.
    #[arg(long, value_parser = swap::parse_size)]
    pub swap: Option<u64>,
    /// Do not add or offer a swap file.
    #[arg(long, conflicts_with = "swap")]
    pub no_swap: bool,
    /// Move an existing serveit server (the old name) over: data, settings, HTTPS and running apps.
    #[arg(long)]
    pub from_serveit: bool,
    /// Do not ask; answer yes to every question (for scripts).
    #[arg(long, short)]
    pub yes: bool,
}

/// What the global options say about where the data is.
#[derive(Default)]
pub struct Data {
    pub dir: Option<PathBuf>,
    pub url: Option<String>,
    pub url_file: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
}

impl Data {
    pub fn given(&self) -> bool {
        self.names_database() || self.key_file.is_some()
    }

    pub fn names_database(&self) -> bool {
        self.dir.is_some() || self.url.is_some() || self.url_file.is_some()
    }

    /// The database and key of the installed service, unless the owner named another database.
    pub fn or_installed(self, sys: &Sys) -> Result<Self> {
        if self.names_database() {
            return Ok(self); // and no need to be root, who alone can read the settings
        }
        let Some(s) = Settings::load(sys)? else { return Ok(self) };
        let path = |key: &str| s.get(key).map(PathBuf::from);
        Ok(Self {
            dir: path("RHINOSERVE_DATA_DIR"),
            url: s.get("RHINOSERVE_DATABASE_URL").map(str::to_string),
            url_file: path("RHINOSERVE_DATABASE_URL_FILE"),
            key_file: self.key_file.or_else(|| path("RHINOSERVE_SECRET_KEY_FILE")),
        })
    }
}

/// `program` is the binary to install: the running one.
pub fn run(sys: &Sys, args: &Args, data: &Data, program: &Path) -> Result<()> {
    need_server(sys)?;
    let _lock = sys::lock(sys)?;
    let existing = Settings::load(sys)?;
    if args.from_serveit {
        check_machine(sys)?;
        return serveit::move_over(sys, args, program);
    }
    let settings = match &existing {
        Some(s) => s.clone(),
        None => new_settings(args, data)?,
    };
    if serveit::left_behind(sys, &settings.data_dir()) {
        bail!("this server runs serveit, the old name of Rhino Serve, and has data in {}. Run `rhinoserve install --from-serveit` to move it over with its apps.", serveit::DATA_DIR);
    }
    check_data_dir(sys, &settings.data_dir())?;
    check_machine(sys)?;
    check_ports(sys, &settings, false)?;
    swap::offer(sys, args.swap, args.no_swap, args.yes)?;
    prepare(sys, &settings)?;
    if existing.is_some() {
        say(format!("Kept your settings in {ENV_FILE}"));
        if args.bind.is_some() || args.proxy_bind.is_some() || args.dashboard_host.is_some() || data.given() {
            say(format!("The addresses, folder, key file or database you just gave were not applied. To change them, edit {ENV_FILE} and run `systemctl restart rhinoserve`."));
        }
    }
    place(sys, &settings, program, args.yes)?;
    say(summary(sys, &settings, std::io::stdout().is_terminal())?);
    Ok(())
}

/// The commands that change a server need one: root, Linux, systemd.
pub fn need_server(sys: &Sys) -> Result<()> {
    if cfg!(test) {
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        bail!("this command sets up a Linux server; on this computer, try `rhinoserve --dev serve`");
    }
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("this needs root: run it again with sudo");
    }
    if !sys.path("/run/systemd/system").is_dir() {
        bail!("systemd is not running this machine, and Rhino Serve needs it to run your apps (containers usually do not have it)");
    }
    Ok(())
}

// ---- checks ----

/// Stop on what cannot work, warn about what nobody has tried.
fn check_machine(sys: &Sys) -> Result<()> {
    let missing: Vec<&str> = ["git", "curl", "tar", "useradd", "systemd-run", "ss"].into_iter().filter(|t| !sys.has(t)).collect();
    if !missing.is_empty() {
        bail!("missing on this server: {}. Install with `apt-get update && apt-get install -y git curl tar passwd systemd iproute2 dbus`, then run this again", missing.join(", "));
    }
    if let Some(note) = for_private_repositories(sys.has("ssh"), knows_temporary_users(sys)) {
        say(note);
    }
    check_dbus(sys)?;
    // Apps are locked down with options that older versions ignore without a word.
    let version = sys.run("systemctl", &["--version"])?;
    let version: u32 = version.split_whitespace().nth(1).and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()).unwrap_or(0);
    if version < 247 {
        bail!("systemd {version} is too old to keep your apps apart from each other; 247 or newer is needed (Debian 12, Ubuntu 24.04 and later have it)");
    }
    let os = Settings::parse(&std::fs::read_to_string(sys.path("/etc/os-release")).unwrap_or_default());
    let (id, release) = (os.get("ID").unwrap_or("unknown"), os.get("VERSION_ID").unwrap_or(""));
    if !matches!((id, release), ("ubuntu", "24.04" | "26.04") | ("debian", "12" | "13")) {
        say(format!("Note: {} is not tested. Ubuntu 24.04 and 26.04 and Debian 12 and 13 are. Continuing.", os.get("PRETTY_NAME").unwrap_or(id)));
    }
    Ok(())
}

/// Private repositories are fetched over SSH by a temporary user, and `ssh` refuses to run for a user
/// it cannot look up. Everything else works without these.
fn for_private_repositories(ssh: bool, temporary_users: bool) -> Option<String> {
    let missing: Vec<&str> = [("openssh-client", ssh), ("libnss-systemd", temporary_users)].into_iter().filter(|(_, there)| !there).map(|(package, _)| package).collect();
    (!missing.is_empty()).then(|| format!("Note: missing on this server: {}. Only private repositories need this. Install with `apt-get update && apt-get install -y {}`. Continuing.", missing.join(", "), missing.join(" ")))
}

/// Is libnss-systemd there, which answers for users that exist only while something of theirs runs?
fn knows_temporary_users(sys: &Sys) -> bool {
    let folders = std::fs::read_dir(sys.path("/usr/lib")).into_iter().flatten().flatten().map(|e| e.path());
    folders.chain(["/usr/lib", "/usr/lib64"].map(|dir| sys.path(dir))).any(|dir| dir.join("libnss_systemd.so.2").exists())
}

pub const DBUS: &str = "/run/dbus/system_bus_socket";

/// The server waits for builds with `systemd-run --wait`, which needs D-Bus, and refuses to start
/// without it. A minimal Debian does not have it.
pub fn check_dbus(sys: &Sys) -> Result<()> {
    if !sys.path(DBUS).exists() {
        bail!("D-Bus is not running on this server ({DBUS} is missing), and Rhino Serve needs it to build and start your apps. Nothing was changed. Install it with `apt-get update && apt-get install -y dbus`, then run this again. If it is installed already, start it with `systemctl start dbus.socket`");
    }
    Ok(())
}

/// Not for data: closed to apps, part of the system, or folders of ours that are not data and that
/// uninstalling removes.
const NOT_FOR_DATA: [&str; 21] = [
    "/tmp", "/var/tmp", "/home", "/root", "/run", "/var/run", "/etc", "/usr", "/boot", "/dev", "/proc", "/sys", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32",
    OPT_DIR, "/var/lib/private", "/var/lib/rhinoserve-caddy",
];

pub fn check_data_dir(sys: &Sys, dir: &Path) -> Result<()> {
    let text = dir.to_str().context("the data directory must be valid UTF-8")?;
    if !dir.is_absolute() || text.contains(char::is_whitespace) || text.contains(['%', '"', '\\']) || dir.components().any(|c| c == std::path::Component::ParentDir) {
        bail!("the data directory must be a full path without spaces or special characters, not {text}");
    }
    // As given, and where it leads if there is a link in it.
    let bad = |dir: &Path| NOT_FOR_DATA.iter().any(|p| dir.starts_with(p) || Path::new(p).starts_with(dir));
    if dir.components().count() < 3 || bad(dir) || bad(&sys.resolve(dir)) {
        bail!("the data directory cannot be {text}: that is a folder of the system, one of Rhino Serve's folders for programs and settings, or one that apps cannot see (/tmp, /home, /root, /run). Use {} or a folder of its own on another disk", sys::DEFAULT_DATA_DIR);
    }
    Ok(())
}

/// (port, program) for everything that listens, from `ss -ltnpH`.
fn listeners(text: &str) -> Vec<(u16, String)> {
    text.lines()
        .filter_map(|l| {
            let port = l.split_whitespace().nth(3)?.rsplit_once(':')?.1.parse().ok()?;
            let name = l.split_once("((\"").and_then(|(_, r)| r.split('"').next()).unwrap_or("another program");
            Some((port, name.to_string()))
        })
        .collect()
}

/// Are the ports we need free, or held by ourselves? While moving from serveit, its ports count as ours.
pub fn check_ports(sys: &Sys, settings: &Settings, moving: bool) -> Result<()> {
    let listening = listeners(&sys.run("ss", &["-ltnpH"])?);
    let mut allowed: Vec<&str> = Vec::new();
    if moving {
        allowed.push("serveit");
    }
    if service::is_active(sys, SERVICE) {
        allowed.push("rhinoserve");
    }
    if service::is_active(sys, "rhinoserve-caddy.service") || (moving && service::is_active(sys, "serveit-caddy.service")) {
        allowed.push("caddy");
    }
    let taken = |port: u16| listening.iter().find(|(p, name)| *p == port && !allowed.contains(&name.as_str())).map(|(_, name)| name.clone());
    let mut problems = Vec::new();
    let mut needed = vec![(settings.bind()?.port(), "for its dashboard", "--bind 127.0.0.1:9000")];
    if let Some(proxy) = settings.proxy_bind()? {
        needed.push((proxy.port(), "to receive your apps' visitors", "--proxy-bind 0.0.0.0:8000"));
    }
    for (port, why, option) in needed {
        match taken(port).as_deref() {
            None => {}
            Some("rhinoserve") => problems.push(format!("Port {port} is used by a rhinoserve that was started by hand. Stop it first; the service takes over its data.")),
            Some(name) => problems.push(format!("Port {port} is used by {name}, and Rhino Serve needs it {why}. Stop it (for a service: `systemctl disable --now {name}`), or choose another port, for example {option}.")),
        }
    }
    if !problems.is_empty() {
        bail!("nothing was changed, because:\n  {}", problems.join("\n  "));
    }
    if let Some(name) = taken(443) {
        say(format!("Note: port 443 is used by {name}. That is fine for now, but turning on HTTPS will need it."));
    }
    Ok(())
}

// ---- settings and folders ----

pub fn new_settings(args: &Args, data: &Data) -> Result<Settings> {
    let mut vars = Vec::new();
    let mut set = |key: &str, value: Option<String>| vars.extend(value.map(|v| (key.to_string(), v)));
    set("RHINOSERVE_BIND", Some(args.bind.map_or("127.0.0.1:8080".into(), |a| a.to_string())));
    set("RHINOSERVE_PROXY_BIND", Some(args.proxy_bind.map_or("0.0.0.0:80".into(), |a| a.to_string())));
    let host = args.dashboard_host.as_deref().map(rhinoserve_core::util::normalize_domain).transpose().map_err(anyhow::Error::msg)?;
    set("RHINOSERVE_DASHBOARD_HOST", host);
    set("RHINOSERVE_DATA_DIR", data.dir.as_ref().map(|d| d.display().to_string()));
    set("RHINOSERVE_DATABASE_URL", data.url.clone());
    // The service runs in another folder, so a relative path would not be found.
    let url_file = data.url_file.as_ref().map(|f| f.canonicalize().with_context(|| format!("reading {}", f.display()))).transpose()?;
    set("RHINOSERVE_DATABASE_URL_FILE", url_file.map(|f| f.display().to_string()));
    // Created at the first start, so it does not have to be there.
    let key_file = data.key_file.as_ref().map(std::path::absolute).transpose()?;
    set("RHINOSERVE_SECRET_KEY_FILE", key_file.map(|f| f.display().to_string()));
    Ok(Settings(vars))
}

/// The folders, the settings file and the users of projects that are already there.
pub fn prepare(sys: &Sys, settings: &Settings) -> Result<()> {
    // Caddy and the apps run as other users and pass through these; the secrets inside are 0600.
    make_dir(&sys.path(CONFIG_DIR), 0o755)?;
    make_dir(&sys.path(OPT_DIR), 0o755)?;
    write_settings(sys, settings)?;
    let data = sys.path(settings.data_dir());
    // An existing one keeps its permissions: running apps go through it, and the server sets them
    // when it starts.
    if !data.exists() {
        make_dir(&data, 0o711)?;
        say(format!("Created {}", settings.data_dir().display()));
    }
    restore_project_users(sys, &settings.data_dir())
}

/// Write the settings file if there is none. It can hold a database password.
pub fn write_settings(sys: &Sys, settings: &Settings) -> Result<()> {
    let file = sys.path(ENV_FILE);
    if file.exists() {
        return Ok(std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?);
    }
    if settings.0.iter().any(|(k, v)| k.contains(char::is_whitespace) || v.contains(['\n', '\r', '\0'])) {
        bail!("a setting contains a line break, which the settings file cannot hold");
    }
    let text = format!(
        "# Settings of Rhino Serve. After a change: systemctl restart rhinoserve\n\
         # `rhinoserve serve --help` lists them all, each with its name for this file.\n{}",
        settings.lines()
    );
    write_file(&file, &text, 0o600)?;
    say(format!("Wrote the settings to {ENV_FILE}"));
    Ok(())
}

/// In a project's folder while its files change hands: every user id they may still have. Only root
/// can write there.
const HANDOVER: &str = ".changing-owner";

/// Projects whose files were kept when Rhino Serve was uninstalled need their users back, and the
/// same numeric ids, or they could not read their own files. If an id has gone to someone else in
/// the meantime, the project gets a new one and its files are handed over. What counts is who owns
/// the files, not whether the user exists: an earlier run may have been cut short in between.
fn restore_project_users(sys: &Sys, data_dir: &Path) -> Result<()> {
    let Ok(projects) = std::fs::read_dir(sys.path(data_dir).join("projects")) else { return Ok(()) };
    let users = || std::fs::read_to_string(sys.path("/etc/passwd"));
    let mut closed = false;
    for entry in projects {
        let entry = entry?;
        let Some(id) = entry.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else { continue };
        let user = rhinoserve_run::systemd::project_user(id);
        let Ok(home) = std::fs::symlink_metadata(entry.path().join("home")) else { continue };
        let is_new = rhinoserve_run::systemd::parse_passwd(&users()?, &user).is_none();
        if is_new {
            let path = data_dir.join("projects").join(id.to_string()).join("home");
            create_user(sys, &user, &path.to_string_lossy(), home.uid(), home.gid())?;
        }
        let (uid, _) = rhinoserve_run::systemd::parse_passwd(&users()?, &user).with_context(|| format!("user {user} was not created"))?;

        let owners = format!("{user}:{user}");
        let note = entry.path().join(HANDOVER);
        let mut ids: std::collections::BTreeSet<u32> = std::fs::read_to_string(&note).unwrap_or_default().lines().filter_map(|l| l.parse().ok()).collect();
        ids.extend([home.uid(), uid]);
        ids.remove(&0);
        if ids.len() > 1 {
            say(format!("Giving the files of project {id} to {user}"));
            // Ctrl-C would reach `chown` too.
            sys.hold_signals();
            write_file(&note, ids.iter().map(|id| format!("{id}\n")).collect::<String>(), 0o600)?;
            // Keeps whoever has an old id now out while this runs.
            make_dir(&sys.path(data_dir), 0o700)?;
            closed = true;
            for old in ids.iter().filter(|id| **id != uid) {
                // `-h` changes links themselves, and -R does not follow them.
                sys.run("chown", &["-Rh", &format!("--from={old}"), &owners, &entry.path().to_string_lossy()])?;
            }
            std::fs::remove_file(&note)?;
        } else if is_new && home.uid() == 0 {
            sys.run("chown", &["-h", &owners, &entry.path().join("home").to_string_lossy()])?;
        }
        if is_new {
            say(format!("Brought back {user}, the user of project {id}"));
        }
    }
    if closed {
        // As the server sets it when it starts; one that is running already would not do it again.
        make_dir(&sys.path(data_dir), 0o711)?;
    }
    Ok(())
}

/// Create a project's user, with these ids if nobody else has them.
fn create_user(sys: &Sys, user: &str, home: &str, uid: u32, gid: u32) -> Result<()> {
    let passwd = std::fs::read_to_string(sys.path("/etc/passwd"))?;
    let group = std::fs::read_to_string(sys.path("/etc/group"))?;
    let id_taken = |text: &str, id: u32| text.lines().any(|l| l.split(':').nth(2) == Some(&id.to_string()));
    // Left by a run that was cut short between the two commands below.
    let own_group = group.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f[0] == user).and_then(|f| f.get(2)?.parse::<u32>().ok());
    let (uid_text, gid_text) = (uid.to_string(), gid.to_string());
    let mut args = vec!["--system", "--no-create-home", "--home-dir", home, "--shell", "/usr/sbin/nologin"];
    if uid != 0 && !id_taken(&passwd, uid) && own_group.map_or(!id_taken(&group, gid), |own| own == gid) {
        if own_group.is_none() {
            sys.run("groupadd", &["--system", "--gid", &gid_text, user])?;
        }
        args.extend(["--uid", &uid_text, "--gid", &gid_text]);
    } else if own_group.is_some() {
        args.extend(["--gid", user]);
    } else {
        args.push("--user-group");
    }
    args.push(user);
    sys.run("useradd", &args).map(drop)
}

// ---- the program ----

/// Put this program in place and make sure the service runs it.
fn place(sys: &Sys, settings: &Settings, me: &Path, yes: bool) -> Result<()> {
    service::recover(sys, settings, yes)?;
    let this = Release::of(sys, me)?;
    let (bin, unit) = (sys.path(BIN), sys.path(UNIT));
    let unit_text = std::fs::read_to_string(&unit).ok();
    if unit_text.is_some() && same_contents(me, &bin) {
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        if unit_text.as_deref() != Some(&this.unit) {
            write_file(&unit, &this.unit, 0o644)?;
            sys.run("systemctl", &["daemon-reload"])?;
            say("Updated the service's unit file");
        } else if service::is_active(sys, SERVICE) {
            sys.run("systemctl", &["enable", "--quiet", SERVICE])?;
            say(format!("Rhino Serve {} is already installed and running; it was not restarted.", this.version));
            return Ok(());
        }
        return service::start(sys, &service::local_url(settings)?).context("Rhino Serve did not start");
    }
    service::check_schema(sys, settings, &this, yes)?;
    service::put_in_place(sys, settings, me, &this, None)
}

// ---- what to do next ----

/// How the owner gets their first account, while there is none. The link is a secret, and what does not
/// go to a terminal can end up in a log, for example of the tool that sets the server up.
fn first_sign_in(sys: &Sys, settings: &Settings, terminal: bool) -> Result<Option<String>> {
    let db = match (settings.get("RHINOSERVE_DATABASE_URL"), settings.get("RHINOSERVE_DATABASE_URL_FILE")) {
        (Some(url), _) => Db::connect(url),
        (None, Some(file)) => crate::database_url(None, Some(Path::new(file))).and_then(|url| Db::connect(&url.unwrap_or_default())),
        (None, None) => Db::open(&sys.path(settings.data_dir()).join("rhinoserve.db")),
    }?;
    Ok(match db.user_count()? {
        0 if terminal => Some(owner::setup_link(&db, settings.bind()?)?),
        0 => Some("Next, make your account in the browser. Run this in a terminal on the server to get a private link:\n  sudo rhinoserve setup-link".into()),
        _ => None,
    })
}

/// This server's address as other machines see it, as far as it knows. Sends nothing.
fn own_address() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map_or_else(|_| "your-server".into(), |a| a.ip().to_string())
}

/// `terminal`: is this going to be read there, and not kept anywhere?
pub fn summary(sys: &Sys, settings: &Settings, terminal: bool) -> Result<String> {
    let bind = settings.bind()?;
    let port = bind.port();
    let address = own_address();
    let dashboard = if bind.ip().is_loopback() {
        format!(
            "Dashboard: only this server can open it, because it has no HTTPS yet. From your computer, run\n  ssh -L {port}:127.0.0.1:{port} root@{address}\nand open http://127.0.0.1:{port}"
        )
    } else {
        let host = if bind.ip().is_unspecified() { address } else { bind.ip().to_string() };
        format!("Dashboard: http://{host}:{port}\nThis address has no HTTPS yet: what you type there, including your password, can be read on the way.")
    };
    let next = match first_sign_in(sys, settings, terminal) {
        Ok(first) => first.unwrap_or(dashboard),
        Err(e) => format!("{dashboard}\n\nNo link for making your account could be made: {e:#}\nTo try again, run: sudo rhinoserve setup-link"),
    };
    let mut ports: Vec<u16> = settings.proxy_bind()?.map(|a| a.port()).into_iter().chain([443]).collect();
    if !bind.ip().is_loopback() {
        ports.push(port);
    }
    let rules: String = ports.iter().map(|p| format!("\n  ufw allow {p}/tcp")).collect();
    Ok(format!(
        "\nRhino Serve {} is running.\n\n{next}\n\nFirewall: nothing was changed. Visitors need these ports; with ufw:{rules}\nIf your provider has a firewall or security group of its own, open them there too.",
        env!("CARGO_PKG_VERSION")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Server;
    use crate::uninstall;
    use rhinoserve_core::db;

    const DB: &str = "/srv/rhinoserve/rhinoserve.db";

    fn args() -> Args {
        Args { no_swap: true, ..Default::default() }
    }

    /// Version 1, whose server creates its database when it starts.
    fn version_1(s: &Server) -> PathBuf {
        if !s.exists("/empty.db") {
            Db::open(&s.path("/empty.db")).unwrap();
        }
        s.program("1.0.0", db::schema_versions(), "[ -e $R/srv/rhinoserve/rhinoserve.db ] || cp $R/empty.db $R/srv/rhinoserve/rhinoserve.db")
    }

    fn restarts(s: &Server) -> usize {
        s.calls("systemctl").iter().filter(|c| c.starts_with("restart")).count()
    }

    #[test]
    fn a_fresh_server_gets_a_running_service_and_running_it_again_changes_nothing() {
        let s = Server::new();
        let v1 = version_1(&s);
        run(&s.sys, &args(), &Data::default(), &v1).unwrap();
        assert!(s.active(SERVICE) && s.exists("/enabled/rhinoserve.service"));
        let modes = [BIN, UNIT, CONFIG_DIR, ENV_FILE, OPT_DIR, "/srv/rhinoserve"].map(|p| s.mode(p));
        assert_eq!(modes, [0o755, 0o644, 0o755, 0o600, 0o755, 0o711]);
        let settings = Settings::load(&s.sys).unwrap().unwrap();
        assert_eq!((settings.bind().unwrap().to_string(), settings.proxy_bind().unwrap().unwrap().to_string()), ("127.0.0.1:8080".into(), "0.0.0.0:80".into()));

        // The owner's settings win over options given later, and a healthy service is left alone.
        s.write(ENV_FILE, "RHINOSERVE_BIND=127.0.0.1:9000\n");
        s.write("/ss", "LISTEN 0 4096 127.0.0.1:9000 0.0.0.0:* users:((\"rhinoserve\",pid=42,fd=9))\n");
        let other = Args { bind: Some("0.0.0.0:1234".parse().unwrap()), ..args() };
        run(&s.sys, &other, &Data::default(), &v1).unwrap();
        assert_eq!(s.read(ENV_FILE), "RHINOSERVE_BIND=127.0.0.1:9000\n");
        assert_eq!(s.mode(ENV_FILE), 0o600, "closed again if it was open");
        assert_eq!(restarts(&s), 1);

        // A stopped service is started, and a changed unit is put right.
        std::fs::remove_file(s.path("/active/rhinoserve.service")).unwrap();
        s.write("/ss", "");
        run(&s.sys, &args(), &Data::default(), &v1).unwrap();
        s.write(UNIT, "something else");
        run(&s.sys, &args(), &Data::default(), &v1).unwrap();
        assert_eq!(restarts(&s), 3);
        assert!(s.read(UNIT).contains("1.0.0"));
    }

    #[test]
    fn a_busy_port_is_explained_before_anything_is_changed() {
        let s = Server::new();
        s.write("/ss", "LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:((\"nginx\",pid=7,fd=6),(\"nginx\",pid=8,fd=6))\nLISTEN 0 1 [::]:8080 [::]:* users:((\"rhinoserve\",pid=9,fd=6))\n");
        let err = run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap_err().to_string();
        assert!(err.contains("Port 80 is used by nginx") && err.contains("disable --now nginx") && err.contains("--proxy-bind"), "{err}");
        assert!(err.contains("Port 8080 is used by a rhinoserve that was started by hand"), "{err}");
        assert!(!s.exists(BIN) && !s.exists(ENV_FILE) && !s.exists("/srv/rhinoserve"));
        // Another address avoids it.
        let elsewhere = Args { proxy_bind: Some("0.0.0.0:8000".parse().unwrap()), bind: Some("127.0.0.1:9000".parse().unwrap()), ..args() };
        run(&s.sys, &elsewhere, &Data::default(), &version_1(&s)).unwrap();
    }

    #[test]
    fn a_first_start_that_fails_says_why_and_can_be_repeated() {
        let s = Server::new();
        let err = run(&s.sys, &args(), &Data::default(), &s.program("1.0.0", db::schema_versions(), "exit 1")).unwrap_err().to_string();
        assert!(err.contains("the last thing it logged") && err.contains("run the same command again") && err.contains("It is stopped and off"), "{err}");
        assert!(!s.active(SERVICE) && !s.exists("/enabled/rhinoserve.service"), "it does not start at the next boot either");
        // The same program once more: it is in place already, which takes another way through.
        run(&s.sys, &args(), &Data::default(), &s.program("1.0.0", db::schema_versions(), "exit 1")).unwrap_err();
        assert!(!s.active(SERVICE) && !s.exists("/enabled/rhinoserve.service"));
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert!(s.active(SERVICE));
    }

    #[test]
    fn data_goes_only_where_apps_can_reach_it() {
        let s = Server::new();
        for good in ["/srv/rhinoserve", "/data/apps/rhinoserve", "/mnt/disk", "/var/lib/rhinoserve", "/opt/rhinoserve-data", "/opt/serveit/data"] {
            assert!(check_data_dir(&s.sys, Path::new(good)).is_ok(), "{good}");
        }
        for bad in ["relative/dir", "/srv", "/", "/home/me/data", "/tmp/x", "/root/data", "/srv/has space", "/srv/../etc/x", "/srv/50%"] {
            assert!(check_data_dir(&s.sys, Path::new(bad)).is_err(), "{bad}");
        }
        // Folders that uninstalling removes, that hold them, or that belong to the system.
        for bad in ["/opt/rhinoserve", "/opt/rhinoserve/data", "/etc/rhinoserve", "/etc/rhinoserve/data", "/etc/x", "/usr/local", "/usr/share/x", "/var/lib", "/var/lib/private/x", "/var/lib/rhinoserve-caddy/x", "/boot/x", "/proc/1", "/lib/x"] {
            assert!(check_data_dir(&s.sys, Path::new(bad)).is_err(), "{bad}");
        }
        // Nor by way of a link.
        std::fs::create_dir_all(s.path("/opt/rhinoserve")).unwrap();
        std::os::unix::fs::symlink(s.path("/opt/rhinoserve"), s.path("/srv/apps")).unwrap();
        assert!(check_data_dir(&s.sys, Path::new("/srv/apps")).is_err() && check_data_dir(&s.sys, Path::new("/srv/apps/data")).is_err());
    }

    #[test]
    fn serveits_data_is_pointed_out_instead_of_starting_empty() {
        let s = Server::new();
        s.write("/srv/serveit/serveit.db", "");
        let err = run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap_err().to_string();
        assert!(err.contains("--from-serveit"), "{err}");
        assert!(!s.exists("/srv/rhinoserve") && !s.exists(ENV_FILE));
    }

    /// Installed, with an app of project 1 running, Caddy, and its certificates.
    fn in_use() -> Server {
        let s = Server::new();
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        Db::open(&s.path(DB)).unwrap().create_user("owner", "hash").unwrap();
        for file in ["/active/rhinoserve-7.service", "/active/rhinoserve-1.slice", "/active/rhinoserve.slice", "/active/rhinoserve-caddy.service", "/etc/systemd/system/rhinoserve-caddy.service", "/opt/rhinoserve/caddy", "/var/lib/private/rhinoserve-caddy/key", "/srv/rhinoserve/projects/1/home/file", "/srv/rhinoserve/previous/rhinoserve"] {
            s.write(file, "");
        }
        s.write("/etc/passwd", "root:x:0:0::/root:/bin/sh\nsv-1:x:990:990::/srv/rhinoserve/projects/1/home:/x\nsv-2:x:991:991::/home/sv-2:/bin/sh\n");
        s
    }

    #[test]
    fn uninstalling_leaves_only_the_data_and_installing_again_brings_everything_back() {
        let s = in_use();
        s.write("/rhinoserve.swap", "");
        s.write("/etc/fstab", "/rhinoserve.swap none swap sw,nofail 0 0\n");
        s.write("/usr/local/bin/.rhinoserve.next", "from an update that was cut short");
        uninstall::run(&s.sys, &uninstall::Args { delete_data: false, yes: true }).unwrap();
        assert!(!s.exists("/usr/local/bin/.rhinoserve.next"));
        assert!(!s.exists("/rhinoserve.swap") && s.read("/fstab-at-last-reload").is_empty(), "systemd makes a unit of the swap file until it reads the boot table again");
        for gone in [BIN, UNIT, "/etc/systemd/system/rhinoserve-caddy.service", OPT_DIR, "/srv/rhinoserve/previous", "/active/rhinoserve.service", "/active/rhinoserve-7.service", "/active/rhinoserve-1.slice", "/active/rhinoserve.slice", "/active/rhinoserve-caddy.service"] {
            assert!(!s.exists(gone), "{gone}");
        }
        assert_eq!(s.calls("userdel"), ["sv-1"], "sv-2 has nothing to do with us");
        assert!(s.exists(DB) && s.exists(ENV_FILE) && s.exists("/var/lib/private/rhinoserve-caddy/key"));
        assert_eq!(s.mode("/srv/rhinoserve"), 0o700, "the ids of the removed users may go to someone else");

        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        let me = std::fs::metadata(s.path(DB)).unwrap();
        assert_eq!(s.calls("groupadd"), [format!("--system --gid {} sv-1", me.gid())], "with the ids its files have");
        assert!(s.calls("useradd").last().unwrap().ends_with(&format!("--home-dir /srv/rhinoserve/projects/1/home --shell /usr/sbin/nologin --uid {} --gid {} sv-1", me.uid(), me.gid())));
        assert!(s.calls("chown").is_empty(), "so no file changes hands");
        assert_eq!(Db::open(&s.path(DB)).unwrap().user_count().unwrap(), 1);
    }

    #[test]
    fn a_project_whose_old_id_was_given_away_gets_a_new_one_and_its_files() {
        let s = in_use();
        uninstall::run(&s.sys, &uninstall::Args { delete_data: false, yes: true }).unwrap();
        let me = std::fs::metadata(s.path(DB)).unwrap();
        s.write("/etc/passwd", &format!("postgres:x:{}:5::/var/lib/postgresql:/x\n", me.uid()));
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert!(s.calls("useradd").last().unwrap().ends_with("--user-group sv-1"));
        let chown = s.calls("chown");
        assert!(chown.len() == 1 && chown[0].starts_with(&format!("-Rh --from={} sv-1:sv-1 ", me.uid())), "{chown:?}");
        assert!(!s.exists("/srv/rhinoserve/projects/1/.changing-owner"));
        assert_eq!(s.mode("/srv/rhinoserve"), 0o711, "open again for the apps");
    }

    #[test]
    fn handing_over_files_that_was_cut_short_is_finished_by_the_next_install() {
        let s = in_use();
        uninstall::run(&s.sys, &uninstall::Args { delete_data: false, yes: true }).unwrap();
        let me = std::fs::metadata(s.path(DB)).unwrap();
        s.write("/etc/passwd", &format!("postgres:x:{}:5::/var/lib/postgresql:/x\n", me.uid()));
        s.write("/fail/chown", "");
        assert!(run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap_err().to_string().contains("chown"));
        assert_eq!(s.mode("/srv/rhinoserve"), 0o700, "closed to whoever has the old id while some files still have it");
        std::fs::remove_file(s.path("/fail/chown")).unwrap();

        // The user is there now, but the files are not all theirs.
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        let chown = s.calls("chown");
        assert!(chown.len() == 2 && chown[1] == chown[0], "{chown:?}");
        assert_eq!(s.calls("useradd").iter().filter(|c| c.ends_with("sv-1")).count(), 1);

        // Cut short after the home folder changed hands, with files left that have not: the note
        // says whose they were.
        s.write("/etc/passwd", &format!("sv-1:x:{}:{}::/srv/rhinoserve/projects/1/home:/x\n", me.uid(), me.gid()));
        s.write("/srv/rhinoserve/projects/1/.changing-owner", &format!("4242\n{}\n", me.uid()));
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert!(s.calls("chown").last().unwrap().starts_with("-Rh --from=4242 sv-1:sv-1 "));
        // Done: another install leaves the files alone.
        let count = s.calls("chown").len();
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert_eq!(s.calls("chown").len(), count);
    }

    #[test]
    fn a_group_left_by_an_install_that_was_cut_short_is_not_in_the_way() {
        let s = in_use();
        uninstall::run(&s.sys, &uninstall::Args { delete_data: false, yes: true }).unwrap();
        let me = std::fs::metadata(s.path(DB)).unwrap();
        // `groupadd` had run, `useradd` had not.
        s.write("/etc/group", &format!("root:x:0:\nsv-1:x:{}:\n", me.gid()));
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert!(s.read("/etc/passwd").contains(&format!("sv-1:x:{}:{}:", me.uid(), me.gid())) && s.calls("groupadd").is_empty());
        // And with a group of another number.
        s.write("/etc/passwd", "root:x:0:0::/root:/bin/sh\n");
        s.write("/etc/group", "root:x:0:\nsv-1:x:4242:\n");
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert!(s.calls("useradd").last().unwrap().ends_with("--gid sv-1 sv-1"));
    }

    #[test]
    fn deleting_the_data_needs_a_yes_and_only_deletes_what_is_ours() {
        let s = in_use();
        let all = uninstall::Args { delete_data: true, yes: false };
        let err = uninstall::run(&s.sys, &all).unwrap_err().to_string();
        assert!(err.contains("--yes") && s.exists(DB) && s.active(SERVICE), "{err}");
        // A settings file that names somebody else's folder.
        s.write("/var/important/file", "x");
        s.write(ENV_FILE, "RHINOSERVE_DATA_DIR=/var/important\n");
        let yes = uninstall::Args { delete_data: true, yes: true };
        assert!(uninstall::run(&s.sys, &yes).unwrap_err().to_string().contains("does not look like"));
        assert!(s.exists("/var/important/file") && s.active(SERVICE));

        s.write(ENV_FILE, "");
        uninstall::run(&s.sys, &yes).unwrap();
        for gone in ["/srv/rhinoserve", CONFIG_DIR, OPT_DIR, BIN, UNIT, "/var/lib/private/rhinoserve-caddy"] {
            assert!(!s.exists(gone), "{gone}");
        }
        assert!(s.exists("/var/important/file"));
    }

    const KEEP: uninstall::Args = uninstall::Args { delete_data: false, yes: true };
    const DELETE: uninstall::Args = uninstall::Args { delete_data: true, yes: true };

    #[test]
    fn uninstalling_never_deletes_data_that_is_in_a_folder_of_ours() {
        for dir in ["/opt/rhinoserve", "/opt/rhinoserve/data"] {
            let s = Server::new();
            let data = Data { dir: Some(dir.into()), ..Default::default() };
            let err = run(&s.sys, &args(), &data, &version_1(&s)).unwrap_err().to_string();
            assert!(err.contains("the data directory cannot be") && !s.exists(ENV_FILE) && !s.exists(BIN), "{err}");

            // Somebody wrote it into the settings by hand.
            s.write(ENV_FILE, &format!("RHINOSERVE_DATA_DIR={dir}\n"));
            s.write(BIN, "");
            s.write("/opt/rhinoserve/caddy", "the program");
            Db::open(&s.path(&format!("{dir}/rhinoserve.db"))).unwrap().create_user("owner", "hash").unwrap();
            uninstall::run(&s.sys, &KEEP).unwrap();
            assert_eq!(Db::open(&s.path(&format!("{dir}/rhinoserve.db"))).unwrap().user_count().unwrap(), 1);
            assert!(!s.exists("/opt/rhinoserve/caddy") && !s.exists(BIN));
        }
    }

    #[test]
    fn data_behind_a_link_is_deleted_and_not_only_the_link() {
        let s = in_use();
        std::fs::create_dir_all(s.path("/mnt")).unwrap();
        std::fs::rename(s.path("/srv/rhinoserve"), s.path("/mnt/rhinoserve")).unwrap();
        std::os::unix::fs::symlink(s.path("/mnt/rhinoserve"), s.path("/srv/rhinoserve")).unwrap();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(!s.exists("/mnt/rhinoserve") && !s.exists("/srv/rhinoserve") && s.exists("/mnt"));
        drop(s);

        // A link inside the folder: nothing can be said about what it leads to.
        let s = in_use();
        std::fs::create_dir_all(s.path("/mnt")).unwrap();
        std::fs::rename(s.path("/srv/rhinoserve/projects"), s.path("/mnt/photos")).unwrap();
        std::os::unix::fs::symlink(s.path("/mnt/photos"), s.path("/srv/rhinoserve/projects")).unwrap();
        let err = uninstall::run(&s.sys, &DELETE).unwrap_err().to_string();
        assert!(err.contains("is a link to") && err.contains("nothing was deleted"), "{err}");
        assert!(s.exists(DB) && s.active(SERVICE) && s.exists("/mnt/photos/1/home/file"));
    }

    #[test]
    fn a_deletion_that_failed_is_not_called_done_and_the_next_one_finds_the_data_again() {
        let s = Server::new();
        version_1(&s);
        let program = s.program("1.0.0", db::schema_versions(), "[ -e $R/data/rhino/serve/rhinoserve.db ] || cp $R/empty.db $R/data/rhino/serve/rhinoserve.db");
        run(&s.sys, &args(), &Data { dir: Some("/data/rhino/serve".into()), ..Default::default() }, &program).unwrap();
        let home = "/data/rhino/serve/projects/1/home";
        s.write(&format!("{home}/file"), "x");
        s.write("/var/lib/private/rhinoserve-caddy/key", "");
        let lock = |mode| std::fs::set_permissions(s.path(home), std::fs::Permissions::from_mode(mode)).unwrap();
        // One folder that cannot be emptied this time. (Root could; then there is nothing to test.)
        lock(0o500);
        if std::fs::write(s.path(&format!("{home}/probe")), "").is_ok() {
            return;
        }
        let err = uninstall::run(&s.sys, &DELETE).unwrap_err().to_string();
        assert!(err.contains("/data/rhino/serve") && err.contains("--delete-data` again"), "{err}");
        assert!(s.exists(ENV_FILE) && s.exists(BIN), "the settings say where the data is");
        lock(0o700);
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(!s.exists("/data/rhino/serve") && !s.exists(CONFIG_DIR) && !s.exists(BIN));
    }

    #[test]
    fn files_that_are_not_ours_survive_the_deletion_of_the_data() {
        let s = in_use();
        s.write("/srv/rhinoserve/photos/cat.jpg", "cat");
        s.write("/srv/rhinoserve/rhinoserve.db.my-backup", "backup");
        s.write("/etc/rhinoserve/ca.crt", "certificate");
        s.write("/opt/rhinoserve/notes", "notes");
        uninstall::run(&s.sys, &DELETE).unwrap();
        for kept in ["/srv/rhinoserve/photos/cat.jpg", "/srv/rhinoserve/rhinoserve.db.my-backup", "/etc/rhinoserve/ca.crt", "/opt/rhinoserve/notes"] {
            assert!(s.exists(kept), "{kept}");
        }
        for gone in [DB, "/srv/rhinoserve/projects", "/srv/rhinoserve/previous", ENV_FILE, "/opt/rhinoserve/caddy", BIN] {
            assert!(!s.exists(gone), "{gone}");
        }
    }

    /// Node, Python and Go are installed there by a user of their own, for all projects.
    #[test]
    fn the_shared_tools_and_their_user_go_and_what_a_link_in_there_leads_to_stays() {
        let s = in_use();
        s.write("/opt/rhinoserve/tools/node-22/bin/node", "node");
        s.write("/home/owner/file", "not ours");
        for (link, to) in [("/opt/rhinoserve/tools/node-22/folder", "/home/owner"), ("/opt/rhinoserve/tools/file", "/home/owner/file")] {
            std::os::unix::fs::symlink(s.path(to), s.path(link)).unwrap();
        }
        s.write("/etc/passwd", "root:x:0:0::/root:/bin/sh\nrhinoserve-tools:x:992:992::/nonexistent:/x\n");
        uninstall::run(&s.sys, &KEEP).unwrap();
        assert!(!s.exists(OPT_DIR) && s.read("/home/owner/file") == "not ours");
        assert_eq!(s.calls("userdel"), ["rhinoserve-tools"]);
    }

    #[test]
    fn what_starts_while_the_question_is_open_is_stopped_as_well() {
        let s = in_use();
        s.write("/late-unit", "rhinoserve-build-8.service");
        uninstall::run(&s.sys, &KEEP).unwrap();
        assert!(!s.active("rhinoserve-build-8.service") && !s.active("rhinoserve-7.service"));
    }

    #[test]
    fn what_is_left_of_a_unit_whose_file_is_gone_is_removed_and_does_not_stop_the_uninstall() {
        let s = in_use();
        const LINK: &str = "/etc/systemd/system/multi-user.target.wants/rhinoserve-caddy.service";
        std::fs::remove_file(s.path("/active/rhinoserve-caddy.service")).unwrap();
        std::fs::remove_file(s.path("/etc/systemd/system/rhinoserve-caddy.service")).unwrap();
        std::fs::create_dir_all(s.path(LINK).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(s.path("/etc/systemd/system/rhinoserve-caddy.service"), s.path(LINK)).unwrap();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(!s.active("rhinoserve-7.service") && !s.exists(DB) && !s.exists(BIN));
        assert!(s.path(LINK).symlink_metadata().is_err(), "or systemd goes on listing it");
    }

    #[test]
    fn nothing_is_deleted_under_something_that_may_still_be_running() {
        let s = in_use();
        s.write("/fail/userdel", "");
        let err = uninstall::run(&s.sys, &DELETE).unwrap_err().to_string();
        assert!(err.contains("sv-1") && s.exists(DB) && s.exists("/srv/rhinoserve/projects/1/home/file") && s.exists(ENV_FILE), "{err}");
    }

    #[test]
    fn the_key_to_data_that_stays_stays_too() {
        const KEY: &str = "/etc/rhinoserve/secret.key";
        let s = in_use();
        s.write(KEY, "the key");
        s.write(ENV_FILE, "RHINOSERVE_DATABASE_URL=postgres://u:p@h/db\n");
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert_eq!(s.read(KEY), "the key", "PostgreSQL still has what only this key opens");
        assert!(!s.exists(ENV_FILE) && !s.exists("/srv/rhinoserve"));
        drop(s);

        // With SQLite the data is gone, and so is its key. If the data stays, so does the key.
        for (how, stays) in [(DELETE, false), (KEEP, true)] {
            let s = in_use();
            s.write(KEY, "the key");
            uninstall::run(&s.sys, &how).unwrap();
            assert_eq!((s.exists(KEY), s.exists(DB)), (stays, stays));
        }
    }

    #[test]
    fn the_setup_link_is_printed_in_a_terminal_only_and_only_until_there_is_an_account() {
        let s = Server::new();
        run(&s.sys, &Args { bind: Some("127.0.0.1:9000".parse().unwrap()), ..args() }, &Data::default(), &version_1(&s)).unwrap();
        let (db, settings) = (Db::open(&s.path(DB)).unwrap(), Settings::load(&s.sys).unwrap().unwrap());
        let text = summary(&s.sys, &settings, true).unwrap();
        let code = text.split("http://localhost:9000/setup#").nth(1).unwrap().split_whitespace().next().unwrap();
        let works = || db.setup_link_fits(&rhinoserve_core::auth::sha256_hex(code)).unwrap();
        assert!(works() && text.matches("ssh -L").count() == 1, "{text}");
        let text = summary(&s.sys, &settings, false).unwrap();
        assert!(!text.contains("/setup#") && text.contains("sudo rhinoserve setup-link") && works(), "{text}");
        db.create_user("owner", "hash").unwrap();
        for terminal in [true, false] {
            let text = summary(&s.sys, &settings, terminal).unwrap();
            assert!(!text.contains("setup") && text.contains("Dashboard: "), "{text}");
        }
    }

    /// A data disk that is not mounted looks the same as data that is gone.
    #[test]
    fn without_a_database_the_key_stays_and_an_uninstall_that_was_cut_short_still_ends() {
        const KEY: &str = "/etc/rhinoserve/secret.key";
        let mut s = in_use();
        s.write(KEY, "the key");
        std::fs::rename(s.path("/srv/rhinoserve"), s.path("/disk")).unwrap();
        std::fs::create_dir(s.path("/srv/rhinoserve")).unwrap();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(s.read(KEY) == "the key" && s.exists("/disk/rhinoserve.db"));
        assert!(!s.exists(ENV_FILE) && !s.exists(BIN), "the rest is gone");

        std::fs::rename(s.path("/disk"), s.path("/srv/rhinoserve")).unwrap();
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        s.film_files();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(!s.exists(KEY) && !s.exists(DB));
        let mut cut_after_the_data = 0;
        for moment in s.moments() {
            s.power_cut_at(&moment);
            let (database, key) = (s.exists(DB), s.exists(KEY));
            uninstall::run(&s.sys, &DELETE).unwrap_or_else(|e| panic!("{}: {e:#}", moment.display()));
            assert!(!s.exists(DB) && !s.exists(ENV_FILE) && !s.exists(BIN), "{}", moment.display());
            assert_eq!(s.exists(KEY), key && !database, "{}", moment.display());
            cut_after_the_data += usize::from(key && !database);
        }
        assert!(cut_after_the_data > 0);
    }

    #[test]
    fn a_server_without_d_bus_is_told_what_to_install_before_anything_is_changed() {
        let s = Server::new();
        std::fs::remove_file(s.path(DBUS)).unwrap();
        let err = run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap_err().to_string();
        assert!(err.contains("install -y dbus") && err.contains("Nothing was changed"), "{err}");
        assert!(!s.exists(BIN) && !s.exists(UNIT) && !s.exists(ENV_FILE) && !s.exists("/srv/rhinoserve"));
    }

    #[test]
    fn what_only_private_repositories_need_is_named_and_does_not_stop_the_install() {
        let s = Server::new();
        assert!(!knows_temporary_users(&s.sys));
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        assert!(s.active(SERVICE));
        s.write("/usr/lib/x86_64-linux-gnu/libnss_systemd.so.2", "");
        assert!(knows_temporary_users(&s.sys));

        for (ssh, users, packages) in [(false, false, "openssh-client libnss-systemd"), (true, false, "libnss-systemd"), (false, true, "openssh-client")] {
            let note = for_private_repositories(ssh, users).unwrap();
            assert!(note.contains(&format!("apt-get install -y {packages}`")), "{note}");
        }
        assert_eq!(for_private_repositories(true, true), None);
    }

    /// `user` and `key` change a database and the key that belongs to it. They have to be the ones that
    /// the service uses.
    #[test]
    fn the_owners_commands_use_the_database_and_key_of_the_service() {
        let s = Server::new();
        let given = Data { dir: Some("/data/rhino".into()), key_file: Some("/data/keys/rhino.key".into()), ..Default::default() };
        prepare(&s.sys, &new_settings(&args(), &given).unwrap()).unwrap();
        let (dir, key) = (Some(PathBuf::from("/data/rhino")), Some(PathBuf::from("/data/keys/rhino.key")));
        let found = Data::default().or_installed(&s.sys).unwrap();
        assert_eq!((&found.dir, &found.key_file, found.url), (&dir, &key, None));
        // Another key for the same database, for example to see whether it fits.
        let found = Data { key_file: Some("/other.key".into()), ..Default::default() }.or_installed(&s.sys).unwrap();
        assert_eq!((found.dir, found.key_file), (dir, Some("/other.key".into())));
        // A database the owner named, for example a backup, is not mixed with the service's settings.
        let found = Data { dir: Some("/backup".into()), ..Default::default() }.or_installed(&s.sys).unwrap();
        assert_eq!((found.dir, found.key_file), (Some("/backup".into()), None));
        std::fs::remove_file(s.path(ENV_FILE)).unwrap();
        assert!(!Data::default().or_installed(&s.sys).unwrap().given(), "nothing is installed");
    }

    /// The settings that name the PostgreSQL database go with the first uninstall. The next one, of a
    /// server that has nothing to do with it, must still not take the key.
    #[test]
    fn a_key_that_was_kept_for_postgresql_is_kept_by_every_later_uninstall() {
        const KEY: &str = "/etc/rhinoserve/secret.key";
        let s = in_use();
        s.write(KEY, "the key");
        let replaced = format!("{KEY}.replaced-1798761600-ab12"); // by `key import`
        s.write(&replaced, "an older key");
        s.write(ENV_FILE, "RHINOSERVE_DATABASE_URL=postgres://u:p@h/db\n");
        let program = s.path("/program");
        std::fs::copy(s.path(BIN), &program).unwrap();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(s.read(KEY) == "the key" && !s.exists(ENV_FILE));
        // Cut short just before the program was deleted, and run again.
        std::fs::copy(&program, s.path(BIN)).unwrap();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert_eq!(s.read(KEY), "the key");
        // A fresh server on SQLite, removed as well.
        run(&s.sys, &args(), &Data::default(), &version_1(&s)).unwrap();
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(s.read(KEY) == "the key" && s.exists(&replaced) && !s.exists(DB) && !s.exists(ENV_FILE));
        let note = s.read("/etc/rhinoserve/secret.key.note");
        assert!(note.contains("PostgreSQL") && !note.contains("u:p"), "whoever finds the key later learns what it is for: {note}");
    }

    #[test]
    fn the_keys_go_with_the_database_they_belong_to_and_stay_with_it() {
        const KEYS: [&str; 3] = ["/etc/rhinoserve/secret.key", "/etc/rhinoserve/secret.key.replaced-1798761600-ab12", "/etc/rhinoserve/.secret-key-0123456789abcdef"];
        for delete_data in [false, true] {
            let s = in_use();
            KEYS.iter().for_each(|k| s.write(k, "a key"));
            uninstall::run(&s.sys, &uninstall::Args { delete_data, yes: true }).unwrap();
            assert_eq!(s.exists(DB), !delete_data);
            KEYS.iter().for_each(|k| assert_eq!(s.exists(k), !delete_data, "{k}"));
            assert_eq!(s.exists("/etc/rhinoserve"), !delete_data);
        }
        // One that the owner keeps in a place of their own is not ours to delete.
        let s = in_use();
        s.write("/root/rhino.key", "a key");
        s.write(ENV_FILE, "RHINOSERVE_SECRET_KEY_FILE=/root/rhino.key\n");
        uninstall::run(&s.sys, &DELETE).unwrap();
        assert!(s.exists("/root/rhino.key") && !s.exists(DB));
    }

    #[test]
    fn what_could_not_be_removed_is_named_and_the_command_stays() {
        let s = in_use();
        s.write("/fail/userdel", "");
        let err = uninstall::run(&s.sys, &uninstall::Args { delete_data: false, yes: true }).unwrap_err().to_string();
        assert!(err.contains("sv-1") && err.contains("again"), "{err}");
        assert!(s.exists(BIN) && !s.active("rhinoserve-7.service"));
        std::fs::remove_file(s.path("/fail/userdel")).unwrap();
        uninstall::run(&s.sys, &uninstall::Args { delete_data: false, yes: true }).unwrap();
        assert!(!s.exists(BIN));
    }
}
