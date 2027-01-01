-- Doppler service tokens: a project's variables can come from Doppler instead of (or on top of)
-- the ones typed into the settings form. Stored in plaintext like the other secrets here.
ALTER TABLE projects ADD COLUMN doppler_token TEXT;
ALTER TABLE projects ADD COLUMN doppler_preview_token TEXT;
