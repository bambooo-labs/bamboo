// SPDX-License-Identifier: Elastic-2.0
//! Transport-independent query service shared by HTTP and gRPC front ends.

use async_trait::async_trait;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{parse_rfc3339, TemporalFilter, Value};
use bamboo_core::ScopeSet;
use bamboo_engine::graph::WriteStats;
use bamboo_engine::{Engine, QueryRequest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// An authenticated caller.
#[derive(Clone, Debug, PartialEq)]
pub struct Caller {
    pub scope: ScopeSet,
    /// Partitions this caller may touch (`None` = all).
    pub partitions: Option<Vec<String>>,
}

impl Caller {
    pub fn may_access(&self, partition: &str) -> bool {
        self.partitions
            .as_ref()
            .is_none_or(|p| p.iter().any(|x| x == partition))
    }
}

/// A transport-neutral Cypher call.
#[derive(Clone, Debug, Default)]
pub struct CypherCall {
    pub query: String,
    pub params: BTreeMap<String, Value>,
    pub partitions: Vec<String>,
    pub idempotency_key: Option<String>,
    pub temporal: TemporalFilter,
    pub min_seq: u64,
    /// The vectors in `params` were made by this server's embedder, so they
    /// are tagged with its model. Client-supplied vectors are stored
    /// untagged.
    pub server_vectors: bool,
}

/// Sequence observed/committed per partition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartitionSeq {
    pub partition: String,
    pub seq: u64,
}

/// A (possibly fanned-out and merged) result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayResponse {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub partitions: Vec<PartitionSeq>,
    #[serde(default)]
    pub stats: WriteStats,
    #[serde(default)]
    pub deduplicated: bool,
    #[serde(default)]
    pub writes: bool,
    /// Restricted memories the statement read by id. The gateway logs a
    /// `restricted_view` audit event for each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted: Vec<String>,
}

/// Health information.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HealthInfo {
    pub status: String,
    pub role: String,
    pub partitions: Vec<String>,
}

/// Something that executes Cypher for an authenticated caller.
#[async_trait]
pub trait QueryService: Send + Sync + 'static {
    async fn execute(&self, caller: &Caller, call: CypherCall) -> Result<GatewayResponse>;
    async fn health(&self) -> HealthInfo;
}

/// Parse the wire `temporal` field: `""`/`"all"`, `"current"`, or RFC 3339.
pub fn parse_temporal(s: &str) -> Result<TemporalFilter> {
    match s.trim() {
        "" | "all" => Ok(TemporalFilter::All),
        "current" | "now" => Ok(TemporalFilter::Current),
        t => Ok(TemporalFilter::AsOf(parse_rfc3339(t)?)),
    }
}

/// Render a temporal filter for the wire.
pub fn format_temporal(t: TemporalFilter) -> String {
    match t {
        TemporalFilter::All => String::new(),
        TemporalFilter::Current => "current".into(),
        TemporalFilter::AsOf(m) => bamboo_core::model::format_micros(m),
    }
}

/// Parse a JSON object of parameters.
pub fn params_from_json(j: &serde_json::Value) -> Result<BTreeMap<String, Value>> {
    match Value::from_json(j) {
        Value::Map(m) => Ok(m),
        Value::Null => Ok(BTreeMap::new()),
        other => Err(BambooError::InvalidArgument(format!(
            "params must be a JSON object, got {}",
            other.type_name()
        ))),
    }
}

/// Engine roles (`writer`, `reader`, or the in-process engine of `serve`):
/// execute against locally hosted partitions only.
pub struct EngineService {
    engine: Arc<Engine>,
    role: String,
}

impl EngineService {
    pub fn new(engine: Arc<Engine>, role: impl Into<String>) -> Self {
        EngineService {
            engine,
            role: role.into(),
        }
    }
}

#[async_trait]
impl QueryService for EngineService {
    async fn execute(&self, caller: &Caller, call: CypherCall) -> Result<GatewayResponse> {
        if call.partitions.len() > 1 {
            return Err(BambooError::InvalidArgument(
                "engine roles serve one partition per call; fan out at the gateway".into(),
            ));
        }
        let partition = call.partitions.first().cloned();
        if let Some(p) = &partition {
            if !caller.may_access(p) {
                return Err(BambooError::Forbidden(format!(
                    "no access to partition `{p}`"
                )));
            }
        }
        let r = self
            .engine
            .execute(
                &caller.scope,
                QueryRequest {
                    query: call.query,
                    params: call.params,
                    partition,
                    idempotency_key: call.idempotency_key,
                    temporal: call.temporal,
                    min_seq: call.min_seq,
                    server_vectors: call.server_vectors,
                },
            )
            .await?;
        Ok(GatewayResponse {
            columns: r.columns,
            rows: r.rows,
            partitions: vec![PartitionSeq {
                partition: r.partition,
                seq: r.seq,
            }],
            stats: r.stats,
            deduplicated: r.deduplicated,
            writes: r.writes,
            restricted: r.restricted,
        })
    }

    async fn health(&self) -> HealthInfo {
        HealthInfo {
            status: "ok".into(),
            role: self.role.clone(),
            partitions: self.engine.partitions(),
        }
    }
}
