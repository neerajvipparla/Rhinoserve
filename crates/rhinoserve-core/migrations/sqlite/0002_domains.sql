CREATE TABLE domains (
    domain     TEXT PRIMARY KEY,
    project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE
);
CREATE INDEX domains_project ON domains(project_id);
