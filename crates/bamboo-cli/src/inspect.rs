// SPDX-License-Identifier: Elastic-2.0
//! Human-readable decoding of SlateDB keys/values for `bamboo inspect`.

use bamboo_core::keys::{render_key, Key};
use bamboo_core::model::{
    decode_doc_freq, decode_record, decode_seq, decode_token_version, AuditChainPoint, AuditRecord,
    EdgeHopHeader, EdgeRecord, FtPosting, FtsStats, IvfMeta, PartitionMeta, SchemaEntry,
    SuggestionRecord, TxOutcomeRecord, VertexRecord,
};

fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|e| format!("<unserializable: {e}>"))
}

/// Render `key -> value` for one entry.
pub fn describe(key: &[u8], value: &[u8]) -> String {
    let k = render_key(key);
    let v = match Key::decode(key) {
        Ok(Key::Vertex(_)) => decode_record::<VertexRecord>(value).map(|r| json(&r)),
        Ok(Key::Edge(_)) => decode_record::<EdgeRecord>(value).map(|r| json(&r)),
        Ok(Key::AdjOut { .. } | Key::AdjIn { .. }) => {
            EdgeHopHeader::decode(value).map(|h| format!("{h:?}"))
        }
        Ok(Key::Label { .. } | Key::PropIndex { .. }) => Ok("[]".to_string()),
        Ok(Key::Posting { .. }) => FtPosting::decode(value).map(|p| format!("{p:?}")),
        Ok(Key::DocFreq { .. }) => decode_doc_freq(value).map(|d| format!("doc_freq = {d}")),
        Ok(Key::FtsStats) => FtsStats::decode(value).map(|s| format!("{s:?}")),
        Ok(Key::FtsVersion) => decode_token_version(value).map(|v| format!("token_version = {v}")),
        Ok(Key::FtsCleanup) => {
            decode_token_version(value).map(|v| format!("cleanup_from_version = {v}"))
        }
        // The dimension count is not in the value (an optional model tag
        // follows the components), so only the size is shown.
        Ok(Key::Vector(_) | Key::VectorPiece { .. }) => {
            if value.len() >= 4 {
                let scale = f32::from_le_bytes([value[0], value[1], value[2], value[3]]);
                Ok(format!(
                    "QuantizedVec {{ scale: {scale}, bytes: {} }}",
                    value.len()
                ))
            } else {
                Ok(format!("<{} bytes>", value.len()))
            }
        }
        Ok(Key::Tx(_)) => decode_record::<TxOutcomeRecord>(value).map(|r| json(&r)),
        Ok(Key::Schema { .. }) => decode_record::<SchemaEntry>(value).map(|r| json(&r)),
        Ok(Key::CatalogMeta) => decode_record::<PartitionMeta>(value).map(|r| json(&r)),
        Ok(Key::CatalogSeq) => decode_seq(value).map(|s| format!("seq = {s}")),
        Ok(Key::Suggestion(_)) => decode_record::<SuggestionRecord>(value).map(|r| json(&r)),
        Ok(Key::Audit { .. }) => AuditRecord::decode(value).map(|r| json(&r)),
        Ok(Key::AuditByActor { seq, .. }) => Ok(format!("index of audit entry seq = {seq}")),
        Ok(Key::AuditFolded(_)) => {
            decode_seq(value).map(|s| format!("folded audit inbox object, entry seq = {s}"))
        }
        Ok(Key::AuditHead | Key::AuditAnchor) => {
            decode_record::<AuditChainPoint>(value).map(|r| json(&r))
        }
        Ok(Key::IvfMeta) => decode_record::<IvfMeta>(value).map(|r| json(&r)),
        Ok(Key::IvfCentroid { .. }) => Ok(format!("centre ({} dims)", value.len() / 4)),
        Ok(Key::IvfEntry { .. }) => Ok(format!("listed vector ({} bytes)", value.len())),
        Ok(Key::IvfOwner { .. }) => <[u8; 4]>::try_from(value)
            .map(|c| format!("cluster = {}", u32::from_le_bytes(c)))
            .map_err(|_| {
                bamboo_core::error::BambooError::Storage(format!(
                    "cluster is {} bytes, not 4",
                    value.len()
                ))
            }),
        Err(e) => Ok(format!("<undecodable key: {e}> {} bytes", value.len())),
    };
    match v {
        Ok(s) => format!("{k} -> {s}"),
        Err(e) => format!("{k} -> <undecodable value: {e}>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bamboo_core::model::{
        encode_doc_freq, encode_record, encode_token_version, Value, Visibility,
    };
    use bamboo_core::{IdempotencyKey, ObjectId};
    use std::collections::BTreeMap;

    fn key(k: Key) -> Vec<u8> {
        k.encode().unwrap()
    }

    fn vertex() -> VertexRecord {
        let mut properties = BTreeMap::new();
        properties.insert("text".into(), Value::String("hello".into()));
        VertexRecord {
            id: ObjectId::new(),
            labels: vec!["Fact".into()],
            visibility: Visibility::Company,
            owner: "alice".into(),
            confidence: 1.0,
            valid_from: 0,
            valid_to: None,
            created_at: 0,
            properties,
        }
    }

    #[test]
    fn renders_every_record_kind() {
        let id = ObjectId::new();
        let v = vertex();
        let hdr = EdgeHopHeader {
            valid_from: 5,
            valid_to: Some(9),
        };
        let cases: Vec<(Vec<u8>, Vec<u8>, &str)> = vec![
            (
                key(Key::Vertex(v.id)),
                encode_record(&v).unwrap(),
                "\"hello\"",
            ),
            (
                key(Key::AdjOut {
                    src: id,
                    rel_type: "ABOUT".into(),
                    dst: id,
                    edge: id,
                }),
                hdr.encode().to_vec(),
                "valid_to: Some(9)",
            ),
            (
                key(Key::Label {
                    label: "Fact".into(),
                    id,
                }),
                vec![],
                "-> []",
            ),
            (
                key(Key::Posting {
                    term: "timeout".into(),
                    id,
                }),
                FtPosting {
                    tf: 2,
                    field_len: 7,
                }
                .encode()
                .to_vec(),
                "tf: 2",
            ),
            (
                key(Key::DocFreq {
                    term: "timeout".into(),
                }),
                encode_doc_freq(3).to_vec(),
                "doc_freq = 3",
            ),
            (
                key(Key::FtsStats),
                FtsStats {
                    doc_count: 4,
                    total_tokens: 40,
                }
                .encode()
                .to_vec(),
                "doc_count: 4",
            ),
            (
                key(Key::FtsVersion),
                encode_token_version(2).to_vec(),
                "token_version = 2",
            ),
            (
                key(Key::FtsCleanup),
                encode_token_version(1).to_vec(),
                "cleanup_from_version = 1",
            ),
            (
                key(Key::Vector(id)),
                [0.5f32.to_le_bytes().to_vec(), vec![1, 2, 3]].concat(),
                "scale: 0.5, bytes: 7",
            ),
            (
                key(Key::VectorPiece { id, piece: 2 }),
                [0.25f32.to_le_bytes().to_vec(), vec![1, 2]].concat(),
                "/002 -> QuantizedVec { scale: 0.25, bytes: 6 }",
            ),
            (key(Key::Vector(id)), vec![1, 2], "<2 bytes>"),
            (
                key(Key::CatalogMeta),
                encode_record(&PartitionMeta {
                    format_version: 1,
                    writer_epoch: 7,
                    partition: "part-01".into(),
                })
                .unwrap(),
                "\"writer_epoch\":7",
            ),
            (
                key(Key::Tx(IdempotencyKey::new("ops-482").unwrap())),
                vec![0xff],
                "<undecodable value",
            ),
            (
                key(Key::Suggestion(id)),
                encode_record(&bamboo_core::model::SuggestionRecord {
                    id,
                    owner: "alice".into(),
                    text: "deploys go out on Tuesdays".into(),
                    about: vec![],
                    source: None,
                    created_at: 0,
                    expires_at: 1,
                })
                .unwrap(),
                "\"text\":\"deploys go out on Tuesdays\"",
            ),
            (
                key(Key::Audit { seq: 4, id }),
                encode_record(&bamboo_core::model::AuditRecord {
                    nodes_created: 1,
                    ..bamboo_core::model::AuditRecord::empty(id, 4, 0, "alice", "statement")
                })
                .unwrap(),
                "\"actor\":\"alice\"",
            ),
            (
                key(Key::AuditFolded(id)),
                bamboo_core::model::encode_seq(9).to_vec(),
                "entry seq = 9",
            ),
            (
                key(Key::AuditHead),
                encode_record(&AuditChainPoint {
                    seq: 9,
                    id,
                    hash: "ab".into(),
                })
                .unwrap(),
                "\"hash\":\"ab\"",
            ),
            (
                key(Key::IvfMeta),
                encode_record(&IvfMeta::default()).unwrap(),
                "\"active\":null",
            ),
            (
                key(Key::IvfCentroid {
                    version: 1,
                    cluster: 2,
                }),
                vec![0; 16],
                "centre (4 dims)",
            ),
            (
                key(Key::IvfEntry {
                    version: 1,
                    cluster: 2,
                    id,
                    piece: 0,
                }),
                vec![0; 12],
                "listed vector (12 bytes)",
            ),
            (
                key(Key::IvfOwner {
                    version: 1,
                    id,
                    piece: 0,
                }),
                7u32.to_le_bytes().to_vec(),
                "cluster = 7",
            ),
            (
                key(Key::IvfOwner {
                    version: 1,
                    id,
                    piece: 0,
                }),
                vec![1],
                "<undecodable value",
            ),
        ];
        for (k, v, want) in cases {
            let out = describe(&k, &v);
            assert!(out.contains(" -> "), "{out}");
            assert!(out.contains(want), "{want} not in {out}");
        }
    }

    #[test]
    fn corrupt_entries_are_described_not_fatal() {
        let id = ObjectId::new();
        // Truncated values for fixed-width records.
        for k in [
            key(Key::AdjOut {
                src: id,
                rel_type: "T".into(),
                dst: id,
                edge: id,
            }),
            key(Key::Posting {
                term: "x".into(),
                id,
            }),
            key(Key::DocFreq { term: "x".into() }),
            key(Key::FtsStats),
            key(Key::FtsVersion),
            key(Key::FtsCleanup),
            key(Key::Vertex(id)),
        ] {
            let out = describe(&k, &[1, 2]);
            assert!(out.contains("<undecodable value"), "{out}");
        }
        let out = describe(b"ZZ/garbage", b"abc");
        assert!(out.contains("<undecodable key"), "{out}");
        assert!(out.contains("3 bytes"), "{out}");
        assert!(describe(&[], &[]).contains("<undecodable key"));
    }
}
