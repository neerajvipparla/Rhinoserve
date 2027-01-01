//! A small database layer, so the same SQL runs on SQLite (the default) and PostgreSQL.
//!
//! The store is written once, in the SQL both databases share: `?1`-style placeholders,
//! `INSERT ... ON CONFLICT`, `CAST(.. AS BIGINT)` and so on. [`Conn`] hands it a handful of
//! operations (`execute`, `query_all`, `query_row`, `insert_id`, `transaction`) and a [`Row`] of
//! dynamically typed [`Value`]s; each backend converts to and from its own types.
//!
//! Dialect differences that cannot be written in shared SQL live in [`crate::pg`] (placeholders
//! become `$n`, `RETURNING id` is added for inserts) and in each backend's schema.

use std::cell::RefCell;
use std::fmt;

/// A cell. SQLite has no other types and the schema only uses these four.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

#[derive(Debug)]
pub enum SqlError {
    /// `query_row` found nothing.
    NoRows,
    /// A cell could not be read as the requested type.
    Convert(String),
    Sqlite(rusqlite::Error),
    Postgres(postgres::Error),
    /// Anything else the backend reports (connection setup, TLS, ...).
    Other(String),
    /// A stored secret that cannot be decrypted. Says which, and what to do about it.
    Unreadable(String),
}

pub type Result<T> = std::result::Result<T, SqlError>;

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SqlError::NoRows => write!(f, "query returned no rows"),
            SqlError::Convert(m) | SqlError::Other(m) | SqlError::Unreadable(m) => write!(f, "{m}"),
            SqlError::Sqlite(e) => write!(f, "{e}"),
            SqlError::Postgres(e) => {
                // The driver's Display is just "db error"; the server's message is in `source`.
                match std::error::Error::source(e) {
                    Some(src) => write!(f, "{e}: {src}"),
                    None => write!(f, "{e}"),
                }
            }
        }
    }
}

impl std::error::Error for SqlError {}

impl From<rusqlite::Error> for SqlError {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            rusqlite::Error::QueryReturnedNoRows => SqlError::NoRows,
            other => SqlError::Sqlite(other),
        }
    }
}

impl From<postgres::Error> for SqlError {
    fn from(e: postgres::Error) -> Self {
        SqlError::Postgres(e)
    }
}

/// `.optional()` turns "no rows" into `None`, as rusqlite's extension of the same name does.
pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}

impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(v) => Ok(Some(v)),
            Err(SqlError::NoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---- values in and out ----

pub trait ToValue {
    fn to_value(&self) -> Value;
}

macro_rules! int_to_value {
    ($($t:ty),*) => {$(
        impl ToValue for $t {
            fn to_value(&self) -> Value { Value::Int(i64::from(*self)) }
        }
    )*};
}
int_to_value!(i64, i32, u32, u16, u8);

impl ToValue for usize {
    fn to_value(&self) -> Value {
        Value::Int(i64::try_from(*self).unwrap_or(i64::MAX))
    }
}
impl ToValue for bool {
    fn to_value(&self) -> Value {
        Value::Int(i64::from(*self))
    }
}
impl ToValue for f64 {
    fn to_value(&self) -> Value {
        Value::Real(*self)
    }
}
impl ToValue for str {
    fn to_value(&self) -> Value {
        Value::Text(self.to_string())
    }
}
impl ToValue for String {
    fn to_value(&self) -> Value {
        Value::Text(self.clone())
    }
}
impl ToValue for Value {
    fn to_value(&self) -> Value {
        self.clone()
    }
}
impl<T: ToValue + ?Sized> ToValue for &T {
    fn to_value(&self) -> Value {
        (**self).to_value()
    }
}
impl<T: ToValue> ToValue for Option<T> {
    fn to_value(&self) -> Value {
        match self {
            Some(v) => v.to_value(),
            None => Value::Null,
        }
    }
}

pub trait FromValue: Sized {
    fn from_value(v: &Value) -> Result<Self>;
}

fn bad<T>(want: &str, got: &Value) -> Result<T> {
    Err(SqlError::Convert(format!("expected {want}, found {got:?}")))
}

impl FromValue for Value {
    fn from_value(v: &Value) -> Result<Self> {
        Ok(v.clone())
    }
}

impl FromValue for i64 {
    fn from_value(v: &Value) -> Result<Self> {
        match v {
            Value::Int(i) => Ok(*i),
            // A numeric result (`SUM`, `AVG`) with no fractional part.
            Value::Real(f) if f.fract() == 0.0 && f.abs() < 9.0e18 => Ok(*f as i64),
            other => bad("an integer", other),
        }
    }
}

macro_rules! int_from_value {
    ($($t:ty),*) => {$(
        impl FromValue for $t {
            fn from_value(v: &Value) -> Result<Self> {
                let i = i64::from_value(v)?;
                <$t>::try_from(i).map_err(|_| SqlError::Convert(format!("{i} does not fit in {}", stringify!($t))))
            }
        }
    )*};
}
int_from_value!(i32, u32, u16, usize);

impl FromValue for bool {
    fn from_value(v: &Value) -> Result<Self> {
        Ok(i64::from_value(v)? != 0)
    }
}
impl FromValue for f64 {
    fn from_value(v: &Value) -> Result<Self> {
        match v {
            Value::Real(f) => Ok(*f),
            Value::Int(i) => Ok(*i as f64),
            other => bad("a number", other),
        }
    }
}
impl FromValue for String {
    fn from_value(v: &Value) -> Result<Self> {
        match v {
            Value::Text(s) => Ok(s.clone()),
            other => bad("text", other),
        }
    }
}
impl<T: FromValue> FromValue for Option<T> {
    fn from_value(v: &Value) -> Result<Self> {
        match v {
            Value::Null => Ok(None),
            other => T::from_value(other).map(Some),
        }
    }
}

/// One result row.
#[derive(Debug)]
pub struct Row(pub(crate) Vec<Value>);

impl Row {
    pub fn get<T: FromValue>(&self, idx: usize) -> Result<T> {
        match self.0.get(idx) {
            Some(v) => T::from_value(v),
            None => Err(SqlError::Convert(format!("no column {idx}"))),
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

// ---- parameters ----

pub trait IntoParams {
    fn into_params(self) -> Vec<Value>;
}

impl IntoParams for Vec<Value> {
    fn into_params(self) -> Vec<Value> {
        self
    }
}
impl IntoParams for () {
    fn into_params(self) -> Vec<Value> {
        Vec::new()
    }
}
impl<T: ToValue, const N: usize> IntoParams for [T; N] {
    fn into_params(self) -> Vec<Value> {
        self.iter().map(ToValue::to_value).collect()
    }
}
impl<T: ToValue> IntoParams for &[T] {
    fn into_params(self) -> Vec<Value> {
        self.iter().map(ToValue::to_value).collect()
    }
}

/// Bind a run of values of one type, e.g. the ids of an `IN (?,?,?)`.
pub fn params_from_iter<I>(items: I) -> Vec<Value>
where
    I: IntoIterator,
    I::Item: ToValue,
{
    items.into_iter().map(|v| v.to_value()).collect()
}

/// `params![a, b, c]`: the values bound to `?1, ?2, ?3`, whatever their types.
#[macro_export]
macro_rules! params {
    ($($x:expr),* $(,)?) => {
        vec![$($crate::sql::ToValue::to_value(&$x)),*]
    };
}
pub use params;

// ---- the connection handed to store code ----

pub(crate) enum Kind<'a> {
    Sqlite(&'a rusqlite::Connection),
    Pg(RefCell<crate::pg::PgConn<'a>>),
}

/// A database connection, whichever database it is. Obtained from [`crate::db::Db::with`].
pub struct Conn<'a>(pub(crate) Kind<'a>);

impl<'a> Conn<'a> {
    pub fn execute(&self, sql: &str, params: impl IntoParams) -> Result<usize> {
        let params = params.into_params();
        match &self.0 {
            Kind::Sqlite(c) => {
                let mut stmt = c.prepare_cached(sql)?;
                Ok(stmt.execute(rusqlite::params_from_iter(params.iter()))?)
            }
            Kind::Pg(pg) => pg.borrow_mut().execute(sql, &params),
        }
    }

    /// Run a query and map every row.
    pub fn query_all<T>(&self, sql: &str, params: impl IntoParams, mut f: impl FnMut(&Row) -> Result<T>) -> Result<Vec<T>> {
        let params = params.into_params();
        let rows: Vec<Row> = match &self.0 {
            Kind::Sqlite(c) => {
                let mut stmt = c.prepare_cached(sql)?;
                let cols = stmt.column_count();
                let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    let mut cells = Vec::with_capacity(cols);
                    for i in 0..cols {
                        cells.push(match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => Value::Null,
                            rusqlite::types::ValueRef::Integer(i) => Value::Int(i),
                            rusqlite::types::ValueRef::Real(f) => Value::Real(f),
                            rusqlite::types::ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
                            rusqlite::types::ValueRef::Blob(_) => return Err(SqlError::Convert("unexpected blob".into())),
                        });
                    }
                    out.push(Row(cells));
                }
                out
            }
            Kind::Pg(pg) => pg.borrow_mut().query(sql, &params)?,
        };
        rows.iter().map(&mut f).collect()
    }

    /// Exactly one row (the first), or [`SqlError::NoRows`].
    pub fn query_row<T>(&self, sql: &str, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<T> {
        self.query_all(sql, params, f)?.into_iter().next().ok_or(SqlError::NoRows)
    }

    /// Run an `INSERT` into a table whose key is `id` and return the new id. (Write the statement
    /// without `RETURNING`; PostgreSQL gets it added.)
    pub fn insert_id(&self, sql: &str, params: impl IntoParams) -> Result<i64> {
        match &self.0 {
            Kind::Sqlite(c) => {
                self.execute(sql, params)?;
                Ok(c.last_insert_rowid())
            }
            Kind::Pg(pg) => {
                let rows = pg.borrow_mut().query(&format!("{sql} RETURNING id"), &params.into_params())?;
                rows.first().ok_or(SqlError::NoRows)?.get(0)
            }
        }
    }

    /// Run `f` in a transaction: committed if it returns `Ok`, rolled back if it returns `Err`.
    /// Transactions do not nest.
    pub fn transaction<T>(&self, f: impl FnOnce(&Conn) -> anyhow::Result<T>) -> anyhow::Result<T> {
        self.batch("BEGIN")?;
        match f(self) {
            Ok(v) => {
                self.batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Statements with no parameters and no results (`BEGIN`, schema changes).
    pub fn batch(&self, sql: &str) -> Result<()> {
        match &self.0 {
            Kind::Sqlite(c) => Ok(c.execute_batch(sql)?),
            Kind::Pg(pg) => pg.borrow_mut().batch(sql),
        }
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self.0, Kind::Pg(_))
    }

    /// A statement to run with [`Stmt::query_map`]. (Both backends cache prepared statements by
    /// their SQL, so there is nothing to prepare up front.)
    pub fn prepare<'s>(&'s self, sql: &str) -> Result<Stmt<'s, 'a>> {
        Ok(Stmt { conn: self, sql: sql.to_string() })
    }

    pub fn prepare_cached<'s>(&'s self, sql: &str) -> Result<Stmt<'s, 'a>> {
        self.prepare(sql)
    }
}

pub struct Stmt<'s, 'c> {
    conn: &'s Conn<'c>,
    sql: String,
}

impl Stmt<'_, '_> {
    /// Rows mapped by `f`, as an iterator of results (collect into a `Result<Vec<_>>`).
    pub fn query_map<T>(&mut self, params: impl IntoParams, f: impl FnMut(&Row) -> Result<T>) -> Result<std::vec::IntoIter<Result<T>>> {
        let mut f = f;
        // Map inside the query so a failure in one row is reported with the rows before it.
        let rows = self.conn.query_all(&self.sql, params, |r| Ok(f(r)))?;
        Ok(rows.into_iter())
    }

    pub fn execute(&mut self, params: impl IntoParams) -> Result<usize> {
        self.conn.execute(&self.sql, params)
    }
}

impl rusqlite::ToSql for Value {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, Value as V, ValueRef};
        Ok(match self {
            Value::Null => ToSqlOutput::Owned(V::Null),
            Value::Int(i) => ToSqlOutput::Owned(V::Integer(*i)),
            Value::Real(f) => ToSqlOutput::Owned(V::Real(*f)),
            Value::Text(s) => ToSqlOutput::Borrowed(ValueRef::Text(s.as_bytes())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_convert_both_ways() {
        assert_eq!(i64::from_value(&Value::Int(7)).unwrap(), 7);
        assert_eq!(i64::from_value(&Value::Real(3.0)).unwrap(), 3, "a whole-number SUM");
        assert!(i64::from_value(&Value::Real(3.5)).is_err());
        assert_eq!(Option::<i64>::from_value(&Value::Null).unwrap(), None);
        assert_eq!(u16::from_value(&Value::Int(8080)).unwrap(), 8080);
        assert!(u16::from_value(&Value::Int(70_000)).is_err());
        assert!(bool::from_value(&Value::Int(1)).unwrap());
        assert_eq!(f64::from_value(&Value::Int(2)).unwrap(), 2.0);
        assert!(String::from_value(&Value::Int(2)).is_err());
        assert_eq!(params![1_i64, "a", Some(2.5), None::<i64>, true], vec![
            Value::Int(1), Value::Text("a".into()), Value::Real(2.5), Value::Null, Value::Int(1)
        ]);
    }
}
