//! What can go wrong in the store.

use std::fmt;
use std::path::PathBuf;

/// A store failure. Messages are for logs; the engine turns them into problem codes.
#[derive(Debug)]
#[non_exhaustive]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
    /// A read-only open of a database file that is not there.
    Missing(PathBuf),
    /// The database was written by a newer program.
    NewerSchema {
        found: u32,
        supported: u32,
    },
    /// SQLite would not switch to WAL (the journal mode it reported instead).
    NotWal(String),
    /// A JSON column that does not parse or has the wrong shape.
    BadJson {
        table: &'static str,
        column: &'static str,
        id: String,
    },
    /// An id argument of the wrong kind, such as a card id where an event id belongs.
    BadId(String),
    /// An argument the query refuses, such as a full stop with a target.
    Invalid(&'static str),
    /// A row the write needs is not there (the reference's `KeyError`).
    NotFound {
        what: &'static str,
        key: String,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "sqlite: {e}"),
            Self::Io(e) => write!(f, "database file: {e}"),
            Self::Missing(p) => write!(f, "no database at {}", p.display()),
            Self::NewerSchema { found, supported } => write!(
                f,
                "database schema {found} is newer than this program ({supported}); upgrade orch"
            ),
            Self::NotWal(mode) => write!(f, "database stayed in journal mode {mode}, not WAL"),
            Self::BadJson { table, column, id } => {
                write!(f, "{table}.{column} of {id} is not the JSON orch wrote")
            }
            Self::BadId(text) => write!(f, "not an id of that kind: {text:?}"),
            Self::Invalid(why) => f.write_str(why),
            Self::NotFound { what, key } => write!(f, "{what} {key} not found"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
