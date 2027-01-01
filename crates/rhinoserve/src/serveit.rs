//! Moving a server from serveit, the old name of Rhino Serve: `rhinoserve install --from-serveit`.
//!
//! The old service is stopped, its data renamed, and the new service started; that one starts the
//! apps again. Every step is registered with [`Undo`] before it happens, so until the new service
//! is healthy any failure puts the old one back. If the machine dies halfway, running the command
//! again carries on: each step looks at what is there, and the folder [`MOVING`] says that a move has
//! begun and is neither finished nor taken back.

use crate::install::{self, check_ports, prepare, write_settings};
use crate::service::{self, replace_database};
use crate::sys::{BIN, CONFIG_DIR, DEFAULT_DATA_DIR, ENV_FILE, OPT_DIR, SERVICE, Settings, Sys, UNIT, Undo, ask, copy_file, db_files, free_bytes, human, make_dir, remove_if_there, rename, same_contents, say, write_file};
use anyhow::{Context, Result, bail};
use rhinoserve_core::db;
use std::io::IsTerminal;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const DATA_DIR: &str = "/srv/serveit";
/// In the data folder: the copy of serveit's database, for the way back. Becomes `previous` when the
/// move is finished.
pub const MOVING: &str = "moving";
/// In that folder: the name of serveit's systemd service. Once it has been stopped, nothing else says.
const OLD_UNIT: &str = "unit";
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
    // serveit's folder can be a link: made by the move, or by the owner, to a bigger disk.
    let link = std::fs::read_link(&old).ok();
    let leads_here = link.as_ref() == Some(&here) || sys.resolve(DATA_DIR) == sys.resolve(data_dir);
    let has_data = old.join("serveit.db").exists() || old.join("projects").is_dir() || (link.is_some() && !old.exists()); // the last: a disk that is not mounted
    !here.join("rhinoserve.db").exists()
        && (here.join("serveit.db").exists()
            || here.join(MOVING).join("serveit.db").exists()
            || (data_dir == Path::new(DEFAULT_DATA_DIR) && !here.join("projects").exists() && !leads_here && has_data))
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

/// serveit's main process. An app can be a program called `serveit` as well, and its settings would
/// then become those of a service that runs as root. So only root's processes count, and systemd has
/// to say that this one is the service.
fn find_running(sys: &Sys) -> Option<Running> {
    let strings = |path: PathBuf| -> Vec<String> {
        let bytes = std::fs::read(path).unwrap_or_default();
        bytes.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
    };
    let is_main = |pid: u32, unit: &str| sys.run("systemctl", &["show", unit, "-p", "MainPID"]).is_ok_and(|t| t.lines().any(|l| l == format!("MainPID={pid}")));
    let found = std::fs::read_dir(sys.path("/proc")).ok()?.flatten().filter_map(|entry| {
        let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
        let dir = entry.path();
        // Not the owner of the folder in /proc: a program can have the kernel show root there.
        let status = std::fs::read_to_string(dir.join("status")).ok()?;
        if !status.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().all(|id| id == "0") {
            return None;
        }
        let exe = std::fs::read_link(dir.join("exe")).ok()?;
        let args = strings(dir.join("cmdline"));
        // Static sites run `serveit static-server`; those are apps, not the server.
        if exe.file_name()?.to_string_lossy().trim_end_matches(" (deleted)") != "serveit" || !args.iter().skip(1).any(|a| a == "serve") {
            return None;
        }
        let cgroup = std::fs::read_to_string(dir.join("cgroup")).unwrap_or_default();
        let unit = cgroup.lines().find_map(|l| l.split_once("/system.slice/")?.1.split('/').next()).filter(|u| u.ends_with(".service") && app_units(u, "serveit-").is_empty() && is_main(pid, u)).map(str::to_string);
        let environ = strings(dir.join("environ")).iter().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Some(Running { pid, unit, args, environ })
    });
    found.max_by_key(|r| (r.unit.as_deref() == Some("serveit.service"), r.unit.is_some()))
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

fn apps_and_server_are_ours(sys: &Sys, url: &str) -> bool {
    service::works(sys, url) && running_apps(sys, "serveit-").is_ok_and(|apps| apps.is_empty())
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

    // The default folder moves. One the owner chose, a link to one, or a disk mounted there, stays
    // where it is.
    let named: PathBuf = settings.get("RHINOSERVE_DATA_DIR").unwrap_or(DATA_DIR).into();
    let target = sys.resolve(&named);
    let linked = named == Path::new(DATA_DIR) && sys.path(&named).is_symlink() && target != named && target != sys.resolve(DEFAULT_DATA_DIR);
    let old_dir = if linked { target } else { named };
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
    let here = if is_real_dir(&old) { &old } else { &new };
    let copy_here = here.join(MOVING).join("serveit.db");
    let resumed = here.join(MOVING).is_dir();
    let known = |unit: &String| unit.ends_with(".service") && !unit.starts_with('-') && sys.ok("systemctl", &["cat", unit]);
    let old_unit = running.as_ref().and_then(|r| r.unit.clone())
        .or_else(|| std::fs::read_to_string(here.join(MOVING).join(OLD_UNIT)).ok().filter(known))
        .or_else(|| Some("serveit.service".to_string()).filter(known));
    let url = service::local_url(&settings)?;
    let had_database = [here.join("serveit.db"), here.join("rhinoserve.db"), copy_here.clone()].iter().any(|f| f.exists());
    if !had_database && !here.join("projects").is_dir() {
        let hint = if old.is_symlink() { " It is a link; is the disk it leads to there?" } else { "" };
        bail!("there is no data of serveit in {}.{hint} For a new server, run `rhinoserve install`.", old_dir.display());
    }
    // Is there anything left to move?
    if !here.join("serveit.db").exists() && !(moves && is_real_dir(&old)) {
        let works = running.is_none() && apps_and_server_are_ours(sys, &url);
        if resumed && works && (settings.uses_postgres() || here.join("rhinoserve.db").exists()) {
            finish(sys, &new, true)?; // the last step of a move that was cut short
        }
        if existing.is_some() && !here.join(MOVING).exists() && running.is_none() {
            if !works {
                bail!("this server has already been moved, but Rhino Serve does not run or does not answer. Run `rhinoserve install`, which starts it if it is not running; `journalctl -u rhinoserve` says what is wrong");
            }
            say(format!("This server has already been moved; Rhino Serve is running.{}", copy_from_before(sys, &new_dir)));
            return Ok(());
        }
    }
    install::check_data_dir(sys, &new_dir)?;
    check_ports(sys, &settings, true)?;

    let size: u64 = db_files(&here.join("serveit.db")).iter().chain([&copy_here]).filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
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
    let old_binary_needs_database = had_database && !settings.uses_postgres();
    let (old, new) = (&old, &new);
    let mut undo = Undo::default();
    let result = (|| {
        make_dir(&here.join(MOVING), 0o700)?;
        if let Some(unit) = &old_unit {
            write_file(&here.join(MOVING).join(OLD_UNIT), unit, 0o600)?;
        }

        // ---- copies, while serveit is still running ----
        copy_config(sys, &settings, resumed, &mut undo)?;
        let (old_caddy, caddy) = (sys.path("/opt/serveit/caddy"), sys.path(OPT_DIR).join("caddy"));
        if old_caddy.is_file() && (resumed || !caddy.exists()) {
            undo.push("removed the copy of Caddy", || remove_if_there(&sys.path(OPT_DIR).join("caddy")));
            copy_file(&old_caddy, &caddy, 0o755)?;
        }

        // ---- stop serveit ----
        if let Some(unit) = &old_unit {
            let was_enabled = resumed || sys.ok("systemctl", &["is-enabled", "--quiet", unit]);
            let (url, database) = (url.clone(), old.join("serveit.db"));
            undo.push("started serveit, which starts the apps", move || {
                if old_binary_needs_database && !database.is_file() {
                    bail!("not started: without its database it would begin with an empty one");
                }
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
        if certificates.is_dir() && (resumed || !new_certificates.exists()) {
            // Asking for all certificates again could run into Let's Encrypt's weekly limit.
            undo.push("removed the copy of the certificates", || remove_if_there(&sys.path(CADDY_STATE.1)));
            if !new_certificates.exists() {
                // Under another name until it is complete, so that half a copy is not taken for one.
                let partial = new_certificates.with_extension("partial");
                remove_if_there(&partial)?;
                sys.run("cp", &["-a".as_ref(), certificates.as_os_str(), partial.as_os_str()])?;
                rename(&partial, &new_certificates)?;
                say("Copied the HTTPS certificates");
            }
        }

        // ---- the data ----
        let database = here.join("serveit.db");
        if copy_here.exists() && !database.exists() && !here.join("rhinoserve.db").exists() {
            replace_database(&copy_here, &database, false)?; // going back was cut short just before this
        }
        // If not, the database has its new name already, and the copy from before that is there.
        let has_old_name = database.exists();
        if has_old_name {
            db::copy_sqlite(&database, &copy_here)?;
            // Nobody else has it open, so making the copy has emptied the write-ahead log into the
            // database. That makes giving it a new name a single step.
            if std::fs::metadata(&db_files(&database)[0]).is_ok_and(|m| m.len() > 0) {
                bail!("another program is still using the database {}", database.display());
            }
        }
        if moves {
            undo.push(format!("moved the data back to {DATA_DIR}"), || {
                if is_real_dir(old) {
                    return Ok(());
                }
                remove_if_there(old)?; // the link made below
                rename(new, old)
            });
            if is_real_dir(old) {
                rename(old, new)?;
            }
            if !old.exists() {
                // Apps can contain full paths to their own folder (a Python venv does).
                remove_if_there(old)?;
                std::os::unix::fs::symlink(sys.path(&new_dir), old)?;
                say(format!("Moved the data to {DEFAULT_DATA_DIR} and left a link at {DATA_DIR}"));
            }
        }
        if had_database {
            undo.push("put the database back as it was", move || {
                let (copy, database, old_name) = (new.join(MOVING).join("serveit.db"), new.join("rhinoserve.db"), new.join("serveit.db"));
                if old_name.exists() && !database.exists() {
                    return Ok(()); // it had not been renamed yet
                }
                if service::is_active(sys, SERVICE) || !copy.exists() {
                    bail!("{}", if copy.exists() { "Rhino Serve is still running" } else { "the copy of it is not there" });
                }
                // Renamed by an earlier attempt: Rhino Serve may have been used since.
                if let Some(kept) = replace_database(&copy, &database, !has_old_name)? {
                    say(format!("  kept the database as Rhino Serve left it in {}", kept.display()));
                }
                rename(&database, &old_name)
            });
        }
        if has_old_name {
            let (from, to) = (db_files(&new.join("serveit.db")), db_files(&new.join("rhinoserve.db")));
            from[..2].iter().chain(&to[..2]).try_for_each(|f| remove_if_there(f))?;
            rename(&from[2], &to[2])?;
            say("Renamed the database");
        }
        if moves {
            undo.push("put the project users' home folders back", || set_homes(sys, DEFAULT_DATA_DIR, DATA_DIR));
            set_homes(sys, DATA_DIR, DEFAULT_DATA_DIR)?;
        }

        // ---- the new service ----
        prepare(sys, &settings)?;
        let (bin, had_bin) = (sys.path(BIN), sys.path(BIN).exists() && !resumed);
        undo.push("removed the new service", move || {
            if sys.path(UNIT).exists() {
                sys.run("systemctl", &["disable", "--quiet", "--now", SERVICE])?;
            }
            // Apps, and builds that were running: `usermod` refuses a user with processes.
            service::stop_units(sys, &service::our_units(sys)?)?;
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
            // Only now: until everything is back, another attempt needs both.
            if existing.is_none() || resumed {
                let _ = remove_if_there(&sys.path(ENV_FILE));
            }
            for dir in [old, new] {
                let _ = remove_if_there(&dir.join(MOVING));
            }
            if old_unit.is_none() {
                bail!("the move did not work, so everything of serveit is back where it was. Nothing was lost. serveit is not running: it was not a service when this began, so start it the way you did before.\nWhy: {e:#}");
            }
            bail!("the move did not work, so serveit is back as it was. Nothing was lost.\nWhy: {e:#}");
        }
        let postgres = if settings.uses_postgres() { "\nIf serveit says that its database was created by a newer version, restore your PostgreSQL backup and start it again." } else { "" };
        let copy = [(old, &old_dir), (new, &new_dir)].iter().find(|(path, _)| path.join(MOVING).join("serveit.db").exists()).map(|(_, dir)| format!("\nA copy of the database from before is {}; do not delete it.", dir.join(MOVING).join("serveit.db").display())).unwrap_or_default();
        bail!("the move did not work, and going back did not fully work:\n  {}{copy}{postgres}\nSolve this, then run the same command again: it carries on from here.\nWhy the move did not work: {e:#}", problems.join("\n  "));
    }
    finish(sys, new, resumed).context("Rhino Serve is running and everything was moved, but the last step failed. Run the same command again")?;

    if !apps.is_empty() {
        report_apps(sys, &apps);
    }
    say(install::summary(sys, &settings, std::io::stdout().is_terminal())?);
    say(leftovers(sys, &settings, old_unit.as_deref(), moves));
    Ok(())
}

/// The move is over: what was kept for the way back becomes the previous database. If the move was cut
/// short, Rhino Serve may have been used since the copy was made, and nobody knows how that went.
fn finish(sys: &Sys, data: &Path, resumed: bool) -> Result<()> {
    let moving = data.join(MOVING);
    if !moving.join("serveit.db").exists() {
        return remove_if_there(&moving);
    }
    service::finish(sys, data, MOVING, !resumed)
}

/// What to know about the copy of the database from before the move, if there still is one.
fn copy_from_before(sys: &Sys, data_dir: &Path) -> String {
    let (data, copy) = (sys.path(data_dir), data_dir.join(service::PREVIOUS).join("serveit.db"));
    if !sys.path(&copy).exists() {
        return String::new();
    }
    let until = if service::previous_stays(&data) {
        format!("The move was cut short, so an update does not delete it, but moves it to {}. Delete it yourself when nothing is missing.", data_dir.join(service::SET_ASIDE).display())
    } else {
        "The next update deletes it.".to_string()
    };
    format!("\nThe database as serveit left it is {}. The secrets in it are not encrypted. {until}", copy.display())
}

/// `/etc/serveit`, without overwriting anything: a database address or certificate can be in there.
fn copy_config<'a>(sys: &'a Sys, settings: &Settings, resumed: bool, undo: &mut Undo<'a>) -> Result<()> {
    make_dir(&sys.path(CONFIG_DIR), 0o755)?;
    make_dir(&sys.path(OPT_DIR), 0o755)?;
    for entry in std::fs::read_dir(sys.path(OLD_CONFIG_DIR)).into_iter().flatten() {
        let entry = entry?;
        let to = sys.path(CONFIG_DIR).join(entry.file_name());
        // Caddy's configuration is written anew.
        if entry.file_name() == "caddy" || (to.exists() && !resumed) {
            continue;
        }
        let copied = to.clone();
        undo.push(format!("removed the copy of {}", entry.file_name().to_string_lossy()), move || remove_if_there(&copied));
        if !to.exists() {
            sys.run("cp", &["-a".as_ref(), entry.path().as_os_str(), to.as_os_str()])?;
        }
    }
    if let Some(file) = settings.get("RHINOSERVE_DATABASE_URL_FILE").filter(|f| f.starts_with(CONFIG_DIR)) {
        let file = sys.path(file);
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        // It can name a certificate in the old folder.
        write_file(&file, text.replace("/etc/serveit/", "/etc/rhinoserve/"), 0o600)?;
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

fn leftovers(sys: &Sys, settings: &Settings, old_unit: Option<&str>, moves: bool) -> String {
    let unit = old_unit.map(|u| format!("/etc/systemd/system/{u}"));
    let caddy_unit = format!("/etc/systemd/system/{OLD_CADDY}");
    let files = ["/usr/local/bin/serveit", unit.as_deref().unwrap_or(""), &caddy_unit, OLD_CONFIG_DIR, "/opt/serveit", CADDY_STATE.0, "/var/lib/serveit-caddy"];
    // Never advise deleting a folder that the data, or a file named in the settings, is in.
    let data = sys.resolve(settings.data_dir());
    let in_use = |f: &str| data.starts_with(f) || settings.0.iter().any(|(_, v)| v.contains(&format!("{f}/")));
    let (keep, delete): (Vec<&str>, Vec<&str>) = files.into_iter().filter(|f| !f.is_empty()).partition(|f| in_use(f));
    let keep = if keep.is_empty() { String::new() } else { format!("\nDo not delete {}: Rhino Serve still uses files in there.", keep.join(" or ")) };
    let link = if moves { format!("\n{DATA_DIR} is now a link to {DEFAULT_DATA_DIR}, for apps that contain their own full path. Delete it once every project has been deployed again.") } else { String::new() };
    format!(
        "\nWhat changed with the name:\n  Settings in your repos are now read from rhinoserve.toml; rename serveit.toml.\n  Alerts are signed in the X-Rhinoserve-Signature-256 header (it was X-Serveit-Signature-256).\n\
         serveit is off and its files are still there. When you are happy with the move:\n  rm -rf {} && systemctl daemon-reload{keep}{link}{}",
        delete.join(" "),
        copy_from_before(sys, &settings.data_dir())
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

    /// The pretend systemd says that 42 is the main process of every service.
    fn running_process(s: &Server, cgroup: &str) {
        process(s, 10, "0 0 0 0", "/usr/local/bin/serveit static-server --dir /x", "", "/system.slice/serveit-7.service");
        process(s, 42, "0 0 0 0", "/usr/local/bin/serveit serve --bind 127.0.0.1:9000 --proxy-bind=0.0.0.0:80 --secure-cookies", "PATH=/bin SERVEIT_BIND=1.2.3.4:5 SERVEIT_LOG_MAX_MB=20", cgroup);
    }

    fn process(s: &Server, pid: u32, uids: &str, command: &str, environ: &str, cgroup: &str) {
        let file = |name: &str| format!("/proc/{pid}/{name}");
        s.write(&file("status"), &format!("Name:\tserveit\nUid:\t{}\nGid:\t0\t0\t0\t0\n", uids.replace(' ', "\t")));
        s.write(&file("cmdline"), &format!("{command} ").replace(' ', "\0"));
        s.write(&file("environ"), &format!("{environ} ").replace(' ', "\0"));
        s.write(&file("cgroup"), &format!("0::{cgroup}\n"));
        std::os::unix::fs::symlink(command.split(' ').next().unwrap(), s.path(&file("exe"))).unwrap();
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
        assert_eq!(std::fs::read_link(s.path("/srv/serveit")).unwrap(), s.path("/srv/rhinoserve"), "for apps that contain their own path");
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

        assert!(!s.exists("/srv/rhinoserve/moving") && users(&s, "/srv/rhinoserve/previous/serveit.db") == 1, "finished, and the old database is kept until the next update");

        // Again: nothing to do, and nothing is stopped.
        let before = s.calls("systemctl").iter().filter(|c| !c.starts_with("show") && (c.contains("stop") || c.contains("start"))).count();
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap();
        assert_eq!(s.calls("systemctl").iter().filter(|c| !c.starts_with("show") && (c.contains("stop") || c.contains("start"))).count(), before);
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
        std::fs::create_dir(s.path("/srv/rhinoserve/moving")).unwrap();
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
        copy_config(&s.sys, &settings, false, &mut undo).unwrap();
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
        std::os::unix::fs::symlink(s.path(DEFAULT_DATA_DIR), s.path(DATA_DIR)).unwrap();
        assert!(!left_behind(&s.sys, default));
        std::fs::create_dir(s.path(DEFAULT_DATA_DIR)).unwrap();
        assert!(!left_behind(&s.sys, default));
        // Going back was cut short: the database is only in the copy.
        s.write("/srv/rhinoserve/moving/serveit.db", "");
        assert!(left_behind(&s.sys, default));
    }

    /// serveit's folder is a link the owner made, to a bigger disk.
    fn on_another_disk() -> Server {
        let s = serveit_server();
        std::fs::create_dir_all(s.path("/mnt/disk")).unwrap();
        std::fs::rename(s.path("/srv/serveit"), s.path("/mnt/disk/serveit")).unwrap();
        std::os::unix::fs::symlink(s.path("/mnt/disk/serveit"), s.path("/srv/serveit")).unwrap();
        s
    }

    #[test]
    fn data_behind_a_link_is_noticed_and_moves_without_leaving_its_disk() {
        let s = on_another_disk();
        let data = install::Data::default();
        let args = install::Args { no_swap: true, ..Default::default() };
        let err = install::run(&s.sys, &args, &data, &s.program("0.1.0", SCHEMA, "")).unwrap_err().to_string();
        assert!(err.contains("--from-serveit") && !s.exists("/srv/rhinoserve") && !s.exists(ENV_FILE), "{err}");
        // Not even when that disk is not there at the moment.
        std::fs::rename(s.path("/mnt/disk"), s.path("/mnt/unplugged")).unwrap();
        assert!(left_behind(&s.sys, Path::new(DEFAULT_DATA_DIR)));
        let err = move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap_err().to_string();
        assert!(err.contains("is the disk it leads to there?") && s.active("serveit.service"), "{err}");
        std::fs::rename(s.path("/mnt/unplugged"), s.path("/mnt/disk")).unwrap();

        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap();
        assert_eq!(users(&s, "/mnt/disk/serveit/rhinoserve.db"), 1);
        assert_eq!(Settings::load(&s.sys).unwrap().unwrap().data_dir(), Path::new("/mnt/disk/serveit"));
        assert!(!s.exists("/srv/rhinoserve") && s.exists("/srv/serveit"), "no second, empty folder, and the owner's link stays");
        drop(s);

        let s = on_another_disk();
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "exit 1")).unwrap_err();
        assert!(users(&s, "/mnt/disk/serveit/serveit.db") == 1 && s.active("serveit.service") && !s.exists("/mnt/disk/serveit/rhinoserve.db"));
    }

    #[test]
    fn an_app_that_is_called_serveit_is_not_taken_for_the_server() {
        let s = serveit_server();
        let evil = "SERVEIT_DATA_DIR=/srv/serveit/projects/3/home/evil SERVEIT_BIND=127.0.0.1:9";
        let program = "/srv/serveit/projects/3/releases/9/serveit serve";
        // As an app really runs; if it somehow were root; and a root process in some other service.
        process(&s, 20, "990 990 990 990", program, evil, "/system.slice/serveit-9.service");
        process(&s, 21, "0 990 0 0", program, evil, "/system.slice/serveit.service");
        process(&s, 22, "0 0 0 0", program, evil, "/system.slice/serveit-9.service");
        process(&s, 99, "0 0 0 0", program, evil, "/system.slice/other.service");
        let found = find_running(&s.sys).unwrap();
        assert_eq!((found.pid, found.unit.as_deref()), (42, Some("serveit.service")));
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap();
        let settings = s.read(ENV_FILE);
        assert!(settings.contains("RHINOSERVE_BIND=\"127.0.0.1:9000\"") && !settings.contains("evil"), "{settings}");
        drop(s);

        // Each of the two checks by itself. The pretend systemd says that 42 is the main process of
        // whatever it is asked about: of an app, and of a service that started a second serveit.
        for (pid, cgroup) in [(42, "/system.slice/serveit-9.service"), (77, "/system.slice/serveit.service")] {
            let s = Server::new();
            process(&s, pid, "0 0 0 0", "/usr/local/bin/serveit serve", "", cgroup);
            assert_eq!(find_running(&s.sys).unwrap().unit, None, "{cgroup}");
        }

        // Without the real one running, an app is no substitute.
        let s = serveit_server();
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        process(&s, 20, "990 990 990 990", program, evil, "/system.slice/serveit-9.service");
        assert!(move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap_err().to_string().contains("systemctl start serveit"));
        assert!(!s.exists(ENV_FILE));
    }

    #[test]
    fn the_closing_advice_never_names_a_folder_with_data_in_it() {
        let s = serveit_server();
        std::fs::rename(s.path("/srv/serveit"), s.path("/opt/serveit/data")).unwrap();
        let settings = Settings(vec![("RHINOSERVE_DATA_DIR".into(), "/opt/serveit/data".into())]);
        let text = leftovers(&s.sys, &settings, Some("serveit.service"), false);
        let command = text.lines().find(|l| l.contains("rm -rf")).unwrap();
        assert!(!command.contains("/opt/serveit") && command.contains(" /etc/serveit "), "{command}");
        assert!(text.contains("Do not delete /opt/serveit:"), "{text}");

        let settings = Settings(vec![("RHINOSERVE_DATABASE_URL".into(), "postgres://h/db?sslrootcert=/opt/serveit/ca.crt".into())]);
        assert!(leftovers(&s.sys, &settings, None, true).contains("Do not delete /opt/serveit:"));
        let text = leftovers(&s.sys, &Settings::default(), None, true);
        assert!(text.contains(" /opt/serveit ") && !text.contains("Do not delete"), "{text}");
    }

    #[test]
    fn a_finished_move_is_never_done_again_wherever_the_data_is() {
        let s = serveit_server();
        s.write("/proc/42/environ", "SERVEIT_DATABASE_URL=postgres://u:p@h/db\0");
        std::fs::remove_file(s.path("/srv/serveit/serveit.db")).unwrap();
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap();
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        // A program that would not start: if anything were done, it would show.
        let broken = s.program("0.1.1", SCHEMA, "exit 1");
        move_over(&s.sys, &yes(), &broken).unwrap();
        assert!(s.active(SERVICE) && s.active("rhinoserve-7.service"));
        // Nor if it happens to be down.
        std::fs::remove_file(s.path("/active/rhinoserve.service")).unwrap();
        let err = move_over(&s.sys, &yes(), &broken).unwrap_err().to_string();
        assert!(err.contains("already been moved") && err.contains("rhinoserve install"), "{err}");
        assert!(s.active("rhinoserve-7.service") && s.installed() == "0.1.0" && !s.active("serveit.service"));
    }

    #[test]
    fn taking_a_move_back_stops_builds_before_it_renames_their_users() {
        let s = serveit_server();
        let broken = s.program("0.1.0", SCHEMA, ": >$R/active/rhinoserve-build-8.service; : >$R/active/rhinoserve-7.service; exit 1");
        assert!(move_over(&s.sys, &yes(), &broken).unwrap_err().to_string().contains("back as it was"));
        assert!(!s.active("rhinoserve-build-8.service") && !s.active("rhinoserve-7.service"));
    }

    #[test]
    fn serveit_is_not_started_without_its_database() {
        let s = serveit_server();
        // Something is in the way of putting the database back; on a real server, a full disk.
        let broken = s.program("0.1.0", SCHEMA, "mkdir -p $R/srv/rhinoserve/serveit.db/x; exit 1");
        let err = move_over(&s.sys, &yes(), &broken).unwrap_err().to_string();
        assert!(err.contains("going back did not fully work") && err.contains("without its database") && !err.contains("Nothing was lost"), "{err}");
        assert!(err.contains("/srv/serveit/moving/serveit.db; do not delete it"), "{err}");
        assert!(!s.active("serveit.service") && users(&s, "/srv/serveit/moving/serveit.db") == 1);

        // Once that is solved, the same command carries on, and can still be taken back.
        std::fs::remove_dir_all(s.path("/srv/serveit/serveit.db")).unwrap();
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        assert!(move_over(&s.sys, &yes(), &s.program("0.1.1", SCHEMA, "exit 1")).unwrap_err().to_string().contains("back as it was"));
        assert!(s.active("serveit.service") && users(&s, "/srv/serveit/serveit.db") == 1 && !s.exists("/srv/serveit/moving") && !s.exists(ENV_FILE));
    }

    #[test]
    fn a_move_that_could_not_be_taken_back_carries_on_when_it_is_run_again() {
        let s = serveit_server();
        let broken = s.program("0.1.0", SCHEMA, "mkdir -p $R/srv/rhinoserve/serveit.db/x; exit 1");
        move_over(&s.sys, &yes(), &broken).unwrap_err();
        std::fs::remove_dir_all(s.path("/srv/serveit/serveit.db")).unwrap();
        std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
        move_over(&s.sys, &yes(), &s.program("0.1.1", SCHEMA, STARTS_THE_APP)).unwrap();
        assert_eq!(users(&s, "/srv/rhinoserve/rhinoserve.db"), 1);
        assert_eq!(Settings::load(&s.sys).unwrap().unwrap().bind().unwrap().port(), 9000, "with the settings serveit had");
    }

    /// serveit did not encrypt the secrets in its database, and a copy of it stays behind.
    #[test]
    fn the_owner_hears_where_the_old_database_is_and_what_becomes_of_it() {
        for cut_short in [false, true] {
            let s = serveit_server();
            move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap();
            if cut_short {
                // Everything was done but the last step.
                let _ = std::fs::remove_dir_all(s.path("/proc/42"));
                std::fs::remove_dir_all(s.path("/srv/rhinoserve/previous")).unwrap();
                db::copy_sqlite(&s.path("/srv/rhinoserve/rhinoserve.db"), &s.path("/srv/rhinoserve/serveit.db")).unwrap();
                std::fs::create_dir(s.path("/srv/rhinoserve/moving")).unwrap();
                std::fs::rename(s.path("/srv/rhinoserve/serveit.db"), s.path("/srv/rhinoserve/moving/serveit.db")).unwrap();
                move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "exit 1")).unwrap();
            }
            let text = leftovers(&s.sys, &Settings::default(), None, true);
            assert!(text.contains(" /srv/rhinoserve/previous/serveit.db. ") && text.contains("not encrypted"), "{text}");
            assert_eq!((text.contains("The next update deletes it"), text.contains("/srv/rhinoserve/set-aside")), (!cut_short, cut_short), "{text}");

            let next = s.program("0.2.0", SCHEMA, "");
            service::put_in_place(&s.sys, &Settings::default(), &next, &service::Release::of(&s.sys, &next).unwrap(), None).unwrap();
            assert_eq!((service::tests::databases(&s).len(), s.exists("/srv/rhinoserve/set-aside")), (if cut_short { 3 } else { 2 }, cut_short), "as it said");
            assert!(!leftovers(&s.sys, &Settings::default(), None, true).contains("not encrypted"));
        }
    }

    /// The new version throws the users out at its first start, and the power fails before the move is
    /// finished. It works, so the move is finished. The copy from before is then all there is.
    #[test]
    fn the_copy_from_before_a_move_that_was_cut_short_is_never_taken_for_a_spare_one() {
        const DB: &str = "/srv/rhinoserve/rhinoserve.db";
        let mut s = serveit_server();
        s.film_files();
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, &format!("sqlite3 $R{DB} 'DELETE FROM users'"))).unwrap();
        let moments: Vec<PathBuf> = s.moments().into_iter().filter(|m| m.join(&BIN[1..]).exists()).collect();
        assert!(moments.len() > 4, "{}", moments.len());
        let mut emptied = 0;
        for moment in moments {
            s.power_cut_at(&moment);
            std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
            emptied += usize::from(users(&s, DB) == 0);
            let before = service::tests::databases(&s);
            move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, "")).unwrap_or_else(|e| panic!("{}: {e:#}", moment.display()));
            assert!(s.exists("/srv/rhinoserve/previous/serveit.db") && !s.exists("/srv/rhinoserve/moving"), "{}", moment.display());
            service::tests::nothing_is_lost_from_here_on(&s, &before, &moment.display().to_string());
        }
        assert!(emptied > 1, "{emptied}");
    }

    /// The names of the users in every database in the data folder, wherever that is now.
    fn all_users(s: &Server) -> Vec<String> {
        let out = std::process::Command::new("find").arg(s.path("/srv")).args(["-name", "*.db", "-size", "+0"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().map(|f| service::tests::sql(Path::new(f), "SELECT group_concat(username) FROM (SELECT username FROM users ORDER BY username)")).collect()
    }

    #[test]
    fn after_a_power_cut_at_any_moment_the_move_can_be_finished_or_taken_back() {
        // serveit as it is: without a database it makes an empty one.
        const SERVEIT: &str = "#!/bin/sh\nR=$FAKE_ROOT; d=$R/srv/serveit; mkdir -p $d; [ -e $d/serveit.db ] || cp $R/empty.db $d/serveit.db\n";
        // Its successor is used: what was done there is in the database.
        const USED: &str = "db=$R/srv/rhinoserve/rhinoserve.db; [ -e $db ] || cp $R/empty.db $db; sqlite3 $db \"INSERT OR IGNORE INTO users (username, password_hash, created_at) VALUES ('used', 'h', 1)\"";
        for outcome in ["", "; exit 1"] {
            let mut s = serveit_server();
            Db::open(&s.path("/empty.db")).unwrap();
            s.write("/usr/local/bin/serveit", SERVEIT);
            std::fs::set_permissions(s.path("/usr/local/bin/serveit"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            let (works, breaks) = (s.program("0.1.0", SCHEMA, USED), s.program("0.1.1", SCHEMA, &format!("{USED}; exit 1")));
            s.film();
            let moved = move_over(&s.sys, &yes(), if outcome.is_empty() { &works } else { &breaks });
            assert_eq!(moved.is_ok(), outcome.is_empty());
            let moments = s.moments();
            assert!(moments.len() > 7, "{}", moments.len());

            for (moment, program) in moments.iter().flat_map(|m| [(m, &works), (m, &breaks)]) {
                s.power_cut_at(moment);
                if !s.active("serveit.service") {
                    std::fs::remove_dir_all(s.path("/proc/42")).unwrap();
                }
                let was_used = all_users(&s).iter().any(|u| u.contains("used"));
                let result = move_over(&s.sys, &yes(), program).map_err(|e| format!("{e:#}"));
                let at = format!("{} then {}: {result:?}", moment.display(), program.display());
                assert!(!s.exists("/srv/rhinoserve/moving") && !s.exists("/srv/serveit/moving"), "{at}");
                let Err(err) = result else {
                    assert!(s.active(SERVICE) && !s.active("serveit.service") && !s.exists("/enabled/serveit.service"), "{at}");
                    assert_eq!(service::tests::sql(&s.path("/srv/rhinoserve/rhinoserve.db"), "SELECT count(*) FROM users WHERE username IN ('owner', 'used')"), "2", "{at}");
                    continue;
                };
                assert!(err.contains("serveit is back as it was"), "{at}");
                assert!(s.active("serveit.service") && s.exists("/enabled/serveit.service") && !s.active(SERVICE), "{at}");
                assert!(is_real_dir(&s.path("/srv/serveit")) && !s.exists("/srv/rhinoserve") && !s.exists(ENV_FILE) && !s.exists(UNIT), "{at}");
                assert_eq!(service::tests::sql(&s.path("/srv/serveit/serveit.db"), "SELECT group_concat(username) FROM users"), "owner", "{at}");
                // What was done in the meantime is not thrown away.
                assert!(!was_used || all_users(&s).iter().any(|u| u.contains("used")), "{at}");
            }
        }
    }

    #[test]
    fn without_d_bus_serveit_is_not_even_stopped() {
        let s = serveit_server();
        std::fs::remove_file(s.path(install::DBUS)).unwrap();
        let args = install::Args { from_serveit: true, ..yes() };
        let err = install::run(&s.sys, &args, &install::Data::default(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap_err().to_string();
        assert!(err.contains("install -y dbus") && err.contains("Nothing was changed"), "{err}");
        assert!(s.active("serveit.service") && s.active("serveit-7.service") && s.exists("/srv/serveit/serveit.db") && !s.exists(BIN));
    }

    #[test]
    fn serveit_under_another_name_is_started_again_too() {
        const UNIT_NAME: &str = "deploys.service";
        let mut s = serveit_server();
        for dir in ["active", "enabled", "etc/systemd/system"] {
            std::fs::rename(s.path(&format!("/{dir}/serveit.service")), s.path(&format!("/{dir}/{UNIT_NAME}"))).unwrap();
        }
        std::fs::write(s.path("/proc/42/cgroup"), format!("0::/system.slice/{UNIT_NAME}\n")).unwrap();
        let broken = s.program("0.1.1", SCHEMA, "exit 1");
        s.film();
        move_over(&s.sys, &yes(), &broken).unwrap_err();
        let mut stopped = 0;
        for moment in s.moments() {
            s.power_cut_at(&moment);
            if !s.active(UNIT_NAME) {
                stopped += 1;
                let _ = std::fs::remove_dir_all(s.path("/proc/42"));
            }
            let err = move_over(&s.sys, &yes(), &broken).unwrap_err().to_string();
            assert!(err.contains("serveit is back as it was"), "{}: {err}", moment.display());
            assert!(s.active(UNIT_NAME) && s.exists(&format!("/enabled/{UNIT_NAME}")), "{}", moment.display());
        }
        assert!(stopped > 3, "{stopped}");
    }

    #[test]
    fn a_move_is_not_finished_while_the_new_service_does_not_answer() {
        let s = serveit_server();
        // Everything was moved and the last step was not done. The service runs, and does not answer.
        move_over(&s.sys, &yes(), &s.program("0.1.0", SCHEMA, STARTS_THE_APP)).unwrap();
        let _ = std::fs::remove_dir_all(s.path("/proc/42"));
        std::fs::rename(s.path("/srv/rhinoserve/previous"), s.path("/srv/rhinoserve/moving")).unwrap();
        s.write("/crashed/rhinoserve.service", "");
        let restarts = || s.calls("systemctl").iter().filter(|c| c.starts_with("restart")).count();
        let before = restarts();
        move_over(&s.sys, &yes(), &s.program("0.1.1", SCHEMA, STARTS_THE_APP)).unwrap();
        assert!(restarts() > before && !s.exists("/crashed/rhinoserve.service"), "it was started again, not called finished");
        assert!(s.exists("/srv/rhinoserve/previous/serveit.db") && !s.exists("/srv/rhinoserve/moving"));

        // And when nothing is left to finish, it says so instead of saying that it runs.
        s.write("/crashed/rhinoserve.service", "");
        let err = move_over(&s.sys, &yes(), &s.program("0.1.1", SCHEMA, "exit 1")).unwrap_err().to_string();
        assert!(err.contains("already been moved, but"), "{err}");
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
