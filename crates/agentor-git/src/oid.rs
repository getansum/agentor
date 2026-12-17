use std::str::FromStr;

use thiserror::Error;

/// Полный ненулевой OID SHA-1 или SHA-256 в каноническом нижнем регистре.
/// Существование объекта и его тип проверяются в конкретном репозитории.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOid(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("expected a full nonzero SHA-1 or SHA-256 object ID")]
pub struct InvalidCommitOid;

impl CommitOid {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for CommitOid {
    type Err = InvalidCommitOid;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if !is_full_hex_oid(value.as_bytes()) || value.bytes().all(|byte| byte == b'0') {
            return Err(InvalidCommitOid);
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

pub(crate) fn is_full_hex_oid(value: &[u8]) -> bool {
    matches!(value.len(), 40 | 64) && value.iter().all(u8::is_ascii_hexdigit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_full_nonzero_hex_object_id() {
        for width in [40, 64] {
            assert_eq!(
                "F".repeat(width).parse::<CommitOid>(),
                Ok(CommitOid("f".repeat(width)))
            );
            assert_eq!(
                "0".repeat(width).parse::<CommitOid>(),
                Err(InvalidCommitOid)
            );
        }
        for value in [
            "HEAD",
            "deadbeef",
            "--force",
            "fffffffffffffffffffffffffffffffffffffff/",
        ] {
            assert_eq!(value.parse::<CommitOid>(), Err(InvalidCommitOid));
        }
    }
}
