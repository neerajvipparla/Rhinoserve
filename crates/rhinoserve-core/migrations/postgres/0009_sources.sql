-- Where a project's files come from. A project whose builds are made elsewhere and uploaded has no
-- repository: its `repo_url` is ''.
--
-- `deploy_key` is the project's own SSH key (the private half, encrypted), `deploy_key_public` the
-- half to add where the repository is hosted. NULL: the server's own SSH setup is used.
-- `repo_host_keys` holds `known_hosts` lines of hosts that were trusted the first time.
ALTER TABLE projects ADD COLUMN deploy_key TEXT;
ALTER TABLE projects ADD COLUMN deploy_key_public TEXT;
ALTER TABLE projects ADD COLUMN repo_host_keys TEXT;
ALTER TABLE deploys ADD COLUMN commit_message TEXT;
