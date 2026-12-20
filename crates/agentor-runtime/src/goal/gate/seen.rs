use std::collections::HashSet;

use agentor_storage::ObservationIndex;

/// Keep the short-turn path in memory. Spill all keys together, rather than
/// forgetting a generation and rediscovering it on the next lap of a cycle.
pub(super) struct Seen<const HOT: usize>(Index);

enum Index {
    Hot(HashSet<u64>),
    Spill(ObservationIndex),
    Unavailable,
}

impl<const HOT: usize> Default for Seen<HOT> {
    fn default() -> Self {
        Self(Index::Hot(HashSet::new()))
    }
}

impl<const HOT: usize> Seen<HOT> {
    pub(super) fn insert(&mut self, key: u64) -> bool {
        if let Index::Hot(keys) = &mut self.0 {
            if keys.contains(&key) {
                return false;
            }
            if keys.len() < HOT {
                return keys.insert(key);
            }
            match ObservationIndex::with_keys(keys.iter().copied()) {
                Ok(index) => self.0 = Index::Spill(index),
                Err(error) => {
                    agentor_diagnostics::warn!(event = "index_spill_failed", %error);
                    self.0 = Index::Unavailable;
                }
            }
        }
        if let Index::Spill(index) = &self.0 {
            match index.insert(key) {
                Ok(new) => return new,
                Err(error) => {
                    agentor_diagnostics::warn!(event = "index_update_failed", %error);
                    self.0 = Index::Unavailable;
                }
            }
        }
        false
    }

    #[cfg(test)]
    pub(super) fn mark_unavailable(&mut self) {
        self.0 = Index::Unavailable;
    }

    pub(super) fn unavailable(&self) -> bool {
        matches!(self.0, Index::Unavailable)
    }
}
