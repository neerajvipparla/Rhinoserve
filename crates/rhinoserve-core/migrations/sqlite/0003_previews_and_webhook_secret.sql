ALTER TABLE projects ADD COLUMN webhook_secret TEXT;
ALTER TABLE projects ADD COLUMN parent_id INTEGER REFERENCES projects(id) ON DELETE CASCADE;
ALTER TABLE projects ADD COLUMN previews_enabled INTEGER NOT NULL DEFAULT 0;
ALTER TABLE projects ADD COLUMN preview_domain TEXT;
ALTER TABLE projects ADD COLUMN max_previews INTEGER NOT NULL DEFAULT 3;
ALTER TABLE projects ADD COLUMN preview_env TEXT NOT NULL DEFAULT '';
ALTER TABLE projects ADD COLUMN preview_inherit_env INTEGER NOT NULL DEFAULT 0;
CREATE INDEX projects_parent ON projects(parent_id);
