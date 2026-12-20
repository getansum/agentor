use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior};

const SCHEMA_VERSION: i32 = 1;

pub(crate) enum DatabaseOpenError {
    InvalidPath,
    ForeignDatabase,
    UnsupportedSchemaVersion { found: i32 },
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for DatabaseOpenError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

pub(crate) fn connect(path: &Path, flags: OpenFlags) -> Result<Connection, DatabaseOpenError> {
    let path_bytes = path.as_os_str().as_encoded_bytes();
    // Bundled SQLite recognizes file: URIs even without SQLITE_OPEN_URI.
    if path_bytes.is_empty() || path_bytes == b":memory:" || path_bytes.starts_with(b"file:") {
        agentor_diagnostics::warn!(event = "database_open_rejected", reason = "invalid_path");
        return Err(DatabaseOpenError::InvalidPath);
    }

    let connection = Connection::open_with_flags(path, flags).inspect_err(|error| {
        // An absent optional database is normal; record the SQLite code at debug.
        agentor_diagnostics::debug!(event = "database_open_failed", path = %path.display(), code = ?error.sqlite_error_code());
    })?;
    connection.busy_timeout(Duration::from_secs(5))?;
    agentor_diagnostics::debug!(event = "database_connected", path = %path.display(), read_only = flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY));
    Ok(connection)
}

pub(crate) fn connect_read_only_if_present(
    path: &Path,
) -> Result<Option<Connection>, DatabaseOpenError> {
    match connect(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(connection) => Ok(Some(connection)),
        // CANTOPEN alone also covers existing paths, such as directories.
        Err(DatabaseOpenError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::CannotOpen
                && path
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn open_database(
    path: &Path,
    application_id: i32,
    schema: &str,
) -> Result<Connection, DatabaseOpenError> {
    let mut connection = connect(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    connection.pragma_update(None, "foreign_keys", true)?;

    // Take the write lock before inspecting metadata or initializing a new database.
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_database(&transaction, application_id, schema)?;
    transaction.commit()?;
    Ok(connection)
}

pub(crate) fn validate_database(
    transaction: &Transaction<'_>,
    application_id: i32,
) -> Result<(), DatabaseOpenError> {
    validate_header(database_header(transaction)?, application_id)
}

fn validate_header(
    (found_id, found_version): (i32, i32),
    application_id: i32,
) -> Result<(), DatabaseOpenError> {
    if found_id != application_id {
        agentor_diagnostics::warn!(
            event = "database_rejected",
            reason = "foreign_application",
            application_id,
            found_id
        );
        return Err(DatabaseOpenError::ForeignDatabase);
    }
    if found_version != SCHEMA_VERSION {
        return Err(DatabaseOpenError::UnsupportedSchemaVersion {
            found: found_version,
        });
    }
    Ok(())
}

/// Requires a write transaction; the caller commits both initialization and any writes.
pub(crate) fn initialize_database(
    transaction: &Transaction<'_>,
    application_id: i32,
    schema: &str,
) -> Result<(), DatabaseOpenError> {
    let header = database_header(transaction)?;
    if header != (0, 0) {
        return validate_header(header, application_id);
    }
    let has_objects: bool =
        transaction.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
            row.get(0)
        })?;
    if has_objects {
        return Err(DatabaseOpenError::ForeignDatabase);
    }
    transaction.execute_batch(schema)?;
    transaction.pragma_update(None, "application_id", application_id)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

fn database_header(transaction: &Transaction<'_>) -> rusqlite::Result<(i32, i32)> {
    let application_id =
        transaction.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let user_version = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok((application_id, user_version))
}
