use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{SessionId, SessionStore, StorageError};

impl SessionStore {
    pub fn load_team(
        &self,
        workspace: &[u8],
        id: &SessionId,
    ) -> Result<Option<(i64, Vec<u8>)>, StorageError> {
        Ok(self
            .connection
            .query_row(
                "SELECT revision, payload FROM session_teams WHERE workspace=?1 AND session_id=?2",
                params![workspace, id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Saves a team if its revision still matches. `None` expects a cataloged
    /// owner with no team. Returns the committed revision or `None` on conflict.
    pub fn save_team(
        &mut self,
        workspace: &[u8],
        id: &SessionId,
        previous: Option<i64>,
        payload: &[u8],
    ) -> Result<Option<i64>, StorageError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = id.as_str();
        let revision = if let Some(previous) = previous {
            tx.query_row(
                "UPDATE session_teams SET payload=?3, revision=revision+1
                 WHERE workspace=?1 AND session_id=?2 AND revision=?4 RETURNING revision",
                params![workspace, id, payload, previous],
                |row| row.get(0),
            )
            .optional()?
        } else {
            tx.query_row(
                "INSERT INTO session_teams (workspace, session_id, revision, payload)
                 SELECT ?1, ?2, 1, ?3 WHERE EXISTS (SELECT 1 FROM session_catalog WHERE id=?2)
                 ON CONFLICT DO NOTHING RETURNING revision",
                params![workspace, id, payload],
                |row| row.get(0),
            )
            .optional()?
        };
        tx.commit()?;
        Ok(revision)
    }

    /// Returns a stable, private journal ID for a worker of a catalogued owner.
    pub fn worker_session(
        &mut self,
        owner: &SessionId,
        agent: &str,
    ) -> Result<SessionId, StorageError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO session_workers (owner, agent, id)
             SELECT ?1, ?2, 'worker/' || lower(hex(randomblob(16)))
             WHERE EXISTS (SELECT 1 FROM session_catalog WHERE id=?1) ON CONFLICT(owner, agent) DO NOTHING",
            params![owner.as_str(), agent],
        )?;
        let id: String = tx
            .query_row(
                "SELECT id FROM session_workers WHERE owner=?1 AND agent=?2 AND deleted=0",
                params![owner.as_str(), agent],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::SessionUnavailable)?;
        tx.commit()?;
        SessionId::new(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionPayload;

    #[test]
    fn deleting_a_catalogued_owner_removes_its_team_and_worker_snapshots()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut store = SessionStore::open(directory.path().join("sessions.db"))?;
        let team = store.create_session(".", "Team conversation", None)?;
        let other = store.create_session(".", "Other conversation", None)?;
        assert_eq!(store.save_team(b".", &team.id, None, b"team")?, Some(1));
        let agent = store.worker_session(&team.id, "reader")?;
        assert_eq!(store.worker_session(&team.id, "reader")?, agent);
        let other_agent = store.worker_session(&other.id, "reader")?;
        assert_ne!(other_agent, agent);
        let payload = SessionPayload {
            version: 1,
            bytes: b"history".to_vec(),
        };
        store.save(&agent, &payload)?;
        store.save(&other_agent, &payload)?;

        store.delete_session(".", team.number)?;
        assert!(store.load_team(b".", &team.id)?.is_none());
        assert!(store.load(&agent)?.is_none());
        assert!(!store.compare_and_swap(&agent, None, &payload)?);
        assert!(store.worker_session(&team.id, "reader").is_err());
        assert_eq!(store.load(&other_agent)?, Some(payload));
        Ok(())
    }
}
