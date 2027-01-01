-- API tokens. Only the SHA-256 is stored. `project_id` limits a token to one project (and its
-- previews); NULL means everything. Deleting the project must delete its tokens: clearing the
-- column instead would turn them into tokens for everything.
CREATE TABLE api_tokens (
    id           INTEGER PRIMARY KEY,
    user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    project_id   INTEGER REFERENCES projects(id) ON DELETE CASCADE,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER,
    last_used_at INTEGER
);
CREATE UNIQUE INDEX api_tokens_name ON api_tokens(user_id, name);
CREATE INDEX api_tokens_project ON api_tokens(project_id);
