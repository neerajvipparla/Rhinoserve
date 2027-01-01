-- Two-factor sign-in. `totp_secret` is encrypted like the other secrets; NULL means it is off.
-- `totp_last_step` is the 30-second step of the last code accepted: that one and older ones are
-- refused, so a code works once.
ALTER TABLE users ADD COLUMN totp_secret TEXT;
ALTER TABLE users ADD COLUMN totp_last_step INTEGER NOT NULL DEFAULT 0;
-- SHA-256 of each unused recovery code. Using one deletes it.
CREATE TABLE recovery_codes (
    user_id   INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    code_hash TEXT NOT NULL,
    PRIMARY KEY (user_id, code_hash)
);
