//! `rhinoserve uninstall`: everything but the owner's data goes, and the data too if asked.

use crate::install;
use crate::swap;
use crate::sys::{self, BIN, CONFIG_DIR, OPT_DIR, SERVICE, Settings, Sys, UNIT, ask, remove_if_there, say};
use anyhow::{Context, Result, bail};
use std::path::Path;

const CADDY_UNIT: &str = "/etc/systemd/system/rhinoserve-caddy.service";
/// Certificates: systemd keeps them in the first and links to it from the second.
const CADDY_STATE: [&str; 2] = ["/var/lib/private/rhinoserve-caddy", "/var/lib/rhinoserve-caddy"];
/// The owner's own changes, made with `systemctl edit`.
const DROP_INS: &str = "/etc/systemd/system/rhinoserve.service.d";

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
    let data = sys.path(&data_dir);
    let units = our_units(sys)?;
    let users = project_users(&std::fs::read_to_string(sys.path("/etc/passwd"))?);

    say(format!("This stops {} app(s) and removes Rhino Serve, its service{} and {} project user(s).", units.iter().filter(|u| is_app(u)).count(), if units.iter().any(|u| u == "rhinoserve-caddy.service") { ", Caddy" } else { "" }, users.len()));
    let owned: Vec<String> = [data_dir.to_string_lossy().as_ref(), CONFIG_DIR, CADDY_STATE[0], DROP_INS].into_iter().filter(|p| sys.path(p).exists()).map(str::to_string).collect();
    if args.delete_data {
        // The path comes from a settings file; make sure it is ours before deleting all of it.
        install::check_data_dir(&data_dir)?;
        if data.exists() && !data.join("rhinoserve.db").exists() && !data.join("projects").is_dir() {
            bail!("{} does not look like a data directory of Rhino Serve, so nothing was deleted", data_dir.display());
        }
        say("It also deletes, for good:");
        for path in &owned {
            let size = sys.run("du", &["-sh", &sys.path(path).to_string_lossy()]).ok().and_then(|t| t.split_whitespace().next().map(str::to_string)).unwrap_or_default();
            say(format!("  {path}  {size}{}", if Path::new(path) == data_dir { "  (your projects, files their apps wrote, logs, the database)" } else { "" }));
        }
        if settings.uses_postgres() {
            say("Your PostgreSQL database is not touched.");
        }
        match if args.yes { Some(true) } else { ask("Delete all of this?", false) } {
            Some(true) => {}
            Some(false) => bail!("nothing was changed"),
            None => bail!("nothing was changed. To delete the data without being asked, add --yes"),
        }
    } else if !args.yes && ask("Continue? Your data stays.", false) == Some(false) {
        bail!("nothing was changed");
    }

    sys.hold_signals();
    let mut problems = Vec::new();
    let mut step = |what: &str, result: Result<()>| match result {
        Ok(()) => say(format!("  {what}")),
        Err(e) => problems.push(format!("{what}: {e:#}")),
    };
    if sys.path(UNIT).exists() {
        step("stopped the service", sys.run("systemctl", &["disable", "--quiet", "--now", SERVICE]).map(drop));
    }
    if !units.is_empty() {
        let mut stop = vec!["stop"];
        stop.extend(units.iter().map(String::as_str));
        step(&format!("stopped {}", units.join(", ")), sys.run("systemctl", &stop).map(drop));
    }
    // Before the unit files: systemd keeps a unit for the swap file until it is told to read
    // everything again, which comes with those.
    match swap::remove(sys) {
        Ok(false) => {}
        result => step("removed the swap file", result.map(drop)),
    }
    step("removed the unit files", remove_units(sys));
    for user in &users {
        step(&format!("removed the user {user}"), sys.run("userdel", &[user]).map(drop));
    }
    let link = sys.path(crate::serveit::DATA_DIR);
    if std::fs::read_link(&link).is_ok_and(|to| to == data_dir) {
        step(&format!("removed the link {}", crate::serveit::DATA_DIR), remove_if_there(&link));
    }
    if args.delete_data {
        for path in &owned {
            step(&format!("deleted {path}"), delete_all(&sys.path(path)));
        }
        let _ = remove_if_there(&sys.path(CADDY_STATE[1]));
    } else if data.is_dir() {
        // Programs, and an older copy of the database: not needed without Rhino Serve.
        for leftover in ["previous", "updating", "download"].map(|name| data.join(name)).into_iter().filter(|p| p.exists()) {
            step(&format!("removed {}", leftover.display()), remove_if_there(&leftover));
        }
        // The project users are gone, and their numeric ids may go to someone else.
        step("closed the data to everyone but root", sys::make_dir(&data, 0o700));
    }
    if sys.path(OPT_DIR).exists() {
        step(&format!("removed {OPT_DIR}"), remove_if_there(&sys.path(OPT_DIR)));
    }
    if !problems.is_empty() {
        bail!("some things could not be removed:\n  {}\nThe program is still there: fix these and run `rhinoserve uninstall` again.", problems.join("\n  "));
    }
    remove_if_there(&sys.path(BIN))?;
    say(if args.delete_data {
        "Rhino Serve is gone, with its data.".to_string()
    } else {
        format!("Rhino Serve is gone. Your data is still in {}.\nInstalling it again on this server picks up where you left off.", owned.join(", "))
    });
    Ok(())
}

/// Everything named `rhinoserve-*`: apps, builds, Caddy. That prefix is ours.
fn our_units(sys: &Sys) -> Result<Vec<String>> {
    let text = sys.run("systemctl", &["list-units", "--all", "--plain", "--no-legend", "--no-pager", "rhinoserve-*"])?;
    Ok(text.lines().filter_map(|l| l.split_whitespace().next()).filter(|u| u.starts_with("rhinoserve-")).map(str::to_string).collect())
}

fn is_app(unit: &str) -> bool {
    unit.strip_prefix("rhinoserve-").and_then(|u| u.strip_suffix(".service")).is_some_and(|id| id.parse::<i64>().is_ok())
}

/// Users that `prepare_project` created: `sv-<id>` whose home is `.../projects/<id>/home`. Somebody
/// else's `sv-1` has another home.
fn project_users(passwd: &str) -> Vec<String> {
    passwd
        .lines()
        .filter_map(|l| {
            let fields: Vec<&str> = l.split(':').collect();
            let id: i64 = fields[0].strip_prefix("sv-")?.parse().ok()?;
            fields.get(5)?.ends_with(&format!("/projects/{id}/home")).then(|| fields[0].to_string())
        })
        .collect()
}

fn remove_units(sys: &Sys) -> Result<()> {
    if sys.path(CADDY_UNIT).exists() {
        sys.ok("systemctl", &["disable", "--quiet", "rhinoserve-caddy.service"]);
        remove_if_there(&sys.path(CADDY_UNIT))?;
    }
    remove_if_there(&sys.path(UNIT))?;
    sys.ok("systemctl", &["reset-failed", "rhinoserve*"]);
    sys.run("systemctl", &["daemon-reload"]).map(drop)
}

/// Delete a folder. If a disk is mounted there, the folder itself stays, empty.
fn delete_all(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(_) if std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_none()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.with_context(|| format!("deleting {}", path.display())),
    }
}
