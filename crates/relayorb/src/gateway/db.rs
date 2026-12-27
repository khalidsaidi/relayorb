//! One small SQL layer over SQLite and PostgreSQL. Statements use the subset both understand,
//! with `?1` parameters.

use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use bytes::BytesMut;
use futures_util::future::try_join_all;
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use tokio_postgres::types::{to_sql_checked, IsNull, ToSql, Type};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Text(String),
    Blob(Vec<u8>),
}

macro_rules! integers {
    ($($kind:ty),*) => {$(
        impl From<$kind> for Value {
            fn from(value: $kind) -> Self {
                // Token counts and prices are checked to fit long before they get here.
                Self::Int(i64::try_from(value).unwrap_or(i64::MAX))
            }
        }
        impl FromValue for $kind {
            fn from_value(value: &Value) -> Result<Self> {
                match value {
                    Value::Int(value) => Ok(<$kind>::try_from(*value)?),
                    other => bail!("expected a number in the ledger, found {other:?}"),
                }
            }
        }
    )*};
}
integers!(i64, u64, u32, u16);

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Int(value.into())
    }
}
impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}
impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}
impl From<&String> for Value {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}
impl From<Vec<u8>> for Value {
    fn from(value: Vec<u8>) -> Self {
        Self::Blob(value)
    }
}

impl From<&[u8; 32]> for Value {
    fn from(value: &[u8; 32]) -> Self {
        Self::Blob(value.to_vec())
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

pub trait FromValue: Sized {
    fn from_value(value: &Value) -> Result<Self>;
}
impl FromValue for bool {
    fn from_value(value: &Value) -> Result<Self> {
        Ok(i64::from_value(value)? != 0)
    }
}
impl FromValue for String {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Text(value) => Ok(value.clone()),
            other => bail!("expected text in the ledger, found {other:?}"),
        }
    }
}
impl FromValue for Vec<u8> {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Blob(value) => Ok(value.clone()),
            other => bail!("expected bytes in the ledger, found {other:?}"),
        }
    }
}
impl<T: FromValue> FromValue for Option<T> {
    fn from_value(value: &Value) -> Result<Self> {
        match value {
            Value::Null => Ok(None),
            value => T::from_value(value).map(Some),
        }
    }
}

#[derive(Debug)]
pub struct Row(Vec<Value>);

impl Row {
    pub fn get<T: FromValue>(&self, index: usize) -> Result<T> {
        T::from_value(self.0.get(index).context("a ledger row is too short")?)
    }
}

/// Parameters for one statement.
macro_rules! args {
    ($($value:expr),* $(,)?) => { vec![$($crate::gateway::db::Value::from($value)),*] };
}
pub(super) use args;

pub type Args = Vec<Value>;

impl rusqlite::ToSql for Value {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::Borrowed(match self {
            Self::Null => ValueRef::Null,
            Self::Int(value) => ValueRef::Integer(*value),
            Self::Text(value) => ValueRef::Text(value.as_bytes()),
            Self::Blob(value) => ValueRef::Blob(value),
        }))
    }
}

impl ToSql for Value {
    fn to_sql(
        &self,
        kind: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Int(value) => match *kind {
                Type::INT4 => i32::try_from(*value)?.to_sql(kind, out),
                Type::BOOL => (*value != 0).to_sql(kind, out),
                _ => value.to_sql(kind, out),
            },
            Self::Text(value) => value.to_sql(kind, out),
            Self::Blob(value) => value.to_sql(kind, out),
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// A connection. Its methods block, so each one lives on a thread of its own.
pub enum Db {
    Sqlite(Connection),
    Postgres(Box<Postgres>),
}

pub struct Postgres {
    runtime: tokio::runtime::Runtime,
    client: Arc<tokio_postgres::Client>,
    statements: HashMap<String, tokio_postgres::Statement>,
    /// Set after a timeout, when an answer may still arrive for a question nobody remembers.
    abandoned: std::cell::Cell<bool>,
}

/// The PostgreSQL address, when the ledger is one rather than a file.
pub fn postgres_url(path: &Path) -> Option<&str> {
    path.to_str()
        .filter(|path| path.starts_with("postgres://") || path.starts_with("postgresql://"))
}

/// Whether PostgreSQL refused a value itself, so that trying again can't help.
pub fn refuses_the_data(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Failure>()
        .is_some_and(|failure| failure.bad_data)
}

/// What went wrong in PostgreSQL.
#[derive(Debug)]
struct Failure {
    message: String,
    bad_data: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PostgreSQL: {}", self.message)
    }
}

impl std::error::Error for Failure {}

/// Whether an error is the database's, or about what is in it.
pub fn is_failure(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<Failure>() || cause.is::<rusqlite::Error>() || cause.is::<serde_json::Error>()
    })
}

/// Any number that no other program on the same database is likely to lock.
const LOCK: i64 = 0x5265_6c61_794f_7262;

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(url) = postgres_url(path) {
            return Ok(Self::Postgres(Box::new(Postgres::connect(url)?)));
        }
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.set_prepared_statement_cache_capacity(64);
        Ok(Self::Sqlite(conn))
    }

    /// Opens a ledger to look at it. Never creates or changes one.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        if postgres_url(path).is_some() {
            return Self::open(path);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open existing gateway ledger {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(Self::Sqlite(conn))
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    /// Whether the connection can still be used. A lost one has to be opened again.
    pub fn is_lost(&self) -> bool {
        matches!(self, Self::Postgres(postgres)
            if postgres.client.is_closed() || postgres.abandoned.get())
    }

    /// Notices a connection that was lost while nobody used it.
    pub fn probe(&mut self) {
        if self.is_postgres() {
            // The failure shows in `is_lost`.
            let _ = self.batch("SELECT 1");
        }
    }

    /// Runs `work` in one transaction. Only one writing transaction runs at a time, over all
    /// processes and machines that use the ledger. That is what keeps budgets exact.
    pub fn transaction<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        match self {
            Self::Sqlite(_) => self.batch("BEGIN IMMEDIATE")?,
            Self::Postgres(_) => {
                // Each statement has to see what was committed before the lock was granted, whatever
                // the database's default is.
                self.batch("BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE")?;
                return self.end(|db| {
                    db.batch(&format!("SELECT pg_advisory_xact_lock({LOCK})"))?;
                    work(db)
                });
            }
        }
        self.end(work)
    }

    /// Runs `work` on one unchanging view of the ledger, without holding up writers.
    pub fn snapshot<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.batch(match self {
            Self::Sqlite(_) => "BEGIN",
            Self::Postgres(_) => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        })?;
        self.end(work)
    }

    fn end<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = work(self).and_then(|value| {
            self.batch("COMMIT")?;
            Ok(value)
        });
        if result.is_err() {
            // Fails when the failure has ended the transaction already.
            let _ = self.batch("ROLLBACK");
        }
        result
    }

    /// Runs statements that take no parameters.
    pub fn batch(&mut self, sql: &str) -> Result<()> {
        match self {
            Self::Sqlite(conn) => conn.execute_batch(sql)?,
            Self::Postgres(postgres) => {
                let client = postgres.client.clone();
                postgres.wait(async move { client.batch_execute(sql).await })?;
            }
        }
        Ok(())
    }

    pub fn execute(&mut self, sql: &str, args: Args) -> Result<u64> {
        Ok(self.execute_many(sql, vec![args])?.pop().unwrap_or(0))
    }

    /// Runs one statement for each set of parameters. PostgreSQL gets them all at once instead of
    /// waiting for each answer.
    pub fn execute_many(&mut self, sql: &str, many: Vec<Args>) -> Result<Vec<u64>> {
        if many.is_empty() {
            return Ok(Vec::new());
        }
        match self {
            Self::Sqlite(conn) => {
                let mut statement = conn.prepare_cached(sql)?;
                many.into_iter()
                    .map(|args| Ok(statement.execute(rusqlite::params_from_iter(args))? as u64))
                    .collect()
            }
            Self::Postgres(postgres) => {
                let statement = postgres.prepare(sql)?;
                let client = postgres.client.clone();
                postgres.wait(async move {
                    try_join_all(many.iter().map(|args| {
                        let (client, statement) = (client.clone(), statement.clone());
                        async move { client.execute_raw(&statement, args).await }
                    }))
                    .await
                })
            }
        }
    }

    pub fn query(&mut self, sql: &str, args: Args) -> Result<Vec<Row>> {
        Ok(self.query_many(sql, vec![args])?.pop().unwrap_or_default())
    }

    pub fn query_one(&mut self, sql: &str, args: Args) -> Result<Row> {
        self.query(sql, args)?
            .pop()
            .context("the ledger returned no row")
    }

    /// Like `execute_many`, for statements that return rows.
    pub fn query_many(&mut self, sql: &str, many: Vec<Args>) -> Result<Vec<Vec<Row>>> {
        if many.is_empty() {
            return Ok(Vec::new());
        }
        match self {
            Self::Sqlite(conn) => {
                let mut statement = conn.prepare_cached(sql)?;
                let width = statement.column_count();
                many.into_iter()
                    .map(|args| {
                        let rows =
                            statement.query_map(rusqlite::params_from_iter(args), |row| {
                                (0..width)
                                    .map(|index| {
                                        Ok(match row.get_ref(index)? {
                                            ValueRef::Null => Value::Null,
                                            ValueRef::Integer(value) => Value::Int(value),
                                            ValueRef::Real(value) => Value::Int(value as i64),
                                            ValueRef::Text(value) => Value::Text(
                                                String::from_utf8_lossy(value).into_owned(),
                                            ),
                                            ValueRef::Blob(value) => Value::Blob(value.to_vec()),
                                        })
                                    })
                                    .collect::<rusqlite::Result<_>>()
                                    .map(Row)
                            })?;
                        Ok(rows.collect::<rusqlite::Result<_>>()?)
                    })
                    .collect()
            }
            Self::Postgres(postgres) => {
                let statement = postgres.prepare(sql)?;
                let client = postgres.client.clone();
                let found = postgres.wait(async move {
                    try_join_all(many.iter().map(|args| {
                        let (client, statement) = (client.clone(), statement.clone());
                        async move {
                            let args: Vec<&(dyn ToSql + Sync)> =
                                args.iter().map(|arg| arg as _).collect();
                            client.query(&statement, &args).await
                        }
                    }))
                    .await
                })?;
                found
                    .iter()
                    .map(|rows| rows.iter().map(from_postgres).collect())
                    .collect()
            }
        }
    }
}

fn from_postgres(row: &tokio_postgres::Row) -> Result<Row> {
    row.columns()
        .iter()
        .enumerate()
        .map(|(index, column)| {
            Ok(match *column.type_() {
                Type::BOOL => row.try_get::<_, Option<bool>>(index)?.into(),
                Type::INT4 => row.try_get::<_, Option<i32>>(index)?.map(i64::from).into(),
                Type::INT8 => row.try_get::<_, Option<i64>>(index)?.into(),
                Type::BYTEA => row
                    .try_get::<_, Option<Vec<u8>>>(index)?
                    .map_or(Value::Null, Value::Blob),
                _ => row.try_get::<_, Option<String>>(index)?.into(),
            })
        })
        .collect::<Result<_>>()
        .map(Row)
}

impl Postgres {
    fn connect(url: &str) -> Result<Self> {
        let mut config: tokio_postgres::Config = url
            .parse()
            // The parser's own message can repeat the password.
            .map_err(|_| anyhow::anyhow!("the PostgreSQL address isn't valid"))?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(Duration::from_secs(5));
        }
        config
            .application_name("relayorb")
            .keepalives_idle(Duration::from_secs(20))
            .tcp_user_timeout(Duration::from_secs(20));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let client = runtime
            .block_on(async {
                let (client, connection) = config.connect(tls()?).await?;
                tokio::spawn(connection);
                client
                    .batch_execute(
                        "SET lock_timeout='15s'; SET statement_timeout='60s';
                         SET idle_in_transaction_session_timeout='15s'",
                    )
                    .await?;
                anyhow::Ok(client)
            })
            .context("connect to PostgreSQL")?;
        Ok(Self {
            runtime,
            client: Arc::new(client),
            statements: HashMap::new(),
            abandoned: false.into(),
        })
    }

    fn wait<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, tokio_postgres::Error>>,
    ) -> Result<T> {
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(70), work)
                .await
                .inspect_err(|_| self.abandoned.set(true))
                .map_err(|_| Failure {
                    message: "it didn't answer".to_owned(),
                    bad_data: false,
                })?
                .map_err(|err| {
                    let reason = err.as_db_error();
                    anyhow::Error::new(Failure {
                        message: reason.map_or(err.to_string(), |reason| reason.message().into()),
                        // Class 22 is about the data, not the statement or the connection.
                        bad_data: err.code().is_some_and(|code| code.code().starts_with("22")),
                    })
                })
        })
    }

    fn prepare(&mut self, sql: &str) -> Result<tokio_postgres::Statement> {
        if let Some(statement) = self.statements.get(sql) {
            return Ok(statement.clone());
        }
        let client = self.client.clone();
        let text = sql.replace('?', "$");
        let statement = self
            .wait(async move { client.prepare(&text).await })
            .with_context(|| format!("prepare {sql}"))?;
        self.statements.insert(sql.to_owned(), statement.clone());
        Ok(statement)
    }
}

/// Public certificate authorities, plus the ones in `RELAYORB_DB_CA` for a database with its own.
fn tls() -> Result<tokio_postgres_rustls::MakeRustlsConnect> {
    let own = std::env::var_os("RELAYORB_DB_CA");
    let config = tls_config(own.as_deref())?;
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(config))
}

/// Trusts the public certificate authorities, and those in a file.
// The only alternative with post-quantum key exchange needs a C toolchain on every platform.
#[allow(deprecated)]
pub fn tls_config(own: Option<&std::ffi::OsStr>) -> Result<rustls::ClientConfig> {
    let mut roots =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = own {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        for certificate in CertificateDer::pem_file_iter(path)
            .with_context(|| format!("read the certificates in {}", path.to_string_lossy()))?
        {
            roots.add(certificate?)?;
        }
    }
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth())
}
