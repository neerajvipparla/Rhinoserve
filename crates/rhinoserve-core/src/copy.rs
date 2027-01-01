//! Copying everything one rhinoserve database holds into another, for moving from the default
//! SQLite file to PostgreSQL (or back). The destination must be empty: this never merges.

use crate::db::Db;
use crate::sql::Value;
use anyhow::{Result, bail};

/// Every table, in an order that satisfies foreign keys, with the columns to copy. Columns are
/// listed rather than discovered so the two databases cannot disagree about their order; the
/// schema-parity test and the copy tests keep this list honest.
pub const TABLES: &[(&str, &[&str], &str)] = &[
    ("users", &["id", "username", "password_hash", "created_at", "totp_secret", "totp_last_step"], "id"),
    ("recovery_codes", &["user_id", "code_hash"], "user_id, code_hash"),
    ("sessions", &["token_hash", "user_id", "created_at", "expires_at"], "token_hash"),
    (
        "projects",
        &[
            "id", "name", "repo_url", "branch", "auto_deploy", "env", "current_deploy_id", "created_at", "webhook_secret",
            "parent_id", "previews_enabled", "preview_domain", "max_previews", "preview_env", "preview_inherit_env",
            "doppler_token", "doppler_preview_token", "install_command", "build_commands", "start_command", "health_path", "public_port", "memory_limit_mb",
            "deploy_key", "deploy_key_public", "repo_host_keys", "background",
        ],
        "id",
    ),
    (
        "api_tokens",
        &["id", "user_id", "name", "token_hash", "project_id", "created_at", "expires_at", "last_used_at"],
        "id",
    ),
    (
        "deploys",
        &["id", "project_id", "branch", "commit_sha", "status", "port", "pid", "error", "plan", "source", "created_at", "started_at", "finished_at", "commit_message"],
        "id",
    ),
    ("job_runs", &["id", "project_id", "deploy_id", "job", "due", "started_at", "finished_at", "ok", "detail", "skipped"], "id"),
    ("domains", &["domain", "project_id"], "domain"),
    (
        "route_metrics",
        &["project_id", "route", "ts", "span_s", "req", "s2xx", "s3xx", "s4xx", "s5xx", "limited", "upstream_errors", "bytes_out", "p50_ms", "p95_ms"],
        "project_id, route, ts",
    ),
    ("audit", &["id", "ts", "actor", "ip", "action", "target", "detail"], "id"),
    ("checks", &["id", "project_id", "ts", "ok", "status", "latency_ms"], "id"),
    (
        "alerts",
        &["id", "kind", "scope", "project_id", "message", "state", "started_at", "resolved_at", "last_delivery_error"],
        "id",
    ),
    ("settings", &["key", "value"], "key"),
    (
        "metrics_1m",
        &["scope", "ts", "cpu", "mem_bytes", "load_pct", "mem_pct", "disk_pct", "req", "s2xx", "s3xx", "s4xx", "s5xx", "limited", "bytes_out", "span_s", "p50_ms", "p95_ms"],
        "scope, ts",
    ),
    (
        "metrics_15m",
        &["scope", "ts", "cpu", "mem_bytes", "load_pct", "mem_pct", "disk_pct", "req", "s2xx", "s3xx", "s4xx", "s5xx", "limited", "bytes_out", "span_s", "p50_ms", "p95_ms"],
        "scope, ts",
    ),
];

/// Copy all rows from `src` to `dst` in one transaction. Returns how many rows each table got.
///
/// Encrypted values are copied as they are stored. They are bound to their table, column and row,
/// all of which stay the same, so the destination needs the same secret key file and nothing else.
pub fn copy_all(src: &Db, dst: &Db) -> Result<Vec<(&'static str, usize)>> {
    for (table, _, _) in TABLES {
        let n: i64 = dst.with(|c| Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table}"), (), |r| r.get(0))?))?;
        if n > 0 {
            bail!("the destination database already has data (table `{table}` has {n} rows); copy into an empty database");
        }
    }
    type TableRows = (&'static str, &'static [&'static str], Vec<Vec<Value>>);
    let mut data: Vec<TableRows> = Vec::new();
    for (table, cols, order) in TABLES {
        let list = cols.join(", ");
        let rows = src.with(|c| {
            Ok(c.query_all(&format!("SELECT {list} FROM {table} ORDER BY {order}"), (), |r| {
                (0..cols.len()).map(|i| r.get::<Value>(i)).collect::<crate::sql::Result<Vec<_>>>()
            })?)
        })?;
        data.push((table, cols, rows));
    }
    dst.with(|c| {
        c.transaction(|tx| {
            let mut counts = Vec::new();
            for (table, cols, rows) in &data {
                let marks: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
                let sql = format!("INSERT INTO {table} ({}) VALUES ({})", cols.join(", "), marks.join(", "));
                for row in rows {
                    tx.execute(&sql, row.clone())?;
                }
                // PostgreSQL hands out ids from a sequence that knows nothing about the ids just
                // inserted; move it past them or the next insert would collide.
                if tx.is_postgres() && cols[0] == "id" {
                    tx.query_all(
                        &format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), (SELECT COALESCE(MAX(id), 0) + 1 FROM {table}), false)"),
                        (),
                        |_| Ok(()),
                    )?;
                }
                counts.push((*table, rows.len()));
            }
            Ok(counts)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::MetricPoint;

    /// A database with a bit of everything, including rows that reference each other.
    fn populated(db: &Db) {
        let u = db.create_user("Admin", "hash").unwrap();
        db.create_session("tok", u, 3600).unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        let pv = db.create_preview(p, "api-x", "/r", "x").unwrap();
        let d = db.create_deploy(p, "main", "manual").unwrap();
        db.set_deploy_plan(d, "{\"a\":1}").unwrap();
        db.promote_deploy(p, d).unwrap();
        db.set_background(p, &crate::background::BackgroundSettings { previews: true, ..Default::default() }).unwrap();
        let run = db.start_job_run(p, d, "nightly", Some(60)).unwrap().unwrap();
        db.finish_job_run(run, Some("exited with code 1")).unwrap();
        db.set_project_domains(p, &["api.example.com".into()]).unwrap();
        db.set_webhook_secret(p, "s3cret").unwrap();
        db.set_setting("alert_webhook_url", "https://hooks.example/x").unwrap();
        db.enable_two_factor(u, "hash", "3132333435363738393031323334353637383930", 7, &["c1".into(), "c2".into()], "tok").unwrap();
        db.create_api_token(u, "hash", "ci", "hash-of-token", Some(p), None).unwrap();
        db.audit("admin", "1.2.3.4", "login", "", "").unwrap();
        db.record_check(p, true, Some(200), Some(12)).unwrap();
        db.record_check(pv, false, None, None).unwrap();
        db.open_alert("down", &format!("p:{pv}"), Some(pv), "down").unwrap();
        db.set_setting("k", "v").unwrap();
        db.record_route_metrics(&[(p, crate::models::RouteSample { route: "GET /orders/:id".into(), ts: 100, span_s: 60.0, req: 5, s2xx: 4, s5xx: 1, p50_ms: Some(2.0), p95_ms: Some(9.0), ..Default::default() })]).unwrap();
        db.record_metric("p:1", &MetricPoint { ts: 100, cpu: Some(1.5), mem_bytes: Some(5_000_000_000), req: Some(7), span_s: Some(60.0), ..Default::default() }).unwrap();
        db.record_metric("host", &MetricPoint { ts: 100, load_pct: Some(3.0), ..Default::default() }).unwrap();
        db.rollup_metrics(100 + 10 * 86_400, 86_400).unwrap();
    }

    fn snapshot(db: &Db) -> Vec<(String, Vec<Vec<Value>>)> {
        TABLES
            .iter()
            .map(|(table, cols, order)| {
                let rows = db
                    .with(|c| {
                        Ok(c.query_all(&format!("SELECT {} FROM {table} ORDER BY {order}", cols.join(", ")), (), |r| {
                            (0..cols.len()).map(|i| r.get::<Value>(i)).collect::<crate::sql::Result<Vec<_>>>()
                        })?)
                    })
                    .unwrap();
                (table.to_string(), rows)
            })
            .collect()
    }

    #[test]
    fn everything_is_copied_exactly_and_new_rows_get_fresh_ids() {
        let src = Db::open_in_memory().unwrap();
        populated(&src);
        let dst = Db::open_test().unwrap(); // PostgreSQL when configured, so this crosses backends
        let counts = copy_all(&src, &dst).unwrap();
        assert_eq!(counts.len(), TABLES.len());
        assert_eq!(snapshot(&src), snapshot(&dst), "every table is identical after the copy");
        assert!(counts.iter().find(|(t, _)| *t == "projects").unwrap().1 == 2);
        // Secrets travel encrypted and still open on the other side.
        assert_eq!(dst.list_projects().unwrap()[0].webhook_secret.as_deref(), Some("s3cret"));
        assert_eq!(dst.get_setting("alert_webhook_url").unwrap().as_deref(), Some("https://hooks.example/x"));
        assert_eq!(dst.two_factor(1).unwrap().unwrap().codes_left, 2);

        // The destination keeps working: a new row must not collide with a copied id.
        let new_project = dst.create_project("second", "/r", "main").unwrap();
        assert!(dst.get_project(new_project).unwrap().is_some());
        assert!(snapshot(&dst).iter().find(|(t, _)| t == "projects").unwrap().1.len() == 3);
        let deploy = dst.create_deploy(new_project, "main", "manual").unwrap();
        assert!(deploy > 1, "ids continue after the copied ones");
        assert!(dst.user_by_name("admin").unwrap().is_some(), "case-insensitive lookup survives the copy");
    }

    #[test]
    fn a_destination_with_data_is_refused_and_left_untouched() {
        let src = Db::open_in_memory().unwrap();
        populated(&src);
        let dst = Db::open_test().unwrap();
        dst.create_project("existing", "/r", "main").unwrap();
        let err = copy_all(&src, &dst).unwrap_err().to_string();
        assert!(err.contains("already has data"), "{err}");
        assert_eq!(dst.list_projects().unwrap().len(), 1);
    }
}
