// SPDX-License-Identifier: Elastic-2.0
//! Unit tests for the gateway's transport layer, run without an engine: the
//! HTTP handler against a recording mock `QueryService`, error ↔ HTTP/gRPC
//! status mapping, wire helpers, metrics rendering and authentication.

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use bamboo_core::config::{GatewayConfig, TokenConfig};
use bamboo_core::model::{parse_rfc3339, TemporalFilter, Value};
use bamboo_core::{BambooError, ScopeSet};
use bamboo_gateway::auth::{bearer, ct_eq, Authenticator};
use bamboo_gateway::grpc::error_to_status;
use bamboo_gateway::http::{app, status_of, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::{merge, status_to_error, ERROR_CODE_KEY};
use bamboo_gateway::service::{
    format_temporal, params_from_json, parse_temporal, GatewayResponse, HealthInfo, PartitionSeq,
};
use bamboo_gateway::{Caller, CypherCall, QueryService};
use http_body_util::BodyExt;
use serde_json::{json, Value as J};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

fn every_error() -> Vec<BambooError> {
    vec![
        BambooError::InvalidId("x".into()),
        BambooError::InvalidIdempotencyKey("x".into()),
        BambooError::InvalidKey("x".into()),
        BambooError::Codec("x".into()),
        BambooError::Config("x".into()),
        BambooError::Storage("x".into()),
        BambooError::Precondition("x".into()),
        BambooError::LeaseHeld {
            partition: "p".into(),
            holder: "h".into(),
            expires_at_ms: 1,
        },
        BambooError::Fenced("x".into()),
        BambooError::ImmutableIdentifier("x".into()),
        BambooError::Syntax {
            line: 2,
            column: 7,
            message: "unexpected `)`".into(),
        },
        BambooError::Plan("x".into()),
        BambooError::LiteralPolicy("x".into()),
        BambooError::Type("x".into()),
        BambooError::Unauthenticated("x".into()),
        BambooError::Forbidden("x".into()),
        BambooError::ResourceLimit("x".into()),
        BambooError::Timeout(1500),
        BambooError::OutcomeUnknown("x".into()),
        BambooError::NotFound("x".into()),
        BambooError::Constraint("x".into()),
        BambooError::InvalidArgument("x".into()),
        BambooError::Unavailable("x".into()),
        BambooError::Internal("x".into()),
    ]
}

// ---------------------------------------------------------------------------
// Status mapping
// ---------------------------------------------------------------------------

#[test]
fn http_status_for_every_error() {
    for e in every_error() {
        let want = match e.code() {
            "SYNTAX"
            | "PLAN"
            | "LITERAL_POLICY"
            | "TYPE"
            | "INVALID_ARGUMENT"
            | "INVALID_ID"
            | "INVALID_KEY"
            | "INVALID_IDEMPOTENCY_KEY"
            | "IMMUTABLE_IDENTIFIER"
            | "CODEC" => 400,
            "UNAUTHENTICATED" => 401,
            "FORBIDDEN" => 403,
            "NOT_FOUND" => 404,
            "CONSTRAINT" | "PRECONDITION" => 409,
            "RESOURCE_LIMIT" => 422,
            "TIMEOUT" => 504,
            "UNAVAILABLE" | "FENCED" | "LEASE_HELD" | "OUTCOME_UNKNOWN" => 503,
            "CONFIG" | "STORAGE" | "INTERNAL" => 500,
            other => panic!("unmapped code {other}"),
        };
        assert_eq!(status_of(&e).as_u16(), want, "{e:?}");
        // Every retryable error is a 5xx: clients can retry on status alone.
        if e.is_retryable() {
            assert!(status_of(&e).is_server_error(), "{e:?}");
        }
    }
}

#[test]
fn grpc_status_for_every_error() {
    use tonic::Code;
    for e in every_error() {
        let want = match e.code() {
            "SYNTAX"
            | "PLAN"
            | "LITERAL_POLICY"
            | "TYPE"
            | "INVALID_ARGUMENT"
            | "INVALID_ID"
            | "INVALID_KEY"
            | "INVALID_IDEMPOTENCY_KEY"
            | "IMMUTABLE_IDENTIFIER" => Code::InvalidArgument,
            "UNAUTHENTICATED" => Code::Unauthenticated,
            "FORBIDDEN" => Code::PermissionDenied,
            "NOT_FOUND" => Code::NotFound,
            "CONSTRAINT" | "PRECONDITION" => Code::FailedPrecondition,
            "RESOURCE_LIMIT" => Code::ResourceExhausted,
            "TIMEOUT" => Code::DeadlineExceeded,
            "UNAVAILABLE" | "FENCED" | "LEASE_HELD" | "OUTCOME_UNKNOWN" => Code::Unavailable,
            "CODEC" | "CONFIG" | "STORAGE" | "INTERNAL" => Code::Internal,
            other => panic!("unmapped code {other}"),
        };
        let s = error_to_status(&e);
        assert_eq!(s.code(), want, "{e:?}");
        assert_eq!(
            s.metadata().get(ERROR_CODE_KEY).unwrap().to_str().unwrap(),
            e.code()
        );
    }
}

#[test]
fn errors_survive_a_grpc_hop_unchanged() {
    for e in every_error() {
        let back = status_to_error(error_to_status(&e));
        if let BambooError::LeaseHeld { .. } = e {
            assert_eq!(back.code(), "UNAVAILABLE");
        } else {
            // Regression: the message used to gain a second `Display` prefix
            // per hop and syntax positions / timeouts were zeroed.
            assert_eq!(back, e);
            assert_eq!(back.to_string(), e.to_string());
        }
        assert_eq!(back.is_retryable(), e.is_retryable());
        assert_eq!(status_of(&back), status_of(&e), "{e:?}");
        // Two hops (engine → gateway → gateway) are as good as one.
        assert_eq!(status_to_error(error_to_status(&back)), back);
    }
}

#[test]
fn foreign_grpc_statuses_map_by_code() {
    use tonic::{Code, Status};
    let cases = [
        (Code::Unavailable, "UNAVAILABLE"),
        (Code::DeadlineExceeded, "UNAVAILABLE"),
        (Code::Cancelled, "UNAVAILABLE"),
        (Code::Unknown, "UNAVAILABLE"),
        (Code::Unauthenticated, "UNAUTHENTICATED"),
        (Code::PermissionDenied, "FORBIDDEN"),
        (Code::InvalidArgument, "INTERNAL"),
        (Code::Internal, "INTERNAL"),
    ];
    for (code, want) in cases {
        let e = status_to_error(Status::new(code, "boom"));
        assert_eq!(e.code(), want, "{code:?}");
        assert!(e.to_string().contains("boom"), "{e}");
    }
    // A non-ASCII metadata value cannot be read; fall back to the code.
    let mut s = Status::new(Code::PermissionDenied, "nope");
    s.metadata_mut()
        .insert(ERROR_CODE_KEY, "NOT_A_CODE".parse().unwrap());
    assert_eq!(status_to_error(s).code(), "INTERNAL");
}

// ---------------------------------------------------------------------------
// Wire helpers
// ---------------------------------------------------------------------------

#[test]
fn temporal_wire_format() {
    assert_eq!(parse_temporal("").unwrap(), TemporalFilter::All);
    assert_eq!(parse_temporal("all").unwrap(), TemporalFilter::All);
    assert_eq!(parse_temporal("  all ").unwrap(), TemporalFilter::All);
    assert_eq!(parse_temporal("current").unwrap(), TemporalFilter::Current);
    assert_eq!(parse_temporal("now").unwrap(), TemporalFilter::Current);
    let t = parse_rfc3339("2026-11-19T14:30:00Z").unwrap();
    assert_eq!(
        parse_temporal("2026-11-19T14:30:00Z").unwrap(),
        TemporalFilter::AsOf(t)
    );
    for bad in ["ALL", "yesterday", "2026-11-19", "12345"] {
        assert!(parse_temporal(bad).is_err(), "{bad}");
    }
    for f in [
        TemporalFilter::All,
        TemporalFilter::Current,
        TemporalFilter::AsOf(t),
    ] {
        assert_eq!(parse_temporal(&format_temporal(f)).unwrap(), f);
    }
}

#[test]
fn params_must_be_a_json_object() {
    let p = params_from_json(&json!({"a": 1, "b": [true, null], "c": {"d": "e"}})).unwrap();
    assert_eq!(p["a"], Value::Int(1));
    assert_eq!(p["b"], Value::List(vec![Value::Bool(true), Value::Null]));
    assert!(params_from_json(&J::Null).unwrap().is_empty());
    assert!(params_from_json(&json!({})).unwrap().is_empty());
    for bad in [json!([1]), json!("x"), json!(1), json!(true)] {
        assert_eq!(
            params_from_json(&bad).unwrap_err().code(),
            "INVALID_ARGUMENT",
            "{bad}"
        );
    }
    // Integers stay integers; floats stay floats.
    let p = params_from_json(&json!({"i": 1, "f": 1.0, "big": i64::MAX})).unwrap();
    assert_eq!(p["i"], Value::Int(1));
    assert_eq!(p["f"], Value::Float(1.0));
    assert_eq!(p["big"], Value::Int(i64::MAX));
}

#[test]
fn caller_partition_allowlist() {
    let all = Caller {
        scope: ScopeSet::new("a"),
        partitions: None,
    };
    assert!(all.may_access("anything"));
    let some = Caller {
        scope: ScopeSet::new("a"),
        partitions: Some(vec!["p1".into()]),
    };
    assert!(some.may_access("p1"));
    assert!(!some.may_access("p2"));
    assert!(!some.may_access("p"));
    assert!(!some.may_access("*"));
    let none = Caller {
        scope: ScopeSet::new("a"),
        partitions: Some(vec![]),
    };
    assert!(!none.may_access("p1"));
}

fn resp(cols: &[&str], rows: Vec<Vec<J>>, p: &str) -> GatewayResponse {
    GatewayResponse {
        columns: cols.iter().map(|c| c.to_string()).collect(),
        rows,
        partitions: vec![PartitionSeq {
            partition: p.into(),
            seq: 3,
        }],
        stats: Default::default(),
        deduplicated: false,
        writes: false,
        restricted: Vec::new(),
    }
}

#[test]
fn merge_edge_cases() {
    // No score column: rows are concatenated in partition order.
    let m = merge(vec![
        Ok(resp(&["x"], vec![vec![json!(1)]], "a")),
        Ok(resp(&["x"], vec![vec![json!(2)]], "b")),
    ])
    .unwrap();
    assert_eq!(m.rows, vec![vec![json!(1)], vec![json!(2)]]);
    // Rows without a numeric score sort last.
    let m = merge(vec![
        Ok(resp(&["score"], vec![vec![J::Null], vec![json!(0.2)]], "a")),
        Ok(resp(
            &["score"],
            vec![vec![json!("x")], vec![json!(0.9)]],
            "b",
        )),
    ])
    .unwrap();
    assert_eq!(m.rows[0], vec![json!(0.9)]);
    assert_eq!(m.rows[1], vec![json!(0.2)]);
    // Any failing partition fails the whole fan-out.
    let e = merge(vec![
        Ok(resp(&["x"], vec![], "a")),
        Err(BambooError::Unavailable("down".into())),
    ])
    .unwrap_err();
    assert_eq!(e.code(), "UNAVAILABLE");
    assert_eq!(merge(vec![]).unwrap_err().code(), "INTERNAL");
    assert_eq!(
        merge(vec![
            Ok(resp(&["x"], vec![], "a")),
            Ok(resp(&["y"], vec![], "b"))
        ])
        .unwrap_err()
        .code(),
        "INTERNAL"
    );
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

#[test]
fn metrics_render_prometheus_text() {
    let m = Metrics::default();
    let empty = m.render();
    assert!(empty.contains("bamboo_requests_total{kind=\"read\"} 0\n"));
    assert!(empty.contains("bamboo_requests_total{kind=\"write\"} 0\n"));
    assert!(empty.contains("bamboo_request_duration_seconds_count 0\n"));
    m.record(false, Duration::from_millis(250), None);
    m.record(true, Duration::from_millis(750), Some("SYNTAX"));
    m.record(false, Duration::from_millis(0), Some("SYNTAX"));
    m.record(false, Duration::from_millis(0), Some("FORBIDDEN"));
    let s = m.render();
    assert!(
        s.contains("bamboo_requests_total{kind=\"read\"} 3\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_requests_total{kind=\"write\"} 1\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_request_errors_total{code=\"SYNTAX\"} 2\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_request_errors_total{code=\"FORBIDDEN\"} 1\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_request_duration_seconds_sum 1.000000\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_request_duration_seconds_count 4\n"),
        "{s}"
    );
    // Every sample line is `name{labels} value` or `name value`.
    for line in s.lines().filter(|l| !l.starts_with('#')) {
        let (_, v) = line.rsplit_once(' ').unwrap();
        assert!(v.parse::<f64>().is_ok(), "{line}");
    }
}

#[test]
fn metrics_are_safe_under_concurrency() {
    let m = Arc::new(Metrics::default());
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let m = m.clone();
            std::thread::spawn(move || {
                for _ in 0..1_000 {
                    m.record(i % 2 == 0, Duration::from_micros(1), Some("X"));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let s = m.render();
    assert!(s.contains("{kind=\"read\"} 4000\n"), "{s}");
    assert!(s.contains("{kind=\"write\"} 4000\n"), "{s}");
    assert!(
        s.contains("bamboo_request_errors_total{code=\"X\"} 8000\n"),
        "{s}"
    );
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[test]
fn bearer_header_parsing() {
    assert_eq!(bearer("Bearer abc"), Some("abc"));
    assert_eq!(bearer("bearer abc"), Some("abc"));
    assert_eq!(bearer("BEARER abc"), Some("abc"));
    assert_eq!(bearer("  Bearer   abc  "), Some("abc"));
    for bad in [
        "",
        "Bearer",
        "Bearer ",
        "Bearer    ",
        "Basic abc",
        "abc",
        "Bearerabc",
    ] {
        assert_eq!(bearer(bad), None, "{bad:?}");
    }
}

#[test]
fn constant_time_eq_edge_cases() {
    assert!(ct_eq(b"", b""));
    assert!(!ct_eq(b"", b"a"));
    assert!(!ct_eq(b"a", b""));
    assert!(!ct_eq(b"abc", b"abC"));
}

fn token(t: &str, principal: &str) -> TokenConfig {
    TokenConfig {
        token: t.into(),
        principal: principal.into(),
        teams: vec![],
        company: false,
        admin: false,
        partitions: vec![],
    }
}

#[test]
fn a_bad_token_is_rejected_even_when_anonymous_access_is_allowed() {
    let a = Authenticator::from_config(&GatewayConfig {
        allow_anonymous: true,
        tokens: vec![token("good", "agent")],
        ..GatewayConfig::default()
    });
    // No header → anonymous.
    assert_eq!(a.authenticate(None).unwrap().scope.principal, "local");
    // A wrong or malformed token must never silently downgrade to anonymous.
    for h in ["Bearer bad", "Basic good", "", "Bearer "] {
        assert_eq!(
            a.authenticate(Some(h)).unwrap_err().code(),
            "UNAUTHENTICATED",
            "{h:?}"
        );
    }
    assert_eq!(
        a.authenticate(Some("Bearer good")).unwrap().scope.principal,
        "agent"
    );
}

#[test]
fn anonymous_admin_flag_and_principal_are_configurable() {
    let a = Authenticator::from_config(&GatewayConfig {
        allow_anonymous: true,
        anonymous_admin: false,
        anonymous_principal: "guest".into(),
        ..GatewayConfig::default()
    });
    let c = a.authenticate(None).unwrap();
    assert_eq!(c.scope.principal, "guest");
    assert!(!c.scope.admin);
    assert!(c.scope.company);
    assert!(c.partitions.is_none());
}

#[test]
fn token_scopes_map_onto_the_caller() {
    let mut t = token("t1", "svc");
    t.teams = vec!["sre".into(), "db".into()];
    t.admin = true;
    t.partitions = vec!["p1".into(), "p2".into()];
    let a = Authenticator::from_config(&GatewayConfig {
        allow_anonymous: false,
        tokens: vec![t, token("t2", "other")],
        ..GatewayConfig::default()
    });
    let c = a.authenticate(Some("Bearer t1")).unwrap();
    assert!(c.scope.admin && !c.scope.company);
    assert!(c.scope.teams.contains("sre") && c.scope.teams.contains("db"));
    assert_eq!(c.partitions, Some(vec!["p1".to_string(), "p2".to_string()]));
    let c = a.authenticate(Some("Bearer t2")).unwrap();
    assert_eq!(c.scope.principal, "other");
    assert!(
        c.partitions.is_none(),
        "empty allowlist means every partition"
    );
    // Prefixes and suffixes of a real token do not match.
    for h in ["Bearer t", "Bearer t11", "Bearer T1"] {
        assert!(a.authenticate(Some(h)).is_err(), "{h}");
    }
}

// ---------------------------------------------------------------------------
// HTTP handler with a recording mock service
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<(Caller, CypherCall)>>,
    fail_with: Mutex<Option<BambooError>>,
}

#[async_trait]
impl QueryService for Mock {
    async fn execute(
        &self,
        caller: &Caller,
        call: CypherCall,
    ) -> bamboo_core::Result<GatewayResponse> {
        self.calls.lock().unwrap().push((caller.clone(), call));
        if let Some(e) = self.fail_with.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(resp(&["x"], vec![vec![json!(1)]], "part-01"))
    }

    async fn health(&self) -> HealthInfo {
        HealthInfo {
            status: "ok".into(),
            role: "mock".into(),
            partitions: vec!["part-01".into()],
        }
    }
}

struct Harness {
    mock: Arc<Mock>,
    metrics: Arc<Metrics>,
    router: axum::Router,
}

fn harness(cfg: GatewayConfig) -> Harness {
    let mock = Arc::new(Mock::default());
    let metrics = Arc::new(Metrics::default());
    let router = app(AppState {
        svc: mock.clone(),
        auth: Arc::new(Authenticator::from_config(&cfg)),
        metrics: metrics.clone(),
        embedder: None,
        oauth: None,
        oidc: None,
        info: Default::default(),
    });
    Harness {
        mock,
        metrics,
        router,
    }
}

impl Harness {
    async fn send(&self, req: Request<Body>) -> (StatusCode, J) {
        let r = self.router.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| J::String(String::from_utf8_lossy(&bytes).into()));
        (status, body)
    }

    async fn post(&self, body: J, headers: &[(&str, &str)]) -> (StatusCode, J) {
        let mut b = Request::post("/v1/cypher").header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        self.send(b.body(Body::from(body.to_string())).unwrap())
            .await
    }

    fn last_call(&self) -> (Caller, CypherCall) {
        self.mock.calls.lock().unwrap().last().cloned().unwrap()
    }

    fn call_count(&self) -> usize {
        self.mock.calls.lock().unwrap().len()
    }
}

#[tokio::test]
async fn cypher_request_fields_reach_the_service() {
    let h = harness(GatewayConfig::default());
    let (status, body) = h
        .post(
            json!({
                "query": "MATCH (n) RETURN n",
                "params": {"a": 1},
                "partitions": ["p2"],
                "partition": "p1",
                "idempotency_key": "body-key",
                "temporal": "current",
                "min_seq": 7
            }),
            &[("idempotency-key", "header-key")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["columns"], json!(["x"]));
    assert_eq!(body["rows"], json!([[1]]));
    assert_eq!(
        body["partitions"],
        json!([{"partition": "part-01", "seq": 3}])
    );
    let (caller, call) = h.last_call();
    assert_eq!(caller.scope.principal, "local");
    assert_eq!(call.query, "MATCH (n) RETURN n");
    assert_eq!(call.params["a"], Value::Int(1));
    assert_eq!(call.partitions, vec!["p2", "p1"]);
    assert_eq!(
        call.idempotency_key.as_deref(),
        Some("body-key"),
        "body wins"
    );
    assert_eq!(call.temporal, TemporalFilter::Current);
    assert_eq!(call.min_seq, 7);
}

#[tokio::test]
async fn idempotency_key_header_and_as_of_shorthand() {
    let h = harness(GatewayConfig::default());
    let (status, _) = h
        .post(
            json!({"query": "RETURN 1", "as_of": "2026-01-01T00:00:00Z", "temporal": "current"}),
            &[("Idempotency-Key", "hdr")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, call) = h.last_call();
    assert_eq!(call.idempotency_key.as_deref(), Some("hdr"));
    assert_eq!(
        call.temporal,
        TemporalFilter::AsOf(parse_rfc3339("2026-01-01T00:00:00Z").unwrap()),
        "as_of takes precedence over temporal"
    );
    // Defaults.
    h.post(json!({"query": "RETURN 1"}), &[]).await;
    let (_, call) = h.last_call();
    assert_eq!(call.temporal, TemporalFilter::All);
    assert!(call.params.is_empty() && call.partitions.is_empty());
    assert_eq!((call.idempotency_key, call.min_seq), (None, 0));
}

#[tokio::test]
async fn malformed_requests_are_400_and_never_reach_the_service() {
    let h = harness(GatewayConfig::default());
    for body in [
        json!({}),
        json!({"query": 1}),
        json!({"query": "RETURN 1", "unknown": true}),
        json!({"query": "RETURN 1", "min_seq": -1}),
        json!({"query": "RETURN 1", "params": [1]}),
        json!({"query": "RETURN 1", "temporal": "yesterday"}),
        json!({"query": "RETURN 1", "as_of": "nope"}),
        json!([1]),
    ] {
        let (status, err) = h.post(body.clone(), &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {err}");
        assert_eq!(err["error"]["retryable"], json!(false), "{body}");
        assert!(err["error"]["code"].is_string(), "{err}");
    }
    let (status, err) = h
        .send(
            Request::post("/v1/cypher")
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], json!("INVALID_ARGUMENT"));
    assert_eq!(h.call_count(), 0);
}

#[tokio::test]
async fn authentication_is_enforced_before_the_service() {
    let h = harness(GatewayConfig {
        allow_anonymous: false,
        tokens: vec![token("s3cret", "agent")],
        ..GatewayConfig::default()
    });
    for auth in [None, Some("Bearer wrong"), Some("Basic s3cret")] {
        let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", *a)).collect();
        let (status, err) = h.post(json!({"query": "RETURN 1"}), &headers).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}");
        assert_eq!(err["error"]["code"], json!("UNAUTHENTICATED"));
    }
    assert_eq!(h.call_count(), 0);
    let (status, _) = h
        .post(
            json!({"query": "RETURN 1"}),
            &[("authorization", "Bearer s3cret")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.last_call().0.scope.principal, "agent");
}

#[tokio::test]
async fn service_errors_become_structured_responses() {
    let h = harness(GatewayConfig::default());
    for e in every_error() {
        *h.mock.fail_with.lock().unwrap() = Some(e.clone());
        let (status, body) = h.post(json!({"query": "RETURN 1"}), &[]).await;
        assert_eq!(status, status_of(&e), "{e:?}");
        assert_eq!(
            body,
            json!({"error": {
                "code": e.code(),
                "message": e.to_string(),
                "retryable": e.is_retryable(),
            }})
        );
    }
}

#[tokio::test]
async fn metrics_count_reads_writes_and_errors() {
    let h = harness(GatewayConfig::default());
    h.post(json!({"query": "MATCH (n) RETURN n"}), &[]).await;
    h.post(json!({"query": "CREATE (n)"}), &[]).await;
    *h.mock.fail_with.lock().unwrap() = Some(BambooError::Forbidden("no".into()));
    h.post(json!({"query": "MATCH (n) RETURN n"}), &[]).await;
    // Unparseable queries count as reads and still reach the service, which
    // reports the syntax error itself.
    *h.mock.fail_with.lock().unwrap() = None;
    h.post(json!({"query": "MATCH ("}), &[]).await;
    let s = h.metrics.render();
    assert!(
        s.contains("bamboo_requests_total{kind=\"read\"} 3\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_requests_total{kind=\"write\"} 1\n"),
        "{s}"
    );
    assert!(
        s.contains("bamboo_request_errors_total{code=\"FORBIDDEN\"} 1\n"),
        "{s}"
    );

    let (status, text) = h
        .send(Request::get("/v1/metrics").body(Body::empty()).unwrap())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text
        .as_str()
        .unwrap()
        .contains("# TYPE bamboo_requests_total counter"));
}

#[tokio::test]
async fn health_and_routing() {
    let h = harness(GatewayConfig::default());
    let (status, body) = h
        .send(Request::get("/v1/health").body(Body::empty()).unwrap())
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"status": "ok", "role": "mock", "partitions": ["part-01"]})
    );
    let (status, _) = h
        .send(Request::get("/v1/cypher").body(Body::empty()).unwrap())
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = h
        .send(Request::get("/v2/cypher").body(Body::empty()).unwrap())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn request_bodies_are_capped() {
    let h = harness(GatewayConfig::default());
    let huge = json!({"query": "RETURN 1", "params": {"blob": "x".repeat(9 << 20)}});
    let (status, err) = h.post(huge, &[]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(err["error"]["code"], json!("RESOURCE_LIMIT"));
    assert_eq!(err["error"]["retryable"], json!(false));
    assert_eq!(h.call_count(), 0);
}
