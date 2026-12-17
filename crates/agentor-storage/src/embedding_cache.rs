use std::{path::Path, time::Duration};

use rusqlite::{Connection, OptionalExtension, params};

/// A bounded store of content-addressed vectors. Source text is never stored.
pub struct EmbeddingCache {
    connection: Connection,
    namespace: blake3::Hash,
}

impl EmbeddingCache {
    pub fn open(
        database: &Path,
        workspace: &Path,
        endpoint: &str,
        model: &str,
    ) -> rusqlite::Result<Self> {
        let connection = Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS semantic_vectors_v1 (
            id INTEGER PRIMARY KEY, key BLOB NOT NULL UNIQUE, vector BLOB NOT NULL
        )",
        )?;
        let mut hash = blake3::Hasher::new_derive_key("Agentor semantic vectors v1");
        for part in [
            workspace.as_os_str().as_encoded_bytes(),
            endpoint.as_bytes(),
            model.as_bytes(),
        ] {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        Ok(Self {
            connection,
            namespace: hash.finalize(),
        })
    }

    pub fn get(&self, text: &str) -> rusqlite::Result<Option<Vec<f32>>> {
        let bytes = self.connection.query_row("SELECT vector FROM semantic_vectors_v1 WHERE key = ? AND length(vector) BETWEEN 4 AND 16384", [self.key(text).as_bytes().as_slice()], |row| row.get::<_, Vec<u8>>(0)).optional()?;
        Ok(bytes.and_then(|bytes| {
            if bytes.len() % 4 != 0 {
                return None;
            }
            let values = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| f32::from_le_bytes(*chunk))
                .collect::<Vec<_>>();
            values
                .iter()
                .all(|value| value.is_finite())
                .then_some(values)
        }))
    }

    pub fn put(
        &mut self,
        items: impl IntoIterator<Item = (String, Vec<f32>)>,
    ) -> rusqlite::Result<()> {
        let transaction = self.connection.transaction()?;
        for (text, vector) in items {
            if !(1..=4096).contains(&vector.len()) || !vector.iter().all(|value| value.is_finite())
            {
                continue;
            }
            let key = blake3::keyed_hash(self.namespace.as_bytes(), text.as_bytes());
            let data = vector
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>();
            transaction.execute(
                "INSERT OR REPLACE INTO semantic_vectors_v1 (key, vector) VALUES (?, ?)",
                params![key.as_bytes(), data],
            )?;
        }
        transaction.execute("DELETE FROM semantic_vectors_v1 WHERE id < (SELECT id FROM semantic_vectors_v1 ORDER BY id DESC LIMIT 1 OFFSET 4095)", [])?;
        transaction.commit()
    }

    fn key(&self, text: &str) -> blake3::Hash {
        blake3::keyed_hash(self.namespace.as_bytes(), text.as_bytes())
    }
}
