// SPDX-License-Identifier: Elastic-2.0
//! Universal object identifiers (`UUIDv7`) and client idempotency keys.

use crate::error::{BambooError, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

/// Length of the canonical lowercase hyphenated UUID encoding.
pub const OBJECT_ID_LEN: usize = 36;

/// Type prefixes that are explicitly forbidden inside identifiers.
const FORBIDDEN_PREFIXES: [&str; 4] = ["fact_", "entity_", "episode_", "edge_"];

/// Identifier of every vertex and edge: a `UUIDv7`.
///
/// The canonical encoding is the 36-byte lowercase hyphenated form, whose
/// lexicographic order equals the chronological order of the embedded
/// millisecond timestamp.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(Uuid);

impl ObjectId {
    /// Generate a fresh, time-ordered `UUIDv7`.
    pub fn new() -> Self {
        ObjectId(Uuid::now_v7())
    }

    /// Wrap an existing UUID, rejecting anything that is not version 7.
    pub fn from_uuid(uuid: Uuid) -> Result<Self> {
        if uuid.get_version_num() != 7 {
            return Err(BambooError::InvalidId(format!(
                "{uuid} is UUID version {}, expected 7",
                uuid.get_version_num()
            )));
        }
        Ok(ObjectId(uuid))
    }

    /// Parse the canonical 36-char lowercase hyphenated encoding.
    pub fn parse(s: &str) -> Result<Self> {
        let lower = s.to_ascii_lowercase();
        if let Some(p) = FORBIDDEN_PREFIXES.iter().find(|p| lower.starts_with(**p)) {
            return Err(BambooError::InvalidId(format!(
                "`{s}` carries forbidden type prefix `{p}`; identifiers are bare UUIDv7"
            )));
        }
        if s.len() != OBJECT_ID_LEN {
            return Err(BambooError::InvalidId(format!(
                "`{s}` must be a 36-char hyphenated UUIDv7"
            )));
        }
        let bytes = s.as_bytes();
        for (i, b) in bytes.iter().enumerate() {
            let ok = match i {
                8 | 13 | 18 | 23 => *b == b'-',
                _ => b.is_ascii_digit() || (b'a'..=b'f').contains(b),
            };
            if !ok {
                return Err(BambooError::InvalidId(format!(
                    "`{s}` is not canonical lowercase hyphenated UUID"
                )));
            }
        }
        let uuid = Uuid::parse_str(s).map_err(|e| BambooError::InvalidId(format!("`{s}`: {e}")))?;
        Self::from_uuid(uuid)
    }

    /// Parse from raw key bytes.
    pub fn parse_bytes(b: &[u8]) -> Result<Self> {
        let s = std::str::from_utf8(b)
            .map_err(|_| BambooError::InvalidId("identifier is not valid UTF-8".into()))?;
        Self::parse(s)
    }

    /// The wrapped UUID.
    pub fn uuid(&self) -> Uuid {
        self.0
    }

    /// Canonical encoding as an owned string.
    pub fn as_string(&self) -> String {
        self.0.hyphenated().to_string()
    }

    /// Write the canonical encoding into `out` (exactly 36 bytes).
    pub fn write_to(&self, out: &mut Vec<u8>) {
        let mut buf = [0u8; OBJECT_ID_LEN];
        let s = self.0.hyphenated().encode_lower(&mut buf);
        out.extend_from_slice(s.as_bytes());
    }

    /// Unix timestamp in milliseconds embedded in the UUIDv7.
    pub fn timestamp_millis(&self) -> i64 {
        let b = self.0.as_bytes();
        let mut ms: i64 = 0;
        for byte in &b[0..6] {
            ms = (ms << 8) | i64::from(*byte);
        }
        ms
    }
}

impl Default for ObjectId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.0.hyphenated())
    }
}

impl FromStr for ObjectId {
    type Err = BambooError;
    fn from_str(s: &str) -> Result<Self> {
        ObjectId::parse(s)
    }
}

impl Serialize for ObjectId {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.as_string())
    }
}

impl<'de> Deserialize<'de> for ObjectId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ObjectId::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Client-supplied retry key stored under `TX/{idempotency_key}`.
///
/// Deliberately a separate type from [`ObjectId`] so the two can never be
/// confused.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct IdempotencyKey(String);

/// Upper bound on idempotency key length.
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;

impl IdempotencyKey {
    /// Validate and wrap a key: 1..=256 bytes, printable, no NUL/control chars.
    pub fn new(s: impl Into<String>) -> Result<Self> {
        let s = s.into();
        if s.is_empty() || s.len() > MAX_IDEMPOTENCY_KEY_LEN {
            return Err(BambooError::InvalidIdempotencyKey(format!(
                "length must be 1..={MAX_IDEMPOTENCY_KEY_LEN} bytes"
            )));
        }
        if s.chars().any(|c| c.is_control()) {
            return Err(BambooError::InvalidIdempotencyKey(
                "control characters are not allowed".into(),
            ));
        }
        Ok(IdempotencyKey(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_v7_and_round_trip() {
        let id = ObjectId::new();
        assert_eq!(id.uuid().get_version_num(), 7);
        let s = id.as_string();
        assert_eq!(s.len(), OBJECT_ID_LEN);
        assert_eq!(ObjectId::parse(&s), Ok(id));
    }

    #[test]
    fn rejects_prefixes_non_v7_and_uppercase() {
        assert!(ObjectId::parse("fact_019a0000-0000-7000-8000-000000000001").is_err());
        assert!(ObjectId::parse("edge_019a0000-0000-7000-8000-000000000001").is_err());
        // v4 UUID
        assert!(ObjectId::parse("550e8400-e29b-41d4-a716-446655440000").is_err());
        // uppercase is not canonical
        assert!(ObjectId::parse("019A0000-0000-7000-8000-000000000001").is_err());
        assert!(ObjectId::parse("019a0000-0000-7000-8000-000000000001").is_ok());
    }

    #[test]
    fn ids_sort_chronologically() {
        let a = ObjectId::new();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = ObjectId::new();
        assert!(a < b);
        assert!(a.as_string() < b.as_string());
        assert!(a.timestamp_millis() <= b.timestamp_millis());
    }

    #[test]
    fn idempotency_keys_validate() {
        assert!(IdempotencyKey::new("idem-ops-482-update").is_ok());
        assert!(IdempotencyKey::new("").is_err());
        assert!(IdempotencyKey::new("a\0b").is_err());
        assert!(IdempotencyKey::new("x".repeat(257)).is_err());
    }
}
