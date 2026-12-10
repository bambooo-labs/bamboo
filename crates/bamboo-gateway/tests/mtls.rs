// SPDX-License-Identifier: Elastic-2.0
//! Mutual TLS: engines that accept only peers their CA signed, gateways
//! that reach them with their own certificate, client certificates as
//! principals on the HTTPS API, and request quotas per team.

use bamboo_core::config::{BambooConfig, CertPrincipal, GatewayConfig, TeamQuota};
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest};
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::grpc::{GrpcAuth, GrpcService};
use bamboo_gateway::http::AppState;
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::Router;
use bamboo_gateway::service::{Caller, CypherCall, EngineService, QueryService};
use bamboo_gateway::tls;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
use serde_json::json;
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "engine-secret";

struct Ca {
    cert: rcgen::Certificate,
    key: KeyPair,
}

fn new_ca(name: &str) -> Ca {
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.distinguished_name.push(DnType::CommonName, name);
    Ca {
        cert: p.self_signed(&key).unwrap(),
        key,
    }
}

/// A certificate for `cn` (also valid for localhost) signed by `ca`, as
/// (cert.pem, key.pem) in `dir`.
fn issue(dir: &Path, ca: &Ca, cn: &str) -> (PathBuf, PathBuf) {
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    p.distinguished_name.push(DnType::OrganizationName, "Acme");
    p.distinguished_name.push(DnType::CommonName, cn);
    let cert = p.signed_by(&key, &ca.cert, &ca.key).unwrap();
    let (c, k) = (dir.join(format!("{cn}.pem")), dir.join(format!("{cn}.key")));
    std::fs::write(&c, cert.pem()).unwrap();
    std::fs::write(&k, key.serialize_pem()).unwrap();
    (c, k)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

async fn engine(store: &Arc<dyn ObjectStore>) -> Arc<Engine> {
    let c = BambooConfig::in_memory();
    Arc::new(
        Engine::open_writers(
            store.clone(),
            &c,
            None,
            WriterIdentity {
                holder: "w".into(),
                endpoint: String::new(),
                lease_wait: Duration::from_secs(5),
            },
            &c.engine.partitions,
        )
        .await
        .unwrap(),
    )
}

#[test]
fn common_names_are_read_from_certificates() {
    let dir = tempfile::tempdir().unwrap();
    let ca = new_ca("Acme CA");
    let (c, _) = issue(dir.path(), &ca, "indexer-svc");
    let pem = std::fs::read_to_string(c).unwrap();
    use rustls_pki_types::pem::PemObject;
    let der = rustls_pki_types::CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
    assert_eq!(tls::common_name(&der).as_deref(), Some("indexer-svc"));
    assert_eq!(tls::common_name(ca.cert.der()).as_deref(), Some("Acme CA"));
    assert_eq!(tls::common_name(b"\x30\x03\x02\x01"), None);
    assert_eq!(tls::common_name(&[]), None);
    for cut in [1, 10, 100, der.len() - 1] {
        let _ = tls::common_name(&der[..cut]); // never panics
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn services_talk_over_mutual_tls() {
    let dir = tempfile::tempdir().unwrap();
    let ca = new_ca("Acme services");
    let (ec, ek) = issue(dir.path(), &ca, "reader-1");
    let (gc, gk) = issue(dir.path(), &ca, "gateway-1");
    let ca_pem = dir.path().join("ca.pem");
    std::fs::write(&ca_pem, ca.cert.pem()).unwrap();

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = engine(&store).await;
    e.execute(
        &ScopeSet::admin("root"),
        QueryRequest {
            query: "CREATE (:Fact {text: 'over mutual TLS', visibility: 'company'})".into(),
            ..QueryRequest::default()
        },
    )
    .await
    .unwrap();

    // A reader that accepts only certificates the CA signed.
    let server = tls::server_config(s(&ec), s(&ek), s(&ca_pem), true, &[b"h2"]).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let grpc = GrpcService::new(
        Arc::new(EngineService::new(e.clone(), "reader")),
        GrpcAuth::Internal {
            engine_token: TOKEN.into(),
        },
        Arc::new(Metrics::default()),
    );
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let srv = tokio::spawn(tls::serve_grpc_tls(l, grpc, server, async {
        let _ = rx.await;
    }));
    let endpoint = format!("https://localhost:{port}");
    let router = |client: Option<Arc<tls::rustls::ClientConfig>>| {
        let r = Router::new(
            None,
            None,
            BambooConfig::in_memory().engine.partitions,
            vec![endpoint.clone()],
            TOKEN.into(),
        );
        match client {
            Some(c) => r.with_tls(c),
            None => r,
        }
    };
    let me = Caller {
        scope: ScopeSet::new("agent").with_company(),
        partitions: None,
    };
    let read = || CypherCall {
        query: "MATCH (f:Fact) RETURN f.text AS t".into(),
        ..CypherCall::default()
    };

    // The gateway presents its certificate and reads through the reader.
    let good = tls::client_config(s(&gc), s(&gk), s(&ca_pem)).unwrap();
    let r = router(Some(good)).execute(&me, read()).await.unwrap();
    assert_eq!(r.rows, vec![vec![json!("over mutual TLS")]]);

    // A certificate from another CA is refused, as is no TLS set up.
    let rogue = new_ca("Someone else");
    let (rc, rk) = issue(dir.path(), &rogue, "gateway-1");
    let bad = tls::client_config(s(&rc), s(&rk), s(&ca_pem)).unwrap();
    assert!(router(Some(bad)).execute(&me, read()).await.is_err());
    let err = router(None).execute(&me, read()).await.unwrap_err();
    assert!(err.to_string().contains("tls_client_ca"), "{err}");
    // A client that does not trust the reader's CA refuses it.
    let other_ca = dir.path().join("other-ca.pem");
    std::fs::write(&other_ca, rogue.cert.pem()).unwrap();
    let wary = tls::client_config(s(&gc), s(&gk), s(&other_ca)).unwrap();
    assert!(router(Some(wary)).execute(&me, read()).await.is_err());

    tx.send(()).unwrap();
    srv.await.unwrap().unwrap();
    e.close().await.unwrap();
    assert!(tls::client_config(s(&gc), s(&gk), "/nope.pem").is_err());
    assert!(tls::server_config(s(&ec), s(&ek), s(&ec), true, &[b"h2"]).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_certificates_act_as_principals_within_team_quotas() {
    let dir = tempfile::tempdir().unwrap();
    let ca = new_ca("Acme services");
    let (sc, sk) = issue(dir.path(), &ca, "memory.acme");
    let (cc, ck) = issue(dir.path(), &ca, "indexer-svc");
    let (uc, uk) = issue(dir.path(), &ca, "unmapped-svc");
    let ca_pem = dir.path().join("ca.pem");
    std::fs::write(&ca_pem, ca.cert.pem()).unwrap();

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = engine(&store).await;
    let gw = GatewayConfig {
        allow_anonymous: false,
        tls_client_ca: s(&ca_pem).into(),
        cert_principals: vec![CertPrincipal {
            common_name: "indexer-svc".into(),
            principal: "indexer".into(),
            teams: vec!["ops".into()],
            company: false,
            admin: false,
            partitions: vec![],
        }],
        team_quotas: vec![TeamQuota {
            team: "ops".into(),
            requests_per_minute: 3,
        }],
        ..GatewayConfig::default()
    };
    let st = AppState {
        svc: Arc::new(Router::new(
            Some(e.clone()),
            Some(store.clone()),
            BambooConfig::in_memory().engine.partitions,
            vec![],
            String::new(),
        )),
        auth: Arc::new(Authenticator::from_config(&gw)),
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: None,
        oidc: None,
        info: Default::default(),
    };
    let server = tls::server_config(
        s(&sc),
        s(&sk),
        &gw.tls_client_ca,
        false,
        &[b"h2", b"http/1.1"],
    )
    .unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://localhost:{}", l.local_addr().unwrap().port());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let srv = tokio::spawn(tls::serve_https(l, st, server, async {
        let _ = rx.await;
    }));

    let client = |id: Option<(&Path, &Path)>| {
        let mut b = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(ca.cert.pem().as_bytes()).unwrap())
            .no_proxy();
        if let Some((c, k)) = id {
            let mut pem = std::fs::read(c).unwrap();
            pem.extend(std::fs::read(k).unwrap());
            b = b.identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        b.build().unwrap()
    };
    let write = json!({
        "query": "CREATE (f:Fact {text: 'nightly reindex done', visibility: 'team:ops'}) RETURN f.owner AS owner",
    });

    // No certificate and no token: refused; health needs neither.
    let anon = client(None);
    let r = anon
        .post(format!("{url}/v1/cypher"))
        .json(&write)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(
        anon.get(format!("{url}/v1/health"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // Claiming a certificate in a header does nothing.
    let r = anon
        .post(format!("{url}/v1/cypher"))
        .header("x-bamboo-client-cn", "indexer-svc")
        .json(&write)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // A valid certificate that maps to no principal is not enough.
    let r = client(Some((&uc, &uk)))
        .post(format!("{url}/v1/cypher"))
        .json(&write)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // The indexer's certificate acts as `indexer` in team ops...
    let indexer = client(Some((&cc, &ck)));
    for _ in 0..3 {
        let r = indexer
            .post(format!("{url}/v1/cypher"))
            .json(&write)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["rows"][0][0], json!("indexer"), "{body}");
    }
    // ...until the team's three requests a minute are used.
    let r = indexer
        .post(format!("{url}/v1/cypher"))
        .json(&write)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);

    // A certificate from another CA fails the handshake.
    let rogue = new_ca("Someone else");
    let (rc, rk) = issue(dir.path(), &rogue, "indexer-svc");
    assert!(client(Some((&rc, &rk)))
        .get(format!("{url}/v1/health"))
        .send()
        .await
        .is_err());

    tx.send(()).unwrap();
    srv.await.unwrap().unwrap();
    e.close().await.unwrap();
}
