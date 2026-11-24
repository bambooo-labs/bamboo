// SPDX-License-Identifier: Elastic-2.0
//! tonic implementation of `ogm.v1.Ogm`.
//!
//! * [`GrpcAuth::Users`]: SDK-facing (gateway / serve) — callers present user
//!   bearer tokens; any `principal` in the request is ignored.
//! * [`GrpcAuth::Internal`]: engine roles — the caller must present the shared
//!   engine token, and the gateway-asserted `principal` is used.

use crate::auth::{bearer, ct_eq, Authenticator};
use crate::metrics::Metrics;
use crate::pb::{self, ogm_server::Ogm};
use crate::router::ERROR_CODE_KEY;
use crate::service::{params_from_json, parse_temporal, Caller, CypherCall, QueryService};
use futures::Stream;
use ogm_core::error::{OgmError, Result};
use ogm_core::ScopeSet;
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

/// The `ogm.v1.Ogm` service.
pub struct GrpcService {
    svc: Arc<dyn QueryService>,
    auth: GrpcAuth,
    metrics: Arc<Metrics>,
}

impl GrpcService {
    pub fn new(svc: Arc<dyn QueryService>, auth: GrpcAuth, metrics: Arc<Metrics>) -> Self {
        GrpcService { svc, auth, metrics }
    }

    pub fn into_server(self) -> pb::ogm_server::OgmServer<GrpcService> {
        pb::ogm_server::OgmServer::new(self)
    }

    fn caller(
        &self,
        auth_header: Option<&str>,
        principal: Option<pb::Principal>,
    ) -> Result<Caller> {
        match &self.auth {
            GrpcAuth::Users(a) => a.authenticate(auth_header),
            GrpcAuth::Internal { engine_token } => {
                if !engine_token.is_empty() {
                    let tok = auth_header.and_then(bearer).unwrap_or("");
                    if !ct_eq(tok.as_bytes(), engine_token.as_bytes()) {
                        return Err(OgmError::Unauthenticated("invalid engine token".into()));
                    }
                }
                let p = principal.ok_or_else(|| {
                    OgmError::Unauthenticated(
                        "engine roles require a gateway-asserted principal".into(),
                    )
                })?;
                if p.name.is_empty() {
                    return Err(OgmError::Unauthenticated("empty principal".into()));
                }
                Ok(Caller {
                    scope: ScopeSet {
                        principal: p.name,
                        teams: p.teams.into_iter().collect(),
                        company: p.company,
                        admin: p.admin,
                    },
                    partitions: None,
                })
            }
        }
    }
}

/// Convert an [`OgmError`] to a gRPC status carrying the ogm code in metadata.
pub fn error_to_status(e: &OgmError) -> Status {
    use tonic::Code;
    let code = match e {
        OgmError::Syntax { .. }
        | OgmError::Plan(_)
        | OgmError::LiteralPolicy(_)
        | OgmError::Type(_)
        | OgmError::InvalidArgument(_)
        | OgmError::InvalidId(_)
        | OgmError::InvalidKey(_)
        | OgmError::InvalidIdempotencyKey(_)
        | OgmError::ImmutableIdentifier(_) => Code::InvalidArgument,
        OgmError::Unauthenticated(_) => Code::Unauthenticated,
        OgmError::Forbidden(_) => Code::PermissionDenied,
        OgmError::NotFound(_) => Code::NotFound,
        OgmError::Constraint(_) | OgmError::Precondition(_) => Code::FailedPrecondition,
        OgmError::ResourceLimit(_) => Code::ResourceExhausted,
        OgmError::Timeout(_) => Code::DeadlineExceeded,
        OgmError::Unavailable(_)
        | OgmError::Fenced(_)
        | OgmError::LeaseHeld { .. }
        | OgmError::OutcomeUnknown(_) => Code::Unavailable,
        _ => Code::Internal,
    };
    let mut md = tonic::metadata::MetadataMap::new();
    if let Ok(v) = e.code().parse() {
        md.insert(ERROR_CODE_KEY, v);
    }
    let msg = match e {
        // Keep the original text (the code is carried separately).
        OgmError::Unavailable(m)
        | OgmError::Fenced(m)
        | OgmError::OutcomeUnknown(m)
        | OgmError::Plan(m)
        | OgmError::Forbidden(m)
        | OgmError::NotFound(m)
        | OgmError::Constraint(m)
        | OgmError::InvalidArgument(m)
        | OgmError::Type(m)
        | OgmError::ResourceLimit(m)
        | OgmError::LiteralPolicy(m)
        | OgmError::ImmutableIdentifier(m)
        | OgmError::Unauthenticated(m) => m.clone(),
        other => other.to_string(),
    };
    Status::with_metadata(code, msg, md)
}

type ChunkStream =
    Pin<Box<dyn Stream<Item = std::result::Result<pb::CypherResponseChunk, Status>> + Send>>;

#[tonic::async_trait]
impl Ogm for GrpcService {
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
        let req = request.into_inner();
        let write = ogm_engine::classify(&req.query).unwrap_or(false);
        let result: Result<crate::service::GatewayResponse> = async {
            let caller = self.caller(auth.as_deref(), req.principal.clone())?;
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
        .map_err(|e| OgmError::Unavailable(format!("gRPC server: {e}")))
}

/// Bind a TCP listener.
pub async fn bind(addr: &str) -> Result<(tokio::net::TcpListener, SocketAddr)> {
    let l = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| OgmError::Config(format!("cannot bind {addr}: {e}")))?;
    let a = l
        .local_addr()
        .map_err(|e| OgmError::Config(format!("local_addr: {e}")))?;
    Ok((l, a))
}
