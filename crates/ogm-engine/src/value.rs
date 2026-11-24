// SPDX-License-Identifier: Elastic-2.0
//! Runtime values flowing through the Cypher executor.

use ogm_core::model::{format_micros, EdgeRecord, Value, VertexRecord};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A runtime value: property values plus graph entities.
#[derive(Clone, Debug)]
pub enum RtValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<RtValue>),
    Map(BTreeMap<String, RtValue>),
    Node(Arc<VertexRecord>),
    Rel(Arc<EdgeRecord>),
}

impl RtValue {
    pub fn from_value(v: &Value) -> RtValue {
        match v {
            Value::Null => RtValue::Null,
            Value::Bool(b) => RtValue::Bool(*b),
            Value::Int(i) => RtValue::Int(*i),
            Value::Float(f) => RtValue::Float(*f),
            Value::String(s) => RtValue::Str(s.clone()),
            Value::List(l) => RtValue::List(l.iter().map(RtValue::from_value).collect()),
            Value::Map(m) => RtValue::Map(
                m.iter()
                    .map(|(k, v)| (k.clone(), RtValue::from_value(v)))
                    .collect(),
            ),
        }
    }

    /// Convert to a storable property value (graph entities are rejected).
    pub fn to_value(&self) -> Option<Value> {
        Some(match self {
            RtValue::Null => Value::Null,
            RtValue::Bool(b) => Value::Bool(*b),
            RtValue::Int(i) => Value::Int(*i),
            RtValue::Float(f) => Value::Float(*f),
            RtValue::Str(s) => Value::String(s.clone()),
            RtValue::List(l) => {
                Value::List(l.iter().map(RtValue::to_value).collect::<Option<_>>()?)
            }
            RtValue::Map(m) => Value::Map(
                m.iter()
                    .map(|(k, v)| v.to_value().map(|v| (k.clone(), v)))
                    .collect::<Option<_>>()?,
            ),
            RtValue::Node(_) | RtValue::Rel(_) => return None,
        })
    }

    pub fn is_null(&self) -> bool {
        matches!(self, RtValue::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            RtValue::Null => "NULL",
            RtValue::Bool(_) => "BOOLEAN",
            RtValue::Int(_) => "INTEGER",
            RtValue::Float(_) => "FLOAT",
            RtValue::Str(_) => "STRING",
            RtValue::List(_) => "LIST",
            RtValue::Map(_) => "MAP",
            RtValue::Node(_) => "NODE",
            RtValue::Rel(_) => "RELATIONSHIP",
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            RtValue::Int(i) => Some(*i as f64),
            RtValue::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// JSON rendering for result rows.
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::{json, Value as J};
        match self {
            RtValue::Null => J::Null,
            RtValue::Bool(b) => J::Bool(*b),
            RtValue::Int(i) => J::from(*i),
            RtValue::Float(f) => serde_json::Number::from_f64(*f)
                .map(J::Number)
                .unwrap_or(J::Null),
            RtValue::Str(s) => J::String(s.clone()),
            RtValue::List(l) => J::Array(l.iter().map(RtValue::to_json).collect()),
            RtValue::Map(m) => J::Object(m.iter().map(|(k, v)| (k.clone(), v.to_json())).collect()),
            RtValue::Node(v) => json!({
                "id": v.id.as_string(),
                "labels": v.labels,
                "properties": Value::Map(v.properties.clone()).to_json(),
                "visibility": v.visibility.to_string(),
                "owner": v.owner,
                "confidence": v.confidence,
                "valid_from": format_micros(v.valid_from),
                "valid_to": v.valid_to.map(format_micros),
            }),
            RtValue::Rel(e) => json!({
                "id": e.id.as_string(),
                "type": e.rel_type,
                "src": e.src.as_string(),
                "dst": e.dst.as_string(),
                "properties": Value::Map(e.properties.clone()).to_json(),
                "valid_from": format_micros(e.valid_from),
                "valid_to": e.valid_to.map(format_micros),
            }),
        }
    }

    /// Canonical string used for DISTINCT and grouping.
    pub fn group_key(&self, out: &mut String) {
        match self {
            RtValue::Null => out.push('N'),
            RtValue::Bool(b) => out.push_str(if *b { "T" } else { "F" }),
            RtValue::Int(i) => {
                out.push('#');
                out.push_str(&(*i as f64).to_bits().to_string());
                out.push(':');
                out.push_str(&i.to_string());
            }
            RtValue::Float(f) => {
                out.push('#');
                out.push_str(&f.to_bits().to_string());
                if f.fract() == 0.0 && f.abs() < 9.0e15 {
                    out.push(':');
                    out.push_str(&(*f as i64).to_string());
                }
            }
            RtValue::Str(s) => {
                out.push('S');
                out.push_str(&s.len().to_string());
                out.push(':');
                out.push_str(s);
            }
            RtValue::List(l) => {
                out.push('[');
                for v in l {
                    v.group_key(out);
                    out.push(',');
                }
                out.push(']');
            }
            RtValue::Map(m) => {
                out.push('{');
                for (k, v) in m {
                    out.push_str(&k.len().to_string());
                    out.push(':');
                    out.push_str(k);
                    v.group_key(out);
                    out.push(',');
                }
                out.push('}');
            }
            RtValue::Node(v) => {
                out.push('V');
                out.push_str(&v.id.as_string());
            }
            RtValue::Rel(e) => {
                out.push('E');
                out.push_str(&e.id.as_string());
            }
        }
    }
}

fn type_rank(v: &RtValue) -> u8 {
    match v {
        RtValue::Map(_) => 0,
        RtValue::Node(_) => 1,
        RtValue::Rel(_) => 2,
        RtValue::List(_) => 3,
        RtValue::Str(_) => 4,
        RtValue::Bool(_) => 5,
        RtValue::Int(_) | RtValue::Float(_) => 6,
        RtValue::Null => 7,
    }
}

/// Total order used by `ORDER BY` (null sorts last ascending).
pub fn order_cmp(a: &RtValue, b: &RtValue) -> Ordering {
    let (ra, rb) = (type_rank(a), type_rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (RtValue::Str(x), RtValue::Str(y)) => x.cmp(y),
        (RtValue::Bool(x), RtValue::Bool(y)) => x.cmp(y),
        (RtValue::List(x), RtValue::List(y)) => {
            for (p, q) in x.iter().zip(y) {
                let c = order_cmp(p, q);
                if c != Ordering::Equal {
                    return c;
                }
            }
            x.len().cmp(&y.len())
        }
        (RtValue::Node(x), RtValue::Node(y)) => x.id.cmp(&y.id),
        (RtValue::Rel(x), RtValue::Rel(y)) => x.id.cmp(&y.id),
        (RtValue::Int(x), RtValue::Int(y)) => x.cmp(y),
        _ => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            _ => Ordering::Equal,
        },
    }
}

/// Cypher equality: `None` means "unknown" (null involved).
pub fn cypher_eq(a: &RtValue, b: &RtValue) -> Option<bool> {
    match (a, b) {
        (RtValue::Null, _) | (_, RtValue::Null) => None,
        (RtValue::Int(x), RtValue::Int(y)) => Some(x == y),
        (RtValue::Int(_) | RtValue::Float(_), RtValue::Int(_) | RtValue::Float(_)) => {
            Some(a.as_f64() == b.as_f64())
        }
        (RtValue::Str(x), RtValue::Str(y)) => Some(x == y),
        (RtValue::Bool(x), RtValue::Bool(y)) => Some(x == y),
        (RtValue::Node(x), RtValue::Node(y)) => Some(x.id == y.id),
        (RtValue::Rel(x), RtValue::Rel(y)) => Some(x.id == y.id),
        (RtValue::List(x), RtValue::List(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            let mut unknown = false;
            for (p, q) in x.iter().zip(y) {
                match cypher_eq(p, q) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown {
                None
            } else {
                Some(true)
            }
        }
        (RtValue::Map(x), RtValue::Map(y)) => {
            if x.len() != y.len() || x.keys().ne(y.keys()) {
                return Some(false);
            }
            let mut unknown = false;
            for (p, q) in x.values().zip(y.values()) {
                match cypher_eq(p, q) {
                    Some(false) => return Some(false),
                    None => unknown = true,
                    Some(true) => {}
                }
            }
            if unknown {
                None
            } else {
                Some(true)
            }
        }
        _ => Some(false),
    }
}

/// Comparison for `<`, `<=`, `>`, `>=`: `None` when incomparable.
pub fn cypher_cmp(a: &RtValue, b: &RtValue) -> Option<Ordering> {
    match (a, b) {
        (RtValue::Int(x), RtValue::Int(y)) => Some(x.cmp(y)),
        (RtValue::Int(_) | RtValue::Float(_), RtValue::Int(_) | RtValue::Float(_)) => {
            a.as_f64()?.partial_cmp(&b.as_f64()?)
        }
        (RtValue::Str(x), RtValue::Str(y)) => Some(x.cmp(y)),
        (RtValue::Bool(x), RtValue::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}
