// SPDX-License-Identifier: Elastic-2.0
//! Gateway routing.
//!
//! * **Writes** go to the partition's single fenced writer: the in-process
//!   engine in `serve` mode, otherwise the endpoint advertised in the live
//!   lease at `_catalog/leases/<partition>.json` (writer discovery). On
//!   `Unavailable`/`Fenced` the lease is re-read once (writer failover).
//! * **Reads** go to stateless readers chosen by `xxh3` rendezvous hashing of
//!   `(partition, endpoint)`, so repeated queries for a partition land on the
//!   same replica's warm foyer cache; on failure the next replica in rendezvous
//!   order is tried, then the writer.
//! * **Fan-out**: reads over several partitions run concurrently and are
//!   merged (rows concatenated; ordered by `score` when present).

use crate::pb;
use crate::service::{
    format_temporal, Caller, CypherCall, GatewayResponse, HealthInfo, PartitionSeq, QueryService,
};
use async_trait::async_trait;
use bamboo_core::error::{BambooError, Result};
use bamboo_engine::graph::WriteStats;
use bamboo_engine::{classify, Engine};
use bamboo_storage::lease::LeaseManager;
use futures::future::join_all;
use slatedb::object_store::ObjectStore;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::transport::{Channel, Endpoint};
use xxhash_rust::xxh3::xxh3_64;

/// Order `endpoints` by descending rendezvous weight for `partition`.
pub fn rendezvous_order(partition: &str, endpoints: &[String]) -> Vec<String> {
    let mut scored: Vec<(u64, &String)> = endpoints
        .iter()
        .map(|e| {
            let mut key = Vec::with_capacity(partition.len() + e.len() + 1);
            key.extend_from_slice(partition.as_bytes());
            key.push(0);
            key.extend_from_slice(e.as_bytes());
            (xxh3_64(&key), e)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored.into_iter().map(|(_, e)| e.clone()).collect()
}

/// Header carrying the engine token on gateway → engine calls.
pub const ENGINE_TOKEN_HEADER: &str = "authorization";
/// Metadata key carrying the `BambooError` code on gRPC errors.
pub const ERROR_CODE_KEY: &str = "x-bamboo-code";

/// The stateless gateway's router.
pub struct Router {
    local: Option<Arc<Engine>>,
    leases: Option<LeaseManager>,
    partitions: Vec<String>,
    readers: Vec<String>,
    engine_token: String,
    clients: Mutex<HashMap<String, pb::bamboo_client::BambooClient<Channel>>>,
    /// Service TLS for `https://` engine endpoints.
    tls: Option<crate::tls::Connector>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router")
            .field("local", &self.local.is_some())
            .field("partitions", &self.partitions)
            .field("readers", &self.readers)
            .finish()
    }
}

impl Router {
    /// `local`: in-process engine (`serve`); `store`: object store for lease
    /// discovery (disaggregated `gateway`).
    pub fn new(
        local: Option<Arc<Engine>>,
        store: Option<Arc<dyn ObjectStore>>,
        partitions: Vec<String>,
        readers: Vec<String>,
        engine_token: String,
    ) -> Self {
        Router {
            local,
            leases: store.map(|s| LeaseManager::new(s, 1)),
            partitions,
            readers,
            engine_token,
            clients: Mutex::new(HashMap::new()),
            tls: None,
        }
    }

    /// Reach `https://` engine endpoints over TLS with this client config
    /// (service certificate and the CA that signs engine certificates).
    pub fn with_tls(mut self, cfg: Arc<tokio_rustls::rustls::ClientConfig>) -> Self {
        self.tls = Some(crate::tls::Connector::new(cfg));
        self
    }

    async fn client(&self, endpoint: &str) -> Result<pb::bamboo_client::BambooClient<Channel>> {
        let mut c = self.clients.lock().await;
        if let Some(cl) = c.get(endpoint) {
            return Ok(cl.clone());
        }
        let ep = Endpoint::from_shared(endpoint.to_string())
            .map_err(|e| BambooError::Config(format!("bad endpoint `{endpoint}`: {e}")))?
            .connect_timeout(std::time::Duration::from_secs(2));
        let ch = if endpoint.starts_with("https://") {
            let tls = self.tls.clone().ok_or_else(|| {
                BambooError::Config(format!(
                    "`{endpoint}` uses TLS: set gateway.tls_cert, tls_key and tls_client_ca"
                ))
            })?;
            ep.connect_with_connector_lazy(tls)
        } else {
            ep.connect_lazy()
        };
        let cl = pb::bamboo_client::BambooClient::new(ch);
        c.insert(endpoint.to_string(), cl.clone());
        Ok(cl)
    }

    /// Endpoint of the live writer for `partition`, from its lease.
    pub async fn discover_writer(&self, partition: &str) -> Result<String> {
        let leases = self
            .leases
            .as_ref()
            .ok_or_else(|| BambooError::Unavailable("writer discovery is not configured".into()))?;
        match leases.read(partition).await? {
            Some((rec, _)) if rec.expires_at_ms > leases.now_ms() && !rec.endpoint.is_empty() => {
                Ok(rec.endpoint)
            }
            Some((rec, _)) if rec.endpoint.is_empty() => Err(BambooError::Unavailable(format!(
                "writer for `{partition}` advertises no endpoint"
            ))),
            _ => Err(BambooError::Unavailable(format!(
                "no live writer lease for `{partition}`"
            ))),
        }
    }

    async fn remote(
        &self,
        endpoint: &str,
        caller: &Caller,
        call: &CypherCall,
        partition: &str,
    ) -> Result<GatewayResponse> {
        let mut client = self.client(endpoint).await?;
        let req = pb::CypherRequest {
            query: call.query.clone(),
            params_json: serde_json::to_string(
                &bamboo_core::model::Value::Map(call.params.clone()).to_json(),
            )?,
            partitions: vec![partition.to_string()],
            idempotency_key: call.idempotency_key.clone().unwrap_or_default(),
            temporal: format_temporal(call.temporal),
            min_seq: call.min_seq,
            server_vectors: call.server_vectors,
            principal: Some(pb::Principal {
                name: caller.scope.principal.clone(),
                teams: caller.scope.teams.iter().cloned().collect(),
                company: caller.scope.company,
                admin: caller.scope.admin,
                read_only: caller.scope.read_only,
                auditor: caller.scope.auditor,
            }),
        };
        let mut request = tonic::Request::new(req);
        if !self.engine_token.is_empty() {
            let v = format!("Bearer {}", self.engine_token)
                .parse()
                .map_err(|_| {
                    BambooError::Config("engine token is not a valid header value".into())
                })?;
            request.metadata_mut().insert(ENGINE_TOKEN_HEADER, v);
        }
        let stream = client
            .execute_cypher(request)
            .await
            .map_err(status_to_error)?;
        collect_stream(stream.into_inner()).await
    }

    async fn execute_one(
        &self,
        caller: &Caller,
        call: &CypherCall,
        partition: &str,
        write: bool,
    ) -> Result<GatewayResponse> {
        if let Some(engine) = &self.local {
            if let Some(h) = engine.handle(partition) {
                if !write || h.writer.is_some() {
                    let svc = crate::service::EngineService::new(engine.clone(), "local");
                    let mut c = call.clone();
                    c.partitions = vec![partition.to_string()];
                    return svc.execute(caller, c).await;
                }
            }
        }
        if write {
            let mut last = None;
            for _ in 0..2 {
                let ep = self.discover_writer(partition).await?;
                match self.remote(&ep, caller, call, partition).await {
                    Err(e @ (BambooError::Unavailable(_) | BambooError::Fenced(_))) => {
                        last = Some(e)
                    }
                    other => return other,
                }
            }
            return Err(
                last.unwrap_or_else(|| BambooError::Unavailable("writer unavailable".into()))
            );
        }
        let mut last = None;
        for ep in rendezvous_order(partition, &self.readers) {
            match self.remote(&ep, caller, call, partition).await {
                Err(e @ BambooError::Unavailable(_)) => {
                    tracing::warn!(endpoint = %ep, partition, error = %e, "reader failed; trying next");
                    last = Some(e);
                }
                other => return other,
            }
        }
        // Fall back to the writer, which also serves snapshot reads.
        match self.discover_writer(partition).await {
            Ok(ep) => self.remote(&ep, caller, call, partition).await,
            Err(e) => Err(last.unwrap_or(e)),
        }
    }

    fn resolve_partitions(&self, caller: &Caller, requested: &[String]) -> Result<Vec<String>> {
        let parts: Vec<String> = if requested.is_empty() {
            let first = self
                .partitions
                .iter()
                .find(|p| caller.may_access(p))
                .cloned()
                .ok_or_else(|| BambooError::Forbidden("no accessible partitions".into()))?;
            vec![first]
        } else if requested.iter().any(|p| p == "*") {
            self.partitions
                .iter()
                .filter(|p| caller.may_access(p))
                .cloned()
                .collect()
        } else {
            // Duplicates (`["p", "p"]`, or the same partition in both the
            // HTTP `partition` and `partitions` fields) would fan out twice
            // and return every row twice — and make a single-partition write
            // look like a multi-partition one.
            let mut seen = std::collections::HashSet::new();
            requested
                .iter()
                .filter(|p| seen.insert(p.as_str()))
                .cloned()
                .collect()
        };
        for p in &parts {
            if !self.partitions.contains(p) {
                return Err(BambooError::NotFound(format!("partition `{p}`")));
            }
            if !caller.may_access(p) {
                return Err(BambooError::Forbidden(format!(
                    "no access to partition `{p}`"
                )));
            }
        }
        if parts.is_empty() {
            return Err(BambooError::Forbidden("no accessible partitions".into()));
        }
        Ok(parts)
    }
}

#[async_trait]
impl QueryService for Router {
    async fn execute(&self, caller: &Caller, call: CypherCall) -> Result<GatewayResponse> {
        let write = classify(&call.query)?;
        let parts = self.resolve_partitions(caller, &call.partitions)?;
        if write && parts.len() != 1 {
            return Err(BambooError::InvalidArgument(
                "writes target exactly one partition".into(),
            ));
        }
        if parts.len() == 1 {
            return self.execute_one(caller, &call, &parts[0], write).await;
        }
        let results = join_all(
            parts
                .iter()
                .map(|p| self.execute_one(caller, &call, p, false)),
        )
        .await;
        merge(results)
    }

    async fn health(&self) -> HealthInfo {
        HealthInfo {
            status: "ok".into(),
            role: if self.local.is_some() {
                "serve"
            } else {
                "gateway"
            }
            .into(),
            partitions: self.partitions.clone(),
        }
    }
}

/// Merge per-partition results of a fanned-out read.
pub fn merge(results: Vec<Result<GatewayResponse>>) -> Result<GatewayResponse> {
    let mut out: Option<GatewayResponse> = None;
    for r in results {
        let r = r?;
        match &mut out {
            None => out = Some(r),
            Some(acc) => {
                if acc.columns != r.columns {
                    return Err(BambooError::Internal(
                        "partitions returned different columns".into(),
                    ));
                }
                acc.rows.extend(r.rows);
                acc.partitions.extend(r.partitions);
                acc.restricted.extend(r.restricted);
            }
        }
    }
    let mut acc = out.ok_or_else(|| BambooError::Internal("no partitions".into()))?;
    if let Some(i) = acc.columns.iter().position(|c| c == "score") {
        // Ties break as in memory.recall: higher confidence, then the newer
        // fact, when those columns are returned. The sort is stable, so rows
        // that still tie keep each partition's order.
        let col = |name: &str| acc.columns.iter().position(|c| c == name);
        let (conf, from) = (col("confidence"), col("valid_from"));
        let num = |row: &[serde_json::Value], i: Option<usize>| {
            i.and_then(|i| row.get(i))
                .and_then(|v| v.as_f64())
                .unwrap_or(f64::NEG_INFINITY)
        };
        let time = |row: &[serde_json::Value]| {
            from.and_then(|i| row.get(i)).and_then(|v| match v {
                serde_json::Value::String(s) => bamboo_core::model::parse_rfc3339(s).ok(),
                v => v.as_i64(),
            })
        };
        acc.rows.sort_by(|a, b| {
            num(b, Some(i))
                .total_cmp(&num(a, Some(i)))
                .then(num(b, conf).total_cmp(&num(a, conf)))
                .then(time(b).cmp(&time(a)))
        });
    }
    acc.stats = WriteStats::default();
    Ok(acc)
}

/// Map a tonic status (with our error-code metadata when present) to `BambooError`.
pub fn status_to_error(s: tonic::Status) -> BambooError {
    if let Some(code) = s
        .metadata()
        .get(ERROR_CODE_KEY)
        .and_then(|v| v.to_str().ok())
    {
        return BambooError::from_code(code, s.message().to_string());
    }
    match s.code() {
        tonic::Code::Unavailable
        | tonic::Code::DeadlineExceeded
        | tonic::Code::Cancelled
        | tonic::Code::Unknown => BambooError::Unavailable(s.message().to_string()),
        tonic::Code::Unauthenticated => BambooError::Unauthenticated(s.message().to_string()),
        tonic::Code::PermissionDenied => BambooError::Forbidden(s.message().to_string()),
        _ => BambooError::Internal(format!("{}: {}", s.code(), s.message())),
    }
}

/// Collect a streamed response.
pub async fn collect_stream(
    mut stream: tonic::Streaming<pb::CypherResponseChunk>,
) -> Result<GatewayResponse> {
    let mut resp = GatewayResponse {
        columns: Vec::new(),
        rows: Vec::new(),
        partitions: Vec::new(),
        stats: WriteStats::default(),
        deduplicated: false,
        writes: false,
        restricted: Vec::new(),
    };
    while let Some(chunk) = stream.message().await.map_err(status_to_error)? {
        if !chunk.columns.is_empty() {
            resp.columns = chunk.columns;
        }
        for r in chunk.rows_json {
            resp.rows.push(serde_json::from_str(&r)?);
        }
        if let Some(s) = chunk.summary {
            resp.partitions = s
                .partitions
                .into_iter()
                .map(|p| PartitionSeq {
                    partition: p.partition,
                    seq: p.seq,
                })
                .collect();
            resp.deduplicated = s.deduplicated;
            resp.writes = s.writes;
            resp.restricted = s.restricted;
            if !s.stats_json.is_empty() {
                resp.stats = serde_json::from_str(&s.stats_json)?;
            }
        }
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eps(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("http://reader-{i}:9091")).collect()
    }

    #[test]
    fn rendezvous_is_stable_and_minimally_disruptive() {
        let all = eps(5);
        let a = rendezvous_order("part-01", &all);
        assert_eq!(a, rendezvous_order("part-01", &all), "deterministic");
        let mut shuffled = all.clone();
        shuffled.reverse();
        assert_eq!(
            a,
            rendezvous_order("part-01", &shuffled),
            "input order irrelevant"
        );
        // Removing a non-primary replica never moves the partition.
        let primary = a[0].clone();
        let without: Vec<String> = all.iter().filter(|e| **e != a[4]).cloned().collect();
        assert_eq!(rendezvous_order("part-01", &without)[0], primary);
        // Removing the primary moves it to the previous second choice.
        let without: Vec<String> = all.iter().filter(|e| **e != primary).cloned().collect();
        assert_eq!(rendezvous_order("part-01", &without)[0], a[1]);
    }

    #[test]
    fn rendezvous_spreads_partitions() {
        let all = eps(4);
        let mut counts = HashMap::new();
        for p in 0..400 {
            *counts
                .entry(rendezvous_order(&format!("part-{p:03}"), &all)[0].clone())
                .or_insert(0) += 1;
        }
        assert_eq!(counts.len(), 4);
        assert!(counts.values().all(|c| *c > 60), "{counts:?}");
    }

    #[test]
    fn merge_orders_by_score() {
        let mk = |p: &str, scores: &[f64]| {
            Ok(GatewayResponse {
                columns: vec!["id".into(), "score".into()],
                rows: scores
                    .iter()
                    .map(|s| vec![serde_json::json!(p), serde_json::json!(s)])
                    .collect(),
                partitions: vec![PartitionSeq {
                    partition: p.into(),
                    seq: 1,
                }],
                stats: WriteStats::default(),
                deduplicated: false,
                writes: false,
                restricted: Vec::new(),
            })
        };
        let m = merge(vec![mk("a", &[0.5, 0.1]), mk("b", &[0.9])]).unwrap();
        let scores: Vec<f64> = m.rows.iter().map(|r| r[1].as_f64().unwrap()).collect();
        assert_eq!(scores, vec![0.9, 0.5, 0.1]);
        assert_eq!(m.partitions.len(), 2);
    }

    #[test]
    fn merge_breaks_ties_like_recall() {
        let mk = |p: &str, rows: Vec<Vec<serde_json::Value>>| {
            Ok(GatewayResponse {
                columns: vec![
                    "id".into(),
                    "score".into(),
                    "confidence".into(),
                    "valid_from".into(),
                ],
                rows,
                partitions: vec![PartitionSeq {
                    partition: p.into(),
                    seq: 1,
                }],
                stats: WriteStats::default(),
                deduplicated: false,
                writes: false,
                restricted: Vec::new(),
            })
        };
        let row = |id: &str, c: f64, t: &str| {
            vec![
                serde_json::json!(id),
                serde_json::json!(0.5),
                serde_json::json!(c),
                serde_json::json!(t),
            ]
        };
        let m = merge(vec![
            mk(
                "a",
                vec![
                    row("old", 1.0, "2023-01-01T00:00:00Z"),
                    row("low", 0.5, "2023-02-01T00:00:00Z"),
                ],
            ),
            mk("b", vec![row("new", 1.0, "2023-03-01T00:00:00Z")]),
        ])
        .unwrap();
        let ids: Vec<&str> = m.rows.iter().map(|r| r[0].as_str().unwrap()).collect();
        assert_eq!(ids, ["new", "old", "low"]);
    }

    fn router(parts: &[&str]) -> Router {
        Router::new(
            None,
            None,
            parts.iter().map(|p| p.to_string()).collect(),
            vec![],
            String::new(),
        )
    }

    fn caller(allowed: Option<&[&str]>) -> Caller {
        Caller {
            scope: bamboo_core::ScopeSet::new("alice"),
            partitions: allowed.map(|a| a.iter().map(|p| p.to_string()).collect()),
        }
    }

    fn req(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn default_partition_is_the_first_accessible_one() {
        let r = router(&["p1", "p2", "p3"]);
        assert_eq!(
            r.resolve_partitions(&caller(None), &[]).unwrap(),
            vec!["p1"]
        );
        assert_eq!(
            r.resolve_partitions(&caller(Some(&["p3", "p2"])), &[])
                .unwrap(),
            vec!["p2"],
            "configured order, not allowlist order"
        );
        let e = r
            .resolve_partitions(&caller(Some(&["zz"])), &[])
            .unwrap_err();
        assert_eq!(e.code(), "FORBIDDEN");
    }

    #[test]
    fn star_expands_to_every_accessible_partition() {
        let r = router(&["p1", "p2", "p3"]);
        assert_eq!(
            r.resolve_partitions(&caller(None), &req(&["*"])).unwrap(),
            vec!["p1", "p2", "p3"]
        );
        assert_eq!(
            r.resolve_partitions(&caller(Some(&["p3", "p1"])), &req(&["*"]))
                .unwrap(),
            vec!["p1", "p3"]
        );
        // `*` mixed with names still means "all accessible".
        assert_eq!(
            r.resolve_partitions(&caller(Some(&["p2"])), &req(&["p1", "*"]))
                .unwrap(),
            vec!["p2"]
        );
        let e = r
            .resolve_partitions(&caller(Some(&[])), &req(&["*"]))
            .unwrap_err();
        assert_eq!(e.code(), "FORBIDDEN");
    }

    #[test]
    fn explicit_partitions_are_checked_and_deduplicated() {
        let r = router(&["p1", "p2"]);
        assert_eq!(
            r.resolve_partitions(&caller(None), &req(&["p2", "p1"]))
                .unwrap(),
            vec!["p2", "p1"]
        );
        // Regression: duplicates fanned out twice and doubled every row.
        assert_eq!(
            r.resolve_partitions(&caller(None), &req(&["p1", "p1", "p2", "p1"]))
                .unwrap(),
            vec!["p1", "p2"]
        );
        let e = r
            .resolve_partitions(&caller(None), &req(&["p9"]))
            .unwrap_err();
        assert_eq!(e.code(), "NOT_FOUND");
        let e = r
            .resolve_partitions(&caller(Some(&["p1"])), &req(&["p1", "p2"]))
            .unwrap_err();
        assert_eq!(e.code(), "FORBIDDEN");
        // Unknown partitions are reported as not found even to callers who
        // could not access them anyway (names are not secret).
        let e = r
            .resolve_partitions(&caller(Some(&["p1"])), &req(&["nope"]))
            .unwrap_err();
        assert_eq!(e.code(), "NOT_FOUND");
    }

    #[tokio::test]
    async fn duplicate_partitions_do_not_turn_a_write_into_a_fan_out() {
        let r = router(&["p1"]);
        let call = CypherCall {
            query: "CREATE (n)".into(),
            partitions: req(&["p1", "p1"]),
            ..CypherCall::default()
        };
        // No local engine is configured, so routing proceeds to the
        // (unconfigured) writer discovery instead of the multi-partition
        // write rejection.
        let e = r.execute(&caller(None), call).await.unwrap_err();
        assert_eq!(e.code(), "UNAVAILABLE", "{e}");
        let call = CypherCall {
            query: "CREATE (n)".into(),
            partitions: req(&["*"]),
            ..CypherCall::default()
        };
        let r2 = router(&["p1", "p2"]);
        let e = r2.execute(&caller(None), call).await.unwrap_err();
        assert!(e.to_string().contains("exactly one partition"), "{e}");
    }

    #[tokio::test]
    async fn syntax_errors_surface_before_routing() {
        let r = router(&["p1"]);
        let call = CypherCall {
            query: "MATCH (".into(),
            ..CypherCall::default()
        };
        let e = r.execute(&caller(None), call).await.unwrap_err();
        assert_eq!(e.code(), "SYNTAX");
    }

    #[tokio::test]
    async fn health_reports_role_and_partitions() {
        let h = router(&["p1", "p2"]).health().await;
        assert_eq!(h.role, "gateway");
        assert_eq!(h.partitions, vec!["p1", "p2"]);
        assert_eq!(h.status, "ok");
    }
}
