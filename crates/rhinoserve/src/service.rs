//! The systemd service: its unit, whether it is healthy, and replacing the program it runs with a
//! way back. `install`, `update` and `update --rollback` all go through [`put_in_place`].

use crate::sys::{ask, BIN, SERVICE, Settings, Sys, UNIT, Undo, copy_file, db_files, free_bytes, human, make_dir, remove_if_there, rename, same_contents, say, write_file};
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

/// The last lines the service logged, for an error message.
pub fn recent_log(sys: &Sys) -> String {
    let log = sys.run("journalctl", &["-u", SERVICE, "-n", "8", "--no-pager", "-o", "cat"]).unwrap_or_default();
    log.trim().lines().map(|l| format!("\n    {l}")).collect()
}

/// Where the previous version is kept, with the database as it was when that version last ran.
pub fn previous_dir(data: &Path) -> PathBuf {
    data.join("previous")
}

/// An update that was cut short (a power cut, `kill -9`) leaves `updating` behind. If the program
/// had already been replaced, that is now the previous version; otherwise nothing had happened.
pub fn settle(data: &Path, bin: &Path) -> Result<()> {
    let (saved, previous) = (data.join("updating"), previous_dir(data));
    if saved.join("rhinoserve").is_file() && !same_contents(&saved.join("rhinoserve"), bin) {
        say("An earlier update was interrupted; the version from before it is kept as the previous one.");
        remove_if_there(&previous)?;
        rename(&saved, &previous)?;
    }
    remove_if_there(&saved)
}

/// Put back a database copy. The service must be stopped. The old write-ahead log goes first: left
/// next to another database file, SQLite could replay it into that one.
pub fn restore_database(copy: &Path, db: &Path) -> Result<()> {
    let [wal, shm, _] = db_files(db);
    remove_if_there(&wal)?;
    remove_if_there(&shm)?;
    copy_file(copy, db, 0o600)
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
        let current = db::sqlite_schema_version(&db)?;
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
pub fn put_in_place(sys: &Sys, settings: &Settings, binary: &Path, release: &Release, database: Option<&Path>) -> Result<()> {
    let data = sys.path(settings.data_dir());
    let (bin, unit, db) = (sys.path(BIN), sys.path(UNIT), data.join("rhinoserve.db"));
    let saved = data.join("updating");
    let (saved_bin, saved_db) = (saved.join("rhinoserve"), saved.join("rhinoserve.db"));
    let url = local_url(settings)?;
    let has_db = !settings.uses_postgres() && db.exists();
    let old_unit = std::fs::read_to_string(&unit).ok().filter(|_| bin.is_file());

    // Everything slow or likely to fail comes first, while the old version is still serving.
    settle(&data, &bin)?;
    // Before the first copy, so that a refusal leaves nothing on a disk that is full already.
    let size = |files: &[PathBuf]| files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum::<u64>();
    let need = size(&[binary.into(), bin.clone()]) + if has_db { size(&db_files(&db)) * 2 } else { 0 } + (50 << 20);
    let free = sys.free.map_or_else(|| free_bytes(&data), Ok)?;
    if free < need {
        bail!("not enough disk space to keep a copy of the program and the database: {} needed in {}, {} free. Nothing was changed.", human(need), settings.data_dir().display(), human(free));
    }
    make_dir(&saved, 0o700)?;
    let staged = bin.with_file_name(".rhinoserve.next");
    copy_file(binary, &staged, 0o755)?;
    let old = match &old_unit {
        Some(_) => {
            copy_file(&bin, &saved_bin, 0o755)?;
            Release::of(sys, &bin).map_or_else(|_| "the earlier version".to_string(), |r| format!("version {}", r.version))
        }
        None => String::new(),
    };

    sys.hold_signals();
    let mut undo = Undo::default();
    let result = (|| {
        if old_unit.is_some() {
            undo.push(format!("started {old}"), || {
                sys.run("systemctl", &["start", SERVICE])?;
                wait_healthy(sys, SERVICE, &url)
            });
            say("Stopping Rhino Serve (your apps keep running)");
            sys.run("systemctl", &["stop", SERVICE])?;
        }
        if has_db {
            db::copy_sqlite(&db, &saved_db)?;
            say("Copied the database");
            undo.push("put the database back", || restore_database(&saved_db, &db));
            if let Some(copy) = database {
                restore_database(copy, &db)?;
                say("Put the older database in place");
            }
        }
        if let Some(text) = &old_unit {
            undo.push(format!("put {old} back"), || {
                copy_file(&saved_bin, &bin, 0o755)?;
                write_file(&unit, text, 0o644)?;
                sys.run("systemctl", &["daemon-reload"]).map(drop)
            });
        }
        rename(&staged, &bin)?;
        write_file(&unit, &release.unit, 0o644)?;
        sys.run("systemctl", &["daemon-reload"])?;
        undo.push(format!("stopped version {}", release.version), || sys.run("systemctl", &["stop", SERVICE]).map(drop));
        say(format!("Starting version {}", release.version));
        start(sys, &url)
    })();
    let Err(e) = result else {
        // It works: what was saved becomes the previous version.
        if old_unit.is_none() && !has_db {
            return remove_if_there(&saved);
        }
        remove_if_there(&previous_dir(&data))?;
        return rename(&saved, &previous_dir(&data));
    };
    let reason = format!("{e:#}");
    say(format!("Version {} did not start.", release.version));
    let _ = std::fs::remove_file(&staged);
    say("Going back:");
    let problems = undo.run();
    if !problems.is_empty() {
        let mut advice = format!("The old program and database are in {}; keep that folder.", settings.data_dir().join("updating").display());
        if settings.uses_postgres() {
            advice += " If the old version says that the database was created by a newer one, restore your PostgreSQL backup and run `systemctl restart rhinoserve`.";
        }
        bail!("version {} did not start, and going back did not fully work:\n  {}\n{advice}\nWhy it did not start: {reason}", release.version, problems.join("\n  "));
    }
    remove_if_there(&saved)?;
    if old_unit.is_none() {
        bail!("Rhino Serve did not start: {reason}\nIt is stopped. Fix the problem and run the same command again.");
    }
    bail!("version {} did not start, so {old} is back and running with the database as it was. Nothing was lost.\nWhy: {reason}", release.version);
}

/// Enable and start the service and wait until it is healthy. Errors include what it logged.
pub fn start(sys: &Sys, url: &str) -> Result<()> {
    sys.run("systemctl", &["enable", "--quiet", SERVICE])?;
    sys.run("systemctl", &["restart", SERVICE])
        .and_then(|_| wait_healthy(sys, SERVICE, url))
        .map_err(|e| anyhow::anyhow!("{e:#}{}", recent_log(sys)))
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
    fn if_even_going_back_fails_the_old_files_are_kept_and_named() {
        let s = installed();
        // The new version breaks systemctl itself.
        let worst = s.program("1.1.0", db::schema_versions(), ": >$R/fail/systemctl; exit 1");
        let err = put(&s, &worst, None).unwrap_err().to_string();
        assert!(err.contains("going back did not fully work") && err.contains("/srv/rhinoserve/updating"), "{err}");
        assert_eq!(users(&s, "/srv/rhinoserve/updating/rhinoserve.db"), 1);
        assert_eq!(s.installed(), "1.0.0", "what could be put back was");
    }

    #[test]
    fn an_update_cut_short_keeps_the_version_from_before_it() {
        let s = installed();
        let (data, bin) = (s.path("/srv/rhinoserve"), s.path(BIN));
        // Cut short before anything was replaced: nothing worth keeping.
        make_dir(&data.join("updating"), 0o700).unwrap();
        copy_file(&bin, &data.join("updating/rhinoserve"), 0o755).unwrap();
        settle(&data, &bin).unwrap();
        assert!(!data.join("updating").exists() && !data.join("previous").join("rhinoserve").exists());
        // Cut short after.
        make_dir(&data.join("updating"), 0o700).unwrap();
        copy_file(&s.program("0.9.0", (1, 1), ""), &data.join("updating/rhinoserve"), 0o755).unwrap();
        settle(&data, &bin).unwrap();
        assert_eq!(Release::of(&s.sys, &data.join("previous/rhinoserve")).unwrap().version, "0.9.0");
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
