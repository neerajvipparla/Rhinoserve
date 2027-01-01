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
