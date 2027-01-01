-- The most memory (in MB) this project's app may use before it is stopped and restarted. NULL means
-- no limit of its own: what `app.memory` in rhinoserve.toml says, or none. Existing projects keep
-- running without one; new ones are created with a limit.
ALTER TABLE projects ADD COLUMN memory_limit_mb INTEGER;
