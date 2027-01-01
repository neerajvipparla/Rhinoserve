-- Kept folders, the command before a deploy, workers and scheduled jobs, as set on the project page
-- (JSON, see `background.rs`). NULL: nothing is set there, so rhinoserve.toml decides.
ALTER TABLE projects ADD COLUMN background TEXT;
