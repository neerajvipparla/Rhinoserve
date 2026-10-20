-- A fixed port the proxy listens on for this project (so a cloud firewall rule can name it), in
-- addition to host-based routing. NULL means none. A port belongs to at most one project.
ALTER TABLE projects ADD COLUMN public_port INTEGER;
CREATE UNIQUE INDEX projects_public_port ON projects(public_port) WHERE public_port IS NOT NULL;
