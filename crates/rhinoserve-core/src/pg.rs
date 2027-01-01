//! The PostgreSQL backend: connecting (with TLS, for hosted databases such as Supabase), the
//! schema, and the translation of shared SQL into PostgreSQL's dialect.
//!
//! One connection, used by one caller at a time, exactly like the SQLite backend. The `postgres`
//! crate's blocking client runs its own tokio runtime, which panics if used from a thread that is
//! already inside one, so every operation runs on a short-lived scoped thread. When the caller is
//! a worker of a multi-threaded runtime it first tells the runtime it is about to block
//! (`block_in_place`), so a slow network round trip does not stall other tasks.

use crate::sql::{Conn, Kind, Result, Row, SqlError, Value};
use anyhow::{Context, anyhow, bail};
use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};
use postgres::{Client, Config, Statement};
use std::collections::HashMap;
use std::error::Error as StdError;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::Arc;
use std::time::Duration;

/// Statements prepared on the current connection, by the shared-dialect SQL that made them: one
/// network round trip per query instead of two. Dynamic SQL (`IN (?,?,..)`) is bounded by clearing.
const STATEMENT_CACHE_MAX: usize = 256;

// ---- schema ----

/// The PostgreSQL migrations, from `migrations/postgres/*.sql` (embedded by `build.rs`), in order.
/// SQLite's INTEGER is 64-bit and PostgreSQL's 32-bit, so every integer there is BIGINT. The first
/// file is the baseline of everything before PostgreSQL support; later ones mirror the SQLite files.
/// See `migrations/README.md`.
pub(crate) const MIGRATIONS: &[&str] = include!(concat!(env!("OUT_DIR"), "/postgres_migrations.rs"));

// ---- the shared dialect, translated ----

/// `?1`, `?2` (or bare `?`) placeholders become `$1`, `$2`. Text inside single quotes is left alone.
pub(crate) fn translate(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 8);
    let mut chars = sql.chars().peekable();
    let (mut in_text, mut auto) = (false, 0);
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_text = !in_text;
                out.push(c);
            }
            '?' if !in_text => {
                let mut n = String::new();
                while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                    n.push(*d);
                    chars.next();
                }
                if n.is_empty() {
                    auto += 1;
                    n = auto.to_string();
                }
                out.push('$');
                out.push_str(&n);
            }
            _ => out.push(c),
        }
    }
    out
}

// ---- values on the wire ----

impl ToSql for Value {
    fn to_sql(&self, ty: &Type, out: &mut bytes::BytesMut) -> std::result::Result<IsNull, Box<dyn StdError + Sync + Send>> {
        match self {
            Value::Null => Ok(IsNull::Yes),
            Value::Int(i) => match *ty {
                Type::INT8 => i.to_sql(ty, out),
                Type::INT4 => i32::try_from(*i)?.to_sql(ty, out),
                Type::INT2 => i16::try_from(*i)?.to_sql(ty, out),
                Type::FLOAT8 => (*i as f64).to_sql(ty, out),
                Type::FLOAT4 => (*i as f32).to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => i.to_string().to_sql(ty, out),
                _ => Err(format!("cannot send an integer as {ty}").into()),
            },
            Value::Real(f) => match *ty {
                Type::FLOAT8 => f.to_sql(ty, out),
                Type::FLOAT4 => (*f as f32).to_sql(ty, out),
                _ => Err(format!("cannot send a float as {ty}").into()),
            },
            Value::Text(s) => match *ty {
                Type::TEXT | Type::VARCHAR | Type::NAME | Type::BPCHAR | Type::UNKNOWN => s.to_sql(ty, out),
                _ => Err(format!("cannot send text as {ty}").into()),
            },
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

impl<'a> FromSql<'a> for Value {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> std::result::Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(match *ty {
            Type::INT2 => Value::Int(i64::from(i16::from_sql(ty, raw)?)),
            Type::INT4 => Value::Int(i64::from(i32::from_sql(ty, raw)?)),
            Type::INT8 => Value::Int(i64::from_sql(ty, raw)?),
            Type::BOOL => Value::Int(i64::from(bool::from_sql(ty, raw)?)),
            Type::FLOAT4 => Value::Real(f64::from(f32::from_sql(ty, raw)?)),
            Type::FLOAT8 => Value::Real(f64::from_sql(ty, raw)?),
            Type::TEXT | Type::VARCHAR | Type::NAME | Type::BPCHAR => Value::Text(String::from_sql(ty, raw)?),
            Type::NUMERIC => numeric(raw)?,
            _ => return Err(format!("unsupported column type {ty}").into()),
        })
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// PostgreSQL's binary NUMERIC (what `SUM(bigint)` and `AVG(..)` return): base-10000 digits.
fn numeric(raw: &[u8]) -> std::result::Result<Value, Box<dyn StdError + Sync + Send>> {
    let be16 = |i: usize| -> std::result::Result<i16, Box<dyn StdError + Sync + Send>> {
        raw.get(i..i + 2).map(|b| i16::from_be_bytes([b[0], b[1]])).ok_or_else(|| "short numeric".into())
    };
    let (ndigits, weight, sign, dscale) = (be16(0)?, be16(2)?, be16(4)? as u16, be16(6)?);
    if sign == 0xC000 {
        return Err("NaN is not a supported number".into());
    }
    let mut value = 0f64;
    let mut whole = 0i128;
    let mut fits = true;
    for i in 0..ndigits {
        let digit = be16(8 + 2 * usize::try_from(i)?)?;
        let power = i32::from(weight) - i32::from(i);
        value += f64::from(digit) * 10f64.powi(power * 4);
        if power >= 0 {
            whole = whole.checked_mul(10_000).and_then(|w| w.checked_add(i128::from(digit))).unwrap_or_else(|| {
                fits = false;
                0
            });
        }
    }
    // Digits left of the decimal point that were never stored are zeros.
    let stored_whole = i32::from(weight) + 1;
    if stored_whole > i32::from(ndigits) {
        for _ in 0..(stored_whole - i32::from(ndigits)) {
            whole = whole.checked_mul(10_000).unwrap_or_else(|| {
                fits = false;
                0
            });
        }
    }
    let negative = sign == 0x4000;
    if dscale == 0 && fits {
        let whole = if negative { -whole } else { whole };
        return Ok(i64::try_from(whole).map_or(Value::Real(whole as f64), Value::Int));
    }
    Ok(Value::Real(if negative { -value } else { value }))
}

// ---- one connection ----

/// A connection plus its statement cache, borrowed for the length of one `Db::with` call.
pub struct PgConn<'a> {
    client: &'a mut Client,
    stmts: &'a mut HashMap<String, Statement>,
}

impl PgConn<'_> {
    fn statement(&mut self, sql: &str) -> Result<Statement> {
        if let Some(s) = self.stmts.get(sql) {
            return Ok(s.clone());
        }
        let stmt = self.client.prepare(&translate(sql))?;
        if self.stmts.len() >= STATEMENT_CACHE_MAX {
            self.stmts.clear();
        }
        self.stmts.insert(sql.to_string(), stmt.clone());
        Ok(stmt)
    }

    pub(crate) fn execute(&mut self, sql: &str, params: &[Value]) -> Result<usize> {
        let stmt = self.statement(sql)?;
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
        Ok(usize::try_from(self.client.execute(&stmt, &refs)?).unwrap_or(usize::MAX))
    }

    pub(crate) fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        let stmt = self.statement(sql)?;
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
        let rows = self.client.query(&stmt, &refs)?;
        rows.iter()
            .map(|r| {
                (0..r.len())
                    .map(|i| Ok(r.try_get::<_, Option<Value>>(i)?.unwrap_or(Value::Null)))
                    .collect::<Result<Vec<Value>>>()
                    .map(Row)
            })
            .collect()
    }

    pub(crate) fn batch(&mut self, sql: &str) -> Result<()> {
        Ok(self.client.batch_execute(sql)?)
    }
}

// ---- connecting ----

/// How the server's identity is checked (libpq's `sslmode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tls {
    Disable,
    /// Encrypt if the server offers it; no verification.
    Prefer,
    /// Always encrypt; no verification (libpq's `require`). What hosted databases usually need.
    Require,
    /// Encrypt and verify the certificate chain and host name.
    Verify,
}

pub struct PgTarget {
    config: Config,
    tls: Tls,
    root_cert: Option<PathBuf>,
}

fn is_local(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1") || host.starts_with('/')
}

/// Split the libpq options rhinoserve handles itself (`sslmode`, `sslrootcert`) off a connection
/// string, returning what is left for the driver.
fn split_options(url: &str) -> (String, Option<String>, Option<String>) {
    let (mut mode, mut root) = (None, None);
    if url.contains("://") {
        let Some((base, query)) = url.split_once('?') else { return (url.to_string(), None, None) };
        let kept: Vec<&str> = query
            .split('&')
            .filter(|kv| match kv.split_once('=') {
                Some(("sslmode", v)) => {
                    mode = Some(v.to_string());
                    false
                }
                Some(("sslrootcert", v)) => {
                    root = Some(v.to_string());
                    false
                }
                _ => true,
            })
            .collect();
        let rebuilt = if kept.is_empty() { base.to_string() } else { format!("{base}?{}", kept.join("&")) };
        (rebuilt, mode, root)
    } else {
        let kept: Vec<&str> = url
            .split_whitespace()
            .filter(|kv| match kv.split_once('=') {
                Some(("sslmode", v)) => {
                    mode = Some(v.to_string());
                    false
                }
                Some(("sslrootcert", v)) => {
                    root = Some(v.to_string());
                    false
                }
                _ => true,
            })
            .collect();
        (kept.join(" "), mode, root)
    }
}

impl PgTarget {
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        let (rest, mode, root) = split_options(url.trim());
        let mut config = Config::from_str(&rest).map_err(|e| anyhow!("invalid database URL: {e}"))?;
        if config.get_hosts().is_empty() {
            bail!("the database URL has no host");
        }
        let local = config.get_hosts().iter().all(|h| match h {
            postgres::config::Host::Tcp(h) => is_local(h),
            postgres::config::Host::Unix(_) => true,
        });
        let tls = match mode.as_deref() {
            Some("disable") => Tls::Disable,
            Some("allow" | "prefer") => Tls::Prefer,
            Some("require") => Tls::Require,
            Some("verify-ca" | "verify-full") => Tls::Verify,
            Some(other) => bail!("unsupported sslmode `{other}` (use disable, prefer, require or verify-full)"),
            // Hosted databases are reached over the internet: encrypt unless it is this machine.
            None if local => Tls::Prefer,
            None => Tls::Require,
        };
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(Duration::from_secs(10));
        }
        config.keepalives(true).keepalives_idle(Duration::from_secs(60));
        config.application_name("rhinoserve");
        config.ssl_mode(match tls {
            Tls::Disable => postgres::config::SslMode::Disable,
            Tls::Prefer => postgres::config::SslMode::Prefer,
            Tls::Require | Tls::Verify => postgres::config::SslMode::Require,
        });
        Ok(Self { config, tls, root_cert: root.map(PathBuf::from) })
    }

    /// Run every connection in this PostgreSQL schema (tests; also lets several rhinoserve installs
    /// share one database).
    pub fn with_schema(mut self, schema: &str) -> Self {
        self.config.options(&format!("-c search_path={schema}"));
        self
    }

    /// `host:port/database`, never the user's password.
    pub fn describe(&self) -> String {
        let host = self
            .config
            .get_hosts()
            .first()
            .map_or_else(String::new, |h| match h {
                postgres::config::Host::Tcp(h) => h.clone(),
                postgres::config::Host::Unix(p) => p.display().to_string(),
            });
        let port = self.config.get_ports().first().copied().unwrap_or(5432);
        let db = self.config.get_dbname().unwrap_or("postgres");
        format!("{host}:{port}/{db}")
    }

    fn connect(&self) -> anyhow::Result<Client> {
        let config = self.config.clone();
        let client = match self.tls {
            Tls::Disable => config.connect(postgres::NoTls),
            Tls::Prefer | Tls::Require | Tls::Verify => {
                config.connect(tokio_postgres_rustls::MakeRustlsConnect::new(self.tls_config()?))
            }
        };
        client.map_err(|e| anyhow!("connecting to {}: {}", self.describe(), SqlError::Postgres(e)))
    }

    fn tls_config(&self) -> anyhow::Result<rustls::ClientConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .context("TLS protocol versions")?;
        Ok(match self.tls {
            Tls::Verify => {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                if let Some(path) = &self.root_cert {
                    use rustls_pki_types::{CertificateDer, pem::PemObject};
                    let mut added = 0;
                    for cert in CertificateDer::pem_file_iter(path).with_context(|| format!("reading sslrootcert {}", path.display()))? {
                        roots.add(cert.with_context(|| format!("parsing sslrootcert {}", path.display()))?)?;
                        added += 1;
                    }
                    if added == 0 {
                        bail!("sslrootcert {} contains no certificates", path.display());
                    }
                }
                builder.with_root_certificates(roots).with_no_client_auth()
            }
            // Encrypted, but any certificate is accepted: protects against eavesdropping, not
            // against someone impersonating the server. Use sslmode=verify-full for that.
            _ => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider.signature_verification_algorithms)))
                .with_no_client_auth(),
        })
    }
}

#[derive(Debug)]
struct AcceptAnyCert(rustls::crypto::WebPkiSupportedAlgorithms);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls_pki_types::CertificateDer<'_>,
        _intermediates: &[rustls_pki_types::CertificateDer<'_>],
        _server_name: &rustls_pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls_pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls_pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_schemes()
    }
}

// ---- the backend ----

/// Close a connection on a thread of its own: dropping the blocking client runs async code, which
/// panics if this thread is already inside a runtime.
fn discard(slot: &mut Option<Client>) {
    if let Some(client) = slot.take() {
        std::thread::scope(|s| {
            s.spawn(move || drop(client));
        });
    }
}

struct State {
    client: Option<Client>,
    stmts: HashMap<String, Statement>,
    /// `lock_instance` was called: take the lock again after a reconnect.
    exclusive: bool,
    last_used: std::time::Instant,
}

/// A connection unused for this long is tested before it is trusted: hosted databases and their
/// poolers close idle connections, and the client only finds out when it next tries to use one.
const IDLE_CHECK: Duration = Duration::from_secs(20);

pub(crate) struct PgBackend {
    target: PgTarget,
    state: Mutex<State>,
    idle_check: Mutex<Duration>,
    /// A throwaway schema (tests) to drop when the database handle goes away.
    drop_schema: Option<String>,
}

/// Held for as long as this session lives; dies with the connection, so a crashed rhinoserve never
/// leaves the database locked.
const LOCK_SQL: &str = "SELECT pg_try_advisory_lock(hashtext('rhinoserve:' || current_schema()))";

impl PgBackend {
    pub(crate) fn connect(target: PgTarget) -> anyhow::Result<Self> {
        // The blocking client cannot be started on a thread that is inside an async runtime
        // (rhinoserve's `main` is async), so connect on a thread of its own.
        let client = std::thread::scope(|s| s.spawn(|| target.connect()).join()).map_err(|_| anyhow!("connecting panicked"))??;
        let backend = Self {
            target,
            state: Mutex::new(State { client: Some(client), stmts: HashMap::new(), exclusive: false, last_used: std::time::Instant::now() }),
            idle_check: Mutex::new(IDLE_CHECK),
            drop_schema: None,
        };
        backend.with(migrate)?;
        Ok(backend)
    }

    /// Connect with every table in a new schema called `schema`, removed again on drop. For tests.
    pub(crate) fn connect_in_new_schema(target: PgTarget, schema: &str) -> anyhow::Result<Self> {
        std::thread::scope(|s| {
            s.spawn(|| -> anyhow::Result<()> {
                target.connect()?.batch_execute(&format!("CREATE SCHEMA {schema}"))?;
                Ok(())
            })
            .join()
            .map_err(|_| anyhow!("schema setup panicked"))?
        })?;
        let mut backend = Self::connect(target.with_schema(schema))?;
        backend.drop_schema = Some(schema.to_string());
        Ok(backend)
    }

    pub(crate) fn describe(&self) -> String {
        self.target.describe()
    }

    /// Refuse to run if another rhinoserve is already using this database (and schema).
    pub(crate) fn lock_instance(&self) -> anyhow::Result<()> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).exclusive = true;
        self.with(|_| Ok(()))
    }

    fn ensure(&self, st: &mut State) -> anyhow::Result<()> {
        let idle = *self.idle_check.lock().unwrap_or_else(|e| e.into_inner());
        let stale = st.last_used.elapsed() >= idle;
        if let Some(client) = st.client.as_mut().filter(|c| !c.is_closed())
            && (!stale || client.is_valid(Duration::from_secs(5)).is_ok()) {
                st.last_used = std::time::Instant::now();
                return Ok(());
            }
        discard(&mut st.client);
        st.stmts.clear();
        let mut client = self.target.connect()?;
        if st.exclusive {
            let row = client.query_one(LOCK_SQL, &[]).context("taking the instance lock")?;
            if !row.get::<_, bool>(0) {
                bail!(
                    "another rhinoserve is already using the database {}. Two servers sharing one database would fight over deploys; \
                     use a different database or schema for each",
                    self.target.describe()
                );
            }
        }
        st.client = Some(client);
        st.last_used = std::time::Instant::now();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_idle_check(&self, d: Duration) {
        *self.idle_check.lock().unwrap_or_else(|e| e.into_inner()) = d;
    }

    pub(crate) fn with<T: Send>(&self, f: impl FnOnce(&Conn) -> anyhow::Result<T> + Send) -> anyhow::Result<T> {
        let run = move || {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let st = &mut *guard;
            let result = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        self.ensure(st)?;
                        let client = st.client.as_mut().expect("connected above");
                        let conn = Conn(Kind::Pg(std::cell::RefCell::new(PgConn { client, stmts: &mut st.stmts })));
                        f(&conn)
                    })
                    .join()
            });
            match result {
                Ok(r) => {
                    // A dropped connection is replaced on the next call.
                    if r.is_err() && guard.client.as_ref().is_some_and(Client::is_closed) {
                        discard(&mut guard.client);
                    }
                    r
                }
                Err(_) => {
                    // A panic may have left a transaction open; start from a clean session.
                    discard(&mut guard.client);
                    Err(anyhow!("a database operation panicked"))
                }
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(run),
            _ => run(),
        }
    }
}

impl Drop for PgBackend {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(schema), Some(client)) = (&self.drop_schema, st.client.as_mut()) {
            std::thread::scope(|s| {
                let _ = s.spawn(|| client.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))).join();
            });
        }
        st.stmts.clear();
        discard(&mut st.client);
    }
}

pub(crate) fn schema_version() -> i64 {
    MIGRATIONS.len() as i64
}

fn migrate(c: &Conn) -> anyhow::Result<()> {
    // Databases from before the project was renamed keep their history.
    c.batch("ALTER TABLE IF EXISTS serveit_schema RENAME TO rhinoserve_schema")?;
    c.batch("CREATE TABLE IF NOT EXISTS rhinoserve_schema (version BIGINT NOT NULL)")?;
    let current: i64 = c
        .query_all("SELECT COALESCE(MAX(version), 0) FROM rhinoserve_schema", (), |r| r.get(0))?
        .first()
        .copied()
        .unwrap_or(0);
    if usize::try_from(current).unwrap_or(usize::MAX) > MIGRATIONS.len() {
        bail!("this database was created by a newer rhinoserve (schema version {current}, this build knows {})", MIGRATIONS.len());
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(usize::try_from(current)?) {
        c.transaction(|tx| {
            tx.batch(sql).with_context(|| format!("migration {}", i + 1))?;
            tx.execute("INSERT INTO rhinoserve_schema (version) VALUES (?1)", [(i + 1) as i64])?;
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_translated_outside_text_only() {
        assert_eq!(translate("SELECT a FROM t WHERE x = ?1 AND y = ?2 OR z = ?1"), "SELECT a FROM t WHERE x = $1 AND y = $2 OR z = $1");
        assert_eq!(translate("SELECT '?1' FROM t WHERE a IN (?,?,?)"), "SELECT '?1' FROM t WHERE a IN ($1,$2,$3)");
        assert_eq!(translate("SELECT 'it''s ?' , ?10"), "SELECT 'it''s ?' , $10");
    }

    #[test]
    fn option_strings_are_split_off() {
        let (rest, mode, root) = split_options("postgresql://u:p@h:5432/db?sslmode=require&connect_timeout=5&sslrootcert=/ca.crt");
        assert_eq!((rest.as_str(), mode.as_deref(), root.as_deref()), ("postgresql://u:p@h:5432/db?connect_timeout=5", Some("require"), Some("/ca.crt")));
        let (rest, mode, _) = split_options("postgres://u@h/db?sslmode=verify-full");
        assert_eq!((rest.as_str(), mode.as_deref()), ("postgres://u@h/db", Some("verify-full")));
        let (rest, mode, _) = split_options("host=h user=u sslmode=disable dbname=d");
        assert_eq!((rest.as_str(), mode.as_deref()), ("host=h user=u dbname=d", Some("disable")));
        assert_eq!(split_options("postgres://h/db").0, "postgres://h/db");
    }

    #[test]
    fn tls_defaults_follow_where_the_database_is() {
        let tls = |url: &str| PgTarget::parse(url).unwrap().tls;
        assert_eq!(tls("postgres://u:p@db.abc.supabase.co:5432/postgres"), Tls::Require, "remote hosts are encrypted by default");
        assert_eq!(tls("postgres://u:p@localhost/db"), Tls::Prefer);
        assert_eq!(tls("postgres://u:p@127.0.0.1/db?sslmode=disable"), Tls::Disable);
        assert_eq!(tls("postgres://u:p@h/db?sslmode=verify-full"), Tls::Verify);
        assert!(PgTarget::parse("postgres://u:p@h/db?sslmode=bogus").is_err());
        assert!(PgTarget::parse("not a url at all =").is_err());
    }

    #[test]
    fn describing_a_target_never_shows_the_password() {
        let t = PgTarget::parse("postgresql://postgres.abc:hunter2-secret@aws-0-eu.pooler.supabase.com:6543/postgres").unwrap();
        let d = t.describe();
        assert_eq!(d, "aws-0-eu.pooler.supabase.com:6543/postgres");
        assert!(!d.contains("hunter2") && !format!("{:?}", d).contains("secret"));
    }

    fn configured() -> bool {
        std::env::var("RHINOSERVE_TEST_DATABASE_URL").is_ok_and(|u| !u.trim().is_empty())
    }

    #[test]
    fn open_test_uses_the_configured_backend() {
        let db = crate::db::Db::open_test().unwrap();
        assert_eq!(db.is_postgres(), configured());
        assert!(db.describe().starts_with(if configured() { "PostgreSQL " } else { "SQLite " }), "{}", db.describe());
    }

    /// Both schemas must describe the same tables and columns, or code that works on one backend
    /// would fail on the other. Runs only when a PostgreSQL server is configured.
    #[test]
    fn the_two_schemas_have_the_same_tables_and_columns() {
        if !configured() {
            eprintln!("skipped: set RHINOSERVE_TEST_DATABASE_URL to compare the PostgreSQL schema");
            return;
        }
        let columns = |db: &crate::db::Db| -> Vec<String> {
            db.with(|c| {
                let sql = if c.is_postgres() {
                    "SELECT table_name || '.' || column_name || ':' || is_nullable FROM information_schema.columns
                     WHERE table_schema = current_schema() AND table_name <> 'rhinoserve_schema'"
                } else {
                    "SELECT m.name || '.' || p.name || ':' || CASE WHEN p.\"notnull\" = 0 AND p.pk = 0 THEN 'YES' ELSE 'NO' END
                     FROM sqlite_master m, pragma_table_info(m.name) p
                     WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'"
                };
                let mut all = c.query_all(sql, (), |r| r.get::<String>(0))?;
                all.sort();
                Ok(all)
            })
            .unwrap()
        };
        let (pg, lite) = (crate::db::Db::open_test().unwrap(), crate::db::Db::open_in_memory().unwrap());
        let (pg, lite) = (columns(&pg), columns(&lite));
        assert!(!lite.is_empty());
        let only_pg: Vec<_> = pg.iter().filter(|c| !lite.contains(c)).collect();
        let only_lite: Vec<_> = lite.iter().filter(|c| !pg.contains(c)).collect();
        assert!(only_pg.is_empty() && only_lite.is_empty(), "only in PostgreSQL: {only_pg:?}; only in SQLite: {only_lite:?}");
    }

    #[test]
    fn a_database_from_any_earlier_version_is_brought_up_to_date() {
        if !configured() {
            eprintln!("skipped: set RHINOSERVE_TEST_DATABASE_URL");
            return;
        }
        for stopped_at in 1..MIGRATIONS.len() {
            let db = crate::db::Db::open_test().unwrap();
            db.with(|c| {
                // Back to an empty schema, then only the first migrations.
                let schema: String = c.query_row("SELECT current_schema()::text", (), |r| r.get(0))?;
                c.batch(&format!("DROP SCHEMA {schema} CASCADE; CREATE SCHEMA {schema}; CREATE TABLE rhinoserve_schema (version BIGINT NOT NULL)"))?;
                for (i, sql) in MIGRATIONS[..stopped_at].iter().enumerate() {
                    c.batch(sql)?;
                    c.execute("INSERT INTO rhinoserve_schema (version) VALUES (?1)", [(i + 1) as i64])?;
                }
                c.batch(
                    "INSERT INTO users (username, password_hash, created_at) VALUES ('admin', 'h', 1);
                     INSERT INTO projects (name, repo_url, branch, created_at, env) VALUES ('api', '/r', 'main', 1, 'A=1');",
                )?;
                migrate(c)
            })
            .unwrap();
            let done = db.with(|c| Ok(c.query_all("SELECT version FROM rhinoserve_schema ORDER BY version", (), |r| r.get::<i64>(0))?)).unwrap();
            assert_eq!(done, (1..=MIGRATIONS.len() as i64).collect::<Vec<_>>());
            let p = db.list_projects().unwrap().remove(0);
            assert_eq!((p.env.as_str(), p.memory_limit_mb), ("A=1", None), "from version {stopped_at}");
            assert!(!db.two_factor_on(1).unwrap() && db.api_tokens(1).unwrap().is_empty());
        }
    }

    #[test]
    fn an_unreachable_server_is_a_clear_error_that_hides_the_password() {
        let err = crate::db::Db::connect("postgres://u:topsecret@127.0.0.1:1/db?sslmode=disable&connect_timeout=2").err().expect("nothing listens on port 1");
        let msg = format!("{err:#}");
        assert!(msg.contains("127.0.0.1:1/db"), "{msg}");
        assert!(!msg.contains("topsecret"), "{msg}");
    }

    #[test]
    fn transactions_roll_back_on_postgres_and_sqlite_alike() {
        let db = crate::db::Db::open_test().unwrap();
        let r: anyhow::Result<()> = db.with(|c| {
            c.transaction(|tx| {
                tx.execute("INSERT INTO settings (key, value) VALUES ('a', '1')", ())?;
                anyhow::bail!("fail half way")
            })
        });
        assert!(r.is_err());
        assert_eq!(db.get_setting("a").unwrap(), None, "the insert was rolled back");
        db.set_setting("a", "2").unwrap();
        assert_eq!(db.get_setting("a").unwrap().as_deref(), Some("2"), "and the connection still works");
    }

    /// Hosted databases close idle connections. After that happens the next call must work, not
    /// fail once and recover on the call after.
    #[test]
    fn a_connection_the_server_closed_is_replaced_before_use() {
        if !configured() {
            return;
        }
        let db = crate::db::Db::open_test().unwrap();
        let pg = db.pg().unwrap();
        pg.set_idle_check(Duration::ZERO); // test the connection before every use
        db.set_setting("k", "before").unwrap();
        // Another session kills ours, as an idle timeout or a failover would.
        let url = std::env::var("RHINOSERVE_TEST_DATABASE_URL").unwrap();
        let (backend_pid, killed): (i64, i64) = std::thread::scope(|s| {
            s.spawn(|| {
                let mut other = PgTarget::parse(&url).unwrap().connect().unwrap();
                let pid: i64 = i64::from(
                    db.with(|c| Ok(c.query_row("SELECT pg_backend_pid()", (), |r| r.get::<i64>(0))?)).unwrap() as i32,
                );
                let n = other.execute("SELECT pg_terminate_backend($1::int)", &[&(pid as i32)]).unwrap();
                (pid, n as i64)
            })
            .join()
            .unwrap()
        });
        assert!(backend_pid > 0 && killed == 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(db.get_setting("k").unwrap().as_deref(), Some("before"), "reconnected, and the data is still there");
        db.set_setting("k", "after").unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_tasks_can_use_the_database_at_once() {
        let db = crate::db::Db::open_test().unwrap();
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let db = db.clone();
                tokio::spawn(async move {
                    for i in 0..15 {
                        db.set_setting(&format!("t{t}"), &i.to_string()).unwrap();
                        assert_eq!(db.get_setting(&format!("t{t}")).unwrap().as_deref(), Some(i.to_string().as_str()));
                    }
                })
            })
            .collect();
        for h in handles {
            h.await.unwrap();
        }
    }

    /// Needs a TLS-enabled server with a self-signed certificate (see scripts/test-postgres-tls.sh):
    /// `RHINOSERVE_TEST_TLS_URL` is its URL without `sslmode`, `RHINOSERVE_TEST_TLS_CA` its certificate.
    #[test]
    fn tls_modes_behave_like_libpq() {
        let (Ok(url), Ok(ca)) = (std::env::var("RHINOSERVE_TEST_TLS_URL"), std::env::var("RHINOSERVE_TEST_TLS_CA")) else {
            eprintln!("skipped: no TLS server configured");
            return;
        };
        let connect = |q: &str| crate::db::Db::connect(&format!("{url}{q}"));
        // Encrypted without verification (what `require` means, and what hosted databases need).
        assert!(connect("?sslmode=require").is_ok());
        // No sslmode on a remote-looking default would be `require`; here the host is local, so `prefer`.
        assert!(connect("").is_ok());
        // Verification with the right CA works...
        assert!(connect(&format!("?sslmode=verify-full&sslrootcert={ca}")).is_ok(), "the server's own certificate is trusted when given");
        // ...and without it a self-signed certificate is rejected.
        let err = connect("?sslmode=verify-full").err().expect("self-signed must not verify").to_string();
        assert!(err.to_lowercase().contains("certificate") || err.to_lowercase().contains("tls") || err.to_lowercase().contains("unknown"), "{err}");
        // A CA file that is not a certificate is a clear error, not a silent skip.
        let bogus = std::env::temp_dir().join("rhinoserve-not-a-cert.pem");
        std::fs::write(&bogus, "nothing here").unwrap();
        assert!(connect(&format!("?sslmode=verify-full&sslrootcert={}", bogus.display())).is_err());
    }

    fn numeric_bytes(ndigits: i16, weight: i16, sign: u16, dscale: i16, digits: &[i16]) -> Vec<u8> {
        let mut b = Vec::new();
        for v in [ndigits, weight, sign as i16, dscale] {
            b.extend(v.to_be_bytes());
        }
        for d in digits {
            b.extend(d.to_be_bytes());
        }
        b
    }

    #[test]
    fn numeric_results_decode() {
        // 0
        assert_eq!(numeric(&numeric_bytes(0, 0, 0, 0, &[])).unwrap(), Value::Int(0));
        // 12345678 = [1234][5678], weight 1
        assert_eq!(numeric(&numeric_bytes(2, 1, 0, 0, &[1234, 5678])).unwrap(), Value::Int(12_345_678));
        // 100000000 stored as [1] with weight 2 (trailing zero groups are not stored)
        assert_eq!(numeric(&numeric_bytes(1, 2, 0, 0, &[1])).unwrap(), Value::Int(100_000_000));
        // -42
        assert_eq!(numeric(&numeric_bytes(1, 0, 0x4000, 0, &[42])).unwrap(), Value::Int(-42));
        // 20.5 = [20][5000], weight 0, scale 1
        match numeric(&numeric_bytes(2, 0, 0, 1, &[20, 5000])).unwrap() {
            Value::Real(f) => assert!((f - 20.5).abs() < 1e-9, "{f}"),
            other => panic!("{other:?}"),
        }
        // 0.0005 = [5], weight -1... digits after the point: weight -1 means 0.0000-0.0001 group
        match numeric(&numeric_bytes(1, -1, 0, 4, &[5])).unwrap() {
            Value::Real(f) => assert!((f - 0.0005).abs() < 1e-12, "{f}"),
            other => panic!("{other:?}"),
        }
        assert!(numeric(&numeric_bytes(0, 0, 0xC000, 0, &[])).is_err(), "NaN");
        assert!(numeric(&[0, 1]).is_err(), "truncated");
    }
}
