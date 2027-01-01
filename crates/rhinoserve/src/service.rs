//! The systemd service: its unit, whether it is healthy, and replacing the program it runs with a
//! way back. `install`, `update` and `update --rollback` all go through [`put_in_place`].

use crate::update::order;
use crate::sys::{ask, BIN, SERVICE, Settings, Sys, UNIT, copy_file, db_files, free_bytes, human, make_dir, remove_if_there, rename, same_contents, say, sync_dir, write_file};
use anyhow::{Context, Result, bail};
use rhinoserve_core::db;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// * Apps run in units of their own (`rhinoserve-<id>.service`, started with `systemd-run`), so they
///   are not in this service's control group and nothing here stops them.
/// * `KillMode=mixed`: on stop, only the server is asked to finish. What it started itself (git,
///   curl) is killed once it has gone, instead of being interrupted under it.
/// * `OOMPolicy=continue`: if a child runs out of memory, the server and the proxy stay up.
/// * `StartLimitIntervalSec=0`: keep trying. At boot the network or a PostgreSQL server elsewhere
///   may not be ready yet, and giving up would leave every app down.
/// * `HOME`: git and ssh look for root's credentials there; systemd does not set it.
pub fn unit_file() -> String {
    format!(
        "# Written by rhinoserve, and written again by `rhinoserve install` and `rhinoserve update`.\n\
         # To change something, run `systemctl edit rhinoserve`: that is kept.\n\
         [Unit]\n\
         Description=Rhino Serve, deploys and dashboard\n\
         Documentation=https://github.com/neerajvipparla/rhinoserve\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=exec\n\
         Environment=HOME=/root\n\
         EnvironmentFile={}\n\
         ExecStart={BIN} serve\n\
         KillMode=mixed\n\
         TimeoutStopSec=30\n\
         OOMPolicy=continue\n\
         LimitNOFILE=65536\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        crate::sys::ENV_FILE
    )
}

/// What a rhinoserve binary says about itself, so that one version can install another.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    /// Database migrations it knows: (SQLite, PostgreSQL).
    pub schema: (i64, i64),
    pub unit: String,
}

impl Release {
    /// The running program.
    pub fn this() -> Self {
        Self { version: env!("CARGO_PKG_VERSION").into(), schema: db::schema_versions(), unit: unit_file() }
    }

    /// What `rhinoserve release-info` prints.
    pub fn describe(&self) -> String {
        format!("version={}\nschema-sqlite={}\nschema-postgres={}\n\n{}", self.version, self.schema.0, self.schema.1, self.unit)
    }

    /// Ask another binary. This is also the proof that it runs on this machine at all.
    pub fn of(sys: &Sys, binary: &Path) -> Result<Self> {
        let text = sys.run(binary, &["release-info"])?;
        Self::parse(&text).with_context(|| format!("{} does not look like a rhinoserve program", binary.display()))
    }

    fn parse(text: &str) -> Option<Self> {
        let (head, unit) = text.split_once("\n\n")?;
        let field = |name: &str| head.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix('='));
        Some(Self {
            version: field("version")?.to_string(),
            schema: (field("schema-sqlite")?.parse().ok()?, field("schema-postgres")?.parse().ok()?),
            unit: unit.to_string(),
        })
    }
}

pub fn is_active(sys: &Sys, unit: &str) -> bool {
    sys.ok("systemctl", &["is-active", "--quiet", unit])
}

/// Where this machine reaches the dashboard.
pub fn local_url(settings: &Settings) -> Result<String> {
    let mut addr = settings.bind()?;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() { [127, 0, 0, 1].into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
    }
    Ok(format!("http://{addr}"))
}

/// Wait until the service answers `/healthz` three times in a row without having been restarted in
/// between. Fails early if it keeps crashing.
pub fn wait_healthy(sys: &Sys, service: &str, url: &str) -> Result<()> {
    let url = format!("{url}/healthz");
    let deadline = Instant::now() + sys.patience;
    let (mut streak, mut streak_pid) = (0, String::new());
    // systemd does not always start counting at zero: stopping a unit that waits for its next
    // restart keeps the count, so a good version can inherit that of the broken one before it.
    let mut before = None;
    loop {
        let text = sys.run("systemctl", &["show", service, "-p", "ActiveState", "-p", "NRestarts", "-p", "MainPID"])?;
        let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix('=')).unwrap_or("").to_string();
        let (state, restarts, pid) = (field("ActiveState"), field("NRestarts").parse::<u64>().unwrap_or(0), field("MainPID"));
        if state == "failed" || restarts >= *before.get_or_insert(restarts) + 2 {
            bail!("it stops again right after starting");
        }
        // `-q`: no ~/.curlrc, and no proxy for a request to this machine.
        let answers = state == "active" && sys.ok("curl", &["-q", "-fsS", "--noproxy", "*", "--max-time", "3", "-o", "/dev/null", &url]);
        streak = match answers {
            true if pid == streak_pid => streak + 1,
            true => 1,
            false => 0,
        };
        streak_pid = pid;
        if streak == 3 {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("it did not answer on {url} within {} seconds", sys.patience.as_secs());
        }
        std::thread::sleep(sys.pause);
    }
}

/// Does the service run and answer?
pub fn works(sys: &Sys, url: &str) -> bool {
    is_active(sys, SERVICE) && wait_healthy(sys, SERVICE, url).is_ok()
}

/// The last lines the service logged, for an error message.
pub fn recent_log(sys: &Sys) -> String {
    let log = sys.run("journalctl", &["-u", SERVICE, "-n", "8", "--no-pager", "-o", "cat"]).unwrap_or_default();
    log.trim().lines().map(|l| format!("\n    {l}")).collect()
}

// ---- the version before, and its database ----
//
// A version and the database it last used are kept together in one folder in the data directory. The
// folder's NAME says what state things are in. Changing it is a single rename, so a power cut leaves
// one state or the other, never something in between that the next command could misread.

/// The new program, next to the one it is going to replace.
pub const STAGED: &str = ".rhinoserve.next";
/// Being put together, or no longer needed. Always safe to delete.
const PREPARING: &str = "preparing";
/// What was there before a change that has begun to replace things and has not finished.
pub const UPDATING: &str = "updating";
/// The same, once it is being put back. That has to be finished before anything else.
pub const RESTORING: &str = "restoring";
/// The same, after a change that worked: what `--rollback` goes back to.
pub const PREVIOUS: &str = "previous";
/// Databases that were moved out of the way and exist nowhere else. Only the owner deletes these.
pub const SET_ASIDE: &str = "set-aside";
/// In a kept folder: its database was replaced by another one, so nothing else has what is in it.
const ONLY_COPY: &str = "only-copy";
/// In the folder of a way back to another database: that one, until it is put in place. A single
/// rename does that, so whether it is still here says whether it was.
const NEXT: &str = "next.db";
/// In `previous`: the change went straight through, and the version after it has worked on the
/// database that grew out of this one. Without this mark, a kept database is never deleted. The mark is
/// written last and going back removes it, so whatever is cut short, fails or is not thought of here
/// costs disk space, not data.
pub const SPARE: &str = "spare";

/// Is the database in `previous` one that exists nowhere else?
pub fn previous_is_only_copy(data: &Path) -> bool {
    data.join(PREVIOUS).join(ONLY_COPY).exists()
}

/// Will the database in `previous` be kept, whatever comes?
pub fn previous_stays(data: &Path) -> bool {
    let previous = data.join(PREVIOUS);
    database_in(&previous).exists() && !previous.join(SPARE).exists()
}

/// What a program calls itself, for a sentence.
fn version_of(sys: &Sys, program: &Path, otherwise: &str) -> String {
    Release::of(sys, program).map_or_else(|_| otherwise.to_string(), |r| format!("version {}", r.version))
}

fn version_in(sys: &Sys, dir: &Path) -> String {
    version_of(sys, &dir.join("rhinoserve"), "the version before")
}

/// The database in one of the kept folders. The one from before the move still has serveit's name.
pub fn database_in(dir: &Path) -> PathBuf {
    let moved = dir.join("serveit.db");
    if moved.exists() { moved } else { dir.join("rhinoserve.db") }
}

/// Is this a database somebody can carry on with? Returns its layout number. One that is empty counts
/// as damaged: a version that has started has made its tables.
pub fn intact(db: &Path) -> Result<i64> {
    match db::sqlite_schema_version(db)? {
        0 => bail!("it is empty"),
        layout => Ok(layout),
    }
}

/// Keep a database for good, whatever happens to the original. Returns where. This gives the file a
/// second name, which needs no space and works even if the disk can no longer read all of it.
pub fn set_aside(data: &Path, db: &Path) -> Result<PathBuf> {
    let dir = data.join(SET_ASIDE);
    make_dir(&dir, 0o700)?;
    // The last program to close a database moves its write-ahead log into it, and that is this one.
    let _ = db::sqlite_schema_version(db);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let to = (now..).map(|n| dir.join(format!("rhinoserve-{n}.db"))).find(|p| !db_files(p).iter().any(|f| f.exists())).expect("some number is free");
    for (from, to) in db_files(db).iter().zip(db_files(&to)).filter(|(from, _)| from.exists()) {
        // Some file systems cannot give a file two names.
        std::fs::hard_link(from, &to).or_else(|_| copy_file(from, &to, 0o600))?;
    }
    sync_dir(&dir);
    Ok(to)
}

/// Delete one of the kept folders. A database in it is set aside first, unless it is a spare one and
/// the one in use can be read.
pub fn retire(sys: &Sys, data: &Path, name: &str) -> Result<()> {
    let dir = data.join(name);
    let db = database_in(&dir);
    let spare = dir.join(SPARE).exists() && intact(&data.join("rhinoserve.db")).is_ok();
    if db.exists() && !spare {
        let version = if db.ends_with("serveit.db") { "serveit (its secrets are not encrypted)".to_string() } else { version_in(sys, &dir) };
        let to = set_aside(data, &db)?;
        say(format!("Kept the database of {version} in {}, in case something is missing from the one in use now. Delete it when you are sure you do not need it.", to.display()));
    }
    discard(data, &dir)
}

/// Delete a folder that is not needed any more. It gets another name first, so that half of it is
/// never taken for the whole.
fn discard(data: &Path, dir: &Path) -> Result<()> {
    let scrap = data.join(PREPARING);
    remove_if_there(&scrap)?;
    if dir.exists() {
        rename(dir, &scrap)?;
    }
    remove_if_there(&scrap)
}

/// Copy a database that nobody has open, as it is, even if it is damaged.
fn copy_as_it_is(db: &Path, to: &Path) -> Result<()> {
    db_files(db).iter().zip(db_files(to)).filter(|(from, _)| from.exists()).try_for_each(|(from, to)| copy_file(from, &to, 0o600))
}

/// Put a database where another one is. There is one at every moment: after a power cut, a server that
/// finds none starts with an empty one.
fn move_in(from: &Path, db: &Path) -> Result<()> {
    // The write-ahead log of the one in use goes first: left next to another database file, SQLite
    // could replay it into that one. For the same reason the new one's comes last.
    db_files(db)[..2].iter().try_for_each(|f| remove_if_there(f))?;
    db_files(from).iter().zip(db_files(db)).rev().filter(|(from, _)| from.exists()).try_for_each(|(from, to)| rename(from, &to))
}

/// Put a saved database in the place of the one in use. The service must be stopped. Returns where the
/// one in use is now, if it was to be kept.
///
/// What needs space on the disk comes first, so if that runs out, nothing has changed.
pub fn replace_database(copy: &Path, db: &Path, keep: bool) -> Result<Option<PathBuf>> {
    let data = db.parent().context("the database is in a folder")?;
    let stage = data.join(PREPARING);
    let staged = stage.join("rhinoserve.db");
    let result = (|| {
        remove_if_there(&stage)?;
        make_dir(&stage, 0o700)?;
        copy_as_it_is(copy, &staged)?;
        let log = std::fs::metadata(&db_files(db)[0]).map_or(0, |m| m.len());
        let differs = db.exists() && (log > 0 || !same_contents(copy, db));
        let kept = if keep && differs { Some(set_aside(data, db)?) } else { None };
        move_in(&staged, db)?;
        Ok(kept)
    })();
    let _ = remove_if_there(&stage);
    result
}

/// Put back everything in `restoring`, which is then gone. The database and its program belong
/// together: if the database cannot be put back, the program is not either, and nothing is started.
fn restore(sys: &Sys, data: &Path, keep_current: bool) -> Result<()> {
    let from = data.join(RESTORING);
    let copy = from.join("rhinoserve.db");
    if copy.exists() {
        if let Some(kept) = replace_database(&copy, &data.join("rhinoserve.db"), keep_current).context("putting the database back")? {
            say(format!("  kept the database as it was until now in {}", kept.display()));
        }
        say("  put the database back");
    }
    if from.join("rhinoserve").is_file() {
        let version = version_in(sys, &from);
        write_file(&sys.path(UNIT), std::fs::read(from.join("rhinoserve.service"))?, 0o644)?;
        // The program goes last. `recover` takes it as the sign that everything is back.
        copy_file(&from.join("rhinoserve"), &sys.path(BIN), 0o755)?;
        sys.run("systemctl", &["daemon-reload"])?;
        say(format!("  put {version} back"));
    }
    discard(data, &from)
}

/// Finish, or take back, what an earlier command left half done. Every command that changes the
/// installation calls this first. True if that already is what somebody who asks to go back wants.
///
/// A server that works is never taken back: it can have been in use like that for weeks. What was
/// there before is kept as the previous version, where `--rollback` finds it.
pub fn recover(sys: &Sys, settings: &Settings, yes: bool) -> Result<bool> {
    let data = sys.path(settings.data_dir());
    let Some(name) = [RESTORING, UPDATING].into_iter().find(|name| data.join(name).exists()) else { return Ok(false) };
    let (dir, db, bin) = (data.join(name), data.join("rhinoserve.db"), sys.path(BIN));
    let (saved, copy) = (dir.join("rhinoserve"), dir.join("rhinoserve.db"));
    // Was that change itself a way back, to another database? And is that one in place? If it is being
    // undone, nobody can tell which one is.
    let only_copy = dir.join(ONLY_COPY).exists();
    let arrived = name == UPDATING && only_copy && !dir.join(NEXT).exists();
    let url = local_url(settings)?;
    let damage = if settings.uses_postgres() || !(db.exists() || copy.exists()) { None } else { intact(&db).err() };
    let old = version_in(sys, &dir);

    let same = same_contents(&saved, &bin);
    if same && !arrived {
        // The program is the first thing to be replaced and the last to be put back. So nothing was
        // replaced yet, or everything is back. Or the owner has put the program back by hand, and the
        // database in here is the only good one.
        say(format!("An earlier change was cut short, and {old} is in place."));
        retire(sys, &data, name)?;
        sys.run("systemctl", &["daemon-reload"])?;
        if !is_active(sys, SERVICE) {
            say("Starting it again");
            if let Err(e) = start(sys, &url) {
                say(format!("It did not start: {e:#}"));
            }
        }
        return Ok(false);
    }
    let works = damage.is_none() && works(sys, &url);
    let had_program = saved.is_file();
    // Without a program there was no version before, only a database. And a way back that changed the
    // program and not the database has not arrived: where it leads is still in `previous`.
    if (!had_program && (works || name == UPDATING)) || (works && only_copy && !arrived) {
        retire(sys, &data, name)?;
        return Ok(false);
    }
    let new = version_of(sys, &bin, "another version");
    let change = if had_program && !same { format!("An earlier change from {old} to {new}") } else { "An earlier change".to_string() };
    if works {
        let database = if copy.exists() { " Later updates do not delete its database either." } else { "" };
        say(format!("{change} was cut short, but {new} works, so it stays. What was there before is kept as the previous version.{database}"));
        finish(sys, &data, name, false)?;
        return Ok(arrived);
    }

    let problem = damage.map_or_else(|| "the service does not work now".to_string(), |e| format!("the database in use now cannot be read ({e:#})"));
    say(format!("{change} was cut short, and {problem}."));
    let (back, kept) = match (had_program, copy.exists()) {
        (true, false) => (old.clone(), String::new()),
        (program, _) => (if program { format!("{old} and its database") } else { "the database from before".into() }, format!(" The database in use now is kept, in {}.", settings.data_dir().join(SET_ASIDE).display())),
    };
    match if yes { Some(true) } else { ask(&format!("Go back to {back}?{kept}"), true) } {
        Some(true) => {}
        Some(false) => bail!("nothing was changed"),
        None => bail!("nothing was changed. To go back to {back} without being asked, add --yes"),
    }
    if name == UPDATING {
        rename(&dir, &data.join(RESTORING))?;
    }
    say(format!("Going back to {back}:"));
    sys.hold_signals();
    if sys.path(UNIT).exists() {
        sys.run("systemctl", &["stop", SERVICE])?;
    }
    restore(sys, &data, true).with_context(|| cannot_go_back(settings))?;
    if !had_program {
        return Ok(false);
    }
    start(sys, &url).with_context(|| format!("everything from before is in place again, but {old} did not start"))?;
    say(format!("{} is running again.", capital(&old)));
    // If that change was itself a way back, it still has to be made.
    Ok(!only_copy)
}

fn capital(text: &str) -> String {
    text[..1].to_uppercase() + &text[1..]
}

/// The change worked: what was there before becomes `previous`. Its database is a `spare` one if
/// nothing was cut short and the one in use grew out of it.
pub fn finish(sys: &Sys, data: &Path, name: &str, spare: bool) -> Result<()> {
    let previous = data.join(PREVIOUS);
    retire(sys, data, PREVIOUS)?;
    rename(&data.join(name), &previous)?;
    if spare { write_file(&previous.join(SPARE), "", 0o600) } else { Ok(()) }
}

/// What the owner has to know when the way back is blocked.
fn cannot_go_back(settings: &Settings) -> String {
    let dir = settings.data_dir().join(RESTORING);
    let mut text = format!("the version before and its database could not be put back. Both are safe in {0}; do not delete it. Once the problem is solved, run `{0}/rhinoserve update --rollback`, which finishes going back", dir.display());
    if settings.uses_postgres() {
        text += ". If that version then says that the database was created by a newer one, restore your PostgreSQL backup and run `systemctl restart rhinoserve`";
    }
    text
}

/// Refuse to put a version on a database it cannot read, and get the owner's word for a change that
/// cannot be taken back. Call before changing anything.
pub fn check_schema(sys: &Sys, settings: &Settings, release: &Release, yes: bool) -> Result<()> {
    if settings.uses_postgres() {
        // The installed program brought the database to what it knows.
        let Ok(installed) = Release::of(sys, &sys.path(BIN)) else { return Ok(()) };
        if release.schema.1 < installed.schema.1 {
            bail!("version {} is from before the last change to the database layout and cannot use your PostgreSQL database as it is now. Restore the backup you made before that update first, or stay on version {}.", release.version, installed.version);
        }
        if release.schema.1 > installed.schema.1 {
            say("Your data is in PostgreSQL and this version changes its layout. Rhino Serve does not back up PostgreSQL, and the old version cannot use the changed database.");
            if !yes && ask("Do you have a backup of it, made just now?", false) != Some(true) {
                bail!("nothing was changed. Back up the PostgreSQL database first, then run this again and answer yes (or add --yes)");
            }
        }
        return Ok(());
    }
    let db = sys.path(settings.data_dir()).join("rhinoserve.db");
    if db.exists() {
        // An empty one is fine on a new server, but not where there was another one before.
        let had_one = database_in(&sys.path(settings.data_dir()).join(PREVIOUS)).exists();
        let current = if had_one { intact(&db) } else { db::sqlite_schema_version(&db) }.context("the database cannot be read, so nothing was changed. `rhinoserve update --rollback` can bring back the copy from before the last update")?;
        if release.schema.0 < current {
            bail!("version {} is from before the last change to the database layout and cannot read the database as it is now. Nothing was changed.
`rhinoserve update --rollback` goes back to the previous version together with the database copy from that time.", release.version);
        }
    }
    Ok(())
}

/// Replace the program and unit, and start it. The database is copied first, while the service is
/// stopped, so the copy misses nothing. If the new version does not become healthy, the old
/// program, unit and database come back. `database` replaces the current one (for a rollback).
/// Call [`recover`] before this.
pub fn put_in_place(sys: &Sys, settings: &Settings, binary: &Path, release: &Release, database: Option<&Path>) -> Result<()> {
    let data = sys.path(settings.data_dir());
    let (bin, unit, db) = (sys.path(BIN), sys.path(UNIT), data.join("rhinoserve.db"));
    let (preparing, updating) = (data.join(PREPARING), data.join(UPDATING));
    let url = local_url(settings)?;
    let has_db = !settings.uses_postgres() && db.exists();
    let old_unit = std::fs::read(&unit).ok().filter(|_| bin.is_file());

    // Everything slow or likely to fail comes first, while the old version is still serving.
    remove_if_there(&preparing)?;
    // Before the first copy, so that a refusal leaves nothing on a disk that is full already.
    let size = |files: &[PathBuf]| files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum::<u64>();
    let need = size(&[binary.into(), bin.clone()]) + if has_db { size(&db_files(&db)) * 2 } else { 0 } + database.map_or(0, |d| size(&db_files(d))) + (50 << 20);
    let free = sys.free.map_or_else(|| free_bytes(&data), Ok)?;
    if free < need {
        bail!("not enough disk space to keep a copy of the program and the database: {} needed in {}, {} free. Nothing was changed.", human(need), settings.data_dir().display(), human(free));
    }
    make_dir(&preparing, 0o700)?;
    let staged = bin.with_file_name(STAGED);
    copy_file(binary, &staged, 0o755)?;
    if let Some(unit) = &old_unit {
        copy_file(&bin, &preparing.join("rhinoserve"), 0o755)?;
        write_file(&preparing.join("rhinoserve.service"), unit, 0o644)?;
    }
    if let Some(copy) = database {
        copy_as_it_is(copy, &preparing.join(NEXT))?;
    }
    let old = version_in(sys, &preparing);
    // The owner may go back because of what the version in use did to the data. So the copy from before
    // it is not a spare one, even if this is cut short: the mark goes before anything is replaced.
    // Two builds can have the same number, so only a higher one is surely not a way back.
    let older = |installed: Release| !matches!((order(&release.version), order(&installed.version)), (Ok(new), Ok(now)) if new > now);
    if database.is_some() || binary.starts_with(data.join(PREVIOUS)) || Release::of(sys, &bin).map_or(true, older) {
        remove_if_there(&data.join(PREVIOUS).join(SPARE))?;
    }

    sys.hold_signals();
    let mut starting = false;
    let result = (|| -> Result<()> {
        if old_unit.is_some() {
            say("Stopping Rhino Serve (your apps keep running)");
            sys.run("systemctl", &["stop", SERVICE])?;
        }
        if has_db {
            let copy = preparing.join("rhinoserve.db");
            db::copy_sqlite(&db, &copy).or_else(|e| match database {
                Some(_) => copy_as_it_is(&db, &copy), // the other one replaces it because it is damaged
                None => Err(e),
            }).context("copying the database")?;
            if database.is_some() {
                write_file(&preparing.join(ONLY_COPY), "", 0o600)?;
            }
            say("Copied the database");
        }
        // From here on things are replaced, and the folder's name says so.
        rename(&preparing, &updating)?;
        // The program goes first. `recover` relies on it: as long as the old one is there, nothing was
        // replaced.
        rename(&staged, &bin)?;
        write_file(&unit, &release.unit, 0o644)?;
        sys.run("systemctl", &["daemon-reload"])?;
        if database.is_some() {
            move_in(&updating.join(NEXT), &db)?;
            say("Put the other database in place");
        }
        say(format!("Starting version {}", release.version));
        starting = true;
        start(sys, &url)
    })();
    let Err(e) = result else {
        if old_unit.is_none() && !has_db {
            return discard(&data, &updating);
        }
        return finish(sys, &data, UPDATING, database.is_none()).with_context(|| format!("version {} is running, but tidying up after it failed", release.version));
    };

    let what = if starting { "did not start" } else { "could not be put in place" };
    say(format!("Version {} {what}.", release.version));
    let _ = std::fs::remove_file(&staged);
    say("Going back:");
    let back = (|| -> Result<()> {
        if updating.exists() {
            sys.run("systemctl", &["stop", SERVICE]).with_context(|| format!("stopping version {} failed. The version before and its database are safe in {1}; do not delete it. Once the problem is solved, run `{1}/rhinoserve update --rollback`, which goes back to them", release.version, settings.data_dir().join(UPDATING).display()))?;
            rename(&updating, &data.join(RESTORING))?;
            restore(sys, &data, false).with_context(|| cannot_go_back(settings))?;
        } else {
            remove_if_there(&preparing)?;
        }
        if old_unit.is_some() {
            sys.run("systemctl", &["start", SERVICE])
                .and_then(|_| wait_healthy(sys, SERVICE, &url))
                .map_err(|e| anyhow::anyhow!("{old} and its database are in place again, but it does not start: {e:#}{}", recent_log(sys)))?;
            say(format!("  started {old}"));
        }
        Ok(())
    })();
    match back {
        Err(problem) => bail!("version {} {what}, and going back did not fully work: {problem:#}\nWhy version {} {what}: {e:#}", release.version, release.version),
        Ok(()) if old_unit.is_none() => bail!("Rhino Serve {what}: {e:#}\nIt is stopped and off. Fix the problem and run the same command again."),
        Ok(()) => bail!("version {} {what}, so {old} is back and running with the database as it was. Nothing was lost.\nWhy: {e:#}", release.version),
    }
}

/// Enable and start the service and wait until it is healthy. Errors include what it logged.
pub fn start(sys: &Sys, url: &str) -> Result<()> {
    let was_enabled = sys.ok("systemctl", &["is-enabled", "--quiet", SERVICE]);
    let result = sys.run("systemctl", &["enable", "--quiet", SERVICE])
        .and_then(|_| sys.run("systemctl", &["restart", SERVICE]))
        .and_then(|_| wait_healthy(sys, SERVICE, url))
        .map_err(|e| anyhow::anyhow!("{e:#}{}", recent_log(sys)));
    if result.is_err() && !was_enabled {
        // Not at the next boot either: nobody has seen it work.
        sys.ok("systemctl", &["disable", "--quiet", "--now", SERVICE]);
    }
    result
}

/// systemd makes it for the slices `rhinoserve-<project id>.slice`, and keeps it when they are gone.
const SLICES: &str = "rhinoserve.slice";

/// Everything named `rhinoserve-*`: apps, builds, workers, Caddy, and the slices of projects with the one
/// that holds them. That prefix is ours. systemd also lists the
/// name of a unit whose file is gone while something still refers to it. Unless that is running, there
/// is nothing to stop, and systemd would call it an error to try.
pub fn our_units(sys: &Sys) -> Result<Vec<String>> {
    let text = sys.run("systemctl", &["list-units", "--all", "--plain", "--no-legend", "--no-pager", "rhinoserve*"])?;
    let unit = |line: &str| {
        let mut words = line.split_whitespace();
        let (name, load, active) = (words.next()?, words.next()?, words.next()?);
        let only_a_name = ["not-found", "error", "bad-setting"].contains(&load) && active == "inactive";
        ((name.starts_with("rhinoserve-") || name == SLICES) && !only_a_name).then(|| name.to_string())
    };
    Ok(text.lines().filter_map(unit).collect())
}

pub fn stop_units(sys: &Sys, units: &[String]) -> Result<()> {
    if units.is_empty() {
        return Ok(());
    }
    let args: Vec<&str> = std::iter::once("stop").chain(units.iter().map(String::as_str)).collect();
    sys.run("systemctl", &args).map(drop)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testing::Server;
    use rhinoserve_core::db::Db;

    #[test]
    fn a_release_describes_itself_in_a_way_another_version_can_read() {
        let this = Release::this();
        assert_eq!(Release::parse(&this.describe()), Some(this));
        assert_eq!(Release::parse("hello"), None);
        assert_eq!(Release::parse("version=1\n\n[Unit]"), None);
    }

    #[test]
    fn the_unit_keeps_apps_and_the_server_apart() {
        let unit = unit_file();
        for line in ["Type=exec", "EnvironmentFile=/etc/rhinoserve/rhinoserve.env", "ExecStart=/usr/local/bin/rhinoserve serve", "KillMode=mixed", "OOMPolicy=continue", "LimitNOFILE=65536", "Restart=on-failure", "StartLimitIntervalSec=0", "WantedBy=multi-user.target"] {
            assert!(unit.lines().any(|l| l == line), "missing {line}");
        }
    }

    #[test]
    fn the_dashboard_is_found_wherever_it_listens() {
        let url = |bind: &str| local_url(&Settings(vec![("RHINOSERVE_BIND".into(), bind.into())])).unwrap();
        assert_eq!(url("0.0.0.0:9000"), "http://127.0.0.1:9000");
        assert_eq!(url("[::]:9000"), "http://[::1]:9000");
        assert_eq!(url("10.0.0.5:80"), "http://10.0.0.5:80");
        assert_eq!(local_url(&Settings::default()).unwrap(), "http://127.0.0.1:8080");
    }

    const DB: &str = "/srv/rhinoserve/rhinoserve.db";

    /// Version 1 installed and running, with one user in the database and its app running.
    pub fn installed() -> Server {
        let s = Server::new();
        Db::open(&s.path(DB)).unwrap().create_user("owner", "hash").unwrap();
        s.write("/active/rhinoserve-7.service", "");
        let v1 = s.program("1.0.0", db::schema_versions(), "");
        put(&s, &v1, None).unwrap();
        assert_eq!(s.installed(), "1.0.0");
        s
    }

    fn put(s: &Server, program: &Path, database: Option<&Path>) -> Result<()> {
        put_in_place(&s.sys, &Settings::default(), program, &Release::of(&s.sys, program)?, database)
    }

    fn users(s: &Server, db: &str) -> i64 {
        Db::open(&s.path(db)).unwrap().user_count().unwrap()
    }

    #[test]
    fn a_new_version_replaces_the_old_one_which_is_kept_with_its_database() {
        let s = installed();
        put(&s, &s.program("1.1.0", db::schema_versions(), ""), None).unwrap();
        assert_eq!(s.installed(), "1.1.0");
        assert!(s.read(UNIT).contains("1.1.0") && s.active(SERVICE));
        let previous = Release::of(&s.sys, &s.path("/srv/rhinoserve/previous/rhinoserve")).unwrap();
        assert_eq!(previous.version, "1.0.0");
        assert_eq!(users(&s, "/srv/rhinoserve/previous/rhinoserve.db"), 1);
        assert_eq!((s.mode("/srv/rhinoserve/previous"), s.mode(BIN)), (0o700, 0o755));
        assert!(!s.exists("/srv/rhinoserve/updating") && !s.exists("/usr/local/bin/.rhinoserve.next"));
        assert!(s.active("rhinoserve-7.service") && !s.calls("systemctl").iter().any(|c| c.contains("rhinoserve-7")), "apps are not touched");
    }

    #[test]
    fn a_version_that_does_not_start_leaves_the_old_one_running_on_the_old_database() {
        let s = installed();
        put(&s, &s.program("1.1.0", db::schema_versions(), ""), None).unwrap();
        // Ruins the database, leaves a write-ahead log behind, and crashes.
        let broken = s.program("1.2.0", db::schema_versions(), "echo junk >$R/srv/rhinoserve/rhinoserve.db; echo junk >$R/srv/rhinoserve/rhinoserve.db-wal; exit 1");
        let err = put(&s, &broken, None).unwrap_err().to_string();
        assert!(err.contains("version 1.1.0 is back and running") && err.contains("the last thing it logged"), "{err}");
        assert_eq!(s.installed(), "1.1.0");
        assert!(s.read(UNIT).contains("1.1.0") && s.active(SERVICE) && !s.exists("/crashed/rhinoserve.service"));
        assert_eq!(users(&s, DB), 1);
        assert_eq!(s.mode(DB), 0o600);
        let previous = Release::of(&s.sys, &s.path("/srv/rhinoserve/previous/rhinoserve")).unwrap();
        assert_eq!(previous.version, "1.0.0", "a failed update does not cost the version before");
        assert!(!s.exists("/srv/rhinoserve/updating"));
    }

    #[test]
    fn a_full_disk_is_noticed_before_anything_is_written() {
        let mut s = installed();
        s.sys.free = Some(40 << 20);
        let calls = s.calls("systemctl").len();
        let err = put(&s, &s.program("1.1.0", db::schema_versions(), ""), None).unwrap_err().to_string();
        assert!(err.contains("not enough disk space") && err.contains("40 MB free"), "{err}");
        assert!(!s.exists("/srv/rhinoserve/updating") && !s.exists("/usr/local/bin/.rhinoserve.next"));
        assert_eq!((s.installed().as_str(), s.calls("systemctl").len()), ("1.0.0", calls));
    }

    #[test]
    fn if_the_service_cannot_be_stopped_everything_stays_until_the_next_command_goes_back() {
        let s = installed();
        // The new version breaks systemctl itself.
        let worst = s.program("1.1.0", db::schema_versions(), ": >$R/fail/systemctl; exit 1");
        let err = put(&s, &worst, None).unwrap_err().to_string();
        assert!(err.contains("going back did not fully work") && err.contains("/srv/rhinoserve/updating") && err.contains("do not delete it"), "{err}");
        assert_eq!(users(&s, "/srv/rhinoserve/updating/rhinoserve.db"), 1);

        std::fs::remove_file(s.path("/fail/systemctl")).unwrap();
        assert!(recover(&s.sys, &Settings::default(), true).unwrap());
        assert_eq!((s.installed().as_str(), users(&s, DB), s.active(SERVICE)), ("1.0.0", 1, true));
        assert!(!s.exists("/srv/rhinoserve/updating") && !s.exists("/srv/rhinoserve/restoring"));
    }

    #[test]
    fn a_database_that_cannot_be_put_back_keeps_its_program_company_until_it_can() {
        let s = installed();
        // The new version ruins the database, and the copy cannot be made. On a real server that would
        // be a full disk; here, a part of the saved database is a folder.
        let bad = s.program("1.1.0", db::schema_versions(), "echo junk >$R/srv/rhinoserve/rhinoserve.db; mkdir $R/srv/rhinoserve/updating/rhinoserve.db-wal; exit 1");
        let err = put(&s, &bad, None).unwrap_err().to_string();
        assert!(err.contains("Both are safe in /srv/rhinoserve/restoring; do not delete it"), "{err}");
        assert_eq!(s.installed(), "1.1.0", "the old program does not come back without its database");
        assert!(!s.active(SERVICE));

        // Trying again before the problem is solved loses nothing.
        s.write("/fail/systemctl", "");
        assert!(recover(&s.sys, &Settings::default(), true).is_err());
        std::fs::remove_file(s.path("/fail/systemctl")).unwrap();
        std::fs::remove_dir(s.path("/srv/rhinoserve/restoring/rhinoserve.db-wal")).unwrap();
        assert_eq!(users(&s, "/srv/rhinoserve/restoring/rhinoserve.db"), 1);

        // Nobody knows how long ago that was, so somebody has to agree.
        let err = recover(&s.sys, &Settings::default(), false).unwrap_err().to_string();
        assert!(err.contains("nothing was changed") && err.contains("--yes"), "{err}");
        assert!(recover(&s.sys, &Settings::default(), true).unwrap());
        assert_eq!((s.installed().as_str(), users(&s, DB), s.active(SERVICE)), ("1.0.0", 1, true));
        assert!(!s.exists("/srv/rhinoserve/restoring"));
    }

    /// A server that finds no database makes an empty one, and its owner finds no users or projects.
    #[test]
    fn there_is_a_database_even_while_it_is_being_replaced() {
        let s = installed();
        let (db, copy) = (s.path(DB), s.path("/saved.db"));
        db::copy_sqlite(&db, &copy).unwrap();
        sql(&db, "INSERT INTO users (username, password_hash, created_at) VALUES ('later', 'h', 1)");
        let before = databases(&s);

        // No room for the copy: nothing has changed.
        std::fs::create_dir(s.path("/saved.db-wal")).unwrap();
        replace_database(&copy, &db, true).unwrap_err();
        assert_eq!(databases(&s), before);
        assert_eq!(std::fs::read_dir(s.path("/srv/rhinoserve")).unwrap().filter(|e| e.as_ref().unwrap().file_name() == PREPARING).count(), 0);
        std::fs::remove_dir(s.path("/saved.db-wal")).unwrap();

        // Somebody who looks all the time never finds it missing.
        let looking = std::sync::atomic::AtomicBool::new(true);
        std::thread::scope(|scope| {
            let missing = scope.spawn(|| {
                let mut missing = 0;
                while looking.load(std::sync::atomic::Ordering::Relaxed) {
                    missing += usize::from(!db.exists());
                }
                missing
            });
            let replaced: Vec<Result<()>> = (0..50).map(|_| {
                Db::open(&db)?.create_user("later", "hash").ok();
                replace_database(&copy, &db, true).map(drop)
            }).collect();
            looking.store(false, std::sync::atomic::Ordering::Relaxed);
            assert!(replaced.iter().all(Result::is_ok), "{replaced:?}");
            assert_eq!(missing.join().unwrap(), 0);
        });
        let all = databases(&s);
        assert_eq!((users(&s, DB), all.len(), all.iter().filter(|d| d.len() == 2).count()), (1, before.len() + 50, 50), "and every one that was replaced is kept");
    }

    /// Add a user as a service does that is killed right after: only to the write-ahead log.
    fn add_to_the_log_only(db: &Path, user: &str) {
        // Copied while it is open: closing it would empty the log into the database.
        let add = format!("PRAGMA journal_mode = WAL; INSERT INTO users (username, password_hash, created_at) VALUES ('{user}', 'h', 1)");
        let copy_both = format!(".shell cp {0} {0}.keep; cp {0}-wal {0}-wal.keep", db.display());
        assert!(std::process::Command::new("sqlite3").arg(db).args([add, copy_both]).status().unwrap().success());
        for suffix in ["", "-wal"] {
            std::fs::rename(format!("{}{suffix}.keep", db.display()), format!("{}{suffix}", db.display())).unwrap();
        }
        assert!(std::fs::metadata(&db_files(db)[0]).unwrap().len() > 0);
    }

    /// What was written last can still be in the write-ahead log, if the service was killed.
    #[test]
    fn what_is_only_in_the_log_of_a_database_is_kept_with_it() {
        let s = installed();
        let (db, copy) = (s.path(DB), s.path("/saved.db"));
        db::copy_sqlite(&db, &copy).unwrap();
        add_to_the_log_only(&db, "later");
        std::fs::copy(&db, &copy).unwrap(); // without the log, the two are the same
        replace_database(&copy, &db, true).unwrap();
        assert!(databases(&s).contains(&vec!["later".to_string(), "owner".to_string()]), "{:?}", databases(&s));
        assert_eq!(users(&s, DB), 1);
    }

    #[test]
    fn a_failure_before_the_start_is_not_called_a_failed_start() {
        let s = installed();
        Db::open(&s.path(DB)).unwrap();
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(s.path(&format!("{DB}{suffix}")));
        }
        s.write(DB, &"junk".repeat(4000));
        let err = put(&s, &s.program("1.1.0", db::schema_versions(), ""), None).unwrap_err().to_string();
        assert!(err.contains("could not be put in place") && !err.contains("did not start") && err.contains("copying the database"), "{err}");
        assert!(s.installed() == "1.0.0" && s.active(SERVICE) && s.read(DB).starts_with("junk"), "left as it was");
    }

    /// Every database there is, as the names of the users in it.
    pub fn databases(s: &Server) -> Vec<Vec<String>> {
        let out = std::process::Command::new("find").arg(s.path("/srv")).args(["-name", "*.db", "-size", "+0"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().map(|f| sql(Path::new(f), "SELECT username FROM users ORDER BY username")).map(|t| t.lines().map(str::to_string).collect()).collect()
    }

    pub fn sql(db: &Path, text: &str) -> String {
        let out = std::process::Command::new("sqlite3").arg(db).arg(text).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Like a real one, it refuses a database from a later version, and brings an older one to its
    /// own layout. It leaves its name among the users. With a file `/flaky`, it does not start once.
    pub fn realistic(s: &Server, version: &str, layout: i64) -> PathBuf {
        let db = "$R/srv/rhinoserve/rhinoserve.db";
        s.program(version, (layout, 1), &format!("[ -e $R/flaky ] && rm $R/flaky && exit 1\n[ \"$(sqlite3 {db} 'PRAGMA user_version')\" -le {layout} ] || exit 1\nsqlite3 {db} \"PRAGMA user_version = {layout}; INSERT OR IGNORE INTO users (username, password_hash, created_at) VALUES ('{version}', 'h', 1)\""))
    }

    #[test]
    fn a_power_cut_at_any_moment_leaves_every_version_its_database_and_loses_none() {
        let mut s = Server::new();
        let (v1, v2) = (realistic(&s, "1.0.0", 12), realistic(&s, "2.0.0", 13));
        let v3 = s.program("3.0.0", (14, 1), "sqlite3 $R/srv/rhinoserve/rhinoserve.db 'PRAGMA user_version = 14; DELETE FROM users'; exit 1");
        Db::open(&s.path(DB)).unwrap();
        sql(&s.path(DB), "PRAGMA user_version = 12");
        put(&s, &v1, None).unwrap();
        s.film();
        put(&s, &v2, None).unwrap();
        // Back to version 1 and its database, and forward again to version 2 and its own.
        for _ in 0..2 {
            let previous = s.path("/srv/rhinoserve/previous");
            put(&s, &previous.join("rhinoserve"), Some(&previous.join("rhinoserve.db"))).unwrap();
        }
        assert_eq!((s.installed().as_str(), sql(&s.path(DB), "SELECT group_concat(username) FROM users").as_str()), ("2.0.0", "1.0.0,2.0.0"));
        put(&s, &v3, None).unwrap_err();
        let moments = s.moments();
        assert!(moments.len() > 15, "{}", moments.len());

        for moment in &moments {
            s.power_cut_at(moment);
            let before = databases(&s);
            recover(&s.sys, &Settings::default(), true).unwrap_or_else(|e| panic!("{}: {e:#}", moment.display()));
            let (version, users) = (s.installed(), sql(&s.path(DB), "SELECT group_concat(username) FROM users"));
            let layout = sql(&s.path(DB), "PRAGMA user_version");
            assert!(s.active(SERVICE) && !s.exists("/crashed/rhinoserve.service"), "{}", moment.display());
            assert!([("1.0.0", "12", "1.0.0"), ("2.0.0", "13", "1.0.0,2.0.0")].contains(&(&version, &layout, &users)), "{}: {version} on layout {layout} with {users}", moment.display());
            assert!(!s.exists("/srv/rhinoserve/updating") && !s.exists("/srv/rhinoserve/restoring"), "{}", moment.display());
            let after = databases(&s);
            for old in &before {
                assert!(after.iter().any(|new| old.iter().all(|user| new.contains(user))), "{}: {old:?} is gone, left are {after:?}", moment.display());
            }
        }
    }

    const ADD_LATER: &str = "INSERT OR IGNORE INTO users (username, password_hash, created_at) VALUES ('weeks-later', 'h', 1)";

    /// The next command, two updates and uninstalling: each database that was there `before` is still
    /// there after each of them, or one that has everything that was in it.
    pub fn nothing_is_lost_from_here_on(s: &Server, before: &[Vec<String>], at: &str) {
        let check = |after: &str| {
            let left = databases(s);
            for old in before {
                assert!(left.iter().any(|new| old.iter().all(|user| new.contains(user))), "{at}, {after}: {old:?} is gone, left are {left:?}");
            }
        };
        recover(&s.sys, &Settings::default(), true).unwrap_or_else(|e| panic!("{at}: {e:#}"));
        check("the next command");
        for version in ["8.0.0", "9.0.0"] {
            put(s, &s.program(version, (99, 1), ""), None).unwrap_or_else(|e| panic!("{at}: {e:#}"));
            check(version);
        }
        crate::uninstall::run(&s.sys, &crate::uninstall::Args { delete_data: false, yes: true }).unwrap();
        check("uninstalling");
    }

    /// Version 2 was worked on for two weeks. Then back to version 1, which has its own database.
    fn back_on_version_1() -> Server {
        let s = Server::new();
        Db::open(&s.path(DB)).unwrap();
        sql(&s.path(DB), "PRAGMA user_version = 12");
        for (version, layout) in [("1.0.0", 12), ("2.0.0", 13)] {
            put(&s, &realistic(&s, version, layout), None).unwrap();
        }
        let add = |user: &str| sql(&s.path(DB), &format!("INSERT INTO users (username, password_hash, created_at) VALUES ('{user}', 'h', 1)"));
        add("two-weeks-of-work");
        swap(&s).unwrap();
        add("back-on-1"); // so that neither database has all that is in the other
        s
    }

    /// Go to the version in `previous` and its database.
    fn swap(s: &Server) -> Result<()> {
        let previous = s.path("/srv/rhinoserve/previous");
        put(s, &previous.join("rhinoserve"), Some(&previous.join("rhinoserve.db")))
    }

    /// A change goes wrong and is cut short, the version that is there then works for weeks, and life
    /// goes on.
    #[test]
    fn what_a_power_cut_leaves_survives_weeks_of_work_two_updates_and_uninstalling() {
        let changes: [fn(&Server); 2] = [
            // Forward again to version 2, which does not start this once.
            |s| {
                s.write("/flaky", "");
                swap(s).unwrap_err();
            },
            // Version 3 throws the users out and fails, and there is no room for going back.
            |s| {
                let db = "$R/srv/rhinoserve/rhinoserve.db";
                let v3 = s.program("3.0.0", (14, 1), &format!("[ -e $R/room ] && exit 0\nsqlite3 {db} 'PRAGMA user_version = 14; DELETE FROM users'; mkdir $R/srv/rhinoserve/updating/rhinoserve.db-wal; exit 1"));
                let err = put(s, &v3, None).unwrap_err().to_string();
                assert!(err.contains("do not delete it"), "{err}");
            },
        ];
        for (number, change) in changes.iter().enumerate() {
            let mut s = back_on_version_1();
            s.film_files();
            change(&s);
            let moments = s.moments();
            assert!(moments.len() > 10, "{}", moments.len());
            for moment in moments {
                s.power_cut_at(&moment);
                // The owner has made room, and systemd tries again.
                for dir in [UPDATING, RESTORING] {
                    let _ = std::fs::remove_dir(s.path(&format!("/srv/rhinoserve/{dir}/rhinoserve.db-wal")));
                }
                s.write("/room", "");
                s.sys.run("systemctl", &["restart", SERVICE]).unwrap();
                if !s.exists("/crashed/rhinoserve.service") {
                    sql(&s.path(DB), ADD_LATER);
                }
                nothing_is_lost_from_here_on(&s, &databases(&s), &format!("change {number}, {}", moment.display()));
            }
        }
    }

    /// Going back failed, so the owner put the old program back by hand. It runs, on the database that
    /// the new one has ruined. That both programs are the same says nothing about the databases.
    #[test]
    fn a_program_put_back_by_hand_does_not_make_its_database_a_spare_one() {
        for room in ["", "mkdir $R/srv/rhinoserve/updating/rhinoserve.db-wal; "] {
            let s = installed();
            let v2 = s.program("1.1.0", db::schema_versions(), &format!("sqlite3 $R/srv/rhinoserve/rhinoserve.db 'DELETE FROM users'; {room}: >$R/fail/systemctl; exit 1"));
            put(&s, &v2, None).unwrap_err();
            std::fs::remove_file(s.path("/fail/systemctl")).unwrap();
            if !room.is_empty() {
                recover(&s.sys, &Settings::default(), true).unwrap_err();
                std::fs::remove_dir(s.path("/srv/rhinoserve/restoring/rhinoserve.db-wal")).unwrap();
            }
            let kept = s.path("/srv/rhinoserve").join(if room.is_empty() { UPDATING } else { RESTORING });
            std::fs::copy(kept.join("rhinoserve"), s.path(BIN)).unwrap();
            s.sys.run("systemctl", &["restart", SERVICE]).unwrap();
            nothing_is_lost_from_here_on(&s, &databases(&s), &kept.display().to_string());
        }
    }

    /// A database moves in before its log. Cut in between, it can be read, and misses what was done last.
    #[test]
    fn a_database_that_lost_its_log_on_the_way_is_not_the_reason_to_delete_the_whole_one() {
        let mut s = back_on_version_1();
        add_to_the_log_only(&s.path("/srv/rhinoserve/previous/rhinoserve.db"), "last-minute");
        s.film_files();
        swap(&s).unwrap();
        let between = |m: &&PathBuf| !m.join("srv/rhinoserve/updating/next.db").exists() && m.join("srv/rhinoserve/updating/next.db-wal").exists();
        let moments = s.moments();
        s.power_cut_at(moments.iter().find(between).expect("the database is in place and its log is not"));
        assert_eq!((intact(&s.path(DB)).unwrap(), s.exists("/crashed/rhinoserve.service")), (13, false), "it works");
        assert!(!sql(&s.path(DB), "SELECT username FROM users").contains("last-minute"), "and nobody notices");
        nothing_is_lost_from_here_on(&s, &databases(&s), "without its log");
    }

    #[test]
    fn an_older_layout_is_refused_and_a_postgres_change_needs_the_owners_word() {
        let s = installed();
        let (sqlite, pg) = db::schema_versions();
        let release = |schema| Release { version: "9".into(), schema, unit: String::new() };
        let check = |settings: &Settings, schema, yes| check_schema(&s.sys, settings, &release(schema), yes).map_err(|e| e.to_string());
        assert_eq!(check(&Settings::default(), (sqlite, 0), false), Ok(()));
        assert!(check(&Settings::default(), (sqlite - 1, pg), true).unwrap_err().contains("--rollback"), "not even with --yes");

        let postgres = Settings(vec![("RHINOSERVE_DATABASE_URL".into(), "postgres://h/db".into())]);
        assert_eq!(check(&postgres, (0, pg), false), Ok(()));
        assert!(check(&postgres, (0, pg - 1), true).unwrap_err().contains("PostgreSQL"));
        assert!(check(&postgres, (0, pg + 1), false).unwrap_err().contains("Back up"), "nobody to ask");
        assert_eq!(check(&postgres, (0, pg + 1), true), Ok(()));
    }
}
