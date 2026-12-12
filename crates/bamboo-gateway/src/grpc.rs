// SPDX-License-Identifier: Elastic-2.0
//! tonic implementation of `bamboo.v1.Bamboo`.
//!
//! * [`GrpcAuth::Users`]: SDK-facing (gateway / serve) — callers present user
//!   bearer tokens; any `principal` in the request is ignored.
//! * [`GrpcAuth::Internal`]: engine roles — the caller must present the shared
//!   engine token, and the gateway-asserted `principal` is used.

use crate::auth::{bearer, ct_eq, Authenticator};
use crate::metrics::Metrics;
use crate::pb::{self, bamboo_server::Bamboo};
use crate::router::ERROR_CODE_KEY;
use crate::service::{params_from_json, parse_temporal, Caller, CypherCall, QueryService};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::ScopeSet;
use futures::Stream;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;
use tonic::{Request, Response, Status};

/// Rows per streamed chunk.
pub const ROWS_PER_CHUNK: usize = 256;

/// How the gRPC endpoint authenticates callers.
#[derive(Clone, Debug)]
pub enum GrpcAuth {
    Users(Arc<Authenticator>),
    Internal { engine_token: String },
}

/// The `bamboo.v1.Bamboo` service.
pub struct GrpcService {
    svc: Arc<dyn QueryService>,
    auth: GrpcAuth,
    metrics: Arc<Metrics>,
    embedder: Option<Arc<dyn bamboo_engine::embed::Embedder>>,
}

impl GrpcService {
    pub fn new(svc: Arc<dyn QueryService>, auth: GrpcAuth, metrics: Arc<Metrics>) -> Self {
        GrpcService {
            svc,
            auth,
            metrics,
            embedder: None,
        }
    }

    /// Embed `Remember` text with `e`.
    pub fn with_embedder(mut self, e: Option<Arc<dyn bamboo_engine::embed::Embedder>>) -> Self {
        self.embedder = e;
        self
    }

    pub fn into_server(self) -> pb::bamboo_server::BambooServer<GrpcService> {
        pb::bamboo_server::BambooServer::new(self)
    }

    async fn caller(
        &self,
        auth_header: Option<&str>,
        principal: Option<pb::Principal>,
        peer: Option<std::net::IpAddr>,
    ) -> Result<Caller> {
        match &self.auth {
            GrpcAuth::Users(a) => a.resolve_from(auth_header, peer).await,
            GrpcAuth::Internal { engine_token } => {
                if !engine_token.is_empty() {
                    let tok = auth_header.and_then(bearer).unwrap_or("");
                    if !ct_eq(tok.as_bytes(), engine_token.as_bytes()) {
                        return Err(BambooError::Unauthenticated("invalid engine token".into()));
                    }
                }
                let p = principal.ok_or_else(|| {
                    BambooError::Unauthenticated(
                        "engine roles require a gateway-asserted principal".into(),
                    )
                })?;
                if p.name.is_empty() {
                    return Err(BambooError::Unauthenticated("empty principal".into()));
                }
                Ok(Caller {
                    scope: ScopeSet {
                        principal: p.name,
                        teams: p.teams.into_iter().collect(),
                        company: p.company,
                        admin: p.admin,
                        inherited: Default::default(),
                        read_only: p.read_only,
                        auditor: p.auditor,
                        shared: Default::default(),
                    },
                    partitions: None,
                })
            }
        }
    }
}

/// Convert an [`BambooError`] to a gRPC status carrying the bamboo code in metadata.
pub fn error_to_status(e: &BambooError) -> Status {
    use tonic::Code;
    let code = match e {
        BambooError::Syntax { .. }
        | BambooError::Plan(_)
        | BambooError::LiteralPolicy(_)
        | BambooError::Type(_)
        | BambooError::InvalidArgument(_)
        | BambooError::InvalidId(_)
        | BambooError::InvalidKey(_)
        | BambooError::InvalidIdempotencyKey(_)
        | BambooError::ImmutableIdentifier(_) => Code::InvalidArgument,
        BambooError::Unauthenticated(_) => Code::Unauthenticated,
        BambooError::Forbidden(_) => Code::PermissionDenied,
        BambooError::NotFound(_) => Code::NotFound,
        BambooError::Constraint(_) | BambooError::Precondition(_) => Code::FailedPrecondition,
        BambooError::ResourceLimit(_) | BambooError::RateLimited(_) => Code::ResourceExhausted,
        BambooError::Timeout(_) => Code::DeadlineExceeded,
        BambooError::Unavailable(_)
        | BambooError::Fenced(_)
        | BambooError::LeaseHeld { .. }
        | BambooError::OutcomeUnknown(_) => Code::Unavailable,
        _ => Code::Internal,
    };
    let mut md = tonic::metadata::MetadataMap::new();
    if let Ok(v) = e.code().parse() {
        md.insert(ERROR_CODE_KEY, v);
    }
    // The code travels in metadata, so send the bare detail; `status_to_error`
    // rebuilds the identical error with `BambooError::from_code`.
    let msg = e.detail();
    Status::with_metadata(code, msg, md)
}

fn recall_response(r: crate::context::RecallContext) -> pb::RecallResponse {
    let n32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    pb::RecallResponse {
        tokens: n32(r.tokens),
        facts: r
            .facts
            .into_iter()
            .map(|f| pb::RecallFact {
                n: n32(f.n),
                id: f.id,
                text: f.text,
                score: f.score,
                valid_from: f.valid_from,
                valid_to: f.valid_to.unwrap_or_default(),
                confidence: f.confidence,
                entities: f.entities,
                sources: f.sources,
                via: f.via,
                tokens: n32(f.tokens),
                owner: f.owner,
                owner_name: f.owner_name.unwrap_or_default(),
                created_at: f.created_at,
                updated_by: f.updated_by,
                updated_at: f.updated_at,
                confirmations: u32::try_from(f.confirmations).unwrap_or(u32::MAX),
                contributors: f.contributors,
                names: f.names.into_iter().collect(),
            })
            .collect(),
        partitions: r
            .partitions
            .into_iter()
            .map(|p| pb::PartitionSeq {
                partition: p.partition,
                seq: p.seq,
            })
            .collect(),
        context: r.context,
    }
}

type ChunkStream =
    Pin<Box<dyn Stream<Item = std::result::Result<pb::CypherResponseChunk, Status>> + Send>>;

#[tonic::async_trait]
impl Bamboo for GrpcService {
    type ExecuteCypherStream = ChunkStream;

    async fn execute_cypher(
        &self,
        request: Request<pb::CypherRequest>,
    ) -> std::result::Result<Response<Self::ExecuteCypherStream>, Status> {
        let start = Instant::now();
        let auth = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let peer = request.remote_addr().map(|a| a.ip());
        let req = request.into_inner();
        // Only a forwarding Gateway (engine token) may vouch for vectors.
        let server_vectors = req.server_vectors && req.principal.is_some();
        let write = bamboo_engine::classify(&req.query).unwrap_or(false);
        let result: Result<crate::service::GatewayResponse> = async {
            let caller = self
                .caller(auth.as_deref(), req.principal.clone(), peer)
                .await?;
            let params = if req.params_json.trim().is_empty() {
                Default::default()
            } else {
                params_from_json(&serde_json::from_str(&req.params_json)?)?
            };
            let call = CypherCall {
                query: req.query,
                params,
                partitions: req.partitions,
                idempotency_key: (!req.idempotency_key.is_empty()).then_some(req.idempotency_key),
                temporal: parse_temporal(&req.temporal)?,
                min_seq: req.min_seq,
                server_vectors,
            };
            self.svc.execute(&caller, call).await
        }
        .await;
        self.metrics.record(
            write,
            start.elapsed(),
            result.as_ref().err().map(|e| e.code()),
        );
        let resp = result.map_err(|e| error_to_status(&e))?;
        let mut chunks = Vec::new();
        let rows: Vec<String> = resp
            .rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap_or_else(|_| "[]".into()))
            .collect();
        let mut iter = rows.chunks(ROWS_PER_CHUNK).peekable();
        let summary = pb::Summary {
            partitions: resp
                .partitions
                .iter()
                .map(|p| pb::PartitionSeq {
                    partition: p.partition.clone(),
                    seq: p.seq,
                })
                .collect(),
            deduplicated: resp.deduplicated,
            writes: resp.writes,
            stats_json: serde_json::to_string(&resp.stats).unwrap_or_default(),
            restricted: resp.restricted.clone(),
        };
        let mut first = true;
        if iter.peek().is_none() {
            chunks.push(pb::CypherResponseChunk {
                columns: resp.columns.clone(),
                rows_json: Vec::new(),
                summary: Some(summary.clone()),
            });
        }
        while let Some(batch) = iter.next() {
            let last = iter.peek().is_none();
            chunks.push(pb::CypherResponseChunk {
                columns: if first {
                    resp.columns.clone()
                } else {
                    Vec::new()
                },
                rows_json: batch.to_vec(),
                summary: last.then(|| summary.clone()),
            });
            first = false;
        }
        let stream = tokio_stream::iter(chunks.into_iter().map(Ok));
        Ok(Response::new(Box::pin(stream)))
    }

    async fn recall(
        &self,
        request: Request<pb::RecallRequest>,
    ) -> std::result::Result<Response<pb::RecallResponse>, Status> {
        let start = Instant::now();
        let auth = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let peer = request.remote_addr().map(|a| a.ip());
        let req = request.into_inner();
        let result = async {
            let caller = self
                .caller(auth.as_deref(), req.principal.clone(), peer)
                .await?;
            let opt = |n: u32| (n > 0).then(|| usize::try_from(n).unwrap_or(usize::MAX));
            let call = crate::context::RecallCall {
                query: req.query,
                vector: (!req.vector.is_empty()).then_some(req.vector),
                partitions: req.partitions,
                k: opt(req.k),
                token_budget: opt(req.token_budget),
                hops: req.hops,
                as_of: (!req.as_of.is_empty()).then_some(req.as_of),
                min_seq: req.min_seq,
            };
            let people = match &self.auth {
                GrpcAuth::Users(a) => a.user_store(),
                GrpcAuth::Internal { .. } => None,
            };
            crate::context::recall_named(self.svc.as_ref(), &caller, call, people).await
        }
        .await;
        self.metrics.record(
            false,
            start.elapsed(),
            result.as_ref().err().map(|e| e.code()),
        );
        let r = result.map_err(|e| error_to_status(&e))?;
        Ok(Response::new(recall_response(r)))
    }

    async fn remember(
        &self,
        request: Request<pb::RememberRequest>,
    ) -> std::result::Result<Response<pb::RememberResponse>, Status> {
        let start = Instant::now();
        let auth = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let peer = request.remote_addr().map(|a| a.ip());
        let req = request.into_inner();
        let result = async {
            let caller = self
                .caller(auth.as_deref(), req.principal.clone(), peer)
                .await?;
            let some = |s: String| (!s.is_empty()).then_some(s);
            let call = crate::remember::RememberCall {
                text: req.text,
                about: req.about,
                source: some(req.source),
                visibility: some(req.visibility),
                confidence: req.confidence,
                valid_from: some(req.valid_from),
                supersedes: some(req.supersedes),
                partition: some(req.partition),
                idempotency_key: some(req.idempotency_key),
                suggestion: None,
            };
            crate::remember::remember(self.svc.as_ref(), &caller, self.embedder.as_deref(), call)
                .await
        }
        .await;
        self.metrics.record(
            true,
            start.elapsed(),
            result.as_ref().err().map(|e| e.code()),
        );
        let r = result.map_err(|e| error_to_status(&e))?;
        Ok(Response::new(pb::RememberResponse {
            id: r.id,
            partition: r.partition,
            seq: r.seq,
            deduplicated: r.deduplicated,
            embedded: r.embedded,
        }))
    }

    async fn health(
        &self,
        _request: Request<pb::HealthRequest>,
    ) -> std::result::Result<Response<pb::HealthResponse>, Status> {
        let h = self.svc.health().await;
        Ok(Response::new(pb::HealthResponse {
            status: h.status,
            role: h.role,
            partitions: h.partitions,
        }))
    }
}

/// Serve `svc` over gRPC on an already-bound listener until `shutdown`.
pub async fn serve_grpc(
    listener: tokio::net::TcpListener,
    service: GrpcService,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    tonic::transport::Server::builder()
        .add_service(service.into_server())
        .serve_with_incoming_shutdown(
            tokio_stream::wrappers::TcpListenerStream::new(listener),
            shutdown,
        )
        .await
        .map_err(|e| BambooError::Unavailable(format!("gRPC server: {e}")))
}

/// Bind a TCP listener.
pub async fn bind(addr: &str) -> Result<(tokio::net::TcpListener, SocketAddr)> {
    let l = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| BambooError::Config(format!("cannot bind {addr}: {e}")))?;
    let a = l
        .local_addr()
        .map_err(|e| BambooError::Config(format!("local_addr: {e}")))?;
    Ok((l, a))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{GatewayResponse, HealthInfo};
    use bamboo_core::config::{GatewayConfig, TokenConfig};

    struct Nop;

    #[async_trait::async_trait]
    impl QueryService for Nop {
        async fn execute(&self, _: &Caller, _: CypherCall) -> Result<GatewayResponse> {
            Err(BambooError::Internal("unused".into()))
        }
        async fn health(&self) -> HealthInfo {
            HealthInfo {
                status: "ok".into(),
                role: "nop".into(),
                partitions: vec![],
            }
        }
    }

    fn svc(auth: GrpcAuth) -> GrpcService {
        GrpcService::new(Arc::new(Nop), auth, Arc::new(Metrics::default()))
    }

    fn principal(name: &str) -> Option<pb::Principal> {
        Some(pb::Principal {
            name: name.into(),
            teams: vec!["sre".into()],
            company: true,
            admin: false,
            ..pb::Principal::default()
        })
    }

    #[tokio::test]
    async fn user_calls_are_charged_to_team_quotas() {
        // The gRPC front end charges the same quotas as HTTP.
        let gw = bamboo_core::config::GatewayConfig {
            allow_anonymous: false,
            tokens: vec![bamboo_core::config::TokenConfig {
                token: "t-sre".into(),
                principal: "alice".into(),
                teams: vec!["sre".into()],
                company: false,
                admin: false,
                partitions: vec![],
            }],
            team_quotas: vec![bamboo_core::config::TeamQuota {
                team: "sre".into(),
                requests_per_minute: 1,
            }],
            ..Default::default()
        };
        let s = svc(GrpcAuth::Users(Arc::new(Authenticator::from_config(&gw))));
        let c = s.caller(Some("Bearer t-sre"), None, None).await.unwrap();
        assert_eq!(c.scope.principal, "alice");
        let e = s
            .caller(Some("Bearer t-sre"), None, None)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "RATE_LIMITED");
    }

    #[tokio::test]
    async fn internal_auth_requires_the_engine_token() {
        let s = svc(GrpcAuth::Internal {
            engine_token: "eng".into(),
        });
        for h in [None, Some("Bearer wrong"), Some("eng"), Some("Bearer ")] {
            let e = s.caller(h, principal("alice"), None).await.unwrap_err();
            assert_eq!(e.code(), "UNAUTHENTICATED", "{h:?}");
        }
        let c = s
            .caller(Some("Bearer eng"), principal("alice"), None)
            .await
            .unwrap();
        assert_eq!(c.scope.principal, "alice");
        assert!(c.scope.teams.contains("sre") && c.scope.company && !c.scope.admin);
        assert!(
            c.partitions.is_none(),
            "the gateway already enforced the allowlist"
        );
    }

    #[tokio::test]
    async fn internal_auth_requires_an_asserted_principal() {
        let s = svc(GrpcAuth::Internal {
            engine_token: "eng".into(),
        });
        assert_eq!(
            s.caller(Some("Bearer eng"), None, None)
                .await
                .unwrap_err()
                .code(),
            "UNAUTHENTICATED"
        );
        assert_eq!(
            s.caller(Some("Bearer eng"), principal(""), None)
                .await
                .unwrap_err()
                .code(),
            "UNAUTHENTICATED"
        );
    }

    #[tokio::test]
    async fn internal_auth_without_a_token_trusts_any_asserted_principal() {
        // Documented: `gateway.engine_token` must be set in production.
        let s = svc(GrpcAuth::Internal {
            engine_token: String::new(),
        });
        let mut p = principal("mallory");
        if let Some(p) = p.as_mut() {
            p.admin = true;
        }
        let c = s.caller(None, p, None).await.unwrap();
        assert!(c.scope.admin);
    }

    #[tokio::test]
    async fn user_auth_ignores_asserted_principals() {
        let cfg = GatewayConfig {
            allow_anonymous: false,
            tokens: vec![TokenConfig {
                token: "tok".into(),
                principal: "agent".into(),
                teams: vec![],
                company: false,
                admin: false,
                partitions: vec!["p1".into()],
            }],
            ..GatewayConfig::default()
        };
        let s = svc(GrpcAuth::Users(Arc::new(Authenticator::from_config(&cfg))));
        let mut forged = principal("root");
        if let Some(p) = forged.as_mut() {
            p.admin = true;
        }
        let c = s
            .caller(Some("Bearer tok"), forged.clone(), None)
            .await
            .unwrap();
        assert_eq!(c.scope.principal, "agent");
        assert!(!c.scope.admin);
        assert_eq!(c.partitions, Some(vec!["p1".to_string()]));
        assert_eq!(
            s.caller(None, forged, None).await.unwrap_err().code(),
            "UNAUTHENTICATED"
        );
    }
}
