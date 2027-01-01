CREATE TABLE route_metrics (
    project_id      BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    route           TEXT NOT NULL,
    ts              BIGINT NOT NULL,
    span_s          DOUBLE PRECISION NOT NULL,
    req             BIGINT NOT NULL,
    s2xx            BIGINT NOT NULL,
    s3xx            BIGINT NOT NULL,
    s4xx            BIGINT NOT NULL,
    s5xx            BIGINT NOT NULL,
    limited         BIGINT NOT NULL,
    upstream_errors BIGINT NOT NULL,
    bytes_out       BIGINT NOT NULL,
    p50_ms          DOUBLE PRECISION,
    p95_ms          DOUBLE PRECISION,
    PRIMARY KEY (project_id, route, ts)
);
CREATE INDEX route_metrics_ts ON route_metrics(ts);
