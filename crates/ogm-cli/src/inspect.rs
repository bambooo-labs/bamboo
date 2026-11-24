// SPDX-License-Identifier: Elastic-2.0
//! Human-readable decoding of SlateDB keys/values for `ogm inspect`.

use ogm_core::keys::{render_key, Key};
use ogm_core::model::{
    decode_doc_freq, decode_record, EdgeHopHeader, EdgeRecord, FtPosting, FtsStats, PartitionMeta,
    SchemaEntry, TxOutcomeRecord, VertexRecord,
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
        Ok(Key::Vector(_)) => {
            if value.len() >= 4 {
                let scale = f32::from_le_bytes([value[0], value[1], value[2], value[3]]);
                Ok(format!(
                    "QuantizedVec {{ scale: {scale}, dims: {}, bytes: {} }}",
                    value.len() - 4,
                    value.len()
                ))
            } else {
                Ok(format!("<{} bytes>", value.len()))
            }
        }
        Ok(Key::Tx(_)) => decode_record::<TxOutcomeRecord>(value).map(|r| json(&r)),
        Ok(Key::Schema { .. }) => decode_record::<SchemaEntry>(value).map(|r| json(&r)),
        Ok(Key::CatalogMeta) => decode_record::<PartitionMeta>(value).map(|r| json(&r)),
        Err(e) => Ok(format!("<undecodable key: {e}> {} bytes", value.len())),
    };
    match v {
        Ok(s) => format!("{k} -> {s}"),
        Err(e) => format!("{k} -> <undecodable value: {e}>"),
    }
}
