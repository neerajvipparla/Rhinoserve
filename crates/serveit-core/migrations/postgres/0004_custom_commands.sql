-- Per-project overrides for how a project is built and run, set on the project page. NULL means
-- "use what serveit.toml or stack detection says". `build_commands` holds one command per line.
ALTER TABLE projects ADD COLUMN install_command TEXT;
ALTER TABLE projects ADD COLUMN build_commands TEXT;
ALTER TABLE projects ADD COLUMN start_command TEXT;
ALTER TABLE projects ADD COLUMN health_path TEXT;
