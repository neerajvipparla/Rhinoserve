-- Runs of scheduled jobs. `due` is when the schedule asked for it (the last time it did, if that was
-- again while the job was running; `skipped` counts those), and NULL for "Run now". `ok` and
-- `finished_at` are NULL while it runs.
CREATE TABLE job_runs (
    id          INTEGER PRIMARY KEY,
    project_id  INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    deploy_id   INTEGER NOT NULL,
    job         TEXT NOT NULL,
    due         INTEGER,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER,
    ok          INTEGER,
    detail      TEXT,
    skipped     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX job_runs_job ON job_runs(project_id, job, id);
-- A job that is still running is not started again.
CREATE UNIQUE INDEX job_runs_one_at_once ON job_runs(project_id, job) WHERE finished_at IS NULL;
