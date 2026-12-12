// SPDX-License-Identifier: Elastic-2.0
//! Layered configuration and `bamboo doctor`.
//!
//! Precedence, highest first: command-line flags, `BAMBOO_*` environment
//! variables, the TOML file (`--config` or `BAMBOO_CONFIG`, optional), and
//! built-in defaults. With no storage chosen anywhere, data goes to the
//! platform data folder.

use anyhow::{Context, Result};
use bamboo_core::config::{default_data_dir, BambooConfig, Exposure};
use bamboo_storage::backend::{build_object_store, BackendKind};
use std::path::PathBuf;

/// Where the configuration comes from (shared by every subcommand).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct Source {
    /// TOML config file. Optional; also read from BAMBOO_CONFIG.
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Storage connection string: file:///path, s3://bucket/prefix or
    /// r2://ACCOUNT_ID/bucket/prefix. Also BAMBOO_STORAGE_URL.
    #[arg(long, value_name = "URL")]
    pub storage: Option<String>,
}

/// User-facing listen addresses (`serve`, `gateway`, `doctor`).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct Listen {
    /// HTTP listen address (default 127.0.0.1:8080). Also BAMBOO_HTTP_LISTEN.
    #[arg(long, value_name = "ADDR")]
    pub http: Option<String>,
    /// gRPC listen address (default 127.0.0.1:9090). Also BAMBOO_GRPC_LISTEN.
    #[arg(long, value_name = "ADDR")]
    pub grpc: Option<String>,
    /// Turn anonymous access off: every request needs a bearer token
    /// (from `bamboo token create` or the config file). Also
    /// BAMBOO_REQUIRE_TOKEN=true.
    #[arg(long)]
    pub require_token: bool,
    /// PEM certificate chain: serve HTTPS. Also BAMBOO_TLS_CERT.
    #[arg(long, value_name = "PATH", requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,
    /// PEM private key for HTTPS. Also BAMBOO_TLS_KEY.
    #[arg(long, value_name = "PATH", requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,
    /// Public base URL (for sign-in links), e.g. https://memory.example.com.
    /// Also BAMBOO_PUBLIC_URL.
    #[arg(long, value_name = "URL")]
    pub public_url: Option<String>,
}

/// A loaded configuration and where its parts came from.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub cfg: BambooConfig,
    /// The config file used, if any.
    pub file: Option<PathBuf>,
    /// `BAMBOO_*` variables that were applied.
    pub env: Vec<&'static str>,
    /// Set when storage defaulted to the platform data folder.
    pub data_dir: Option<PathBuf>,
}

fn env_var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

/// Build the effective configuration (see the module docs for precedence).
pub fn load(src: &Source, listen: &Listen) -> Result<Loaded> {
    load_with(src, listen, &env_var, cfg!(target_os = "macos"))
}

/// [`load`] with an explicit environment, for tests.
pub fn load_with(
    src: &Source,
    listen: &Listen,
    env: &dyn Fn(&str) -> Option<String>,
    macos: bool,
) -> Result<Loaded> {
    let file = src.config.clone().or_else(|| {
        env("BAMBOO_CONFIG")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    });
    let mut cfg = match &file {
        Some(p) => BambooConfig::load(p).with_context(|| format!("loading {}", p.display()))?,
        None => BambooConfig::unconfigured(),
    };
    let applied = cfg.apply_env(env)?;
    if let Some(s) = &src.storage {
        cfg.storage.url = s.clone();
    }
    if let Some(h) = &listen.http {
        cfg.gateway.http_listen = h.clone();
    }
    if let Some(g) = &listen.grpc {
        cfg.gateway.grpc_listen = g.clone();
    }
    if listen.require_token {
        cfg.gateway.allow_anonymous = false;
    }
    if let (Some(c), Some(k)) = (&listen.tls_cert, &listen.tls_key) {
        cfg.gateway.tls_cert = c.display().to_string();
        cfg.gateway.tls_key = k.display().to_string();
    }
    if let Some(u) = &listen.public_url {
        cfg.gateway.public_url = u.clone();
    }
    let mut data_dir = None;
    if cfg.storage.url.trim().is_empty() {
        let d = default_data_dir(env, macos).context(
            "no storage configured and no data folder found: pass --storage, set BAMBOO_STORAGE_URL, or set HOME/BAMBOO_DATA_DIR",
        )?;
        cfg.default_storage_to(&d);
        data_dir = Some(d);
    }
    cfg.validate()?;
    cfg.storage
        .resolve()
        .with_context(|| format!("storage `{}`", cfg.storage.redacted_url()))?;
    Ok(Loaded {
        cfg,
        file,
        env: applied,
        data_dir,
    })
}

/// One line of the `doctor` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

/// Run `bamboo doctor` and render its report. Returns `(report, healthy)`.
/// One line on how new memories are shared and flagged.
pub fn sharing_summary(e: &bamboo_core::config::EngineConfig) -> String {
    let mode = if e.organisation_mode {
        "organisation mode: new memories are company-wide by default"
    } else {
        "new memories are private by default"
    };
    let check = if e.consolidation.check_on_write {
        "contradictions flagged on write"
    } else {
        "no check on write"
    };
    let stale = match e.consolidation.stale_after_days {
        0 => "stale flag off".to_string(),
        d => format!("stale after {d} days"),
    };
    format!("{mode}; {check}; {stale}")
}

pub async fn doctor(src: &Source, listen: &Listen) -> (String, bool) {
    let mut out = String::new();
    let mut healthy = true;
    let mut line = |status: Status, what: &str, detail: &str| {
        let tag = match status {
            Status::Ok => "[ OK ]",
            Status::Warn => "[WARN]",
            Status::Fail => "[FAIL]",
        };
        if status == Status::Fail {
            healthy = false;
        }
        out.push_str(&format!("{tag} {what:<14} {detail}\n"));
    };

    let loaded = match load(src, listen) {
        Ok(l) => l,
        Err(e) => {
            line(Status::Fail, "config", &format!("{e:#}"));
            return (out, false);
        }
    };
    let cfg = &loaded.cfg;
    line(
        Status::Ok,
        "config",
        &match &loaded.file {
            Some(p) => format!("{}", p.display()),
            None => "no file (defaults)".into(),
        },
    );
    if !loaded.env.is_empty() {
        line(Status::Ok, "environment", &loaded.env.join(", "));
    }
    let storage_detail = match &loaded.data_dir {
        Some(d) => format!(
            "{} (default data folder {})",
            cfg.storage.redacted_url(),
            d.display()
        ),
        None => cfg.storage.redacted_url(),
    };
    match build_object_store(&cfg.storage) {
        Err(e) => line(Status::Fail, "storage", &format!("{storage_detail}: {e}")),
        Ok(b) => {
            let kind = match &b.kind {
                BackendKind::Memory => "in memory (data is lost on exit)".to_string(),
                BackendKind::Local { .. } => "local folder".to_string(),
                BackendKind::S3 { bucket, .. } => format!("S3-compatible bucket `{bucket}`"),
            };
            let status = if matches!(b.kind, BackendKind::Memory) {
                Status::Warn
            } else {
                Status::Ok
            };
            line(status, "storage", &format!("{storage_detail}, {kind}"));
            match bamboo_storage::conformance::preflight(&b.store).await {
                Ok(()) => line(Status::Ok, "writes", "conditional writes work"),
                Err(e) => line(Status::Fail, "writes", &e),
            }
        }
    }
    match bamboo_engine::embed::HttpEmbedder::from_config(
        &cfg.embedding,
        cfg.engine.default_vec_dims,
    ) {
        Ok(None) => line(
            Status::Ok,
            "embeddings",
            "off: recall uses keywords and the graph (set BAMBOO_EMBEDDING_URL=ollama or openai)",
        ),
        Ok(Some(e)) => {
            use bamboo_engine::embed::Embedder;
            match bamboo_engine::embed::embed_one(&e, "bamboo doctor").await {
                Ok(_) => line(Status::Ok, "embeddings", &e.describe()),
                Err(err) => line(
                    Status::Fail,
                    "embeddings",
                    &format!("{}: {err}", e.describe()),
                ),
            }
        }
        Err(err) => line(Status::Fail, "embeddings", &err.to_string()),
    }
    line(Status::Ok, "sharing", &sharing_summary(&cfg.engine));
    for (what, addr) in [
        ("HTTP", &cfg.gateway.http_listen),
        ("gRPC", &cfg.gateway.grpc_listen),
    ] {
        match tokio::net::TcpListener::bind(addr.as_str()).await {
            Ok(_) => line(Status::Ok, what, &format!("{addr} is free")),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => line(
                Status::Warn,
                what,
                &format!("{addr} is in use (is bamboo already running?)"),
            ),
            Err(e) => line(Status::Fail, what, &format!("cannot bind {addr}: {e}")),
        }
    }
    match cfg.check_exposure(Exposure::Gateway) {
        Ok(()) if cfg.gateway.allow_anonymous => line(
            Status::Ok,
            "access",
            "anonymous access, localhost only (single-user mode)",
        ),
        Ok(()) => line(
            Status::Ok,
            "access",
            &format!(
                "bearer token required ({} in the config file; `bamboo token list` shows issued ones)",
                cfg.gateway.tokens.len()
            ),
        ),
        Err(e) => line(Status::Fail, "access", &e.to_string()),
    }
    let g = &cfg.gateway;
    let exposed = !bamboo_core::config::is_loopback(&g.http_listen);
    if g.tls() {
        match bamboo_gateway::tls::load(&g.tls_cert, &g.tls_key) {
            Ok(_) => line(Status::Ok, "HTTPS", &format!("certificate {}", g.tls_cert)),
            Err(e) => line(Status::Fail, "HTTPS", &e.to_string()),
        }
    } else if exposed {
        line(
            Status::Warn,
            "HTTPS",
            &format!(
                "plain HTTP on {}: tokens travel unencrypted. Use --tls-cert/--tls-key, or a TLS proxy in front",
                g.http_listen
            ),
        );
    }
    if !g.allow_anonymous {
        let base = if g.public_url.is_empty() {
            "this server's address".to_string()
        } else {
            g.public_url.clone()
        };
        line(
            Status::Ok,
            "sign-in",
            &format!(
                "OAuth for remote MCP clients at {base}/.well-known/oauth-authorization-server"
            ),
        );
        if g.public_url.is_empty() && exposed {
            line(
                Status::Warn,
                "sign-in",
                "set --public-url (BAMBOO_PUBLIC_URL) so sign-in links use your public address",
            );
        }
    }
    (out, healthy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn sharing_summary_and_environment() {
        let env = |k: &str| match k {
            "BAMBOO_ORGANISATION_MODE" => Some("on".to_string()),
            "BAMBOO_STALE_AFTER_DAYS" => Some("90".to_string()),
            "BAMBOO_STORAGE_URL" => Some("memory://".to_string()),
            _ => None,
        };
        let l = load_with(&Source::default(), &Listen::default(), &env, false).unwrap();
        assert!(l.env.contains(&"BAMBOO_ORGANISATION_MODE"));
        assert_eq!(
            sharing_summary(&l.cfg.engine),
            "organisation mode: new memories are company-wide by default; \
             contradictions flagged on write; stale after 90 days"
        );
        let mut e = bamboo_core::config::EngineConfig::default();
        e.consolidation.check_on_write = false;
        assert_eq!(
            sharing_summary(&e),
            "new memories are private by default; no check on write; stale flag off"
        );
    }

    #[test]
    fn flags_beat_environment_beat_defaults() {
        let src = Source {
            config: None,
            storage: Some("r2://acct/flag-bucket".into()),
        };
        let listen = Listen {
            http: Some("127.0.0.1:1".into()),
            grpc: None,
            require_token: false,
            ..Listen::default()
        };
        let e = env(&[
            ("BAMBOO_STORAGE_URL", "s3://env-bucket"),
            ("BAMBOO_GRPC_LISTEN", "127.0.0.1:2"),
            ("HOME", "/home/me"),
        ]);
        let l = load_with(&src, &listen, &e, false).unwrap();
        assert_eq!(l.cfg.storage.url, "r2://acct/flag-bucket");
        assert_eq!(l.cfg.gateway.http_listen, "127.0.0.1:1");
        assert_eq!(l.cfg.gateway.grpc_listen, "127.0.0.1:2");
        assert!(l.data_dir.is_none());
        assert!(l.file.is_none());
    }

    #[test]
    fn no_storage_anywhere_uses_the_data_folder() {
        let l = load_with(
            &Source::default(),
            &Listen::default(),
            &env(&[("HOME", "/home/me")]),
            false,
        )
        .unwrap();
        assert_eq!(
            l.cfg.storage.url,
            "file:///home/me/.local/share/bamboo/data"
        );
        assert_eq!(
            l.data_dir.unwrap(),
            PathBuf::from("/home/me/.local/share/bamboo")
        );
        let mac = load_with(
            &Source::default(),
            &Listen::default(),
            &env(&[("HOME", "/Users/me")]),
            true,
        )
        .unwrap();
        assert_eq!(
            mac.cfg.storage.url,
            "file:///Users/me/Library/Application Support/bamboo/data"
        );
        let e = load_with(&Source::default(), &Listen::default(), &env(&[]), false).unwrap_err();
        assert!(format!("{e:#}").contains("--storage"), "{e:#}");
    }

    #[test]
    fn config_file_from_env_and_bad_urls_are_explained() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("b.toml");
        std::fs::write(&p, "[storage]\nurl = 's3://file-bucket'\n").unwrap();
        let e = env(&[("BAMBOO_CONFIG", p.to_str().unwrap())]);
        let l = load_with(&Source::default(), &Listen::default(), &e, false).unwrap();
        assert_eq!(l.cfg.storage.url, "s3://file-bucket");
        assert_eq!(l.file.as_deref(), Some(p.as_path()));

        let bad = Source {
            config: None,
            storage: Some("s3://k:hunter2@b?regoin=x".into()),
        };
        let err = load_with(&bad, &Listen::default(), &env(&[]), false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("regoin") && msg.contains("s3://***@b"),
            "{msg}"
        );
        assert!(!msg.contains("hunter2"), "secret leaked: {msg}");
    }

    #[tokio::test]
    async fn doctor_on_a_local_folder() {
        let dir = tempfile::tempdir().unwrap();
        let src = Source {
            config: None,
            storage: Some(format!("file://{}", dir.path().join("data").display())),
        };
        let listen = Listen {
            http: Some("127.0.0.1:0".into()),
            grpc: Some("127.0.0.1:0".into()),
            require_token: false,
            ..Listen::default()
        };
        let (report, ok) = doctor(&src, &listen).await;
        assert!(ok, "{report}");
        assert!(
            report.contains("[ OK ] storage") && report.contains("local folder"),
            "{report}"
        );
        assert!(report.contains("conditional writes work"), "{report}");
        let exposed = Listen {
            http: Some("0.0.0.0:0".into()),
            grpc: Some("127.0.0.1:0".into()),
            require_token: false,
            ..Listen::default()
        };
        let (report, ok) = doctor(&src, &exposed).await;
        assert!(!ok);
        assert!(report.contains("[FAIL] access"), "{report}");
        let locked = Listen {
            require_token: true,
            ..exposed
        };
        let (report, ok) = doctor(&src, &locked).await;
        assert!(ok, "{report}");
        assert!(report.contains("bearer token required"), "{report}");
        assert!(
            report.contains("[ OK ] embeddings") && report.contains("off"),
            "{report}"
        );
        assert!(
            report.contains("[WARN] HTTPS") && report.contains("[WARN] sign-in"),
            "{report}"
        );
    }
}
