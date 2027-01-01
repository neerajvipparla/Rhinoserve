//! Moving a server from serveit, the old name of Rhino Serve: `rhinoserve install --from-serveit`.
//!
//! The old service is stopped, its data renamed, and the new service started; that one starts the
//! apps again. Every step is registered with [`Undo`] before it happens, so until the new service
//! is healthy any failure puts the old one back. If the machine dies halfway, running the command
//! again carries on: each step looks at what is there.

use crate::install::{self, check_ports, prepare, write_settings};
use crate::service::{self, restore_database};
use crate::sys::{BIN, CONFIG_DIR, DEFAULT_DATA_DIR, ENV_FILE, OPT_DIR, SERVICE, Settings, Sys, UNIT, Undo, ask, copy_file, db_files, free_bytes, human, make_dir, remove_if_there, rename, same_contents, say, write_file};
use anyhow::{Context, Result, bail};
use rhinoserve_core::db;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const DATA_DIR: &str = "/srv/serveit";
const OLD_CONFIG_DIR: &str = "/etc/serveit";
const OLD_CADDY: &str = "serveit-caddy.service";
const CADDY_STATE: (&str, &str) = ("/var/lib/private/serveit-caddy", "/var/lib/private/rhinoserve-caddy");
/// serveit's options without a value.
const SWITCHES: [&str; 3] = ["secure-cookies", "trust-local-proxy", "no-repos-dir"];

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Does `data_dir` belong to serveit, or is it the (still empty) default while serveit's own
/// folder has data? Starting there would show an empty dashboard next to the owner's real data.
pub fn left_behind(sys: &Sys, data_dir: &Path) -> bool {
    let here = sys.path(data_dir);
    let old = sys.path(DATA_DIR);
    !here.join("rhinoserve.db").exists()
        && (here.join("serveit.db").exists()
            || (data_dir == Path::new(DEFAULT_DATA_DIR) && !here.join("projects").exists() && is_real_dir(&old) && (old.join("serveit.db").exists() || old.join("projects").is_dir())))
}

/// Why nothing was started, and what to do. Never create an empty database next to the old one.
pub fn refusal(data_dir: &Path, dev: bool) -> String {
    let what = if data_dir.join("serveit.db").exists() { data_dir.display().to_string() } else { DATA_DIR.to_string() };
    let how = if dev {
        "Rename serveit.db to rhinoserve.db, together with serveit.db-wal and serveit.db-shm if they are there."
    } else {
        "Run `rhinoserve install --from-serveit` to move it over with its apps."
    };
    format!("{what} has the data of serveit, the old name of Rhino Serve. Nothing was started, so that you do not end up with a second, empty database. {how}")
}

// ---- what is running now ----

struct Running {
    pid: u32,
    /// Its systemd service, if it is one.
    unit: Option<String>,
    args: Vec<String>,
    environ: Vec<(String, String)>,
}

fn find_running(sys: &Sys) -> Option<Running> {
    let strings = |path: PathBuf| -> Vec<String> {
        let bytes = std::fs::read(path).unwrap_or_default();
        bytes.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
    };
    std::fs::read_dir(sys.path("/proc")).ok()?.flatten().find_map(|entry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let dir = entry.path();
        let exe = std::fs::read_link(dir.join("exe")).ok()?;
        let args = strings(dir.join("cmdline"));
        // Static sites run `serveit static-server`; those are apps, not the server.
        if exe.file_name()?.to_string_lossy().trim_end_matches(" (deleted)") != "serveit" || !args.iter().skip(1).any(|a| a == "serve") {
            return None;
        }
        let cgroup = std::fs::read_to_string(dir.join("cgroup")).unwrap_or_default();
        let unit = cgroup.lines().find_map(|l| l.split_once("/system.slice/")?.1.split('/').next()).filter(|u| u.ends_with(".service")).map(str::to_string);
        let environ = strings(dir.join("environ")).iter().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Some(Running { pid, unit, args, environ })
    })
}

/// serveit's options and variables under their new names. `--proxy-bind X` and `SERVEIT_PROXY_BIND=X`
/// both become `RHINOSERVE_PROXY_BIND=X`; as before, an option beats a variable.
fn translate(args: &[String], environ: &[(String, String)]) -> Result<Settings> {
    let mut vars: Vec<(String, String)> = environ.iter().filter_map(|(k, v)| Some((format!("RHINOSERVE_{}", k.strip_prefix("SERVEIT_")?), v.clone()))).collect();
    let mut rest = args.iter().skip(1).filter(|a| *a != "serve");
    while let Some(arg) = rest.next() {
        let Some(option) = arg.strip_prefix("--") else { bail!("serveit was started with `{arg}`, which this does not understand") };
        if option == "dev" {
            bail!("serveit is running with --dev here; only a server that runs as a service can be moved");
        }
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, value.to_string()),
            None if SWITCHES.contains(&option) => (option, "true".to_string()),
            None => (option, rest.next().with_context(|| format!("--{option} has no value"))?.clone()),
        };
        let key = format!("RHINOSERVE_{}", name.replace('-', "_").to_uppercase());
        vars.retain(|(k, _)| *k != key);
        vars.push((key, value));
    }
    for (_, value) in &mut vars {
        *value = value.replace("/etc/serveit/", "/etc/rhinoserve/");
    }
    Ok(Settings(vars))
}

/// The app units among `systemctl list-units` output: `serveit-<deploy id>.service`.
fn app_units(text: &str, prefix: &str) -> Vec<i64> {
    text.lines().filter_map(|l| l.split_whitespace().next()?.strip_prefix(prefix)?.strip_suffix(".service")?.parse().ok()).collect()
}

fn running_apps(sys: &Sys, prefix: &str) -> Result<Vec<i64>> {
    let text = sys.run("systemctl", &["list-units", "--plain", "--no-legend", "--no-pager", "--type=service", &format!("{prefix}*.service")])?;
    Ok(app_units(&text, prefix))
}

fn apps_and_server_are_ours(sys: &Sys) -> bool {
    service::is_active(sys, SERVICE) && running_apps(sys, "serveit-").is_ok_and(|apps| apps.is_empty())
}

fn stop_apps(sys: &Sys, prefix: &str) -> Result<()> {
    let units: Vec<String> = running_apps(sys, prefix)?.iter().map(|id| format!("{prefix}{id}.service")).collect();
    if units.is_empty() {
        return Ok(());
    }
    let mut args = vec!["stop"];
    args.extend(units.iter().map(String::as_str));
    sys.run("systemctl", &args).map(drop)
}

// ---- the move ----

pub fn move_over(sys: &Sys, args: &install::Args, program: &Path) -> Result<()> {
    let existing = Settings::load(sys)?; // from an attempt that was cut short
    let running = find_running(sys);
    let mut settings = match (&existing, &running) {
        (_, Some(Running { pid, unit: None, .. })) => bail!(
            "serveit is running (process {pid}), but not as a systemd service, so it could not be started again if something went wrong. Stop it yourself with `kill {pid}`, then run this again. Give the addresses it used: --bind and --proxy-bind."
        ),
        (Some(s), _) => s.clone(),
        (None, Some(r)) => translate(&r.args, &r.environ)?,
        (None, None) if sys.ok("systemctl", &["cat", "serveit.service"]) => {
            bail!("serveit is not running, so its settings cannot be read. Start it with `systemctl start serveit`, then run this again")
        }
        (None, None) => install::new_settings(args, &install::Data::default())?,
    };
    let old_unit = running.and_then(|r| r.unit).or_else(|| sys.ok("systemctl", &["cat", "serveit.service"]).then(|| "serveit.service".to_string()));

    // The default folder moves. One the owner chose, or a disk mounted there, stays where it is.
    let old_dir: PathBuf = settings.get("RHINOSERVE_DATA_DIR").unwrap_or(DATA_DIR).into();
    let mounted = |p: &Path| matches!((std::fs::metadata(p), p.parent().map(std::fs::metadata)), (Ok(a), Some(Ok(b))) if a.dev() != b.dev());
    let moves = old_dir == Path::new(DATA_DIR) && !mounted(&sys.path(&old_dir));
    let new_dir: PathBuf = if moves { DEFAULT_DATA_DIR.into() } else { old_dir.clone() };
    settings.0.retain(|(k, _)| k != "RHINOSERVE_DATA_DIR");
    if !moves {
        settings.0.push(("RHINOSERVE_DATA_DIR".into(), new_dir.display().to_string()));
    }
    let (old, new) = (sys.path(&old_dir), sys.path(&new_dir));
    if new.join("rhinoserve.db").exists() && old.join("serveit.db").exists() {
        bail!("{} already has data of Rhino Serve, so serveit's data in {} was not moved over it. Nothing was changed.", new_dir.display(), old_dir.display());
    }
    if moves && is_real_dir(&old) && std::fs::read_dir(&new).is_ok_and(|mut d| d.next().is_some()) {
        bail!("{} already exists and is not empty. Move it out of the way first. Nothing was changed.", new_dir.display());
    }
    if ![&old, &new].iter().any(|d| d.join("serveit.db").exists() || d.join("rhinoserve.db").exists() || d.join("projects").is_dir()) {
        bail!("there is no data of serveit in {}. For a new server, run `rhinoserve install`.", old_dir.display());
    }
    if new.join("rhinoserve.db").exists() && apps_and_server_are_ours(sys) {
        say("This server has already been moved; Rhino Serve is running.");
        return Ok(());
    }
    install::check_data_dir(&new_dir)?;
    check_ports(sys, &settings, true)?;

    let here = if is_real_dir(&old) { &old } else { &new };
    let size: u64 = db_files(&here.join("serveit.db")).iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
    let (need, free) = (size * 2 + (50 << 20), free_bytes(here)?);
    if free < need {
        bail!("not enough disk space to copy the database first: {} needed, {} free. Nothing was changed.", human(need), human(free));
    }
    let apps = running_apps(sys, "serveit-")?;
    say(format!("This moves serveit to its new name, Rhino Serve. {} running app(s) will be down for a short while.", apps.len()));
    if settings.uses_postgres() {
        say("Your data is in PostgreSQL. Rhino Serve changes its layout and does not back it up, and serveit cannot use the changed database.");
        if !args.yes && ask("Do you have a backup of it, made just now?", false) != Some(true) {
            bail!("nothing was changed. Back up the PostgreSQL database first, then run this again and answer yes (or add --yes)");
        }
    } else if !args.yes && ask("Continue?", true) == Some(false) {
        bail!("nothing was changed");
    }
    crate::swap::offer(sys, args.swap, args.no_swap, args.yes)?;

    sys.hold_signals();
    let url = service::local_url(&settings)?;
    let mut undo = Undo::default();
    let result = (|| {
        // ---- copies, while serveit is still running ----
        if existing.is_none() {
            undo.push("removed the new settings", || remove_if_there(&sys.path(ENV_FILE)));
        }
        copy_config(sys, &settings, &mut undo)?;
        let (old_caddy, caddy) = (sys.path("/opt/serveit/caddy"), sys.path(OPT_DIR).join("caddy"));
        if old_caddy.is_file() && !caddy.exists() {
            undo.push("removed the copy of Caddy", || remove_if_there(&sys.path(OPT_DIR).join("caddy")));
            copy_file(&old_caddy, &caddy, 0o755)?;
        }

        // ---- stop serveit ----
        if let Some(unit) = &old_unit {
            let was_enabled = existing.is_some() || sys.ok("systemctl", &["is-enabled", "--quiet", unit]);
            let url = url.clone();
            undo.push("started serveit, which starts the apps", move || {
                if was_enabled {
                    sys.run("systemctl", &["enable", "--quiet", unit])?;
                }
                sys.run("systemctl", &["start", unit])?;
                service::wait_healthy(sys, unit, &url)
            });
            say("Stopping serveit and its apps");
            // Off first: if the machine restarts halfway, serveit must not start on moved data.
            if was_enabled {
                sys.run("systemctl", &["disable", "--quiet", unit])?;
            }
            sys.run("systemctl", &["stop", unit])?;
        }
        stop_apps(sys, "serveit-")?;
        if service::is_active(sys, OLD_CADDY) {
            undo.push("started Caddy", || sys.run("systemctl", &["enable", "--quiet", "--now", OLD_CADDY]).map(drop));
            sys.run("systemctl", &["disable", "--quiet", "--now", OLD_CADDY])?;
        }
        let (certificates, new_certificates) = (sys.path(CADDY_STATE.0), sys.path(CADDY_STATE.1));
        if certificates.is_dir() && !new_certificates.exists() {
            // Asking for all certificates again could run into Let's Encrypt's weekly limit.
            undo.push("removed the copy of the certificates", || remove_if_there(&sys.path(CADDY_STATE.1)));
            sys.run("cp", &["-a".as_ref(), certificates.as_os_str(), new_certificates.as_os_str()])?;
            say("Copied the HTTPS certificates");
        }

        // ---- the data ----
        if here.join("serveit.db").exists() {
            let copies = service::previous_dir(here);
            make_dir(&copies, 0o700)?;
            db::copy_sqlite(&here.join("serveit.db"), &copies.join("serveit.db"))?;
        }
        if moves && is_real_dir(&old) {
            undo.push(format!("moved the data back to {DATA_DIR}"), || {
                if is_real_dir(&old) {
                    return Ok(());
                }
                remove_if_there(&old)?; // the link made below
                rename(&new, &old)
            });
            rename(&old, &new)?;
        }
        if moves && !old.exists() {
            // Apps can contain full paths to their own folder (a Python venv does).
            remove_if_there(&old)?;
            std::os::unix::fs::symlink(&new_dir, &old)?;
            say(format!("Moved the data to {DEFAULT_DATA_DIR} and left a link at {DATA_DIR}"));
        }
        let (old_db, new_db) = (new.join("serveit.db"), new.join("rhinoserve.db"));
        if old_db.exists() {
            undo.push("put the database back as it was", || {
                let copy = service::previous_dir(&new).join("serveit.db");
                restore_database(&copy, &new.join("serveit.db"))?;
                db_files(&new.join("rhinoserve.db")).iter().try_for_each(|f| remove_if_there(f))
            });
            for (from, to) in db_files(&old_db).iter().zip(db_files(&new_db)) {
                if from.exists() {
                    rename(from, &to)?;
                }
            }
            say("Renamed the database");
        }
        if moves {
            undo.push("put the project users' home folders back", || set_homes(sys, DEFAULT_DATA_DIR, DATA_DIR));
            set_homes(sys, DATA_DIR, DEFAULT_DATA_DIR)?;
        }

        // ---- the new service ----
        prepare(sys, &settings)?;
        let (bin, had_bin) = (sys.path(BIN), sys.path(BIN).exists());
        undo.push("removed the new service", move || {
            sys.ok("systemctl", &["disable", "--quiet", "--now", SERVICE]);
            stop_apps(sys, "rhinoserve-")?;
            sys.ok("systemctl", &["disable", "--quiet", "--now", "rhinoserve-caddy.service"]);
            remove_if_there(&sys.path(UNIT))?;
            if !had_bin {
                remove_if_there(&sys.path(BIN))?;
            }
            sys.run("systemctl", &["daemon-reload"]).map(drop)
        });
        if !same_contents(program, &bin) {
            copy_file(program, &bin, 0o755)?;
        }
        write_file(&sys.path(UNIT), &service::Release::of(sys, program)?.unit, 0o644)?;
        sys.run("systemctl", &["daemon-reload"])?;
        say("Starting Rhino Serve, which starts the apps");
        service::start(sys, &url)
    })();
    if let Err(e) = result {
        say("The move did not work.");
        say("Going back:");
        let problems = undo.run();
        if problems.is_empty() {
            bail!("the move did not work, so serveit is back as it was. Nothing was lost.\nWhy: {e:#}");
        }
        let postgres = if settings.uses_postgres() { " If serveit says that its database was created by a newer version, restore your PostgreSQL backup and start it again." } else { "" };
        bail!("the move did not work, and going back did not fully work:\n  {}\nA copy of the database from before is in the folder `previous` with the rest of the data.{postgres}\nWhy it did not work: {e:#}", problems.join("\n  "));
    }

    if !apps.is_empty() {
        report_apps(sys, &apps);
    }
    say(install::summary(sys, &settings)?);
    say(leftovers(old_unit.as_deref(), moves));
    Ok(())
}

/// `/etc/serveit`, without overwriting anything: a database address or certificate can be in there.
fn copy_config<'a>(sys: &'a Sys, settings: &Settings, undo: &mut Undo<'a>) -> Result<()> {
    make_dir(&sys.path(CONFIG_DIR), 0o755)?;
    make_dir(&sys.path(OPT_DIR), 0o755)?;
    for entry in std::fs::read_dir(sys.path(OLD_CONFIG_DIR)).into_iter().flatten() {
        let entry = entry?;
        let to = sys.path(CONFIG_DIR).join(entry.file_name());
        // Caddy's configuration is written anew.
        if entry.file_name() == "caddy" || to.exists() {
            continue;
        }
        let copied = to.clone();
        undo.push(format!("removed the copy of {}", entry.file_name().to_string_lossy()), move || remove_if_there(&copied));
        sys.run("cp", &["-a".as_ref(), entry.path().as_os_str(), to.as_os_str()])?;
    }
    if let Some(file) = settings.get("RHINOSERVE_DATABASE_URL_FILE").filter(|f| f.starts_with(CONFIG_DIR)) {
        let file = sys.path(file);
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        // It can name a certificate in the old folder.
        write_file(&file, &text.replace("/etc/serveit/", "/etc/rhinoserve/"), 0o600)?;
    }
    write_settings(sys, settings)
}

/// Point the project users' home folders in /etc/passwd at where they are now.
fn set_homes(sys: &Sys, from: &str, to: &str) -> Result<()> {
    let passwd = std::fs::read_to_string(sys.path("/etc/passwd"))?;
    for line in passwd.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if let (Some(user), Some(rest)) = (fields.first().filter(|u| u.starts_with("sv-")), fields.get(5).and_then(|h| h.strip_prefix(from)?.strip_prefix('/'))) {
            sys.run("usermod", &["--home", &format!("{to}/{rest}"), user])?;
        }
    }
    Ok(())
}

fn report_apps(sys: &Sys, apps: &[i64]) {
    let deadline = Instant::now() + sys.patience;
    loop {
        let missing: Vec<String> = apps.iter().filter(|id| !service::is_active(sys, &format!("rhinoserve-{id}.service"))).map(|id| format!("#{id}")).collect();
        if missing.is_empty() {
            return say(format!("{} of {} app(s) are running again", apps.len(), apps.len()));
        }
        if Instant::now() > deadline {
            return say(format!("Not running yet: release(s) {}. Open those projects in the dashboard: it says why, and deploying again usually fixes it.", missing.join(", ")));
        }
        std::thread::sleep(sys.pause);
    }
}

fn leftovers(old_unit: Option<&str>, moves: bool) -> String {
    let unit = old_unit.map(|u| format!(" /etc/systemd/system/{u}")).unwrap_or_default();
    let link = if moves { format!("\n{DATA_DIR} is now a link to {DEFAULT_DATA_DIR}, for apps that contain their own full path. Delete it once every project has been deployed again.") } else { String::new() };
    format!(
        "\nWhat changed with the name:\n  Settings in your repos are now read from rhinoserve.toml; rename serveit.toml.\n  Alerts are signed in the X-Rhinoserve-Signature-256 header (it was X-Serveit-Signature-256).\n\
         serveit is off and its files are still there. When you are happy with the move:\n  rm -rf /usr/local/bin/serveit{unit} /etc/systemd/system/{OLD_CADDY} /etc/serveit /opt/serveit {} /var/lib/serveit-caddy && systemctl daemon-reload{link}",
        CADDY_STATE.0
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Server;
    use rhinoserve_core::db::Db;

    const SCHEMA: (i64, i64) = (12, 5);

    /// serveit as a running service with a user in its database and release 7 of project 1 live.
    fn serveit_server() -> Server {
        let s = Server::new();
        Db::open(&s.path("/srv/serveit/serveit.db")).unwrap().create_user("owner", "hash").unwrap();
        s.write("/srv/serveit/projects/1/releases/7/index.js", "app");
        s.write("/etc/passwd", "root:x:0:0::/root:/bin/sh\nsv-1:x:990:990::/srv/serveit/projects/1/home:/usr/sbin/nologin\nsv-2:x:991:991::/elsewhere:/x\n");
        s.write("/etc/serveit/ca.crt", "certificate");
        s.write("/etc/serveit/caddy/Caddyfile", "old");
        s.write("/opt/serveit/caddy", "the caddy program");
        s.write("/var/lib/private/serveit-caddy/certificates/site", "key");
        s.write("/etc/systemd/system/serveit.service", "[Service]\n");
        for unit in ["serveit.service", "serveit-7.service", OLD_CADDY] {
            s.write(&format!("/active/{unit}"), "");
        }
        s.write("/enabled/serveit.service", "");
        running_process(&s, "/system.slice/serveit.service");
        s
    }

    fn running_process(s: &Server, cgroup: &str) {
        s.write("/proc/10/cmdline", &"/usr/local/bin/serveit static-server --dir /x ".replace(' ', "\0"));
        s.write("/proc/42/cmdline", &"/usr/local/bin/serveit serve --bind 127.0.0.1:9000 --proxy-bind=0.0.0.0:80 --secure-cookies ".replace(' ', "\0"));
        s.write("/proc/42/environ", "PATH=/bin\0SERVEIT_BIND=1.2.3.4:5\0SERVEIT_LOG_MAX_MB=20\0");
        s.write("/proc/42/cgroup", &format!("0::{cgroup}\n"));
        for pid in [10, 42] {
            std::os::unix::fs::symlink("/usr/local/bin/serveit", s.path(&format!("/proc/{pid}/exe"))).unwrap();
        }
    }

    fn yes() -> install::Args {
        install::Args { yes: true, no_swap: true, ..Default::default() }
    }

    fn users(s: &Server, db: &str) -> i64 {
        Db::open(&s.path(db)).unwrap().user_count().unwrap()
    }

    /// What the new server does on start: run the apps again.
    const STARTS_THE_APP: &str = ": >$R/active/rhinoserve-7.service";

    #[test]
    fn a_server_moves_with_its_data_settings_certificates_and_apps() {
        let s = serveit_server();
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap();

        assert_eq!(users(&s, "/srv/rhinoserve/rhinoserve.db"), 1);
        assert!(!s.exists("/srv/rhinoserve/serveit.db") && s.exists("/srv/rhinoserve/projects/1/releases/7/index.js"));
        assert_eq!(std::fs::read_link(s.path("/srv/serveit")).unwrap(), Path::new("/srv/rhinoserve"), "for apps that contain their own path");
        let settings = Settings::load(&s.sys).unwrap().unwrap();
        assert_eq!(settings.0, [("RHINOSERVE_LOG_MAX_MB", "20"), ("RHINOSERVE_BIND", "127.0.0.1:9000"), ("RHINOSERVE_PROXY_BIND", "0.0.0.0:80"), ("RHINOSERVE_SECURE_COOKIES", "true")].map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!((s.mode(ENV_FILE), s.mode(CONFIG_DIR), s.mode(BIN)), (0o600, 0o755, 0o755));
        assert_eq!(s.read("/etc/rhinoserve/ca.crt"), "certificate");
        assert!(!s.exists("/etc/rhinoserve/caddy"), "written anew by the server");
        assert_eq!(s.read("/opt/rhinoserve/caddy"), "the caddy program");
        assert_eq!(s.read("/var/lib/private/rhinoserve-caddy/certificates/site"), "key");
        assert_eq!(s.calls("usermod"), ["--home /srv/rhinoserve/projects/1/home sv-1"], "only the project users of serveit");
        for gone in ["serveit.service", "serveit-7.service", OLD_CADDY] {
            assert!(!s.active(gone), "{gone}");
        }
        assert!(s.active(SERVICE) && s.exists("/enabled/rhinoserve.service") && !s.exists("/enabled/serveit.service"));

        // Again: nothing to do, and nothing is stopped.
        let before = s.calls("systemctl").iter().filter(|c| c.contains("stop") || c.contains("start")).count();
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap();
        assert_eq!(s.calls("systemctl").iter().filter(|c| c.contains("stop") || c.contains("start")).count(), before);
    }

    #[test]
    fn if_the_new_service_does_not_start_serveit_is_back_exactly_as_it_was() {
        let s = serveit_server();
        // It gets as far as changing the database and starting the app, then dies.
        let broken = s.program("0.1.0", SCHEMA, ": >$R/active/rhinoserve-7.service; echo junk >$R/srv/rhinoserve/rhinoserve.db; exit 1");
        let err = move_over(&s.sys, &yes(), &broken).unwrap_err().to_string();
        assert!(err.contains("serveit is back as it was") && err.contains("the last thing it logged"), "{err}");

        assert_eq!(users(&s, "/srv/serveit/serveit.db"), 1);
        assert!(is_real_dir(&s.path("/srv/serveit")) && !s.exists("/srv/rhinoserve") && !s.exists("/srv/serveit/rhinoserve.db"));
        assert!(s.active("serveit.service") && s.active(OLD_CADDY) && s.exists("/enabled/serveit.service"));
        assert!(!s.active(SERVICE) && !s.active("rhinoserve-7.service"));
        for gone in [ENV_FILE, BIN, UNIT, "/etc/rhinoserve/ca.crt", "/opt/rhinoserve/caddy", "/var/lib/private/rhinoserve-caddy"] {
            assert!(!s.exists(gone), "{gone}");
        }
        assert_eq!(s.calls("usermod").last().unwrap(), "--home /srv/serveit/projects/1/home sv-1");
        assert!(s.read("/etc/passwd").contains(":/srv/serveit/projects/1/home:"));

        // Nothing is in the way of trying again with a version that works.
        move_over(&s.sys, &yes(), &s.program("0.1.1", SCHEMA, STARTS_THE_APP)).unwrap();
        assert_eq!(users(&s, "/srv/rhinoserve/rhinoserve.db"), 1);
    }

    #[test]
    fn a_move_cut_short_by_a_power_cut_is_finished_by_running_it_again() {
        let s = serveit_server();
        // The folder had been moved and the write-ahead log renamed; the database had not.
        std::fs::rename(s.path("/srv/serveit"), s.path("/srv/rhinoserve")).unwrap();
        s.write(ENV_FILE, "RHINOSERVE_BIND=127.0.0.1:9000\n");
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        for unit in ["serveit.service", "serveit-7.service", OLD_CADDY] {
            std::fs::remove_file(s.path(&format!("/active/{unit}"))).unwrap();
        }
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap();
        assert_eq!(users(&s, "/srv/rhinoserve/rhinoserve.db"), 1);
        assert!(s.active(SERVICE));
    }

    #[test]
    fn a_folder_the_owner_chose_stays_where_it_is() {
        let s = serveit_server();
        std::fs::create_dir_all(s.path("/data")).unwrap();
        std::fs::rename(s.path("/srv/serveit"), s.path("/data/serveit")).unwrap();
        s.write("/proc/42/environ", "SERVEIT_DATA_DIR=/data/serveit\0");
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap();
        assert_eq!(users(&s, "/data/serveit/rhinoserve.db"), 1);
        assert_eq!(Settings::load(&s.sys).unwrap().unwrap().data_dir(), Path::new("/data/serveit"));
        assert!(!s.exists("/srv/serveit") && s.calls("usermod").is_empty());
    }

    #[test]
    fn what_cannot_be_moved_safely_is_refused_before_anything_changes() {
        let program = |s: &Server| s.program("0.1.0", SCHEMA, "");
        let refuse = |s: &Server, args: install::Args| {
            let err = move_over(&s.sys, &args, &program(s)).unwrap_err().to_string();
            assert!(!s.calls("systemctl").iter().any(|c| c.starts_with("stop")), "{err}");
            assert!(s.exists("/srv/serveit/serveit.db") && !s.exists(ENV_FILE), "{err}");
            err
        };
        // Not a service: it could not be started again.
        let s = serveit_server();
        s.write("/proc/42/cgroup", "0::/user.slice/user-0.slice/session-1.scope\n");
        assert!(refuse(&s, yes()).contains("kill 42"));
        // Stopped: its settings cannot be read.
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        assert!(refuse(&s, yes()).contains("systemctl start serveit"));
        drop(s);

        // PostgreSQL cannot be put back, so somebody has to say there is a backup.
        let s = serveit_server();
        s.write("/proc/42/environ", "SERVEIT_DATABASE_URL=postgres://u:p@h/db\0");
        assert!(refuse(&s, install::Args { no_swap: true, ..Default::default() }).contains("PostgreSQL"));
        drop(s);

        let s = serveit_server();
        s.write("/srv/rhinoserve/rhinoserve.db", "somebody's data");
        assert!(refuse(&s, yes()).contains("not moved over it"));
        assert_eq!(s.read("/srv/rhinoserve/rhinoserve.db"), "somebody's data");
    }

    #[test]
    fn a_database_address_kept_in_a_file_moves_with_the_certificate_it_names() {
        let s = serveit_server();
        s.write("/etc/serveit/db-url", "postgres://u:p@h/db?sslrootcert=/etc/serveit/ca.crt\n");
        s.write("/proc/42/environ", "SERVEIT_DATABASE_URL_FILE=/etc/serveit/db-url\0");
        let settings = translate(&find_running(&s.sys).unwrap().args, &find_running(&s.sys).unwrap().environ).unwrap();
        assert_eq!(settings.get("RHINOSERVE_DATABASE_URL_FILE"), Some("/etc/rhinoserve/db-url"));
        let mut undo = Undo::default();
        copy_config(&s.sys, &settings, &mut undo).unwrap();
        assert_eq!(s.read("/etc/rhinoserve/db-url"), "postgres://u:p@h/db?sslrootcert=/etc/rhinoserve/ca.crt\n");
        assert_eq!(s.mode("/etc/rhinoserve/db-url"), 0o600);
        assert!(s.read("/etc/serveit/db-url").contains("/etc/serveit/ca.crt"), "the original is untouched");
        undo.run();
        assert!(!s.exists("/etc/rhinoserve/db-url"));
    }

    #[test]
    fn old_data_is_noticed_instead_of_starting_with_an_empty_database() {
        let s = serveit_server();
        let default = Path::new(DEFAULT_DATA_DIR);
        assert!(left_behind(&s.sys, default), "serveit's own folder has data and ours has none");
        assert!(left_behind(&s.sys, Path::new(DATA_DIR)), "the folder itself");
        assert!(!left_behind(&s.sys, Path::new("/srv/another")), "a folder of its own is the owner's choice");
        assert!(refusal(&s.path(DATA_DIR), false).contains("--from-serveit"));
        s.write("/srv/rhinoserve/rhinoserve.db", "");
        assert!(!left_behind(&s.sys, default));
        // After a move only a link is left.
        std::fs::remove_dir_all(s.path("/srv")).unwrap();
        std::fs::create_dir(s.path("/srv")).unwrap();
        std::os::unix::fs::symlink(DEFAULT_DATA_DIR, s.path(DATA_DIR)).unwrap();
        assert!(!left_behind(&s.sys, default));
    }

    #[test]
    fn options_that_make_no_sense_here_stop_the_move() {
        let args = |list: &[&str]| std::iter::once("serveit").chain(list.iter().copied()).map(str::to_string).collect::<Vec<_>>();
        assert!(translate(&args(&["--dev", "serve"]), &[]).unwrap_err().to_string().contains("--dev"));
        assert!(translate(&args(&["serve", "--bind"]), &[]).is_err());
        assert!(translate(&args(&["serve", "extra"]), &[]).is_err());
        assert_eq!(app_units("serveit-7.service loaded active running x\nserveit-caddy.service loaded\nserveit-12.service x\n", "serveit-"), [7, 12]);
    }
}
