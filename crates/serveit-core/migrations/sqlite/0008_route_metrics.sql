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
