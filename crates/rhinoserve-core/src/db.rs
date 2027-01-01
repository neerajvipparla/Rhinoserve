use crate::pg::{PgBackend, PgTarget};
use crate::secrets::{SecretKey, process_key};
use crate::sql::{Conn, Kind};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The SQLite migrations, from `migrations/sqlite/*.sql` (embedded by `build.rs`), in order.
/// `PRAGMA user_version` records how many have been applied, so a schema change is a new file and
/// an applied one is never edited. See `migrations/README.md`.
const MIGRATIONS: &[&str] = include!(concat!(env!("OUT_DIR"), "/sqlite_migrations.rs"));

/// The database: SQLite in a file under the data directory (the default), or a PostgreSQL server
/// when a connection URL is given. Either way, one connection used by one caller at a time.
///
/// The second field is the key for the secrets in it, absent until [`Db::unlock`].
#[derive(Clone)]
pub struct Db(Arc<Inner>, Option<Arc<SecretKey>>);

enum Inner {
    Sqlite { conn: Mutex<Connection>, what: String },
    Pg(Box<PgBackend>),
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // With a write-ahead log, NORMAL syncs only at checkpoints: a crash can lose the last
        // few commits but never corrupts the database, and writes stop waiting on the disk.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        // A small page cache (4 MiB) keeps memory flat; the working set here is tiny.
        conn.pragma_update(None, "cache_size", -4096)?;
        conn.pragma_update(None, "journal_size_limit", 16 * 1024 * 1024)?;
        Self::init(conn, format!("SQLite {}", path.display()))
    }

    pub fn open_in_memory() -> Result<Self> {
        Ok(Self::init(Connection::open_in_memory()?, "SQLite (in memory)".into())?.with_key(process_key()))
    }

    /// Connect to a PostgreSQL server (Supabase, Neon, RDS, a local one...) and bring its schema
    /// up to date. `url` is a standard `postgresql://user:password@host:port/database` URL; add
    /// `?sslmode=verify-full&sslrootcert=/path/ca.crt` to verify the server's certificate.
    pub fn connect(url: &str) -> Result<Self> {
        Ok(Self(Arc::new(Inner::Pg(Box::new(PgBackend::connect(PgTarget::parse(url)?)?))), None))
    }

    pub(crate) fn with_key(self, key: Arc<SecretKey>) -> Self {
        Self(self.0, Some(key))
    }

    pub(crate) fn key(&self) -> Option<&SecretKey> {
        self.1.as_deref()
    }

    /// The secret key as text to keep somewhere safe. `None` before [`Db::unlock`].
    pub fn recovery_key(&self) -> Option<String> {
        self.key().map(SecretKey::to_recovery_key)
    }

    /// Where the data lives, for display: never includes a password.
    pub fn describe(&self) -> String {
        match &*self.0 {
            Inner::Sqlite { what, .. } => what.clone(),
            Inner::Pg(pg) => format!("PostgreSQL {}", pg.describe()),
        }
    }

    #[cfg(test)]
    pub(crate) fn pg(&self) -> Option<&PgBackend> {
        match &*self.0 {
            Inner::Pg(pg) => Some(pg),
            Inner::Sqlite { .. } => None,
        }
    }

    pub fn is_postgres(&self) -> bool {
        matches!(&*self.0, Inner::Pg(_))
    }

    /// For the server process: refuse to start if another rhinoserve is already using this database.
    /// SQLite is a local file that the OS already guards, so this only matters for PostgreSQL.
    pub fn lock_instance(&self) -> Result<()> {
        match &*self.0 {
            Inner::Sqlite { .. } => Ok(()),
            Inner::Pg(pg) => pg.lock_instance(),
        }
    }

    /// A database for a test: in-memory SQLite, or, when `RHINOSERVE_TEST_DATABASE_URL` is set, a
    /// fresh schema on that PostgreSQL server (dropped when the last handle goes away), so the
    /// same tests exercise both backends.
    pub fn open_test() -> Result<Self> {
        match std::env::var("RHINOSERVE_TEST_DATABASE_URL") {
            Ok(url) if !url.trim().is_empty() => {
                use std::sync::atomic::{AtomicU32, Ordering};
                static N: AtomicU32 = AtomicU32::new(0);
                let schema = format!("t_{}_{}_{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed), rand::random::<u32>());
                Ok(Self(Arc::new(Inner::Pg(Box::new(PgBackend::connect_in_new_schema(PgTarget::parse(&url)?, &schema)?))), Some(process_key())))
            }
            _ => Self::open_in_memory(),
        }
    }

    fn init(conn: Connection, what: String) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut conn = conn;
        migrate(&mut conn)?;
        Ok(Self(Arc::new(Inner::Sqlite { conn: Mutex::new(conn), what }), None))
    }

    /// Run `f` with the connection. Never hold it across an `.await`: queries are short, and the
    /// connection is used by one caller at a time.
    pub fn with<T: Send>(&self, f: impl FnOnce(&Conn) -> Result<T> + Send) -> Result<T> {
        match &*self.0 {
            Inner::Sqlite { conn, .. } => {
                let guard = conn.lock().unwrap_or_else(|e| e.into_inner());
                f(&Conn(Kind::Sqlite(&guard)))
            }
            Inner::Pg(pg) => pg.with(f),
        }
    }
}

/// How many migrations this build knows, for SQLite and for PostgreSQL. `rhinoserve update` compares
/// them, so that an older build is never put on top of a newer database by accident.
pub fn schema_versions() -> (i64, i64) {
    (MIGRATIONS.len() as i64, crate::pg::schema_version())
}

/// Open an existing SQLite file as it is: no migration, and never creating one.
fn open_as_is(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

/// How many migrations a SQLite file has had, without changing it. This reads the whole file, and
/// fails if any of it is damaged: the number is on the first page, which can be fine when others are not.
pub fn sqlite_schema_version(path: &Path) -> Result<i64> {
    let conn = open_as_is(path)?;
    let version = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let verdict: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if verdict != "ok" {
        bail!("it is damaged: {}", verdict.trim());
    }
    Ok(version)
}

/// Write a complete copy of a SQLite database to `to`, readable only by this user. SQLite makes
/// the copy itself, so it includes the write-ahead log and is consistent even if the database is in
/// use (copying the file would be neither). `to` appears only once it is complete.
pub fn copy_sqlite(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut partial = to.as_os_str().to_owned();
    partial.push(".partial");
    let partial = std::path::PathBuf::from(partial);
    let _ = std::fs::remove_file(&partial);
    // SQLite accepts an existing empty file, which is how the copy gets its permissions up front.
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial)?;
    let name = partial.to_str().context("the path of the copy must be valid UTF-8")?;
    open_as_is(from)?
        .execute("VACUUM INTO ?1", [name])
        .with_context(|| format!("copying {} to {name}", from.display()))?;
    std::fs::File::open(&partial)?.sync_all()?;
    std::fs::rename(&partial, to)?;
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if current > MIGRATIONS.len() as i64 {
        bail!("this database was created by a newer rhinoserve (schema version {current}, this build knows {})", MIGRATIONS.len());
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("migration {}", i + 1))?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Db::open(&path).unwrap();
        // Reopening must not re-run migrations.
        let db = Db::open(&path).unwrap();
        let v: i64 = db
            .with(|c| Ok(c.query_row("PRAGMA user_version", (), |r| r.get(0))?))
            .unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
        assert!(db.describe().starts_with("SQLite "));
        assert!(!db.is_postgres());
    }

    #[test]
    fn a_database_from_a_newer_version_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Db::open(&path).unwrap();
        Connection::open(&path).unwrap().pragma_update(None, "user_version", 9999).unwrap();
        let err = Db::open(&path).err().expect("must not open").to_string();
        assert!(err.contains("newer rhinoserve"), "{err}");
        assert_eq!(sqlite_schema_version(&path).unwrap(), 9999);

        // One bad page in the middle, as after a bad sector. The first page still looks fine.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE t (x); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500) INSERT INTO t SELECT hex(randomblob(50)) FROM n;").unwrap();
        drop(conn);
        assert!(sqlite_schema_version(&path).is_ok());
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 4096 - 3;
        bytes[middle * 4096..(middle + 1) * 4096].fill(0);
        std::fs::write(&path, bytes).unwrap();
        assert!(sqlite_schema_version(&path).unwrap_err().to_string().contains("damaged"));
    }

    #[test]
    fn a_copy_includes_what_is_still_in_the_write_ahead_log_and_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (live, copy) = (dir.path().join("live.db"), dir.path().join("copy.db"));
        // Still open, so its last writes are only in live.db-wal.
        let db = Db::open(&live).unwrap();
        db.set_setting("k", "v").unwrap();
        assert!(std::fs::metadata(dir.path().join("live.db-wal")).unwrap().len() > 0);

        copy_sqlite(&live, &copy).unwrap();
        copy_sqlite(&live, &copy).unwrap(); // again, over the first one

        assert_eq!(std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(sqlite_schema_version(&copy).unwrap(), schema_versions().0);
        assert_eq!(Db::open(&copy).unwrap().get_setting("k").unwrap().as_deref(), Some("v"));
        assert!(copy_sqlite(&dir.path().join("missing.db"), &copy).is_err());
        assert!(!dir.path().join("missing.db").exists(), "asking about a file must not create it");
    }

    #[test]
    fn the_checks_table_keeps_its_rows_and_order_through_the_rebuild() {
        // Build the schema as it was before migration 9, add rows, then migrate.
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        for (i, sql) in MIGRATIONS.iter().enumerate().take(MIGRATIONS.len() - 1) {
            conn.execute_batch(sql).unwrap();
            conn.pragma_update(None, "user_version", (i + 1) as i64).unwrap();
        }
        conn.execute("INSERT INTO projects (name, repo_url, branch, created_at) VALUES ('a','r','main',1)", []).unwrap();
        for (ts, ok) in [(10, 1), (10, 0), (11, 1)] {
            conn.execute("INSERT INTO checks (project_id, ts, ok) VALUES (1, ?1, ?2)", [ts, ok]).unwrap();
        }
        migrate(&mut conn).unwrap();
        let rows: Vec<(i64, i64, i64)> = conn
            .prepare("SELECT id, ts, ok FROM checks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, 10, 1), (2, 10, 0), (3, 11, 1)], "same rows, same order, now with ids");
    }

    #[test]
    fn a_database_from_any_earlier_version_ends_up_like_a_new_one() {
        let schema = |conn: &Connection| -> Vec<(String, String)> {
            let mut all = conn.prepare("SELECT name, COALESCE(sql, '') FROM sqlite_master ORDER BY name").unwrap();
            all.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
        };
        let mut new = Connection::open_in_memory().unwrap();
        migrate(&mut new).unwrap();
        for stopped_at in 1..MIGRATIONS.len() {
            let mut conn = Connection::open_in_memory().unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            for sql in &MIGRATIONS[..stopped_at] {
                conn.execute_batch(sql).unwrap();
            }
            conn.pragma_update(None, "user_version", stopped_at as i64).unwrap();
            conn.execute_batch(
                "INSERT INTO users (username, password_hash, created_at) VALUES ('admin', 'h', 1);
                 INSERT INTO projects (name, repo_url, branch, created_at, env) VALUES ('api', '/r', 'main', 1, 'A=1');",
            )
            .unwrap();
            migrate(&mut conn).unwrap();
            assert_eq!(schema(&conn), schema(&new), "from version {stopped_at}");
            let kept: (String, Option<i64>, Option<String>) = conn
                .query_row("SELECT p.env, p.memory_limit_mb, u.totp_secret FROM projects p, users u", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap();
            assert_eq!(kept, ("A=1".into(), None, None), "from version {stopped_at}: kept, without a memory limit or two-factor sign-in");
        }
    }
    /// Applied migrations must never be edited: a database that already ran the old text would
    /// differ from a new one. `migrations/CHECKSUMS` pins every file; a new migration adds a line.
    #[test]
    fn migration_files_match_their_checksums() {
        use sha2::{Digest, Sha256};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let listed: std::collections::BTreeMap<String, String> = std::fs::read_to_string(root.join("CHECKSUMS"))
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let (hash, file) = l.split_once("  ").expect("CHECKSUMS lines are `<sha256>  <folder>/<file>`");
                (file.to_string(), hash.to_string())
            })
            .collect();
        let mut actual = std::collections::BTreeMap::new();
        for backend in ["sqlite", "postgres"] {
            for entry in std::fs::read_dir(root.join(backend)).unwrap() {
                let name = entry.unwrap().file_name().into_string().unwrap();
                let bytes = std::fs::read(root.join(backend).join(&name)).unwrap();
                let hash: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
                actual.insert(format!("{backend}/{name}"), hash);
            }
        }
        let modified: Vec<_> = actual.iter().filter(|(f, h)| listed.get(*f).is_some_and(|l| l != *h)).map(|(f, _)| f).collect();
        assert!(modified.is_empty(), "these migrations were edited after being recorded; add a new migration instead: {modified:?}");
        let missing: Vec<String> = actual.iter().filter(|(f, _)| !listed.contains_key(*f)).map(|(f, h)| format!("{h}  {f}")).collect();
        assert!(missing.is_empty(), "add these lines to migrations/CHECKSUMS:\n{}", missing.join("\n"));
        let gone: Vec<_> = listed.keys().filter(|f| !actual.contains_key(*f)).collect();
        assert!(gone.is_empty(), "migrations were deleted: {gone:?}");
    }
}
