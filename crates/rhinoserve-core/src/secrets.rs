//! Encrypting the secrets rhinoserve keeps in its database, so a copy of the database alone (a
//! backup, a hosted PostgreSQL server) gives nobody the variables and tokens in it.
//!
//! The key is a file outside the database. A value is sealed with ChaCha20-Poly1305 under a random
//! nonce and is bound to its table, column and row, so it cannot be moved to another place and read
//! there. The store seals on the way in and opens on the way out; nothing above it knows.
//!
//! Losing the key loses every secret, so the rules about the file are strict: it is written whole or
//! not at all, it is never overwritten, and a new one is only ever made for a database that holds
//! nothing encrypted.

use crate::db::Db;
use crate::sql::{Conn, OptionalExtension, params};
use anyhow::{Context, Result, anyhow, bail};
use rand::RngCore;
use rand::rngs::OsRng;
use ring::{aead, hmac};
use std::fmt::{Display, Write as _};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// What a sealed value starts with, so it can be told from plain text and so a later format can
/// live next to this one.
const PREFIX: &str = "rhs:v1:";
const NONCE: usize = aead::NONCE_LEN;

/// Columns that hold secrets. Their tables all have an `id`. Adding one here is enough to have
/// existing rows encrypted at the next start; the store must seal and open it.
const COLUMNS: &[(&str, &str)] = &[
    ("projects", "env"),
    ("projects", "preview_env"),
    ("projects", "webhook_secret"),
    ("projects", "doppler_token"),
    ("projects", "doppler_preview_token"),
    ("users", "totp_secret"),
];

/// Settings that are secrets. `get_setting` and `set_setting` open and seal exactly these.
pub const SECRET_SETTINGS: &[&str] = &["alert_webhook_url", "alert_webhook_secret", KEY_CHECK];

/// Written when a database first gets a key, so that a wrong key is noticed even while there is
/// no other secret to try it on.
const KEY_CHECK: &str = "secrets.key_check";

pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

// ---- base32, for everything a person may have to type ----

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// RFC 4648 base32 without padding. Also what authenticator apps expect.
pub fn base32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let (mut buffer, mut bits) = (0u32, 0);
    for b in bytes {
        buffer = (buffer << 8) | u32::from(*b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[(buffer >> bits) as usize & 31] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[(buffer << (5 - bits)) as usize & 31] as char);
    }
    out
}

/// Forgiving about case, spaces, dashes and the digits people write for letters.
pub(crate) fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0);
    for c in text.chars().filter(|c| !c.is_whitespace() && *c != '-') {
        let c = match c.to_ascii_uppercase() {
            '0' => 'O',
            '1' => 'I',
            '8' => 'B',
            c => c,
        };
        let value = ALPHABET.iter().position(|a| *a as char == c)?;
        buffer = (buffer << 5) | value as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    // Five or more bits left over is a letter too many.
    (bits < 5).then_some(out)
}

/// `ABCDEFGH` -> `ABCD-EFGH`
pub fn grouped(code: &str) -> String {
    code.as_bytes().chunks(4).map(String::from_utf8_lossy).collect::<Vec<_>>().join("-")
}

// ---- the key ----

const SEED: usize = 16;
const CHECKSUM: usize = 4;

/// The key. There is one written form, the recovery key: 32 letters and digits in groups of four,
/// holding 128 random bits and a checksum. The key file contains exactly that line, so copying the
/// file and writing the recovery key down are the same thing.
#[derive(Clone)]
pub struct SecretKey {
    seed: [u8; SEED],
    values: aead::LessSafeKey,
}

impl SecretKey {
    fn from_seed(seed: [u8; SEED]) -> Self {
        let mut key = Self { seed, values: cipher(&[0; 32]) };
        key.values = cipher(&key.derive("database values"));
        key
    }

    pub fn generate() -> Self {
        let mut seed = [0; SEED];
        OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    /// An independent 256-bit key for another `purpose` (encrypting backups, say), so that the one
    /// recovery key the owner keeps covers it too.
    pub fn derive(&self, purpose: &str) -> [u8; 32] {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.seed);
        hmac::sign(&key, format!("rhinoserve {purpose}").as_bytes()).as_ref().try_into().expect("SHA-256 is 32 bytes")
    }

    fn checksum(seed: &[u8]) -> [u8; CHECKSUM] {
        let digest = ring::digest::digest(&ring::digest::SHA256, seed);
        digest.as_ref()[..CHECKSUM].try_into().expect("a digest is longer than its checksum")
    }

    /// The key as the owner keeps it: `ABCD-EFGH-...`, eight groups of four. Whoever has this and
    /// the database can read every secret; never log it.
    pub fn to_recovery_key(&self) -> String {
        let mut bytes = self.seed.to_vec();
        bytes.extend(Self::checksum(&self.seed));
        grouped(&base32(&bytes))
    }

    /// Read a recovery key as typed or pasted. Case, spaces and dashes do not matter; a mistake in
    /// it is an error, never a different key.
    pub fn from_recovery_key(text: &str) -> Result<Self> {
        let bytes = base32_decode(text.trim())
            .filter(|b| b.len() == SEED + CHECKSUM)
            .context("a recovery key is 32 letters and digits, in groups of four")?;
        let (seed, checksum) = bytes.split_at(SEED);
        if Self::checksum(seed) != checksum {
            bail!("the recovery key has a mistake in it: check it against your copy");
        }
        Ok(Self::from_seed(seed.try_into().expect("split at SEED")))
    }

    /// Read the key file. `None` only when there is no such file: one that cannot be read or is
    /// damaged is an error, because treating it as missing could lead to a new key.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading the secret key file {}", path.display())),
        };
        Self::from_recovery_key(&text).map(Some).map_err(|e| {
            anyhow!("the secret key file {} is damaged ({e}). Put back a good copy, or restore it from your recovery key with `rhinoserve key import`", path.display())
        })
    }

    /// Write the key to a file that must not exist yet, readable by its owner only, and make sure it
    /// is on disk before returning. The file appears complete or not at all.
    pub fn write_new(&self, path: &Path) -> Result<()> {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let write = || -> std::io::Result<()> {
            if !dir.exists() {
                std::fs::DirBuilder::new().recursive(true).mode(0o755).create(dir)?;
                // The umask hides new directories from everyone else, but other files that are not
                // secret (Caddy's) share this one. The key protects itself.
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
            }
            let temporary = dir.join(format!(".secret-key-{:016x}", OsRng.next_u64()));
            let result = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .and_then(|mut f| {
                    writeln!(f, "{}", self.to_recovery_key())?;
                    f.sync_all()
                })
                // Unlike a rename, a link never replaces what is there.
                .and_then(|()| std::fs::hard_link(&temporary, path));
            let _ = std::fs::remove_file(&temporary);
            result?;
            std::fs::File::open(dir)?.sync_all()?;
            // In case the directory is new as well. Not every parent can be opened.
            let _ = dir.parent().and_then(|d| std::fs::File::open(d).ok()).map(|d| d.sync_all());
            Ok(())
        };
        write().with_context(|| format!("writing the secret key file {}", path.display()))
    }

    fn seal(&self, place: &Place, plain: &str) -> String {
        let mut nonce = [0; NONCE];
        OsRng.fill_bytes(&mut nonce);
        let mut data = plain.as_bytes().to_vec();
        self.values
            .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), place.aad(), &mut data)
            .expect("sealing fails only for values of many gigabytes");
        let mut out = String::with_capacity(PREFIX.len() + 2 * (NONCE + data.len()));
        out.push_str(PREFIX);
        for b in nonce.iter().chain(&data) {
            let _ = write!(out, "{b:02x}");
        }
        out
    }

    /// The plain text, or `None` if this is not what was sealed here with this key.
    fn open(&self, place: &Place, sealed: &str) -> Option<String> {
        let mut data = crate::auth::hex_decode(sealed.strip_prefix(PREFIX)?)?;
        let mut rest = data.split_off(data.len().min(NONCE));
        let nonce = aead::Nonce::try_assume_unique_for_key(&data).ok()?;
        let plain = self.values.open_in_place(nonce, place.aad(), &mut rest).ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}

/// Never prints the key.
impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

fn cipher(key: &[u8; 32]) -> aead::LessSafeKey {
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).expect("the key is 32 bytes"))
}

/// The key of databases that live in memory: gone with the process, as they are.
pub(crate) fn process_key() -> Arc<SecretKey> {
    static KEY: OnceLock<Arc<SecretKey>> = OnceLock::new();
    KEY.get_or_init(|| Arc::new(SecretKey::generate())).clone()
}

// ---- where a value lives ----

struct Place {
    table: &'static str,
    column: &'static str,
    row: String,
}

impl Place {
    fn aad(&self) -> aead::Aad<Vec<u8>> {
        aead::Aad::from(format!("{}\0{}\0{}", self.table, self.column, self.row).into_bytes())
    }
}

impl Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{} of {}", self.table, self.column, self.row)
    }
}

/// Seal a value for its place. An empty one stays empty: it is the "nothing here" of these columns.
pub(crate) fn seal(key: Option<&SecretKey>, table: &'static str, column: &'static str, row: impl Display, plain: &str) -> Result<String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    let key = key.context("the secret key is not loaded, so secrets cannot be saved")?;
    Ok(key.seal(&Place { table, column, row: row.to_string() }, plain))
}

/// Open a stored value. One that is not sealed was written before encryption existed and is
/// returned as it is.
pub(crate) fn open(key: Option<&SecretKey>, table: &'static str, column: &'static str, row: impl Display, stored: String) -> crate::sql::Result<String> {
    if !is_sealed(&stored) {
        return Ok(stored);
    }
    let place = Place { table, column, row: row.to_string() };
    let fail = |why: &str| crate::sql::SqlError::Other(format!("{place} cannot be read: {why}"));
    let key = key.ok_or_else(|| fail("the secret key is not loaded"))?;
    key.open(&place, &stored).ok_or_else(|| fail("it was not encrypted here with this server's key"))
}

/// Every secret the database holds that is not empty, sealed or not.
fn stored_secrets(c: &Conn) -> Result<Vec<(Place, String)>> {
    let mut out = Vec::new();
    for (table, column) in COLUMNS {
        let sql = format!("SELECT id, {column} FROM {table} WHERE {column} IS NOT NULL AND {column} <> ''");
        out.extend(c.query_all(&sql, (), |r| Ok((Place { table, column, row: r.get::<i64>(0)?.to_string() }, r.get(1)?)))?);
    }
    for key in SECRET_SETTINGS {
        let value: Option<String> = c.query_row("SELECT value FROM settings WHERE key = ?1 AND value <> ''", [*key], |r| r.get(0)).optional()?;
        out.extend(value.map(|v| (Place { table: "settings", column: "value", row: key.to_string() }, v)));
    }
    Ok(out)
}

/// Replace a plain value with its sealed form, unless it changed in the meantime.
fn store_sealed(c: &Conn, key: &SecretKey, place: &Place, plain: &str) -> Result<()> {
    let sealed = key.seal(place, plain);
    if place.table == "settings" {
        c.execute("UPDATE settings SET value = ?2 WHERE key = ?1 AND value = ?3", params![place.row, sealed, plain])?;
    } else {
        let (table, column) = (place.table, place.column);
        let id: i64 = place.row.parse()?;
        c.execute(&format!("UPDATE {table} SET {column} = ?2 WHERE id = ?1 AND {column} = ?3"), params![id, sealed, plain])?;
    }
    Ok(())
}

// ---- opening a database with its key ----

impl Db {
    /// Load the key from `path` and return a handle that can read and write secrets. Call once, at
    /// startup, before anything uses the database.
    ///
    /// Values still in plain text are encrypted here. On a database that holds nothing encrypted, a
    /// missing key file is created. In every other case of a missing, damaged or wrong key this is
    /// an error and neither the database nor the file has been changed.
    ///
    /// The strings returned are for the log: what was done that the owner should know.
    pub fn unlock(self, path: &Path) -> Result<(Db, Vec<String>)> {
        let mut notes = Vec::new();
        let secrets = self.with(stored_secrets)?;
        let (sealed, plain): (Vec<_>, Vec<_>) = secrets.into_iter().partition(|(_, v)| is_sealed(v));
        let advice = format!("Nothing was changed. Put the right key file at {}, or restore it from your recovery key with `rhinoserve key import`, then start again", path.display());

        let key = match SecretKey::load(path)? {
            Some(key) => key,
            None if !sealed.is_empty() => bail!(
                "the secret key file {} is missing, and {} holds secrets encrypted with it. A new key could not read them, so none was made. {advice}",
                path.display(),
                self.describe()
            ),
            None => {
                let key = SecretKey::generate();
                key.write_new(path)?;
                notes.push(format!("created the secret key {}. Without it the stored secrets cannot be read: keep a copy of what `rhinoserve key export` prints somewhere else", path.display()));
                key
            }
        };
        let unreadable: Vec<String> = sealed.iter().filter(|(p, v)| key.open(p, v).is_none()).map(|(p, _)| p.to_string()).collect();
        if !unreadable.is_empty() && unreadable.len() == sealed.len() {
            bail!("{} is not the key that {} was encrypted with. {advice}", path.display(), self.describe());
        }
        if !unreadable.is_empty() {
            bail!("some stored secrets cannot be read with {}, though others can, so they were damaged or moved: {}. {advice}", path.display(), unreadable.join(", "));
        }

        let mode = std::fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            notes.push(match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => format!("{} could be read by other users; that is fixed now", path.display()),
                Err(e) => format!("other users can read {}, and that could not be changed: {e}", path.display()),
            });
        }

        let marked = sealed.iter().any(|(p, _)| p.row == KEY_CHECK);
        if !marked || !plain.is_empty() {
            self.with(|c| {
                c.transaction(|tx| {
                    for (place, value) in &plain {
                        store_sealed(tx, &key, place, value)?;
                    }
                    if !marked {
                        let place = Place { table: "settings", column: "value", row: KEY_CHECK.into() };
                        tx.execute("INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT DO NOTHING", params![KEY_CHECK, key.seal(&place, "ok")])?;
                    }
                    Ok(())
                })
            })?;
        }
        if !plain.is_empty() {
            notes.push(format!("encrypted {} secret(s) that were stored in plain text. Older copies of the database still hold them unencrypted", plain.len()));
            if let Err(e) = self.scrub() {
                notes.push(format!("traces of the plain text may remain in unused parts of the database file: {e:#}"));
            }
        }
        Ok((self.with_key(Arc::new(key)), notes))
    }

    /// SQLite leaves old contents in unused pages and in its log: rewrite both.
    fn scrub(&self) -> Result<()> {
        if self.is_postgres() {
            return Ok(());
        }
        self.with(|c| Ok(c.batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?))
    }

    /// Put the key written down as `recovery_key` at `path`, for a restored database or a lost key
    /// file. It must be able to read whatever this database holds encrypted. A different key file
    /// already there is kept next to it under another name, whose path is returned.
    pub fn import_key(&self, path: &Path, recovery_key: &str) -> Result<Option<PathBuf>> {
        let key = SecretKey::from_recovery_key(recovery_key)?;
        let secrets = self.with(stored_secrets)?;
        if secrets.iter().any(|(p, v)| is_sealed(v) && key.open(p, v).is_none()) {
            bail!("that recovery key does not belong to {}: it cannot read the secrets there. Nothing was changed. When restoring a backup, put the database back first", self.describe());
        }
        if matches!(SecretKey::load(path), Ok(Some(current)) if current.seed == key.seed) {
            return Ok(None);
        }
        if std::fs::symlink_metadata(path).is_err() {
            key.write_new(path)?;
            return Ok(None);
        }
        let mut aside = path.as_os_str().to_owned();
        aside.push(format!(".replaced-{}-{:04x}", crate::util::now(), OsRng.next_u32() as u16));
        let aside = PathBuf::from(aside);
        std::fs::rename(path, &aside).with_context(|| format!("moving {} out of the way", path.display()))?;
        if let Err(e) = key.write_new(path) {
            std::fs::rename(&aside, path).with_context(|| format!("putting {} back after: {e:#}", path.display()))?;
            return Err(e);
        }
        Ok(Some(aside))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(row: &str) -> Place {
        Place { table: "projects", column: "env", row: row.into() }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The raw text in a column, as someone holding the database file would see it.
    fn raw(db: &Db, sql: &str) -> String {
        db.with(|c| Ok(c.query_row(sql, (), |r| r.get(0))?)).unwrap()
    }

    /// Everything in the secret columns and settings, to compare before and after a refusal.
    fn all_raw(db: &Db) -> Vec<(String, String)> {
        db.with(stored_secrets).unwrap().into_iter().map(|(p, v)| (p.to_string(), v)).collect()
    }

    /// A database file with a secret in every place, written in plain text by a version of
    /// rhinoserve from before encryption.
    fn old_database(path: &Path) {
        let db = Db::open(path).unwrap();
        db.with(|c| {
            c.batch(
                "INSERT INTO projects (id, name, repo_url, branch, created_at, env, preview_env, webhook_secret, doppler_token, doppler_preview_token)
                 VALUES (1, 'api', '/r', 'main', 1, 'DB=plain-env-value', 'P=plain-preview-value', 'plain-webhook-value', 'dp.st.plain-doppler', 'dp.st.plain-preview-doppler');
                 INSERT INTO projects (id, name, repo_url, branch, created_at) VALUES (2, 'empty', '/r', 'main', 1);
                 INSERT INTO settings (key, value) VALUES ('alert_webhook_url', 'https://hooks.example/plain-url-value'), ('alert_webhook_secret', 'plain-alert-secret'), ('alert_cpu_pct', '80');",
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn file_contains(dir: &Path, needle: &str) -> bool {
        std::fs::read_dir(dir).unwrap().any(|e| {
            let bytes = std::fs::read(e.unwrap().path()).unwrap_or_default();
            bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
        })
    }

    #[test]
    fn base32_matches_the_rfc_and_reads_back_what_people_type() {
        for (plain, encoded) in [("", ""), ("f", "MY"), ("fo", "MZXQ"), ("foo", "MZXW6"), ("foob", "MZXW6YQ"), ("fooba", "MZXW6YTB"), ("foobar", "MZXW6YTBOI")] {
            assert_eq!(base32(plain.as_bytes()), encoded);
            assert_eq!(base32_decode(encoded).unwrap(), plain.as_bytes());
        }
        assert_eq!(base32_decode("mzxw-6ytb oi").unwrap(), b"foobar");
        assert_eq!(base32_decode("MZXW6YT8O1").unwrap(), b"foobar", "8 for B and 1 for I");
        assert!(base32_decode("MZXW9").is_none());
    }

    #[test]
    fn a_sealed_value_opens_only_in_its_own_place_with_its_own_key() {
        let key = SecretKey::generate();
        let sealed = key.seal(&place("1"), "DB=hunter2");
        assert!(is_sealed(&sealed) && !sealed.contains("hunter2"));
        assert_eq!(key.open(&place("1"), &sealed).as_deref(), Some("DB=hunter2"));
        assert_ne!(sealed, key.seal(&place("1"), "DB=hunter2"), "a fresh nonce every time");

        assert!(key.open(&place("2"), &sealed).is_none(), "another row");
        assert!(key.open(&Place { table: "projects", column: "preview_env", row: "1".into() }, &sealed).is_none(), "another column");
        assert!(key.open(&Place { table: "users", column: "env", row: "1".into() }, &sealed).is_none(), "another table");
        assert!(SecretKey::generate().open(&place("1"), &sealed).is_none(), "another key");
        for i in PREFIX.len()..sealed.len() {
            let mut changed = sealed.clone().into_bytes();
            changed[i] = if changed[i] == b'0' { b'1' } else { b'0' };
            assert!(key.open(&place("1"), std::str::from_utf8(&changed).unwrap()).is_none(), "changed at {i}");
        }
        for cut in [PREFIX, "rhs:v1:00", "rhs:v1:zz", &sealed[..sealed.len() - 2], &sealed[..PREFIX.len() + 24]] {
            assert!(key.open(&place("1"), cut).is_none(), "{cut}");
        }
        assert!(!format!("{key:?}").contains(&key.to_recovery_key()), "debug output hides the key");
    }

    #[test]
    fn the_recovery_key_reads_back_and_a_typing_mistake_is_caught() {
        let key = SecretKey::generate();
        let text = key.to_recovery_key();
        assert_eq!((text.len(), text.split('-').count()), (39, 8), "{text}");
        let back = SecretKey::from_recovery_key(&format!("  {}\n", text.to_lowercase().replace('-', " "))).unwrap();
        assert_eq!(back.seed, key.seed);
        assert_eq!(back.derive("x"), key.derive("x"));
        assert_ne!(key.derive("x"), key.derive("y"));

        let chars: Vec<char> = text.chars().collect();
        for (i, c) in chars.iter().enumerate().filter(|(_, c)| **c != '-') {
            let mut wrong = chars.clone();
            wrong[i] = if *c == 'A' { 'C' } else { 'A' };
            let err = SecretKey::from_recovery_key(&wrong.into_iter().collect::<String>()).unwrap_err().to_string();
            assert!(err.contains("mistake"), "{err}");
        }
        for bad in ["", "ABCD", &text[..text.len() - 1], &format!("{text}A"), "!!!!"] {
            assert!(SecretKey::from_recovery_key(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_key_file_is_private_complete_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etc/rhinoserve/secret.key");
        assert!(SecretKey::load(&path).unwrap().is_none());
        let key = SecretKey::generate();
        key.write_new(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o755);
        assert_eq!(SecretKey::load(&path).unwrap().unwrap().seed, key.seed);

        assert!(SecretKey::generate().write_new(&path).is_err(), "an existing key stays");
        assert_eq!(SecretKey::load(&path).unwrap().unwrap().seed, key.seed);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary files left");

        // Damaged and unreadable are errors, not "missing".
        std::fs::write(&path, "").unwrap();
        assert!(SecretKey::load(&path).unwrap_err().to_string().contains("damaged"));
        assert!(SecretKey::load(path.parent().unwrap()).is_err(), "a directory is not a missing file");
    }

    #[test]
    fn plain_text_from_before_is_encrypted_at_the_first_start_and_leaves_no_trace_in_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let (file, key) = (data.join("t.db"), dir.path().join("secret.key"));
        old_database(&file);
        assert!(file_contains(&data, "plain-env-value"), "the test looks in the right place");

        let (db, notes) = Db::open(&file).unwrap().unlock(&key).unwrap();
        assert!(notes.iter().any(|n| n.contains("created the secret key")) && notes.iter().any(|n| n.contains("encrypted 7 secret")), "{notes:?}");
        let p = db.get_project(1).unwrap().unwrap();
        assert_eq!((p.env.as_str(), p.preview_env.as_str()), ("DB=plain-env-value", "P=plain-preview-value"));
        assert_eq!(p.webhook_secret.as_deref(), Some("plain-webhook-value"));
        assert_eq!((p.doppler_token.as_deref(), p.doppler_preview_token.as_deref()), (Some("dp.st.plain-doppler"), Some("dp.st.plain-preview-doppler")));
        assert_eq!(db.get_setting("alert_webhook_url").unwrap().as_deref(), Some("https://hooks.example/plain-url-value"));
        assert_eq!(db.get_setting("alert_webhook_secret").unwrap().as_deref(), Some("plain-alert-secret"));
        let empty = db.get_project(2).unwrap().unwrap();
        assert_eq!((empty.env.as_str(), empty.webhook_secret), ("", None), "empty stays empty");
        assert_eq!(raw(&db, "SELECT value FROM settings WHERE key = 'alert_cpu_pct'"), "80", "ordinary settings are left alone");
        for needle in ["plain-env-value", "plain-preview-value", "plain-webhook-value", "plain-doppler", "plain-preview-doppler", "plain-url-value", "plain-alert-secret"] {
            assert!(!file_contains(&data, needle), "{needle} is still in the database files");
        }

        // A second start changes nothing.
        let before = all_raw(&db);
        drop(db);
        let (db, notes) = Db::open(&file).unwrap().unlock(&key).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(all_raw(&db), before);
    }

    #[test]
    fn new_secrets_are_stored_sealed() {
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        db.update_project_settings(p, "main", "A=value-1").unwrap();
        db.set_preview_settings(p, true, None, 3, "B=value-2", false).unwrap();
        db.set_webhook_secret(p, "value-3").unwrap();
        db.set_doppler_tokens(p, Some("value-4"), Some("value-5")).unwrap();
        db.set_setting("alert_webhook_url", "https://value-6").unwrap();
        db.set_setting("alert_webhook_secret", "value-7").unwrap();
        db.set_setting("plain", "value-8").unwrap();
        let stored = all_raw(&db);
        assert_eq!(stored.len(), 7, "{stored:?}");
        assert!(stored.iter().all(|(_, v)| is_sealed(v) && !v.contains("value")), "{stored:?}");
        let got = db.get_project(p).unwrap().unwrap();
        assert_eq!((got.env.as_str(), got.preview_env.as_str(), got.webhook_secret.as_deref()), ("A=value-1", "B=value-2", Some("value-3")));
        assert_eq!(db.get_setting("alert_webhook_url").unwrap().as_deref(), Some("https://value-6"));
        assert_eq!(raw(&db, "SELECT value FROM settings WHERE key = 'plain'"), "value-8");
    }

    #[test]
    fn a_value_copied_to_another_project_or_column_is_refused_not_used() {
        let db = Db::open_test().unwrap();
        let (a, b) = (db.create_project("a", "/r", "main").unwrap(), db.create_project("b", "/r", "main").unwrap());
        db.update_project_settings(a, "main", "SECRET=of-a").unwrap();
        db.with(|c| Ok(c.execute("UPDATE projects SET env = (SELECT env FROM projects WHERE id = ?1) WHERE id = ?2", [a, b])?)).unwrap();
        let err = format!("{:#}", db.get_project(b).unwrap_err());
        assert!(err.contains("projects.env of") && !err.contains("of-a"), "{err}");
        assert_eq!(db.get_project(a).unwrap().unwrap().env, "SECRET=of-a");
    }

    #[test]
    fn a_missing_key_stops_the_start_and_makes_no_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let (file, key) = (dir.path().join("t.db"), dir.path().join("secret.key"));
        old_database(&file);
        let (db, _) = Db::open(&file).unwrap().unlock(&key).unwrap();
        let before = all_raw(&db);
        drop(db);
        let kept = dir.path().join("elsewhere");
        std::fs::rename(&key, &kept).unwrap();

        for _ in 0..2 {
            let err = Db::open(&file).unwrap().unlock(&key).err().unwrap().to_string();
            assert!(err.contains("is missing") && err.contains("key import") && err.contains(key.to_str().unwrap()), "{err}");
            assert!(!key.exists(), "no key may be created over encrypted data");
        }
        assert_eq!(all_raw(&Db::open(&file).unwrap()), before, "and nothing was touched");

        std::fs::rename(&kept, &key).unwrap();
        let (db, _) = Db::open(&file).unwrap().unlock(&key).unwrap();
        assert_eq!(db.get_project(1).unwrap().unwrap().env, "DB=plain-env-value");
    }

    #[test]
    fn a_missing_key_is_noticed_even_when_no_secret_was_saved_yet() {
        let dir = tempfile::tempdir().unwrap();
        let (file, key) = (dir.path().join("t.db"), dir.path().join("secret.key"));
        Db::open(&file).unwrap().unlock(&key).unwrap();
        std::fs::remove_file(&key).unwrap();
        assert!(Db::open(&file).unwrap().unlock(&key).is_err());
        assert!(!key.exists());
        SecretKey::generate().write_new(&key).unwrap();
        assert!(Db::open(&file).unwrap().unlock(&key).err().unwrap().to_string().contains("is not the key"));
    }

    #[test]
    fn a_wrong_or_damaged_key_stops_the_start_and_changes_neither_side() {
        let dir = tempfile::tempdir().unwrap();
        let (file, key) = (dir.path().join("t.db"), dir.path().join("secret.key"));
        old_database(&file);
        let (db, _) = Db::open(&file).unwrap().unlock(&key).unwrap();
        // Something still in plain text must not be sealed with the wrong key either.
        db.with(|c| Ok(c.execute("UPDATE projects SET env = 'LATE=plain' WHERE id = 2", ())?)).unwrap();
        let before = all_raw(&db);
        drop(db);
        let good = std::fs::read_to_string(&key).unwrap();

        let other = format!("{}\n", SecretKey::generate().to_recovery_key());
        for (content, expected) in [(other.as_str(), "is not the key"), ("", "damaged"), ("garbage", "damaged"), (&good[..20], "damaged")] {
            std::fs::write(&key, content).unwrap();
            let err = Db::open(&file).unwrap().unlock(&key).err().unwrap().to_string();
            assert!(err.contains(expected), "{content:?}: {err}");
            assert_eq!(std::fs::read_to_string(&key).unwrap(), content, "the file is left as it was");
            assert_eq!(all_raw(&Db::open(&file).unwrap()), before, "the database is left as it was");
        }
        std::fs::write(&key, good).unwrap();
        let (db, _) = Db::open(&file).unwrap().unlock(&key).unwrap();
        assert_eq!(db.get_project(2).unwrap().unwrap().env, "LATE=plain");
        assert!(all_raw(&db).iter().all(|(_, v)| is_sealed(v)));
    }

    #[test]
    fn one_damaged_secret_is_named_instead_of_being_lost() {
        let dir = tempfile::tempdir().unwrap();
        let (file, key) = (dir.path().join("t.db"), dir.path().join("secret.key"));
        old_database(&file);
        let (db, _) = Db::open(&file).unwrap().unlock(&key).unwrap();
        db.with(|c| Ok(c.execute("UPDATE projects SET env = (SELECT preview_env FROM projects WHERE id = 1) WHERE id = 1", ())?)).unwrap();
        drop(db);
        let err = Db::open(&file).unwrap().unlock(&key).err().unwrap().to_string();
        assert!(err.contains("projects.env of 1") && !err.contains("is not the key"), "{err}");
    }

    #[test]
    fn a_key_file_others_can_read_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let (file, key) = (dir.path().join("t.db"), dir.path().join("secret.key"));
        Db::open(&file).unwrap().unlock(&key).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (_, notes) = Db::open(&file).unwrap().unlock(&key).unwrap();
        assert!(notes[0].contains("could be read by other users"), "{notes:?}");
        assert_eq!(mode(&key), 0o600);
    }

    #[test]
    fn a_database_without_its_key_neither_shows_nor_stores_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.db");
        old_database(&file);
        let (db, _) = Db::open(&file).unwrap().unlock(&dir.path().join("secret.key")).unwrap();
        drop(db);
        let locked = Db::open(&file).unwrap();
        assert!(format!("{:#}", locked.get_project(1).unwrap_err()).contains("not loaded"));
        assert!(locked.get_setting("alert_webhook_url").is_err());
        assert!(locked.update_project_settings(1, "main", "NEW=plain").unwrap_err().to_string().contains("not loaded"));
        assert_eq!(locked.user_count().unwrap(), 0, "everything else works, so an owner can still be helped");
    }

    #[test]
    fn the_recovery_key_restores_a_lost_key_file_and_a_foreign_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (file, key) = (dir.path().join("t.db"), dir.path().join("secret.key"));
        old_database(&file);
        Db::open(&file).unwrap().unlock(&key).unwrap();
        let recovery = SecretKey::load(&key).unwrap().unwrap().to_recovery_key();
        let db = || Db::open(&file).unwrap();

        // Already in place: nothing to do.
        assert_eq!(db().import_key(&key, &recovery).unwrap(), None);

        std::fs::remove_file(&key).unwrap();
        let foreign = SecretKey::generate().to_recovery_key();
        let err = db().import_key(&key, &foreign).unwrap_err().to_string();
        assert!(err.contains("does not belong"), "{err}");
        assert!(!key.exists());

        assert_eq!(db().import_key(&key, &recovery.to_lowercase()).unwrap(), None);
        assert_eq!(mode(&key), 0o600);
        assert!(db().unlock(&key).is_ok());

        // A restored database next to the key of a fresh install: the other key is kept.
        let fresh = format!("{foreign}\n");
        std::fs::write(&key, &fresh).unwrap();
        let aside = db().import_key(&key, &recovery).unwrap().expect("the other key was moved");
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), fresh);
        assert_eq!(mode(&aside), 0o600);
        assert!(db().unlock(&key).is_ok());

        // The right key already there and a foreign one offered: the right one stays.
        assert!(db().import_key(&key, &foreign).is_err());
        assert!(db().unlock(&key).is_ok());
    }

    /// The tests above use SQLite files; this one runs on PostgreSQL too.
    #[test]
    fn either_kind_of_database_is_encrypted_once_and_refuses_a_missing_or_wrong_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("secret.key");
        let db = Db::open_test().unwrap();
        let p = db.create_project("api", "/r", "main").unwrap();
        db.with(|c| {
            c.execute("UPDATE projects SET env = 'A=plain', webhook_secret = 'plain-hook' WHERE id = ?1", [p])?;
            c.execute("INSERT INTO settings (key, value) VALUES ('alert_webhook_url', 'https://plain')", ())?;
            Ok(())
        })
        .unwrap();

        let (open, notes) = db.clone().unlock(&key).unwrap();
        assert!(notes.iter().any(|n| n.contains("encrypted 3 secret")), "{notes:?}");
        let before = all_raw(&db);
        assert!(before.len() == 4 && before.iter().all(|(_, v)| is_sealed(v) && !v.contains("plain")), "{before:?}");
        let project = open.get_project(p).unwrap().unwrap();
        assert_eq!((project.env.as_str(), project.webhook_secret.as_deref()), ("A=plain", Some("plain-hook")));
        assert_eq!(open.get_setting("alert_webhook_url").unwrap().as_deref(), Some("https://plain"));

        let recovery = std::fs::read_to_string(&key).unwrap();
        std::fs::remove_file(&key).unwrap();
        assert!(db.clone().unlock(&key).err().unwrap().to_string().contains("is missing"));
        assert!(!key.exists());
        SecretKey::generate().write_new(&key).unwrap();
        assert!(db.clone().unlock(&key).err().unwrap().to_string().contains("is not the key"));
        assert_eq!(all_raw(&db), before, "neither refusal changed anything");

        assert!(db.import_key(&key, &recovery).unwrap().is_some());
        let (open, notes) = db.clone().unlock(&key).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(open.get_project(p).unwrap().unwrap().env, "A=plain");
        assert_eq!(all_raw(&db), before);
    }

    #[test]
    fn two_first_starts_at_once_agree_on_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("secret.key");
        let results: Vec<bool> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8).map(|_| s.spawn(|| SecretKey::generate().write_new(&key).is_ok())).collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|ok| **ok).count(), 1, "exactly one wins");
        assert!(SecretKey::load(&key).unwrap().is_some());
    }
}
