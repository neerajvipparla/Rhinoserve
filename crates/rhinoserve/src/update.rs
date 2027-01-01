//! `rhinoserve update`: fetch a release, check it, and put it in place with a way back.

use crate::service::{self, Release};
use crate::sys::{self, BIN, Settings, Sys, ask, make_dir, remove_if_there, same_contents, say};
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_core::util::fmt_ts;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const RELEASES: &str = "https://github.com/neerajvipparla/rhinoserve/releases";

/// Where releases come from. Test builds can be pointed at a local server; a release build has no
/// such setting, so nothing on a real server can send it elsewhere.
fn releases_url() -> String {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("RHINOSERVE_TEST_RELEASES_URL") {
        return url;
    }
    RELEASES.to_string()
}

#[derive(clap::Args)]
pub struct Args {
    /// Install this version instead of the newest, e.g. 0.2.0.
    #[arg(long, conflicts_with = "rollback")]
    version: Option<String>,
    /// Only say whether there is a newer version.
    #[arg(long, conflicts_with_all = ["rollback", "version"])]
    check: bool,
    /// Go back to the version that ran before the last update.
    #[arg(long)]
    rollback: bool,
    /// Do not ask; answer yes to every question (for scripts).
    #[arg(long, short)]
    yes: bool,
}

pub fn run(sys: &Sys, args: &Args) -> Result<()> {
    if args.check {
        let (current, newest) = (env!("CARGO_PKG_VERSION"), newest_version(sys)?);
        if order(&newest)? > order(current)? {
            say(format!("Version {newest} is available (this is {current}). Install it with `rhinoserve update`."));
        } else {
            say(format!("Version {current} is the newest."));
        }
        return Ok(());
    }
    crate::install::need_server(sys)?;
    let settings = Settings::load(sys)?.filter(|_| sys.path(BIN).is_file()).context("Rhino Serve is not installed as a service here. Run `rhinoserve install` first")?;
    let _lock = sys::lock(sys)?;
    crate::install::check_dbus(sys)?;
    if args.rollback {
        return rollback(sys, &settings, args.yes);
    }
    service::recover(sys, &settings, args.yes)?;

    let installed = Release::of(sys, &sys.path(BIN))?;
    let wanted = match &args.version {
        Some(v) => v.trim().trim_start_matches('v').to_string(),
        None => newest_version(sys)?,
    };
    let direction = order(&wanted)?.cmp(&order(&installed.version)?);
    if direction.is_eq() || (direction.is_lt() && args.version.is_none()) {
        say(format!("Version {} is already installed; nothing to do.", installed.version));
        return Ok(());
    }

    // Root only, and not in /tmp, where another user could get there first.
    let work = sys.path(settings.data_dir()).join("download");
    remove_if_there(&work)?;
    make_dir(&work, 0o700)?;
    let result = (|| {
        let binary = download(sys, &wanted, &work)?;
        let release = Release::of(sys, &binary).context("the downloaded program does not run on this server; nothing was changed")?;
        if release.version != wanted {
            bail!("the download says it is version {}, not {wanted}; nothing was changed", release.version);
        }
        service::check_schema(sys, &settings, &release, args.yes)?;
        say(format!("{} from version {} to {wanted}", if direction.is_lt() { "Going back" } else { "Updating" }, installed.version));
        service::put_in_place(sys, &settings, &binary, &release, None)?;
        say(format!("Rhino Serve {wanted} is running. `rhinoserve update --rollback` goes back to {}.", installed.version));
        Ok(())
    })();
    let _ = remove_if_there(&work);
    result
}

fn rollback(sys: &Sys, settings: &Settings, yes: bool) -> Result<()> {
    if service::recover(sys, settings, yes)? {
        return Ok(()); // that was the way back
    }
    let data = sys.path(settings.data_dir());
    let previous = data.join(service::PREVIOUS);
    let (copy, db, installed) = (service::database_in(&previous), data.join("rhinoserve.db"), sys.path(BIN));
    // After the move from serveit there is a database from before and no program. This version can
    // read it, which matters if the one in use is damaged.
    let binary = Some(previous.join("rhinoserve")).filter(|b| b.is_file()).unwrap_or_else(|| installed.clone());
    let same = same_contents(&binary, &installed);
    let release = Release::of(sys, &binary)?;
    let version = &release.version;
    let usable = service::intact(&copy).is_ok_and(|v| v <= release.schema.0);
    let taken = std::fs::metadata(&copy).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| fmt_ts(d.as_secs() as i64)).unwrap_or_default();

    // A version and its database belong together. Is the one in use now not the one it needs?
    let why = if settings.uses_postgres() || !(db.exists() || copy.exists()) {
        None
    } else {
        match service::intact(&db) {
            Err(e) => Some(format!("The database in use now cannot be read ({e:#}).")),
            Ok(now) if now > release.schema.0 => Some(format!("Version {version} cannot read the database as it is now.")),
            Ok(_) if service::previous_is_only_copy(&data) && usable => Some(format!("Version {version} has a database of its own, which was set aside when you went back from it.\nTo take the one in use now along instead, run `rhinoserve update --version {version}`.")),
            Ok(_) => None,
        }
    };
    if same && why.is_none() {
        bail!("there is no previous version to go back to; one is kept after each update");
    }
    if let Some(why) = &why {
        say(why);
        if !usable {
            bail!("there is no copy of the database that version {version} can read, so nothing was changed");
        }
        say(format!("The database from {taken} comes back with version {version}."));
        say("What was changed in Rhino Serve since then is set aside: new projects, deploys, settings and users. It is kept, and going back again returns to it. (Your apps' own data is not touched.)");
        if !yes && ask("Go back anyway?", false) != Some(true) {
            bail!("nothing was changed. To go back without being asked, add --yes");
        }
    } else {
        service::check_schema(sys, settings, &release, yes)?;
    }
    say(if same { format!("Going back to that database, with version {version}") } else { format!("Going back to version {version}") });
    service::put_in_place(sys, settings, &binary, &release, why.is_some().then_some(copy.as_path()))?;
    let left = if same { format!("The database you left is kept in {}.", settings.data_dir().join(service::PREVIOUS).display()) } else { "The version you left is kept: `rhinoserve update --rollback` returns to it.".to_string() };
    say(format!("Rhino Serve {version} is running. {left}"));
    Ok(())
}

// ---- finding and fetching a release ----

/// Sorts versions: numbers first, and `1.0.0-rc.1` before `1.0.0`. Refuses anything else, because
/// a version becomes part of an address.
// ponytail: pre-release names compare as text, so rc.10 sorts before rc.9; parse them if that ever matters.
pub fn order(version: &str) -> Result<(u64, u64, u64, bool, String)> {
    let parse = || {
        let (numbers, pre) = version.split_once('-').map_or((version, ""), |(n, p)| (n, p));
        let mut parts = numbers.split('.').map(|p| p.parse::<u64>().ok());
        let parsed = (parts.next()??, parts.next()??, parts.next()??, pre.is_empty(), pre.to_string());
        let plain = pre.chars().all(|c| c.is_ascii_alphanumeric() || c == '.');
        (parts.next().is_none() && plain && !version.ends_with('-')).then_some(parsed)
    };
    parse().ok_or_else(|| anyhow!("`{version}` is not a version number such as 0.2.0"))
}

/// The target this program was built for, as in the release's file names.
fn archive_name() -> Result<String> {
    let arch = std::env::consts::ARCH;
    if !["x86_64", "aarch64"].contains(&arch) {
        bail!("there are no releases for this processor ({arch})");
    }
    Ok(format!("rhinoserve-{arch}-unknown-linux-musl.tar.gz"))
}

fn curl(sys: &Sys, args: &[&str]) -> Result<String> {
    // `-q`: ignore ~/.curlrc, which could turn certificate checks off.
    let mut all = vec!["-q", "--silent", "--show-error", "--fail", "--location", "--proto", "=https", "--tlsv1.2", "--connect-timeout", "20"];
    all.extend(args);
    sys.run("curl", &all)
}

/// GitHub sends `releases/latest` on to `releases/tag/v<newest>`.
fn newest_version(sys: &Sys) -> Result<String> {
    let url = format!("{}/latest", releases_url());
    let landed = curl(sys, &["--max-time", "60", "--head", "--output", "/dev/null", "--write-out", "%{url_effective}", &url]).context("could not find out which version is the newest")?;
    let version = landed.trim().rsplit_once("/tag/v").map(|(_, v)| v.to_string()).context("no version has been published yet")?;
    order(&version)?;
    Ok(version)
}

/// Download and check a release; returns the unpacked program.
fn download(sys: &Sys, version: &str, work: &Path) -> Result<PathBuf> {
    let file = archive_name()?;
    let base = format!("{}/download/v{version}", releases_url());
    let (archive, sums) = (work.join(&file), work.join("SHA256SUMS"));
    say(format!("Downloading version {version}"));
    for (name, to) in [("SHA256SUMS", &sums), (file.as_str(), &archive)] {
        curl(sys, &["--max-time", "600", "--output", &to.to_string_lossy(), &format!("{base}/{name}")]).with_context(|| format!("could not download {name} for version {version}"))?;
    }
    let expected = find_checksum(&std::fs::read_to_string(&sums)?, &file).with_context(|| format!("{file} is not in the release's list of checksums; nothing was changed"))?;
    let actual: String = Sha256::digest(std::fs::read(&archive)?).iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        bail!("the download does not match the checksum published for it, so it was thrown away and nothing was changed. Try again; if it keeps happening, please report it");
    }
    say("The checksum matches");
    sys.run("tar", &["-xzf", &archive.to_string_lossy(), "-C", &work.to_string_lossy(), "rhinoserve"])?;
    let binary = work.join("rhinoserve");
    if !std::fs::symlink_metadata(&binary)?.is_file() {
        bail!("the release does not contain the program; nothing was changed");
    }
    Ok(binary)
}

/// The SHA-256 listed for `file` in `sha256sum` output.
fn find_checksum(text: &str, file: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (hash, name) = l.split_once(char::is_whitespace)?;
        (name.trim().trim_start_matches('*') == file && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then(|| hash.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{databases, installed, nothing_is_lost_from_here_on, realistic, sql};
    use crate::testing::Server;
    use rhinoserve_core::db::{self, Db};

    fn args(version: Option<&str>, rollback: bool, yes: bool) -> Args {
        Args { version: version.map(str::to_string), check: false, rollback, yes }
    }

    /// Publish a version on the pretend GitHub, with a checksum for these bytes or the right one.
    fn publish(s: &Server, version: &str, schema: (i64, i64), on_start: &str, checksum: Option<&str>) {
        let dir = s.path(&format!("/releases/download/v{version}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(s.program(version, schema, on_start), dir.join("rhinoserve")).unwrap();
        let archive = archive_name().unwrap();
        assert!(std::process::Command::new("tar").arg("-czf").arg(dir.join(&archive)).arg("-C").arg(&dir).arg("rhinoserve").status().unwrap().success());
        let actual: String = Sha256::digest(std::fs::read(dir.join(&archive)).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
        s.write(&format!("/releases/download/v{version}/SHA256SUMS"), &format!("{}  other.tar.gz\n{}  {archive}\n", "0".repeat(64), checksum.unwrap_or(&actual)));
        s.write("/releases/latest", &format!("{RELEASES}/tag/v{version}"));
        s.write(sys::ENV_FILE, "");
    }

    #[test]
    fn versions_are_compared_as_numbers_and_nothing_else_is_accepted() {
        let newer = |a: &str, b: &str| order(a).unwrap() > order(b).unwrap();
        assert!(newer("0.10.0", "0.9.9") && newer("1.0.0", "1.0.0-rc.1") && newer("1.0.1-rc.1", "1.0.0"));
        for bad in ["", "1", "1.2", "1.2.3.4", "v1.2.3", "1.2.3/../x", "1.2.3-", "1.2.3-a b", "latest"] {
            assert!(order(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_newest_version_is_downloaded_checked_and_put_in_place_once() {
        let s = installed();
        publish(&s, "1.1.0", db::schema_versions(), "", None);
        run(&s.sys, &args(None, false, false)).unwrap();
        assert_eq!(s.installed(), "1.1.0");
        assert!(!s.exists("/srv/rhinoserve/download"));
        for call in s.calls("curl").iter().filter(|c| c.contains("/releases/")) {
            assert!(call.starts_with("-q ") && call.contains("--proto =https"), "{call}");
        }
        let starts = s.calls("systemctl").iter().filter(|c| c.starts_with("restart")).count();
        run(&s.sys, &args(None, false, false)).unwrap();
        assert_eq!(s.calls("systemctl").iter().filter(|c| c.starts_with("restart")).count(), starts, "already the newest: nothing is restarted");
    }

    #[test]
    fn a_download_that_is_not_what_was_published_changes_nothing() {
        let s = installed();
        publish(&s, "1.1.0", db::schema_versions(), "", Some(&"ab".repeat(32)));
        let stops = s.calls("systemctl").len();
        let err = format!("{:#}", run(&s.sys, &args(None, false, true)).unwrap_err());
        assert!(err.contains("does not match the checksum"), "{err}");
        // Right file, wrong contents: the release says it is another version.
        publish(&s, "1.1.0", db::schema_versions(), "", None);
        std::fs::rename(s.path("/releases/download/v1.1.0"), s.path("/releases/download/v1.3.0")).unwrap();
        let err = format!("{:#}", run(&s.sys, &args(Some("v1.3.0"), false, true)).unwrap_err());
        assert!(err.contains("it is version 1.1.0, not 1.3.0"), "{err}");
        assert!(run(&s.sys, &args(Some("9.9.9"), false, true)).is_err(), "no such release");
        assert_eq!((s.installed().as_str(), s.calls("systemctl").len()), ("1.0.0", stops), "the service was never touched");
        assert!(!s.exists("/srv/rhinoserve/download") && !s.exists("/srv/rhinoserve/updating"));
    }

    fn users(s: &Server) -> i64 {
        Db::open(&s.path("/srv/rhinoserve/rhinoserve.db")).unwrap().user_count().unwrap()
    }

    fn add_user(s: &Server, name: &str) {
        Db::open(&s.path("/srv/rhinoserve/rhinoserve.db")).unwrap().create_user(name, "hash").unwrap();
    }

    #[test]
    fn rolling_back_keeps_the_database_when_the_old_version_can_read_it() {
        let s = installed();
        s.write(sys::ENV_FILE, "");
        assert!(run(&s.sys, &args(None, true, true)).unwrap_err().to_string().contains("no previous version"));
        publish(&s, "1.1.0", db::schema_versions(), "", None);
        run(&s.sys, &args(None, false, false)).unwrap();
        add_user(&s, "second");
        run(&s.sys, &args(None, true, false)).unwrap();
        assert_eq!((s.installed().as_str(), users(&s)), ("1.0.0", 2), "nothing is lost");
        run(&s.sys, &args(None, true, false)).unwrap();
        assert_eq!((s.installed().as_str(), users(&s)), ("1.1.0", 2), "and forward again");
    }

    #[test]
    fn rolling_back_over_a_layout_change_says_what_it_costs_and_brings_the_old_database() {
        let s = installed();
        let (sqlite, pg) = db::schema_versions();
        // What version 2 makes of the database: one layout further, which version 1 cannot read.
        let migrated = s.path("/migrated.db");
        db::copy_sqlite(&s.path("/srv/rhinoserve/rhinoserve.db"), &migrated).unwrap();
        assert!(std::process::Command::new("sqlite3").arg(&migrated).arg(format!("PRAGMA user_version = {}; INSERT INTO users (username, password_hash, created_at) VALUES ('later', 'h', 1)", sqlite + 1)).status().unwrap().success());
        publish(&s, "2.0.0", (sqlite + 1, pg), "cp $R/migrated.db $R/srv/rhinoserve/rhinoserve.db", None);
        run(&s.sys, &args(None, false, false)).unwrap();

        // The ordinary way back is refused, whatever was said.
        publish(&s, "1.0.0", (sqlite, pg), "", None);
        let err = run(&s.sys, &args(Some("1.0.0"), false, true)).unwrap_err().to_string();
        assert!(err.contains("--rollback"), "{err}");
        // So is going back without anybody to agree to it.
        let err = run(&s.sys, &args(None, true, false)).unwrap_err().to_string();
        assert!(err.contains("nothing was changed"), "{err}");
        assert_eq!(s.installed(), "2.0.0");

        run(&s.sys, &args(None, true, true)).unwrap();
        assert_eq!((s.installed().as_str(), users(&s)), ("1.0.0", 1), "as it was before version 2");
        assert_eq!(db::sqlite_schema_version(&s.path("/srv/rhinoserve/previous/rhinoserve.db")).unwrap(), sqlite + 1, "and what was set aside is kept");
    }

    const DB: &str = "/srv/rhinoserve/rhinoserve.db";
    const ADD_WORK: &str = "INSERT INTO users (username, password_hash, created_at) VALUES ('two-weeks-of-work', 'h', 1)";

    /// Version 2 changed the layout and was worked on for two weeks. Then back to version 1.
    fn back_from_version_2() -> Server {
        let s = installed();
        s.write(sys::ENV_FILE, "");
        let (sqlite, _) = db::schema_versions();
        let v2 = realistic(&s, "2.0.0", sqlite + 1);
        service::put_in_place(&s.sys, &Settings::default(), &v2, &Release::of(&s.sys, &v2).unwrap(), None).unwrap();
        sql(&s.path(DB), ADD_WORK);
        run(&s.sys, &args(None, true, true)).unwrap();
        assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.0.0", "owner"));
        s
    }

    fn names(s: &Server, db: &str) -> String {
        sql(&s.path(db), "SELECT group_concat(username) FROM (SELECT username FROM users ORDER BY username)")
    }

    fn set_aside(s: &Server) -> Vec<String> {
        let mut all: Vec<String> = std::fs::read_dir(s.path("/srv/rhinoserve/set-aside")).into_iter().flatten().map(|e| names(s, &format!("/srv/rhinoserve/set-aside/{}", e.unwrap().file_name().to_string_lossy()))).collect();
        all.sort();
        all
    }

    #[test]
    fn going_back_twice_returns_to_the_database_that_was_set_aside() {
        let s = back_from_version_2();
        sql(&s.path(DB), "INSERT INTO users (username, password_hash, created_at) VALUES ('later', 'h', 1)");
        // It costs what was done since, so somebody has to agree.
        assert!(run(&s.sys, &args(None, true, false)).unwrap_err().to_string().contains("nothing was changed"));
        assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.0.0", "later,owner"));
        run(&s.sys, &args(None, true, true)).unwrap();
        assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("2.0.0", "2.0.0,owner,two-weeks-of-work"));
        // And back: each version keeps its own.
        run(&s.sys, &args(None, true, true)).unwrap();
        assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.0.0", "later,owner"));
        assert_eq!(set_aside(&s).len(), 3, "the one each of them started from is kept as well");
    }

    /// Version 1.1.0 throws the users out and answers. Only the owner notices, and goes back.
    #[test]
    fn going_back_never_deletes_the_copy_from_before() {
        for back in [args(None, true, false), args(Some("1.0.0"), false, false)] {
            let mut s = installed();
            publish(&s, "1.0.0", db::schema_versions(), "", None);
            publish(&s, "1.1.0", db::schema_versions(), "sqlite3 $R/srv/rhinoserve/rhinoserve.db 'DELETE FROM users'", None);
            run(&s.sys, &args(None, false, false)).unwrap();
            assert_eq!((users(&s), s.exists("/srv/rhinoserve/previous/spare")), (0, true));
            s.film();
            run(&s.sys, &back).unwrap();
            assert_eq!((s.installed().as_str(), set_aside(&s)), ("1.0.0", vec!["owner".to_string()]));
            // Nor if it is cut short.
            for moment in s.moments() {
                s.power_cut_at(&moment);
                nothing_is_lost_from_here_on(&s, &databases(&s), &moment.display().to_string());
            }
        }
    }

    #[test]
    fn neither_an_update_nor_uninstalling_deletes_a_database_that_was_set_aside() {
        let s = back_from_version_2();
        let (sqlite, pg) = db::schema_versions();
        publish(&s, "3.0.0", (sqlite, pg), "", None);
        run(&s.sys, &args(None, false, true)).unwrap();
        assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("3.0.0", "owner"));
        assert_eq!(set_aside(&s), ["2.0.0,owner,two-weeks-of-work", "owner"]);
        // One more update: nothing else to keep, and those stay.
        publish(&s, "3.1.0", (sqlite, pg), "", None);
        run(&s.sys, &args(None, false, true)).unwrap();
        assert_eq!(set_aside(&s).len(), 2);
        drop(s);

        let s = back_from_version_2();
        crate::uninstall::run(&s.sys, &crate::uninstall::Args { delete_data: false, yes: true }).unwrap();
        assert_eq!((set_aside(&s), names(&s, DB).as_str()), (vec!["2.0.0,owner,two-weeks-of-work".to_string(), "owner".to_string()], "owner"));
        assert!(!s.exists("/srv/rhinoserve/previous"), "the program is not needed any more");
    }

    /// Two more ways back to an older program than `update --rollback`. Version 1.1.0 lost something of
    /// the owner's, and the copy in `previous`, which says it is a spare one, is the only one that has it.
    #[test]
    fn the_copy_survives_going_back_by_uninstalling_and_to_a_build_with_the_same_number() {
        let lost = || {
            let s = updated();
            sql(&s.path(DB), "DELETE FROM users");
            assert!(s.exists("/srv/rhinoserve/previous/spare"));
            s
        };
        let s = lost();
        crate::uninstall::run(&s.sys, &UNINSTALL).unwrap();
        assert_eq!(set_aside(&s), ["owner"]);
        drop(s);

        let s = lost();
        let other = s.program("1.1.0", db::schema_versions(), "# another build");
        service::put_in_place(&s.sys, &Settings::default(), &other, &Release::of(&s.sys, &other).unwrap(), None).unwrap();
        assert_eq!(set_aside(&s), ["owner"]);
    }

    /// Three ways a database goes bad: nothing in it makes sense, one page in the middle is gone as
    /// after a bad sector, or the file is empty. The last two look fine from the outside.
    const DAMAGE: [fn(&Server); 3] = [
        |s| std::fs::write(s.path(DB), "junk".repeat(4000)).unwrap(),
        |s| {
            sql(&s.path(DB), "CREATE TABLE filler (x); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500) INSERT INTO filler SELECT hex(randomblob(50)) FROM n");
            let mut bytes = std::fs::read(s.path(DB)).unwrap();
            let middle = bytes.len() / 4096 - 3;
            bytes[middle * 4096..(middle + 1) * 4096].fill(0);
            std::fs::write(s.path(DB), bytes).unwrap();
        },
        |s| std::fs::write(s.path(DB), "").unwrap(),
    ];

    fn damage(s: &Server, how: fn(&Server)) -> Vec<u8> {
        sql(&s.path(DB), "PRAGMA wal_checkpoint(TRUNCATE)");
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(s.path(&format!("{DB}{suffix}")));
        }
        how(s);
        std::fs::read(s.path(DB)).unwrap()
    }

    /// Version 1.1.0, with the database from before it in `previous`.
    fn updated() -> Server {
        let s = installed();
        s.write(sys::ENV_FILE, "");
        let v2 = s.program("1.1.0", db::schema_versions(), "");
        service::put_in_place(&s.sys, &Settings::default(), &v2, &Release::of(&s.sys, &v2).unwrap(), None).unwrap();
        s
    }

    const UNINSTALL: crate::uninstall::Args = crate::uninstall::Args { delete_data: false, yes: true };

    #[test]
    fn a_damaged_database_is_when_going_back_has_to_work() {
        for how in DAMAGE {
            let s = updated();
            let damaged = damage(&s, how);
            publish(&s, "1.2.0", db::schema_versions(), "", None);
            let err = format!("{:#}", run(&s.sys, &args(None, false, true)).unwrap_err());
            assert!(err.contains("nothing was changed") && err.contains("update --rollback"), "an update says what helps: {err}");
            assert!(run(&s.sys, &args(None, true, false)).unwrap_err().to_string().contains("nothing was changed"), "it asks");
            run(&s.sys, &args(None, true, true)).unwrap();
            assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.0.0", "owner"));
            assert!(damaged.is_empty() || std::fs::read(s.path("/srv/rhinoserve/previous/rhinoserve.db")).unwrap() == damaged, "the damaged one is kept too: somebody may be able to repair it");
            // Going forward again takes the good one along.
            run(&s.sys, &args(None, true, true)).unwrap();
            assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.1.0", "owner"));
        }
    }

    #[test]
    fn uninstalling_keeps_the_only_copy_that_can_be_read() {
        for how in DAMAGE {
            let s = updated();
            damage(&s, how);
            crate::uninstall::run(&s.sys, &UNINSTALL).unwrap();
            assert_eq!(set_aside(&s), ["owner"]);
        }
    }

    /// After the move from serveit, `previous` has a database by its old name and no program.
    #[test]
    fn the_copy_from_before_the_move_is_as_good_as_one_from_before_an_update() {
        fn moved() -> Server {
            let s = installed();
            s.write(sys::ENV_FILE, "");
            std::fs::remove_dir_all(s.path("/srv/rhinoserve/previous")).unwrap(); // from the first install
            std::fs::create_dir(s.path("/srv/rhinoserve/previous")).unwrap();
            db::copy_sqlite(&s.path(DB), &s.path("/srv/rhinoserve/previous/serveit.db")).unwrap();
            s
        }
        let s = moved();
        assert!(run(&s.sys, &args(None, true, true)).unwrap_err().to_string().contains("no previous version"), "nothing is wrong, so nothing is replaced");
        drop(s);
        for how in DAMAGE {
            let s = moved();
            damage(&s, how);
            crate::uninstall::run(&s.sys, &UNINSTALL).unwrap();
            assert_eq!(set_aside(&s), ["owner"]);
            drop(s);

            let s = moved();
            let damaged = damage(&s, how);
            assert!(run(&s.sys, &args(None, true, false)).unwrap_err().to_string().contains("nothing was changed"), "it asks");
            run(&s.sys, &args(None, true, true)).unwrap();
            assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.0.0", "owner"), "the same version, with the copy");
            assert!(damaged.is_empty() || std::fs::read(s.path("/srv/rhinoserve/previous/rhinoserve.db")).unwrap() == damaged);
            // There is nothing to go back to now: that one is damaged.
            assert!(run(&s.sys, &args(None, true, true)).unwrap_err().to_string().contains("no previous version"));
            assert_eq!(names(&s, DB), "owner");
        }
    }

    /// The new version would not start without D-Bus. It is better to hear that while the old one runs.
    #[test]
    fn without_d_bus_an_update_changes_nothing() {
        let s = installed();
        s.write(sys::ENV_FILE, "");
        publish(&s, "1.1.0", db::schema_versions(), "", None);
        std::fs::remove_file(s.path(crate::install::DBUS)).unwrap();
        let before = s.calls("systemctl").len();
        for rollback in [false, true] {
            let err = run(&s.sys, &args(None, rollback, true)).unwrap_err().to_string();
            assert!(err.contains("install -y dbus") && err.contains("Nothing was changed"), "{err}");
        }
        assert_eq!((s.installed().as_str(), s.calls("systemctl").len()), ("1.0.0", before));
        assert!(s.active(sys::SERVICE));
    }

    /// Going back failed for want of disk space. The owner made room and started the new version by
    /// hand, or the server was restarted. It has worked for weeks.
    #[test]
    fn a_server_that_works_is_never_taken_back_by_an_update() {
        for yes in [false, true] {
            let s = installed();
            s.write(sys::ENV_FILE, "");
            let v2 = s.program("1.1.0", db::schema_versions(), "[ -e $R/room ] || { mkdir -p $R/srv/rhinoserve/updating/rhinoserve.db-wal; exit 1; }");
            service::put_in_place(&s.sys, &Settings::default(), &v2, &Release::of(&s.sys, &v2).unwrap(), None).unwrap_err();
            assert!(s.exists("/srv/rhinoserve/restoring/rhinoserve"));
            std::fs::remove_dir(s.path("/srv/rhinoserve/restoring/rhinoserve.db-wal")).unwrap();
            s.write("/room", "");
            s.sys.run("systemctl", &["start", sys::SERVICE]).unwrap();
            sql(&s.path(DB), ADD_WORK);

            publish(&s, "1.1.0", db::schema_versions(), "", None);
            run(&s.sys, &args(None, false, yes)).unwrap();
            assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.1.0", "owner,two-weeks-of-work"));
            assert!(s.active(sys::SERVICE) && !s.exists("/srv/rhinoserve/restoring") && set_aside(&s).is_empty());
            // The version before is where `--rollback` looks for it, and takes the work along.
            run(&s.sys, &args(None, true, false)).unwrap();
            assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), ("1.0.0", "owner,two-weeks-of-work"));
        }
    }

    /// The same after a power cut, at every step of an update that failed and of a rollback.
    #[test]
    fn weeks_after_a_power_cut_an_update_leaves_a_working_server_alone() {
        let mut s = Server::new();
        s.write(sys::ENV_FILE, "");
        let (v1, v2) = (realistic(&s, "1.0.0", 12), realistic(&s, "2.0.0", 13));
        let v3 = s.program("3.0.0", (14, 1), "exit 1");
        Db::open(&s.path(DB)).unwrap();
        sql(&s.path(DB), "PRAGMA user_version = 12");
        let put = |s: &Server, program: &Path| service::put_in_place(&s.sys, &Settings::default(), program, &Release::of(&s.sys, program).unwrap(), None);
        put(&s, &v1).unwrap();
        put(&s, &v2).unwrap();
        s.film();
        put(&s, &v3).unwrap_err();
        run(&s.sys, &args(None, true, true)).unwrap();
        let mut left_behind = 0;
        for moment in s.moments() {
            s.power_cut_at(&moment);
            if s.exists("/crashed/rhinoserve.service") {
                continue; // such a server does not work, and its owner notices
            }
            left_behind += ["updating", "restoring"].iter().filter(|d| s.exists(&format!("/srv/rhinoserve/{d}"))).count();
            let (version, at) = (s.installed(), moment.display());
            sql(&s.path(DB), ADD_WORK);
            s.write("/releases/latest", &format!("https://github.com/neerajvipparla/rhinoserve/releases/tag/v{version}"));
            run(&s.sys, &args(None, false, true)).unwrap_or_else(|e| panic!("{at}: {e:#}"));
            assert_eq!(s.installed(), version, "{at}");
            assert!(names(&s, DB).contains("two-weeks-of-work") && s.active(sys::SERVICE), "{at}: {}", names(&s, DB));
            assert!(!s.exists("/srv/rhinoserve/updating") && !s.exists("/srv/rhinoserve/restoring"), "{at}");
            let previous = Release::of(&s.sys, &s.path("/srv/rhinoserve/previous/rhinoserve")).unwrap().version;
            assert!(previous != version && previous != "3.0.0", "{at}: `--rollback` leads to {previous}");
        }
        assert!(left_behind > 2, "{left_behind}");
    }

    /// Whoever repeats a command that was cut short wants what it was for.
    #[test]
    fn a_rollback_that_was_cut_short_ends_where_it_was_going_when_it_is_repeated() {
        // Each version has a database of its own, and version 2 can read both.
        let version_2 = ("2.0.0", "2.0.0,owner,two-weeks-of-work");
        for (times_before, fails, arrives_at) in [(0, false, version_2), (0, true, version_2), (1, false, ("1.0.0", "owner"))] {
            let mut s = back_from_version_2();
            for _ in 0..times_before {
                run(&s.sys, &args(None, true, true)).unwrap();
            }
            if fails {
                s.write("/flaky", "");
                s.film_files();
            } else {
                s.film();
            }
            assert_eq!(run(&s.sys, &args(None, true, true)).is_err(), fails);
            for moment in s.moments() {
                s.power_cut_at(&moment);
                let _ = std::fs::remove_file(s.path("/flaky"));
                let at = moment.display();
                run(&s.sys, &args(None, true, true)).unwrap_or_else(|e| panic!("{at}: {e:#}"));
                assert_eq!((s.installed().as_str(), names(&s, DB).as_str()), arrives_at, "{at}");
            }
        }
    }
}
