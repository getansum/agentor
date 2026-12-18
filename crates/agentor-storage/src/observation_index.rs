use rusqlite::Connection;

/// Exact membership for transient observation fingerprints. SQLite's empty
/// filename creates a private temporary database: pages can spill from the
/// pager cache and the database is discarded when the index is dropped.
/// This is not session data and is never used to authorize or replay actions.
pub struct ObservationIndex(Connection);

impl ObservationIndex {
    pub fn with_keys(keys: impl IntoIterator<Item = u64>) -> rusqlite::Result<Self> {
        let mut connection = Connection::open("")?;
        let transaction = connection.transaction()?;
        transaction
            .execute_batch("CREATE TABLE observations (fingerprint INTEGER PRIMARY KEY);")?;
        {
            let mut insert = transaction.prepare("INSERT INTO observations VALUES (?1)")?;
            for key in keys {
                insert.execute([key.cast_signed()])?;
            }
        }
        transaction.commit()?;
        Ok(Self(connection))
    }

    /// True only when this fingerprint has not been recorded in this index.
    pub fn insert(&self, fingerprint: u64) -> rusqlite::Result<bool> {
        let changed = self.0.execute(
            "INSERT OR IGNORE INTO observations (fingerprint) VALUES (?1)",
            [fingerprint.cast_signed()],
        )?;
        Ok(changed == 1)
    }
}
