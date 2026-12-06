// SPDX-License-Identifier: Elastic-2.0
//! Built-in HTTPS for the HTTP API (`gateway.tls_cert` / `tls_key`), and
//! mutual TLS between services (`gateway.tls_client_ca`).
//!
//! The HTTP API is the same axum app as [`crate::http::serve_http`], over
//! rustls with the aws-lc-rs provider, offering HTTP/2 and HTTP/1.1 by ALPN.
//! With a client CA it also asks clients for a certificate: one signed by
//! that CA, sent without a bearer token, acts as the principal its common
//! name maps to in `[[gateway.cert_principals]]`.
//!
//! Engine roles (`writer`, `reader`) with a certificate and a client CA
//! serve gRPC over TLS and accept only peers whose certificate the CA
//! signed; gateways reach `https://` engine endpoints with their own
//! certificate ([`client_config`], [`Connector`]).

use crate::http::{app, AppState};
use bamboo_core::error::{BambooError, Result};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
pub use tokio_rustls::rustls;
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// Most time a client gets to finish the TLS handshake.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn cfg_err(what: &str, path: &str, e: impl std::fmt::Display) -> BambooError {
    BambooError::Config(format!("{what} `{path}`: {e}"))
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn read_certs(path: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| cfg_err("cannot read TLS certificate", path, e))?
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| cfg_err("invalid TLS certificate", path, e))?;
    if certs.is_empty() {
        return Err(cfg_err(
            "no certificate found in",
            path,
            "expected -----BEGIN CERTIFICATE-----",
        ));
    }
    Ok(certs)
}

fn read_key(path: &str) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path).map_err(|e| cfg_err("cannot read TLS private key", path, e))
}

fn roots(ca_path: &str) -> Result<Arc<RootCertStore>> {
    let mut roots = RootCertStore::empty();
    for c in read_certs(ca_path)? {
        roots
            .add(c)
            .map_err(|e| cfg_err("invalid CA certificate in", ca_path, e))?;
    }
    Ok(Arc::new(roots))
}

/// Load a PEM certificate chain and private key into a server config.
pub fn load(cert_path: &str, key_path: &str) -> Result<Arc<ServerConfig>> {
    server_config(cert_path, key_path, "", false, &[b"h2", b"http/1.1"])
}

/// A server config. With `client_ca`, clients are asked for a certificate
/// signed by it: required when `require_client`, else optional.
pub fn server_config(
    cert_path: &str,
    key_path: &str,
    client_ca: &str,
    require_client: bool,
    alpn: &[&[u8]],
) -> Result<Arc<ServerConfig>> {
    let certs = read_certs(cert_path)?;
    let key = read_key(key_path)?;
    let builder = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| BambooError::Config(format!("TLS: {e}")))?;
    let builder = if client_ca.trim().is_empty() {
        builder.with_no_client_auth()
    } else {
        let v = WebPkiClientVerifier::builder_with_provider(roots(client_ca)?, provider());
        let v = if require_client {
            v
        } else {
            v.allow_unauthenticated()
        };
        builder.with_client_cert_verifier(
            v.build()
                .map_err(|e| cfg_err("cannot use client CA", client_ca, e))?,
        )
    };
    let mut cfg = builder
        .with_single_cert(certs, key)
        .map_err(|e| BambooError::Config(format!("TLS certificate and key do not match: {e}")))?;
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(Arc::new(cfg))
}

/// The client side of service TLS: trusts certificates signed by `ca` and
/// presents `cert`/`key`.
pub fn client_config(cert_path: &str, key_path: &str, ca: &str) -> Result<Arc<ClientConfig>> {
    let mut cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| BambooError::Config(format!("TLS: {e}")))?
        .with_root_certificates(roots(ca)?)
        .with_client_auth_cert(read_certs(cert_path)?, read_key(key_path)?)
        .map_err(|e| BambooError::Config(format!("TLS client certificate: {e}")))?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(cfg))
}

// ------------------------------------------------------ certificate names

/// One DER element: (tag, contents, rest).
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, b) = b.split_first()?;
    let (&first, mut b) = b.split_first()?;
    let len = if first < 0x80 {
        usize::from(first)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || b.len() < n {
            return None;
        }
        let len = b[..n]
            .iter()
            .fold(0usize, |a, &x| (a << 8) | usize::from(x));
        b = &b[n..];
        len
    };
    (b.len() >= len).then(|| (tag, &b[..len], &b[len..]))
}

/// The subject common name (OID 2.5.4.3) of a DER certificate.
pub fn common_name(cert: &[u8]) -> Option<String> {
    const SEQ: u8 = 0x30;
    let (t, cert, _) = der(cert)?;
    let (t2, tbs, _) = der(cert)?;
    if t != SEQ || t2 != SEQ {
        return None;
    }
    // version [0] (optional), serial, signature, issuer, validity, subject
    let mut rest = tbs;
    let (tag, _, r) = der(rest)?;
    if tag == 0xa0 {
        rest = r;
    }
    for _ in 0..4 {
        rest = der(rest)?.2;
    }
    let (tag, mut names, _) = der(rest)?;
    if tag != SEQ {
        return None;
    }
    let mut cn = None;
    while !names.is_empty() {
        let (_, set, r) = der(names)?;
        names = r;
        let (_, atv, _) = der(set)?;
        let (oid_tag, oid, value) = der(atv)?;
        if oid_tag == 0x06 && oid == [0x55, 0x04, 0x03] {
            let (vt, v, _) = der(value)?;
            // UTF8String, PrintableString, IA5String, T61String
            if matches!(vt, 0x0c | 0x13 | 0x16 | 0x14) {
                cn = std::str::from_utf8(v).ok().map(str::to_string);
            }
        }
    }
    cn
}

/// The verified client certificate of an HTTPS connection: its common
/// name (a request extension, read by [`crate::http`]).
#[derive(Clone, Debug)]
pub struct ClientCert(pub Option<String>);

fn peer_cn(conn: &rustls::CommonState) -> Option<String> {
    conn.peer_certificates()?
        .first()
        .and_then(|c| common_name(c.as_ref()))
}

/// Serve the HTTP app over TLS until `shutdown`, then drain open connections.
pub async fn serve_https(
    listener: tokio::net::TcpListener,
    state: AppState,
    tls: Arc<ServerConfig>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let acceptor = TlsAcceptor::from(tls);
    let router = app(state);
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let (tcp, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    continue;
                }
            },
            _ = &mut shutdown => break,
        };
        let acceptor = acceptor.clone();
        let router = router.clone();
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::debug!(%peer, "TLS handshake failed: {e}");
                    return;
                }
                Err(_) => return,
            };
            let cert = ClientCert(peer_cn(tls.get_ref().1));
            // Same as `into_make_service_with_connect_info` on plain HTTP.
            let svc = TowerToHyperService::new(
                router
                    .layer(axum::Extension(axum::extract::ConnectInfo(peer)))
                    .layer(axum::Extension(cert)),
            );
            let builder = Builder::new(TokioExecutor::new());
            let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls), svc);
            if let Err(e) = watcher.watch(conn.into_owned()).await {
                tracing::debug!(%peer, "connection ended: {e}");
            }
        });
    }
    tokio::select! {
        _ = graceful.shutdown() => {}
        _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
    }
    Ok(())
}

// ------------------------------------------------------------ gRPC over TLS

/// Who is on the other end of a TLS gRPC connection (a request extension).
#[derive(Clone, Debug)]
pub struct TlsPeer {
    pub remote: SocketAddr,
    /// The verified client certificate's common name.
    pub common_name: Option<String>,
}

/// An accepted TLS connection, as tonic's server takes it.
pub struct TlsConn {
    io: tokio_rustls::server::TlsStream<TcpStream>,
    peer: TlsPeer,
}

impl tonic::transport::server::Connected for TlsConn {
    type ConnectInfo = TlsPeer;
    fn connect_info(&self) -> TlsPeer {
        self.peer.clone()
    }
}

impl AsyncRead for TlsConn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for TlsConn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Serve `service` over TLS (gRPC, HTTP/2) until `shutdown`. Handshakes run
/// concurrently; a failed one only drops that connection.
pub async fn serve_grpc_tls(
    listener: tokio::net::TcpListener,
    service: crate::grpc::GrpcService,
    tls: Arc<ServerConfig>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let acceptor = TlsAcceptor::from(tls);
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<TlsConn>>(64);
    let accept = tokio::spawn(async move {
        loop {
            let (tcp, remote) = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    continue;
                }
            };
            let (acceptor, tx) = (acceptor.clone(), tx.clone());
            tokio::spawn(async move {
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                    Ok(Ok(io)) => {
                        let common_name = peer_cn(io.get_ref().1);
                        let peer = TlsPeer {
                            remote,
                            common_name,
                        };
                        let _ = tx.send(Ok(TlsConn { io, peer })).await;
                    }
                    Ok(Err(e)) => tracing::debug!(%remote, "TLS handshake failed: {e}"),
                    Err(_) => tracing::debug!(%remote, "TLS handshake timed out"),
                }
            });
        }
    });
    let res = tonic::transport::Server::builder()
        .add_service(service.into_server())
        .serve_with_incoming_shutdown(tokio_stream::wrappers::ReceiverStream::new(rx), shutdown)
        .await
        .map_err(|e| BambooError::Unavailable(format!("gRPC server: {e}")));
    accept.abort();
    res
}

/// Connects a tonic channel over TLS with a client certificate.
#[derive(Clone)]
pub struct Connector {
    tls: TlsConnector,
}

impl Connector {
    pub fn new(cfg: Arc<ClientConfig>) -> Self {
        Connector {
            tls: TlsConnector::from(cfg),
        }
    }
}

impl tonic::codegen::Service<tonic::codegen::http::Uri> for Connector {
    type Response = TokioIo<tokio_rustls::client::TlsStream<TcpStream>>;
    type Error = std::io::Error;
    type Future = Pin<
        Box<dyn std::future::Future<Output = std::io::Result<Self::Response>> + Send + 'static>,
    >;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: tonic::codegen::http::Uri) -> Self::Future {
        let tls = self.tls.clone();
        Box::pin(async move {
            let bad =
                |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, m.to_string());
            let host = uri
                .host()
                .ok_or_else(|| bad("endpoint has no host"))?
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            let port = uri.port_u16().unwrap_or(443);
            let name = ServerName::try_from(host.clone())
                .map_err(|_| bad("endpoint host is not a valid name"))?;
            let tcp = TcpStream::connect((host.as_str(), port)).await?;
            tcp.set_nodelay(true)?;
            Ok(TokioIo::new(tls.connect(name, tcp).await?))
        })
    }
}
