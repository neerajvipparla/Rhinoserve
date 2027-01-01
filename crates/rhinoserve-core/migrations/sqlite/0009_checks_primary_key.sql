-- Rows had no key of their own and were ordered by SQLite's hidden rowid; PostgreSQL has none.
-- Rebuild the table with a real id, keeping the existing order.
CREATE TABLE checks_new (
    id         INTEGER PRIMARY KEY,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    ts         INTEGER NOT NULL,
    ok         INTEGER NOT NULL,
    status     INTEGER,
    latency_ms INTEGER
);
INSERT INTO checks_new (project_id, ts, ok, status, latency_ms)
    SELECT project_id, ts, ok, status, latency_ms FROM checks ORDER BY rowid;
DROP TABLE checks;
ALTER TABLE checks_new RENAME TO checks;
CREATE INDEX checks_project_ts ON checks(project_id, ts);
