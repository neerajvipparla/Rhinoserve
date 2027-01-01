//! `rhinoserve update`: fetch a release, check it, and put it in place with a way back.

use crate::service::{self, Release};
use crate::sys::{self, BIN, Settings, Sys, ask, make_dir, remove_if_there, say};
use anyhow::{Context, Result, anyhow, bail};
use rhinoserve_core::db;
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
    if args.rollback {
        return rollback(sys, &settings, args.yes);
    }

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
    let data = sys.path(settings.data_dir());
    service::settle(&data, &sys.path(BIN))?;
    let previous = service::previous_dir(&data);
    let (binary, copy) = (previous.join("rhinoserve"), previous.join("rhinoserve.db"));
    if !binary.is_file() {
        bail!("there is no previous version to go back to; one is kept after each update");
    }
    let release = Release::of(sys, &binary)?;
    let db = data.join("rhinoserve.db");
    let needs_old_database = !settings.uses_postgres() && db.exists() && db::sqlite_schema_version(&db)? > release.schema.0;
    if needs_old_database {
        let taken = std::fs::metadata(&copy)
            .and_then(|m| m.modified())
            .map_err(|_| anyhow!("version {} cannot read the database as it is now, and there is no copy from its time; nothing was changed", release.version))?;
        let taken = taken.duration_since(std::time::UNIX_EPOCH).map(|d| fmt_ts(d.as_secs() as i64)).unwrap_or_default();
        say(format!("Version {} cannot read the database as it is now, so the copy from {taken} comes back with it.", release.version));
        say("Everything changed in Rhino Serve since then is set aside: new projects, deploys, settings and users. (Your apps' own data is not touched.)");
        if !yes && ask("Go back anyway?", false) != Some(true) {
            bail!("nothing was changed. To go back without being asked, add --yes");
        }
    } else {
        service::check_schema(sys, settings, &release, yes)?;
    }
    // Out of the way first: putting a version in place replaces what is in `previous`.
    let work = data.join("download");
    remove_if_there(&work)?;
    make_dir(&work, 0o700)?;
    let result = (|| {
        let (next, next_db) = (work.join("rhinoserve"), work.join("rhinoserve.db"));
        sys::copy_file(&binary, &next, 0o755)?;
        if needs_old_database {
            sys::copy_file(&copy, &next_db, 0o600)?;
        }
        say(format!("Going back to version {}", release.version));
        service::put_in_place(sys, settings, &next, &release, needs_old_database.then_some(next_db.as_path()))?;
        say(format!("Rhino Serve {} is running. The version you left is kept: `rhinoserve update --rollback` returns to it.", release.version));
        Ok(())
    })();
    let _ = remove_if_there(&work);
    result
}

// ---- finding and fetching a release ----

/// Sorts versions: numbers first, and `1.0.0-rc.1` before `1.0.0`. Refuses anything else, because
/// a version becomes part of an address.
// ponytail: pre-release names compare as text, so rc.10 sorts before rc.9; parse them if that ever matters.
fn order(version: &str) -> Result<(u64, u64, u64, bool, String)> {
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
    use crate::service::tests::installed;
    use crate::testing::Server;
    use rhinoserve_core::db::Db;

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
}
