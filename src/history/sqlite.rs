//! Small owned-value adapter around stock `rusqlite`.
//!
//! The history analytics code predates this backend and consumes rows as
//! owned values. Keeping that representation here makes the storage-engine
//! change reviewable while every statement is executed by bundled SQLite.

use rusqlite::types::{ToSql, ToSqlOutput, Value, ValueRef};
use rusqlite::{OpenFlags, params_from_iter};
use std::path::Path;
use std::time::Duration;

const INITIAL_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
pub enum SqliteValue {
    Null,
    Integer(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<String> for SqliteValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for SqliteValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl ToSql for SqliteValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self {
            Self::Null => ToSqlOutput::Owned(Value::Null),
            Self::Integer(value) => ToSqlOutput::Owned(Value::Integer(*value)),
            Self::Float(value) => ToSqlOutput::Owned(Value::Real(*value)),
            Self::Text(value) => ToSqlOutput::Borrowed(ValueRef::Text(value.as_bytes())),
            Self::Blob(value) => ToSqlOutput::Borrowed(ValueRef::Blob(value)),
        })
    }
}

#[derive(Clone, Debug)]
pub struct QueryRow {
    values: Vec<SqliteValue>,
}

impl QueryRow {
    #[must_use]
    pub fn values(&self) -> &[SqliteValue] {
        &self.values
    }
}

pub struct Connection {
    inner: rusqlite::Connection,
}

impl Connection {
    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let path = nofollow_compatible_path(path.as_ref());
        let inner = rusqlite::Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // rusqlite installs a five-second default. Hook replay must replace it
        // before the first inspection query, not later during schema setup.
        inner.busy_timeout(INITIAL_BUSY_TIMEOUT)?;
        Ok(Self { inner })
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let path = nofollow_compatible_path(path.as_ref());
        let inner = rusqlite::Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        inner.busy_timeout(INITIAL_BUSY_TIMEOUT)?;
        Ok(Self { inner })
    }

    pub fn execute(&self, sql: &str) -> rusqlite::Result<()> {
        self.inner.execute_batch(sql)
    }

    pub fn execute_with_params(&self, sql: &str, params: &[SqliteValue]) -> rusqlite::Result<()> {
        self.inner
            .execute(sql, params_from_iter(params.iter()))
            .map(|_| ())
    }

    pub fn query(&self, sql: &str) -> rusqlite::Result<Vec<QueryRow>> {
        self.query_with_params(sql, &[])
    }

    pub fn query_with_params(
        &self,
        sql: &str,
        params: &[SqliteValue],
    ) -> rusqlite::Result<Vec<QueryRow>> {
        let mut statement = self.inner.prepare(sql)?;
        let mut rows = statement.query(params_from_iter(params.iter()))?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(owned_row(row)?);
        }
        Ok(result)
    }

    pub fn query_row(&self, sql: &str) -> rusqlite::Result<QueryRow> {
        let mut statement = self.inner.prepare(sql)?;
        statement.query_row([], owned_row)
    }

    pub fn query_row_with_params(
        &self,
        sql: &str,
        params: &[SqliteValue],
    ) -> rusqlite::Result<QueryRow> {
        let mut statement = self.inner.prepare(sql)?;
        statement.query_row(params_from_iter(params.iter()), owned_row)
    }

    #[must_use]
    pub fn last_insert_rowid(&self) -> i64 {
        self.inner.last_insert_rowid()
    }

    pub(crate) fn inner(&self) -> &rusqlite::Connection {
        &self.inner
    }
}

fn nofollow_compatible_path(path: &Path) -> std::path::PathBuf {
    if path == Path::new(":memory:") {
        return path.to_path_buf();
    }
    let Some(file_name) = path.file_name() else {
        return path.to_path_buf();
    };
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let parent = if parent.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| parent.to_path_buf())
    } else {
        parent.to_path_buf()
    };
    parent.canonicalize().unwrap_or(parent).join(file_name)
}

fn owned_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueryRow> {
    let mut values = Vec::with_capacity(row.as_ref().column_count());
    for index in 0..row.as_ref().column_count() {
        values.push(match row.get_ref(index)? {
            ValueRef::Null => SqliteValue::Null,
            ValueRef::Integer(value) => SqliteValue::Integer(value),
            ValueRef::Real(value) => SqliteValue::Float(value),
            ValueRef::Text(value) => SqliteValue::Text(String::from_utf8_lossy(value).into_owned()),
            ValueRef::Blob(value) => SqliteValue::Blob(value.to_vec()),
        });
    }
    Ok(QueryRow { values })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn canonicalizes_parent_symlinks_but_preserves_final_component() {
        let temp = tempfile::tempdir().unwrap();
        let real_parent = temp.path().join("real");
        std::fs::create_dir(&real_parent).unwrap();
        let linked_parent = temp.path().join("linked");
        symlink(&real_parent, &linked_parent).unwrap();

        let normalized = nofollow_compatible_path(&linked_parent.join("history.db"));
        assert_eq!(
            normalized,
            real_parent.canonicalize().unwrap().join("history.db")
        );

        let target = real_parent.join("target.db");
        rusqlite::Connection::open(&target).unwrap();
        let linked_file = real_parent.join("linked.db");
        symlink(&target, &linked_file).unwrap();
        assert_eq!(
            nofollow_compatible_path(&linked_file),
            real_parent.canonicalize().unwrap().join("linked.db")
        );
        assert!(Connection::open_read_only(&linked_file).is_err());
    }

    #[test]
    fn writable_connection_replaces_rusqlites_default_timeout_immediately() {
        let temp = tempfile::tempdir().unwrap();
        let connection = Connection::open(temp.path().join("history.db")).unwrap();
        let timeout = connection.query_row("PRAGMA busy_timeout").unwrap();
        assert_eq!(timeout.values(), &[SqliteValue::Integer(250)]);
    }
}
