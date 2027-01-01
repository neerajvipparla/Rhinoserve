//! `rhinoserve uninstall`: everything but the owner's data goes, and the data too if asked.

use crate::sys::{self, BIN, CONFIG_DIR, DEFAULT_DATA_DIR, ENV_FILE, OPT_DIR, SERVICE, Settings, Sys, UNIT, ask, remove_if_there, say};
use crate::{install, service, swap};
use anyhow::{Result, bail};
use std::cell::RefCell;
use std::path::Path;

const CADDY_UNIT: &str = "/etc/systemd/system/rhinoserve-caddy.service";
/// Links to the units that start with the server.
const WANTED: &str = "/etc/systemd/system/multi-user.target.wants";
/// Certificates: systemd keeps them in the first and links to it from the second.
const CADDY_STATE: [&str; 2] = ["/var/lib/private/rhinoserve-caddy", "/var/lib/rhinoserve-caddy"];
/// The owner's own changes, made with `systemctl edit`.
const DROP_INS: &str = "/etc/systemd/system/rhinoserve.service.d";

/// The secrets in the database can only be read with this.
const KEY_FILE: &str = "/etc/rhinoserve/secret.key";
/// Says that the key belongs to a PostgreSQL database. The settings that name the database are
/// deleted, and a later uninstall must still not take the key. The key keeps its own name, so that
/// installing again with that database finds it.
const KEY_NOTE: &str = "/etc/rhinoserve/secret.key.note";
const KEY_NOTE_TEXT: &str = "secret.key belongs to a PostgreSQL database that Rhino Serve used on this server.
The secrets in that database can only be read with this key, so `rhinoserve uninstall` leaves it alone,
and any secret.key.replaced-... next to it. Once you no longer need that database, delete them all.
";

/// What Rhino Serve keeps in its data folder. Only these are deleted: the folder can be a whole disk
/// with other things on it. The projects and the database come last, because they are how a second
/// run sees that the folder is ours.
const DATA: [&str; 20] = [
    "preparing", service::UPDATING, service::RESTORING, service::PREVIOUS, service::SET_ASIDE, crate::serveit::MOVING, "download", "tmp", "https", "caddy", "doppler", "env",
    "fetch", "uploads", "projects",
    "rhinoserve.db-journal", "rhinoserve.db-wal", "rhinoserve.db-shm", "rhinoserve.db.partial", "rhinoserve.db",
];
/// What it keeps in the folder for programs.
const PROGRAMS: [&str; 5] = ["caddy", "caddy.new", "download", "check", "tools"];
/// Whoever installs the shared tools. It has no home and no files but those.
const TOOLS_USER: &str = "rhinoserve-tools";

#[derive(clap::Args)]
pub struct Args {
    /// Also delete the data: projects, what the apps wrote, the database, settings and certificates.
    #[arg(long)]
    pub delete_data: bool,
    /// Do not ask; answer yes to every question (for scripts).
    #[arg(long, short)]
    pub yes: bool,
}

pub fn run(sys: &Sys, args: &Args) -> Result<()> {
    install::need_server(sys)?;
    let _lock = sys::lock(sys)?;
    let settings = Settings::load(sys)?.unwrap_or_default();
    let data_dir = settings.data_dir();
    // Where the data really is, if a link leads there.
    let real_dir = sys.resolve(&data_dir);
    let data = sys.path(&real_dir);
    let key = Some(settings.get("RHINOSERVE_SECRET_KEY_FILE").unwrap_or(KEY_FILE)).filter(|k| sys.path(k).exists());
    let noted = sys.path(KEY_NOTE).exists();
    // On a disk that is not mounted now, or deleted by an uninstall that was cut short: that looks the
    // same from here, so the key stays.
    let no_database = !settings.uses_postgres() && !data.join("rhinoserve.db").exists();
    let units = service::our_units(sys)?;

    say(format!("This stops {} app(s) and removes Rhino Serve, its service{} and {} project user(s).", units.iter().filter(|u| is_app(u)).count(), if units.iter().any(|u| u == "rhinoserve-caddy.service") { ", Caddy" } else { "" }, project_users(sys)?.len()));
    if args.delete_data {
        announce_deletion(sys, &settings, &real_dir, key, noted, no_database)?;
        match if args.yes { Some(true) } else { ask("Delete all of this?", false) } {
            Some(true) => {}
            Some(false) => bail!("nothing was changed"),
            None => bail!("nothing was changed. To delete the data without being asked, add --yes"),
        }
    } else if !args.yes && ask("Continue? Your data stays.", false) == Some(false) {
        bail!("nothing was changed");
    }

    sys.hold_signals();
    let problems = RefCell::new(Vec::new());
    let step = |what: &str, result: Result<()>| match result {
        Ok(()) => say(format!("  {what}")),
        Err(e) => problems.borrow_mut().push(format!("{what}: {e:#}")),
    };
    if sys.path(UNIT).exists() {
        step("stopped the service", sys.run("systemctl", &["disable", "--quiet", "--now", SERVICE]).map(drop));
    }
    // Looked up again: until the service stopped, it could still start an app or create a project.
    match service::our_units(sys) {
        Ok(units) if units.is_empty() => {}
        Ok(units) => step(&format!("stopped {}", units.join(", ")), service::stop_units(sys, &units)),
        Err(e) => step("stopped the apps", Err(e)),
    }
    // Before the unit files: systemd keeps a unit for the swap file until it is told to read
    // everything again, which comes with those.
    match swap::remove(sys) {
        Ok(false) => {}
        result => step("removed the swap file", result.map(drop)),
    }
    step("removed the unit files", remove_units(sys));
    let tools_user = std::fs::read_to_string(sys.path("/etc/passwd"))?.lines().any(|l| l.split(':').next() == Some(TOOLS_USER)).then(|| TOOLS_USER.to_string());
    for user in project_users(sys)?.iter().chain(&tools_user) {
        step(&format!("removed the user {user}"), sys.run("userdel", &[user]).map(drop));
    }
    // The link the move from serveit made. One the owner made leads somewhere else.
    let link = sys.path(crate::serveit::DATA_DIR);
    if data_dir == Path::new(DEFAULT_DATA_DIR) && std::fs::read_link(&link).is_ok_and(|to| to == sys.path(&data_dir)) {
        step(&format!("removed the link {}", crate::serveit::DATA_DIR), remove_if_there(&link));
    }
    let mut others = Vec::new();
    let mut clear = |dir: &Path, ours: &[&str]| match clear(sys, dir, ours) {
        Ok(rest) if rest.is_empty() => step(&format!("removed {}", dir.display()), Ok(())),
        Ok(rest) => {
            step(&format!("removed what Rhino Serve had in {}", dir.display()), Ok(()));
            others.extend(rest.iter().map(|name| dir.join(name).display().to_string()));
        }
        Err(e) => step(&format!("removed what Rhino Serve had in {}", dir.display()), Err(e)),
    };
    if sys.path(OPT_DIR).exists() {
        clear(Path::new(OPT_DIR), &PROGRAMS);
    }
    let fine = || problems.borrow().is_empty();
    if args.delete_data {
        // Never under something that may still be running. And the settings last, only when the rest
        // is gone: they say where the data is, which a second run has to know.
        if fine() {
            for dir in [CADDY_STATE[0], DROP_INS].iter().filter(|d| sys.path(d).exists()) {
                step(&format!("deleted {dir}"), delete_all(&sys.path(dir)));
            }
            let _ = remove_if_there(&sys.path(CADDY_STATE[1]));
            if fine() && data.exists() {
                clear(&real_dir, &DATA);
            }
            if fine() && !data.exists() && sys.path(&data_dir).is_symlink() {
                step(&format!("removed the link {}", data_dir.display()), remove_if_there(&sys.path(&data_dir)));
            }
            if fine() && sys.path(CONFIG_DIR).exists() {
                let keys = key_files(sys)?;
                let mut ours = vec!["caddy", ".rhinoserve.env.new", "rhinoserve.env"];
                // PostgreSQL still has the data that only this key opens.
                if settings.uses_postgres() && !noted && !keys.is_empty() {
                    step(&format!("wrote {KEY_NOTE}, which says what the key next to it is for"), sys::write_file(&sys.path(KEY_NOTE), KEY_NOTE_TEXT, 0o644));
                } else if !noted && !no_database {
                    ours.extend(keys.iter().map(String::as_str));
                }
                if fine() {
                    clear(Path::new(CONFIG_DIR), &ours);
                }
            }
        }
        if !fine() {
            say("  did not delete all of the data, because of what went wrong");
        }
    } else if data.is_dir() {
        // Only programs go. Who uninstalls to go back to an older version may need the copy of the
        // database from before the last one.
        remove_if_there(&data.join(service::PREVIOUS).join(service::SPARE))?;
        for name in [service::PREVIOUS, service::UPDATING, service::RESTORING, "download"].into_iter().filter(|name| data.join(name).exists()) {
            step(&format!("removed {}", data_dir.join(name).display()), service::retire(sys, &data, name));
        }
        // The project users are gone, and their numeric ids may go to someone else.
        step("closed the data to everyone but root", sys::make_dir(&data, 0o700));
    }
    let problems = problems.into_inner();
    if !problems.is_empty() {
        bail!("some things could not be removed:\n  {}\nThe program is still there: fix these and run `rhinoserve uninstall{}` again.", problems.join("\n  "), if args.delete_data { " --delete-data" } else { "" });
    }
    remove_if_there(&sys.path(BIN).with_file_name(service::STAGED))?; // from an update that was cut short
    remove_if_there(&sys.path(BIN))?;
    say(goodbye(sys, args, &settings, key, noted, no_database, &others));
    Ok(())
}

/// The names of the key file in its usual place, of keys that `rhinoserve key import` replaced (a copy
/// of the database can still need one), and of one that was being written when the power went.
fn key_files(sys: &Sys) -> Result<Vec<String>> {
    let names = std::fs::read_dir(sys.path(CONFIG_DIR))?.map(|e| Ok(e?.file_name().to_string_lossy().into_owned()));
    let names: Vec<String> = names.collect::<Result<_>>()?;
    Ok(names.into_iter().filter(|n| is_key(n)).collect())
}

fn is_key(name: &str) -> bool {
    name == "secret.key" || name.starts_with("secret.key.replaced-") || name.starts_with(".secret-key-")
}

/// Say exactly what `--delete-data` is going to delete, or refuse. Changes nothing.
fn announce_deletion(sys: &Sys, settings: &Settings, real_dir: &Path, key: Option<&str>, noted: bool, no_database: bool) -> Result<()> {
    let data_dir = &settings.data_dir();
    // The path comes from a settings file; make sure it is ours.
    install::check_data_dir(sys, data_dir)?;
    let data = sys.path(real_dir);
    let ours: Vec<_> = DATA.iter().map(|name| data.join(name)).filter(|p| p.symlink_metadata().is_ok()).collect();
    if std::fs::read_dir(&data).is_ok_and(|mut d| d.next().is_some()) && !data.join("rhinoserve.db").exists() && !data.join("projects").is_dir() {
        bail!("{} does not look like a data directory of Rhino Serve, so nothing was deleted. If the data is gone already, run `rhinoserve uninstall` without --delete-data", data_dir.display());
    }
    if let Some(link) = ours.iter().find(|p| p.is_symlink()) {
        bail!("{} is a link to {}. Rhino Serve deletes nothing behind a link in its folder, so nothing was deleted. Move what it leads to back into place, or delete that and the link yourself, and run this again", link.display(), std::fs::read_link(link)?.display());
    }
    let size = |paths: &[std::path::PathBuf]| {
        let args: Vec<_> = std::iter::once("-shc".into()).chain(paths.iter().map(|p| p.as_os_str().to_owned())).collect();
        sys.run("du", &args).ok().and_then(|t| t.lines().last()?.split_whitespace().next().map(str::to_string)).unwrap_or_default()
    };
    say("It also deletes, for good:");
    if !ours.is_empty() {
        say(format!("  {}  {}  (your projects, files their apps wrote, logs, the database)", real_dir.display(), size(&ours)));
        if data.join(service::SET_ASIDE).exists() || service::previous_stays(&data) {
            say("      with older databases that were kept because the one in use may not have all that is in them");
        }
    }
    for dir in [CADDY_STATE[0], DROP_INS, ENV_FILE].iter().filter(|d| sys.path(d).exists()) {
        say(format!("  {dir}  {}", size(&[sys.path(dir)])));
    }
    match (settings.uses_postgres(), key) {
        (true, Some(key)) => say(format!("Your PostgreSQL database is not touched. Neither is {key}: the secrets in that database can only be read with it.")),
        (true, None) => say("Your PostgreSQL database is not touched."),
        (false, Some(KEY_FILE)) if noted => say(format!("{KEY_FILE} stays: a PostgreSQL database that Rhino Serve used here before can only be read with it. {KEY_NOTE} says more.")),
        (false, Some(KEY_FILE)) if no_database => say(format!("{KEY_FILE} stays, because there is no database in {}. If that is on a disk that is not mounted now, its secrets can only be read with this key.", data_dir.display())),
        (false, Some(KEY_FILE)) => say(format!("  {KEY_FILE}{}  (without it, the secrets in a backup of the database, or in a PostgreSQL database it was used with, can never be read again)", if key_files(sys)?.len() > 1 { " and the keys it replaced" } else { "" })),
        (false, Some(key)) => say(format!("{key} stays. Delete it yourself if no copy of the database needs it.")),
        (false, _) => {}
    }
    Ok(())
}

fn goodbye(sys: &Sys, args: &Args, settings: &Settings, key: Option<&str>, noted: bool, no_database: bool, others: &[String]) -> String {
    let data_dir = &settings.data_dir();
    let mut text = if args.delete_data {
        if no_database { format!("Rhino Serve is gone. There was no database in {} to delete.", data_dir.display()) } else { "Rhino Serve is gone, with its data.".to_string() }
    } else {
        let left: Vec<String> = [data_dir.to_string_lossy().as_ref(), CONFIG_DIR, CADDY_STATE[0], DROP_INS].into_iter().filter(|p| sys.path(p).exists()).map(str::to_string).collect();
        format!("Rhino Serve is gone. Your data is still in {}.\nInstalling it again on this server picks up where you left off.", left.join(", "))
    };
    match key {
        Some(key) if settings.uses_postgres() => text += &format!("\nYour PostgreSQL database still has its data. Keep {key} as long as you keep that database: its secrets can only be read with this key."),
        Some(KEY_FILE) if args.delete_data && noted => text += &format!("\n{KEY_FILE} is still there, for the PostgreSQL database that Rhino Serve used here before. Delete it, with {KEY_NOTE}, once you no longer need that database."),
        Some(KEY_FILE) if args.delete_data && no_database => text += &format!("\n{KEY_FILE} is still there. If the database is on a disk that is not mounted now, its secrets can only be read with this key. Delete the key yourself if the database is gone."),
        Some(key) if args.delete_data && key != KEY_FILE => text += &format!("\n{key} is still there. Delete it yourself if no copy of the database needs it: the secrets in one can only be read with this key."),
        Some(key) if !args.delete_data => text += &format!("\nKeep {} and {key} together, also in a backup: the secrets in the database can only be read with this key.", data_dir.display()),
        _ => {}
    }
    // The key and data that stays have just been named.
    let named = |o: &Path| Some(o) == key.map(Path::new) || o == Path::new(KEY_NOTE) || (o.parent() == Some(Path::new(CONFIG_DIR)) && o.file_name().is_some_and(|n| is_key(&n.to_string_lossy()))) || (!args.delete_data && (o.starts_with(data_dir) || data_dir.starts_with(o)));
    let others: Vec<&str> = others.iter().map(String::as_str).filter(|o| !named(Path::new(o))).collect();
    if !others.is_empty() {
        text += &format!("\nLeft alone, because Rhino Serve does not know these files: {}", others.join(", "));
    }
    text
}

/// Delete these entries of a folder, and the folder if that leaves it empty. Returns what else is in
/// it. Success means that they are really gone.
fn clear(sys: &Sys, dir: &Path, ours: &[&str]) -> Result<Vec<String>> {
    let path = sys.path(dir);
    for name in ours {
        delete_all(&path.join(name))?;
    }
    let mut rest = Vec::new();
    for entry in std::fs::read_dir(&path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !ours.contains(&name.as_str()) {
            rest.push(name);
        } else if !is_empty_dir(&entry.path()) {
            bail!("{} is still there", entry.path().display());
        }
    }
    // Fails for a folder where a disk is mounted; that stays, empty.
    let _ = std::fs::remove_dir(&path);
    rest.sort();
    Ok(rest)
}

fn is_app(unit: &str) -> bool {
    unit.strip_prefix("rhinoserve-").and_then(|u| u.strip_suffix(".service")).is_some_and(|id| id.parse::<i64>().is_ok())
}

/// Users that `prepare_project` created: `sv-<id>` whose home is `.../projects/<id>/home`. Somebody
/// else's `sv-1` has another home.
fn project_users(sys: &Sys) -> Result<Vec<String>> {
    Ok(std::fs::read_to_string(sys.path("/etc/passwd"))?
        .lines()
        .filter_map(|l| {
            let fields: Vec<&str> = l.split(':').collect();
            let id: i64 = fields[0].strip_prefix("sv-")?.parse().ok()?;
            fields.get(5)?.ends_with(&format!("/projects/{id}/home")).then(|| fields[0].to_string())
        })
        .collect())
}

fn remove_units(sys: &Sys) -> Result<()> {
    if sys.path(CADDY_UNIT).exists() {
        sys.ok("systemctl", &["disable", "--quiet", "rhinoserve-caddy.service"]);
        remove_if_there(&sys.path(CADDY_UNIT))?;
    }
    remove_if_there(&sys.path(UNIT))?;
    // `disable` removes these, but not if the unit file had been deleted by hand before.
    for unit in [UNIT, CADDY_UNIT] {
        remove_if_there(&sys.path(WANTED).join(unit.rsplit('/').next().unwrap_or_default()))?;
    }
    sys.ok("systemctl", &["reset-failed", "rhinoserve*"]);
    sys.run("systemctl", &["daemon-reload"]).map(drop)
}

fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_none())
}

/// Delete a file or folder. If a disk is mounted there, the folder itself stays, empty.
fn delete_all(path: &Path) -> Result<()> {
    remove_if_there(path).or_else(|e| if is_empty_dir(path) { Ok(()) } else { Err(e) })
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_folder_in_the_data_directory_is_deleted_with_the_data() {
        let paths = rhinoserve_core::paths::Paths::new("/d");
        for path in [paths.db(), paths.doppler_cache(1), paths.project_dir(1), paths.fetch_dir(), paths.uploads_dir()] {
            let name = path.strip_prefix("/d").unwrap().iter().next().unwrap().to_str().unwrap();
            assert!(super::DATA.contains(&name), "{name}");
        }
    }
}
