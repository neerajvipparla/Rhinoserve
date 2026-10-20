use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Ordered migrations. `PRAGMA user_version` records how many have been applied, so new
/// schema changes are appended here and never edited in place.
const MIGRATIONS: &[&str] = &[r#"
CREATE TABLE users (
    id            INTEGER PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    created_at    INTEGER NOT NULL
);
CREATE TABLE sessions (
    token_hash TEXT PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE TABLE projects (
    id                INTEGER PRIMARY KEY,
    name              TEXT NOT NULL UNIQUE,
    repo_url          TEXT NOT NULL,
    branch            TEXT NOT NULL,
    auto_deploy       INTEGER NOT NULL DEFAULT 0,
    env               TEXT NOT NULL DEFAULT '',
    current_deploy_id INTEGER,
    created_at        INTEGER NOT NULL
);
CREATE TABLE deploys (
    id          INTEGER PRIMARY KEY,
    project_id  INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    branch      TEXT NOT NULL,
    commit_sha  TEXT,
    status      TEXT NOT NULL,
    port        INTEGER,
    pid         INTEGER,
    error       TEXT,
    plan        TEXT,
    source      TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    started_at  INTEGER,
    finished_at INTEGER
);
CREATE INDEX deploys_project ON deploys(project_id, id DESC);
"#,
r#"
CREATE TABLE domains (
    domain     TEXT PRIMARY KEY,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE
);
CREATE INDEX domains_project ON domains(project_id);
"#,
r#"
ALTER TABLE projects ADD COLUMN webhook_secret TEXT;
ALTER TABLE projects ADD COLUMN parent_id INTEGER REFERENCES projects(id) ON DELETE CASCADE;
ALTER TABLE projects ADD COLUMN previews_enabled INTEGER NOT NULL DEFAULT 0;
ALTER TABLE projects ADD COLUMN preview_domain TEXT;
ALTER TABLE projects ADD COLUMN max_previews INTEGER NOT NULL DEFAULT 3;
ALTER TABLE projects ADD COLUMN preview_env TEXT NOT NULL DEFAULT '';
ALTER TABLE projects ADD COLUMN preview_inherit_env INTEGER NOT NULL DEFAULT 0;
CREATE INDEX projects_parent ON projects(parent_id);
"#,
r#"
CREATE TABLE audit (
    id     INTEGER PRIMARY KEY,
    ts     INTEGER NOT NULL,
    actor  TEXT NOT NULL,
    ip     TEXT NOT NULL DEFAULT '',
    action TEXT NOT NULL,
    target TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT ''
);
CREATE INDEX audit_ts ON audit(ts);
"#,
r#"
CREATE TABLE checks (
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    ts         INTEGER NOT NULL,
    ok         INTEGER NOT NULL,
    status     INTEGER,
    latency_ms INTEGER
);
CREATE INDEX checks_project_ts ON checks(project_id, ts);
CREATE TABLE alerts (
    id                  INTEGER PRIMARY KEY,
    kind                TEXT NOT NULL,
    scope               TEXT NOT NULL,
    project_id          INTEGER REFERENCES projects(id) ON DELETE CASCADE,
    message             TEXT NOT NULL,
    state               TEXT NOT NULL,
    started_at          INTEGER NOT NULL,
    resolved_at         INTEGER,
    last_delivery_error TEXT
);
-- At most one open alert per (kind, scope): restarts and races cannot fire it twice.
CREATE UNIQUE INDEX alerts_one_firing ON alerts(kind, scope) WHERE state = 'firing';
CREATE INDEX alerts_started ON alerts(started_at);
CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#,
r#"
-- scope is `host` or `p:<project id>`. Projects fill cpu and mem_bytes; the host fills
-- load_pct, mem_pct and disk_pct. Keyed by project (not deploy) so charts survive redeploys.
CREATE TABLE metrics_1m (
    scope     TEXT NOT NULL,
    ts        INTEGER NOT NULL,
    cpu       REAL,
    mem_bytes INTEGER,
    load_pct  REAL,
    mem_pct   REAL,
    disk_pct  REAL,
    PRIMARY KEY (scope, ts)
);
CREATE TABLE metrics_15m (
    scope     TEXT NOT NULL,
    ts        INTEGER NOT NULL,
    cpu       REAL,
    mem_bytes INTEGER,
    load_pct  REAL,
    mem_pct   REAL,
    disk_pct  REAL,
    PRIMARY KEY (scope, ts)
);
"#,
r#"
-- Request counters for the interval a row covers (`span_s` seconds): requests, status classes,
-- 429s from the rate limiter, bytes served, and latency to the first byte. In 15-minute rows the
-- counts are sums, p50 is an average and p95 is the worst 1-minute p95 (percentiles cannot be
-- averaged, so the maximum is the honest figure).
ALTER TABLE metrics_1m ADD COLUMN req INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s2xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s3xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s4xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s5xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN limited INTEGER;
ALTER TABLE metrics_1m ADD COLUMN bytes_out INTEGER;
ALTER TABLE metrics_1m ADD COLUMN span_s REAL;
ALTER TABLE metrics_1m ADD COLUMN p50_ms REAL;
ALTER TABLE metrics_1m ADD COLUMN p95_ms REAL;
ALTER TABLE metrics_15m ADD COLUMN req INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s2xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s3xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s4xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s5xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN limited INTEGER;
ALTER TABLE metrics_15m ADD COLUMN bytes_out INTEGER;
ALTER TABLE metrics_15m ADD COLUMN span_s REAL;
ALTER TABLE metrics_15m ADD COLUMN p50_ms REAL;
ALTER TABLE metrics_15m ADD COLUMN p95_ms REAL;
"#,
r#"
-- Request counters per route of a project, one row per route that saw traffic in a sampling
-- interval (`span_s` seconds). `route` is "METHOD /pattern" with ids collapsed (`GET /orders/:id`);
-- "(other)" collects routes beyond the per-project cap. Kept for a day, then dropped.
CREATE TABLE route_metrics (
    project_id      INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    route           TEXT NOT NULL,
    ts              INTEGER NOT NULL,
    span_s          REAL NOT NULL,
    req             INTEGER NOT NULL,
    s2xx            INTEGER NOT NULL,
    s3xx            INTEGER NOT NULL,
    s4xx            INTEGER NOT NULL,
    s5xx            INTEGER NOT NULL,
    limited         INTEGER NOT NULL,
    upstream_errors INTEGER NOT NULL,
    bytes_out       INTEGER NOT NULL,
    p50_ms          REAL,
    p95_ms          REAL,
    PRIMARY KEY (project_id, route, ts)
);
CREATE INDEX route_metrics_ts ON route_metrics(ts);
"#];

/// A single SQLite connection behind a mutex. Queries are tiny local lookups, so holding the
/// lock briefly from async code is fine; never hold it across an `.await`.
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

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
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&mut conn)?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(&conn)
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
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
            .with(|c| Ok(c.pragma_query_value(None, "user_version", |r| r.get(0))?))
            .unwrap();
        assert_eq!(v, MIGRATIONS.len() as i64);
    }
}
