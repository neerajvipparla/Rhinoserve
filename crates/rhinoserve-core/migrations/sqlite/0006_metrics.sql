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
