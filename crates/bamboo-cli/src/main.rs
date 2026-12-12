// SPDX-License-Identifier: Elastic-2.0
//! `bamboo` — the single unified binary (crate `bamboo-cli`).
//!
//! * `bamboo serve`       — Gateway + Writer + Reader + Compactor in one process (Tier 1)
//! * `bamboo gateway`     — stateless HTTP/2 + gRPC gateway (Tier 2)
//! * `bamboo writer`      — fenced partition writer (Tier 2)
//! * `bamboo reader`      — stateless reader (Tier 2)
//! * `bamboo compactor`   — standalone compactor + GC (Tier 2)
//! * `bamboo conformance` — 8-check storage conformance suite
//! * `bamboo inspect`     — dump decoded SlateDB keys/values
//! * `bamboo doctor`      — check configuration, storage and ports
//! * `bamboo token`       — issue, list and revoke access tokens
//! * `bamboo mcp`         — MCP server on stdio for desktop AI apps
//! * `bamboo proxy`       — add memory to an OpenAI/Anthropic app via its base URL
//! * `bamboo connect`     — register Bamboo with the AI apps on this machine
//! * `bamboo service`     — run `bamboo serve` in the background (launchd/systemd)
//!
//! A config file is optional: see [`settings`] for how flags, `BAMBOO_*`
//! environment variables, the file and defaults combine.

mod connect;
mod inspect;
mod mcp_bridge;
mod memory;
mod proxy;
mod service;
mod settings;

use anyhow::{bail, Context, Result};
use bamboo_core::config::{BambooConfig, Exposure};
use bamboo_core::error::BambooError;
use bamboo_core::model::AuditEvent;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::grpc::{bind, serve_grpc, GrpcAuth, GrpcService};
use bamboo_gateway::http::{serve_http, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::Router;
use bamboo_gateway::service::EngineService;
use bamboo_storage::audit_inbox::AuditInbox;
use bamboo_storage::backend::{build_object_store, StorageBackend};
use bamboo_storage::cache::{build_db_cache, BuiltCache};
use clap::{Parser, Subcommand};
use settings::{Listen, Source};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[derive(Parser, Debug)]
#[command(
    name = "bamboo",
    version,
    about = "Bamboo: graph memory for AI agents, running on object storage"
)]
struct Cli {
    /// Load KEY=VALUE environment variables from this file first (variables
    /// already set win). Used by `bamboo service`.
    #[arg(long, global = true, value_name = "PATH")]
    env_file: Option<std::path::PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum ServiceCmd {
    /// Install and start the service. Arguments after `--` go to `bamboo serve`.
    Install {
        /// Copy this variable's current value into the service's env file (repeatable),
        /// e.g. --env AWS_ACCESS_KEY_ID --env AWS_SECRET_ACCESS_KEY.
        #[arg(long = "env", value_name = "VAR")]
        env: Vec<String>,
        /// Write the files but do not start the service.
        #[arg(long)]
        no_start: bool,
        /// Print the unit instead of installing it.
        #[arg(long)]
        print: bool,
        /// Arguments for `bamboo serve`, e.g. -- --storage r2://ACCOUNT/bucket.
        #[arg(last = true)]
        serve_args: Vec<String>,
    },
    /// Stop the service and remove it (the env file is kept).
    Uninstall,
    /// Show whether the service is installed and running.
    Status,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Gateway + Writer + Reader + Compactor in one process (local macOS/Linux).
    Serve {
        #[command(flatten)]
        src: Source,
        #[command(flatten)]
        listen: Listen,
    },
    /// Stateless gateway: routes writes to leased writers, reads to readers.
    Gateway {
        #[command(flatten)]
        src: Source,
        #[command(flatten)]
        listen: Listen,
    },
    /// Fenced partition writer serving gRPC to gateways.
    Writer {
        #[command(flatten)]
        src: Source,
        /// Partitions to own (default: all configured).
        #[arg(long)]
        partition: Vec<String>,
        #[arg(long, default_value = "127.0.0.1:9092")]
        listen: String,
    },
    /// Stateless reader serving gRPC to gateways.
    Reader {
        #[command(flatten)]
        src: Source,
        #[arg(long)]
        partition: Vec<String>,
        #[arg(long, default_value = "127.0.0.1:9091")]
        listen: String,
    },
    /// Standalone compactor and garbage collector.
    Compactor {
        #[command(flatten)]
        src: Source,
        #[arg(long)]
        partition: Vec<String>,
        #[arg(long, default_value_t = 60)]
        gc_interval_secs: u64,
    },
    /// Validate a storage backend (local, S3, R2, SeaweedFS, RustFS).
    Conformance {
        #[command(flatten)]
        src: Source,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Dump decoded keys/values of a partition (read-only).
    Inspect {
        #[command(flatten)]
        src: Source,
        #[arg(long, default_value = "")]
        prefix: String,
        #[arg(long)]
        partition: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Check the configuration, storage access, ports and exposure.
    Doctor {
        #[command(flatten)]
        src: Source,
        #[command(flatten)]
        listen: Listen,
    },
    /// Rebuild stored vectors with the configured embedding model, after
    /// changing models or prefixes. Stop `bamboo serve` first.
    Reembed {
        #[command(flatten)]
        src: Source,
        /// Partitions to rebuild (default: all configured).
        #[arg(long)]
        partition: Vec<String>,
        /// Texts per embedding request and per atomic write.
        #[arg(long, default_value_t = bamboo_engine::reembed::DEFAULT_REEMBED_BATCH)]
        batch: usize,
        /// Remove vectors on objects with no text (they cannot be rebuilt).
        #[arg(long)]
        drop_without_text: bool,
        #[arg(long)]
        json: bool,
    },
    /// MCP server on stdin/stdout for Claude Desktop, Cursor and other apps.
    /// Forwards to a running Bamboo (`bamboo serve`).
    Mcp {
        /// Bamboo's HTTP address. Also BAMBOO_URL.
        #[arg(long, env = "BAMBOO_URL", default_value = mcp_bridge::DEFAULT_URL)]
        url: String,
        /// Bearer token from `bamboo token create`. Also BAMBOO_TOKEN.
        #[arg(long, env = "BAMBOO_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
    /// Print how an agent should use Bamboo, as a Claude skill file. Add it
    /// to an agent's instructions (AGENTS.md, CLAUDE.md, custom instructions).
    Guide {
        /// Leave out the skill front matter (name, description).
        #[arg(long)]
        plain: bool,
    },
    /// Recall memories for a question and print them as a prompt block.
    Recall {
        /// The question, in plain words.
        #[arg(required_unless_present = "hook", num_args = 1..)]
        query: Vec<String>,
        /// Bamboo's HTTP address (default http://127.0.0.1:8080). Also BAMBOO_URL.
        #[arg(long, env = "BAMBOO_URL")]
        url: Option<String>,
        /// Bearer token from `bamboo token create`. Also BAMBOO_TOKEN.
        #[arg(long, env = "BAMBOO_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Most facts to return.
        #[arg(short, long)]
        k: Option<usize>,
        /// Print the full JSON answer.
        #[arg(long, conflicts_with = "hook")]
        json: bool,
        /// Run as a Claude Code UserPromptSubmit hook: read the prompt from
        /// the hook's JSON on stdin, print nothing when no memory matches, and
        /// never fail. Without --url/--token, uses Claude Code's Bamboo entry.
        #[arg(long, conflicts_with = "query")]
        hook: bool,
    },
    /// Save one self-contained fact to memory.
    Remember {
        /// The fact, in one or two full sentences.
        text: String,
        /// A person, service or topic it concerns (repeatable).
        #[arg(long = "about", value_name = "NAME")]
        about: Vec<String>,
        /// Where it came from (a URL, ticket or pull request).
        #[arg(long)]
        source: Option<String>,
        /// private, team:<id> or company (default: private, or company
        /// when the server runs in organisation mode).
        #[arg(long)]
        visibility: Option<String>,
        /// Id of the older fact this one replaces.
        #[arg(long)]
        supersedes: Option<String>,
        /// Bamboo's HTTP address (default http://127.0.0.1:8080). Also BAMBOO_URL.
        #[arg(long, env = "BAMBOO_URL")]
        url: Option<String>,
        /// Bearer token from `bamboo token create`. Also BAMBOO_TOKEN.
        #[arg(long, env = "BAMBOO_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Print the full JSON answer.
        #[arg(long)]
        json: bool,
    },
    /// Give an existing OpenAI or Anthropic app memory: point its API base
    /// URL at this proxy (e.g. OPENAI_BASE_URL=http://127.0.0.1:8787/v1).
    Proxy {
        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:8787")]
        listen: String,
        /// Provider: `openai`, `anthropic`, or an OpenAI-compatible base URL.
        #[arg(long, default_value = "openai")]
        upstream: String,
        /// Bamboo's HTTP address. Also BAMBOO_URL.
        #[arg(long, env = "BAMBOO_URL", default_value = mcp_bridge::DEFAULT_URL)]
        memory: String,
        /// Bamboo token whose memory to use. Also BAMBOO_TOKEN.
        #[arg(long, env = "BAMBOO_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Most facts added to each request.
        #[arg(long, default_value_t = 8)]
        k: usize,
        /// Token budget for the added memory.
        #[arg(long, default_value_t = 1_200)]
        token_budget: usize,
        /// Also store each latest user message as a private memory.
        #[arg(long, conflicts_with = "suggest")]
        remember: bool,
        /// Hold each latest user message as a suggested memory instead, for
        /// the person to approve (needs suggestions turned on in Bamboo).
        #[arg(long)]
        suggest: bool,
        /// Listen on a non-loopback address (anyone who can reach it uses your memory).
        #[arg(long)]
        allow_remote: bool,
    },
    /// Connect the AI apps on this machine (Claude Desktop, Claude Code,
    /// Cursor, Windsurf, VS Code): register `bamboo mcp` in each. Claude Code
    /// also gets the Bamboo skill and a hook that recalls before every prompt.
    Connect {
        #[command(flatten)]
        src: Source,
        /// Only this app (repeatable): claude-desktop, claude-code, cursor, windsurf, vscode.
        #[arg(long = "app", value_name = "APP")]
        apps: Vec<String>,
        /// Bamboo's URL for the apps (default: from the HTTP listen address).
        #[arg(long)]
        url: Option<String>,
        /// Issue a token per app: auto (when the server requires tokens), always, never.
        #[arg(long, default_value = "auto", value_parser = ["auto", "always", "never"])]
        tokens: String,
        /// Principal the app tokens act as (default: gateway.anonymous_principal, `local`).
        #[arg(long)]
        principal: Option<String>,
        /// Team whose memory the app tokens may read (repeatable).
        #[arg(long = "team", value_name = "TEAM")]
        teams: Vec<String>,
        /// App tokens may read and publish company memory.
        #[arg(long)]
        company: bool,
        /// Show what would change without writing files or issuing tokens.
        #[arg(long)]
        dry_run: bool,
        /// Claude Code: do not add the hook that recalls before every prompt
        /// (recall then happens only when the model calls the tool).
        #[arg(long)]
        no_hook: bool,
        /// Remove Bamboo from the apps and revoke their tokens.
        #[arg(long, conflicts_with = "list")]
        remove: bool,
        /// Show which apps are installed and connected.
        #[arg(long)]
        list: bool,
    },
    /// Run `bamboo serve` in the background, started at login
    /// (launchd on macOS, a systemd user unit on Linux).
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Issue, list and revoke access tokens (stored hashed in the bucket).
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Add, list, disable and reset people who sign in with a password.
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Export the audit trail or check its hash chain.
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
}

#[derive(Subcommand, Debug)]
enum AuditCmd {
    /// Write the audit trail as NDJSON (one entry per line, oldest first).
    Export {
        #[command(flatten)]
        src: Source,
        /// Only entries at or after this time (RFC 3339).
        #[arg(long)]
        since: Option<String>,
        /// Only entries before this time (RFC 3339).
        #[arg(long)]
        until: Option<String>,
        /// Only entries by this principal.
        #[arg(long)]
        actor: Option<String>,
        /// Only entries with this action (statement, sign_in, alert, ...).
        #[arg(long)]
        action: Option<String>,
        /// The partition whose trail to export (default: the first).
        #[arg(long)]
        partition: Option<String>,
        /// Write to this file instead of stdout.
        #[arg(long, value_name = "FILE")]
        out: Option<std::path::PathBuf>,
    },
    /// Check the hash chain of every partition's trail; fails if one is broken.
    Verify {
        #[command(flatten)]
        src: Source,
        /// Check only this partition.
        #[arg(long)]
        partition: Option<String>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum UserCmd {
    /// Add a person. Prompts for the password (or reads one line from
    /// stdin with `--password-stdin`).
    Add {
        #[command(flatten)]
        src: Source,
        /// Username: the sign-in name and the principal their memory is owned by.
        name: String,
        /// admin, member, read-only or auditor.
        #[arg(long, default_value = "member", value_parser = parse_role)]
        role: bamboo_core::Role,
        /// Team the person belongs to (repeatable).
        #[arg(long = "team", value_name = "TEAM")]
        teams: Vec<String>,
        /// May read and publish `company` memory.
        #[arg(long)]
        company: bool,
        /// Name shown in the console (default: the username).
        #[arg(long)]
        display_name: Option<String>,
        /// Read the password from the first line of stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// List people.
    List {
        #[command(flatten)]
        src: Source,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Stop a person signing in, end their sessions and stop their tokens.
    Disable {
        #[command(flatten)]
        src: Source,
        name: String,
    },
    /// Let a disabled person sign in again.
    Enable {
        #[command(flatten)]
        src: Source,
        name: String,
    },
    /// Set a new password (clears a lockout and ends their sessions).
    ResetPassword {
        #[command(flatten)]
        src: Source,
        name: String,
        /// Read the password from the first line of stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Revoke every token of a person at once.
    RevokeTokens {
        #[command(flatten)]
        src: Source,
        name: String,
    },
}

fn parse_role(s: &str) -> std::result::Result<bamboo_core::Role, String> {
    bamboo_core::Role::parse(s)
        .ok_or_else(|| format!("unknown role `{s}`: use admin, member, read-only or auditor"))
}

#[derive(Subcommand, Debug)]
enum TokenCmd {
    /// Issue a token. The token is printed once, on stdout.
    Create {
        #[command(flatten)]
        src: Source,
        /// Label for the token, e.g. `claude-desktop` (unique among active tokens).
        name: String,
        /// Principal the token acts as (default: the name).
        #[arg(long)]
        principal: Option<String>,
        /// Team whose `team:<id>` memory the token may read (repeatable).
        #[arg(long = "team", value_name = "TEAM")]
        teams: Vec<String>,
        /// May read and publish `company` memory.
        #[arg(long)]
        company: bool,
        /// Administrator: bypasses visibility and may manage indexes.
        #[arg(long)]
        admin: bool,
        /// Limit the token to these partitions (repeatable; default all).
        #[arg(long = "partition", value_name = "PARTITION")]
        partitions: Vec<String>,
        /// Reads only: every write is refused.
        #[arg(long)]
        read_only: bool,
    },
    /// List tokens (active ones; `--all` includes revoked).
    List {
        #[command(flatten)]
        src: Source,
        #[arg(long)]
        all: bool,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Revoke a token by id or name. Gateways stop accepting it within 30 s.
    Revoke {
        #[command(flatten)]
        src: Source,
        id_or_name: String,
    },
}

fn load(src: &Source, listen: &Listen) -> Result<BambooConfig> {
    let l = settings::load(src, listen)?;
    match &l.data_dir {
        Some(d) => tracing::info!(
            storage = %l.cfg.storage.redacted_url(),
            "no storage configured; using the data folder {}",
            d.display()
        ),
        None => tracing::info!(storage = %l.cfg.storage.redacted_url(), "storage"),
    }
    Ok(l.cfg)
}

/// Build the object store; for remote buckets, fail fast if conditional
/// writes do not work instead of failing later at lease takeover.
async fn storage(cfg: &BambooConfig) -> Result<StorageBackend> {
    let b = build_object_store(&cfg.storage)?;
    if !b.is_local() {
        bamboo_storage::conformance::preflight(&b.store)
            .await
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("storage `{}`", cfg.storage.redacted_url()))?;
    }
    Ok(b)
}

async fn cache(cfg: &BambooConfig) -> Result<BuiltCache> {
    let c = build_db_cache(&cfg.cache.foyer).await?;
    tracing::info!(tiers = ?c.tiers, "foyer cache ready");
    Ok(c)
}

fn partitions_or_all(cfg: &BambooConfig, p: &[String]) -> Result<Vec<String>> {
    if p.is_empty() {
        return Ok(cfg.engine.partitions.clone());
    }
    for x in p {
        if !cfg.engine.partitions.contains(x) {
            bail!("partition `{x}` is not configured in engine.partitions");
        }
    }
    Ok(p.to_vec())
}

/// Shutdown channel triggered by Ctrl-C / SIGTERM.
fn shutdown_channel() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut term =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    Ok(s) => s,
                    Err(_) => {
                        let _ = tokio::signal::ctrl_c().await;
                        let _ = tx.send(true);
                        return;
                    }
                };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        tracing::info!("shutdown requested");
        let _ = tx.send(true);
    });
    rx
}

async fn on_shutdown(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn identity(endpoint: String) -> WriterIdentity {
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "host".into());
    WriterIdentity {
        holder: format!("{host}-{}-{}", std::process::id(), uuid::Uuid::now_v7()),
        endpoint,
        lease_wait: Duration::from_secs(60),
    }
}

/// Turn "the writer lease is held" into what to do about it. `now_ms` is the
/// lease clock (Unix milliseconds).
fn in_use(e: BambooError, storage: &str, now_ms: i64) -> anyhow::Error {
    match e {
        BambooError::LeaseHeld {
            partition,
            holder,
            expires_at_ms,
        } => {
            let left = (expires_at_ms - now_ms).max(0).div_euclid(1000) + 1;
            anyhow::anyhow!(
                "another Bamboo is using the memory at {storage}: `{holder}` holds partition \
                 `{partition}`. Either it is still running, or it stopped without releasing its \
                 lease, which expires in about {left} s. Stop it (`bamboo service status` shows a \
                 background service) or wait for the lease to expire, or point this one at \
                 different storage with --storage"
            )
        }
        e => e.into(),
    }
}

/// [`in_use`] at the current time.
fn in_use_now(e: BambooError, storage: &str) -> anyhow::Error {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    in_use(e, storage, now_ms)
}

type DynEmbedder = Arc<dyn bamboo_engine::embed::Embedder>;

/// `bamboo reembed`: takes each partition's writer lease, so a running
/// server must be stopped first (two writers would fence each other).
async fn reembed(
    src: Source,
    partition: Vec<String>,
    batch: usize,
    drop_without_text: bool,
    json: bool,
) -> Result<()> {
    let cfg = load(&src, &Listen::default())?;
    let Some(emb) = embedder(&cfg)? else {
        bail!("embeddings are off: set BAMBOO_EMBEDDING_URL (or [embedding] url) to the model to rebuild with");
    };
    let parts = partitions_or_all(&cfg, &partition)?;
    let backend = storage(&cfg).await?;
    let cache = cache(&cfg).await?;
    bamboo_storage::lease::ensure_catalog(&backend.store, &cfg.engine.partitions).await?;
    let mut id = identity(String::new());
    id.lease_wait = Duration::from_secs(2);
    let engine = match Engine::open_writers(backend.store.clone(), &cfg, Some(&cache), id, &parts).await {
        Ok(e) => with_embedder(e, &Some(emb.clone())),
        Err(BambooError::LeaseHeld { partition, .. }) => bail!(
            "partition `{partition}` is in use by a running Bamboo (`bamboo serve` or `bamboo writer`); \
             stop it, run `bamboo reembed`, then start it again"
        ),
        Err(e) => return Err(e.into()),
    };
    eprintln!("re-embedding with {}", emb.describe());
    let mut reports = Vec::new();
    let mut result = Ok(());
    for p in &parts {
        let Some(w) = engine.handle(p).and_then(|h| h.writer.clone()) else {
            continue;
        };
        match bamboo_engine::reembed::reembed(&w, emb.as_ref(), batch, drop_without_text).await {
            Ok(r) => reports.push(r),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    // A new model needs new cluster centres; retrain where the index is stale.
    let mut index = Vec::new();
    if result.is_ok() {
        match engine.maintain_vector_index(false).await {
            Ok(r) => index = r,
            Err(e) => result = Err(e),
        }
    }
    engine.close().await?;
    cache.cache.close().await.ok();
    result?;
    for r in index.iter().filter(|r| r.action == "built") {
        eprintln!(
            "{}: vector index retrained ({} vectors, {} clusters)",
            r.partition, r.vectors, r.nlist
        );
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        for r in &reports {
            println!(
                "{}: {} rebuilt, {} added, {} already current",
                r.partition, r.reembedded, r.added, r.current
            );
            if r.without_text > 0 {
                println!(
                    "  {} vector(s) belong to objects with no text and {}",
                    r.without_text,
                    if r.dropped > 0 {
                        "were removed"
                    } else {
                        "were left as they are; recall refuses them until they are set again \
                         or removed with --drop-without-text"
                    }
                );
            }
        }
    }
    Ok(())
}

/// The `[embedding]` client, if configured.
fn embedder(cfg: &BambooConfig) -> Result<Option<DynEmbedder>> {
    let e = bamboo_engine::embed::HttpEmbedder::from_config(
        &cfg.embedding,
        cfg.engine.default_vec_dims,
    )?;
    Ok(e.map(|e| {
        tracing::info!(
            "embeddings: {}",
            bamboo_engine::embed::Embedder::describe(&e)
        );
        Arc::new(e) as DynEmbedder
    }))
}

fn with_embedder(mut engine: Engine, e: &Option<DynEmbedder>) -> Engine {
    if let Some(e) = e {
        engine.set_embedder(e.clone());
    }
    engine
}

async fn run_front_ends(
    cfg: &BambooConfig,
    embedder: Option<DynEmbedder>,
    store: Arc<dyn bamboo_storage::object_store::ObjectStore>,
    svc: Arc<dyn bamboo_gateway::QueryService>,
    role: &str,
    started: Instant,
    rx: watch::Receiver<bool>,
) -> Result<()> {
    let auth = Arc::new(Authenticator::from_config(&cfg.gateway).with_issued_tokens(store.clone()));
    // Every front end reports each statement's effect, for bulk-delete alerts.
    let svc: Arc<dyn bamboo_gateway::QueryService> = Arc::new(bamboo_gateway::audit::Watched::new(
        svc,
        auth.audit().clone(),
    ));
    // Sign-in for remote MCP clients only matters when tokens are required.
    let oauth = (!cfg.gateway.allow_anonymous).then(|| {
        Arc::new(bamboo_gateway::oauth::OAuth::new(
            store,
            &cfg.gateway.public_url,
            cfg.gateway.tls(),
        ))
    });
    // Company sign-in sits on the same sign-in page.
    let oidc = match (&oauth, cfg.gateway.oidc.enabled()) {
        (Some(_), true) => Some(Arc::new(bamboo_gateway::oidc::Oidc::new(
            cfg.gateway.oidc.clone(),
        )?)),
        (None, true) => {
            tracing::warn!("[gateway.oidc] is ignored while anonymous access is on");
            None
        }
        _ => None,
    };
    if let Some(o) = &oidc {
        // Read the provider's configuration now, not on the first sign-in.
        let _ = o.discovery_now();
    }
    // Hourly cleanup of spent sign-in codes and never-used clients.
    let gc = oauth.as_ref().map(|o| o.spawn_gc());
    let tls = if cfg.gateway.tls() {
        // With a client CA, clients may also present a certificate (mTLS).
        Some(bamboo_gateway::tls::server_config(
            &cfg.gateway.tls_cert,
            &cfg.gateway.tls_key,
            &cfg.gateway.tls_client_ca,
            false,
            &[b"h2", b"http/1.1"],
        )?)
    } else {
        None
    };
    let metrics = Arc::new(Metrics::default());
    let (http_l, http_addr) = bind(&cfg.gateway.http_listen).await?;
    let (grpc_l, grpc_addr) = bind(&cfg.gateway.grpc_listen).await?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    // MCP and the admin console share the HTTP port; a wildcard listen
    // address becomes loopback so the printed URLs can be opened as is.
    let http_url = connect::url_for(&http_addr.to_string(), scheme == "https");
    let mcp_url = format!("{http_url}/mcp");
    let admin_url = format!("{http_url}/admin");
    let info = bamboo_gateway::admin::ServerInfo {
        storage: bamboo_gateway::admin::redact_url(&cfg.storage.url),
        http_url: http_url.clone(),
        mcp_url: mcp_url.clone(),
        admin_url: admin_url.clone(),
        embedding: embedder.as_ref().map(|e| e.describe()),
        allow_anonymous: cfg.gateway.allow_anonymous,
        anonymous_admin: cfg.gateway.allow_anonymous && cfg.gateway.anonymous_admin,
        settings: bamboo_gateway::admin::redact(&serde_json::to_value(cfg)?),
        ..bamboo_gateway::admin::ServerInfo::new(role)
    };
    let state = AppState {
        svc: svc.clone(),
        auth: auth.clone(),
        metrics: metrics.clone(),
        embedder: embedder.clone(),
        oauth,
        oidc,
        info: Arc::new(info),
    };
    let grpc = GrpcService::new(svc, GrpcAuth::Users(auth), metrics).with_embedder(embedder);
    let http_task = match tls {
        Some(t) => tokio::spawn(bamboo_gateway::tls::serve_https(
            http_l,
            state,
            t,
            on_shutdown(rx.clone()),
        )),
        None => tokio::spawn(serve_http(http_l, state, on_shutdown(rx.clone()))),
    };
    let grpc_task = tokio::spawn(serve_grpc(grpc_l, grpc, on_shutdown(rx.clone())));
    // Machine-readable readiness line (used by tests and supervisors).
    println!(
        "READY role={role} http={http_addr} grpc={grpc_addr} mcp={mcp_url} admin={admin_url} scheme={scheme} startup_ms={}",
        started.elapsed().as_millis()
    );
    tracing::info!(%http_addr, %grpc_addr, %mcp_url, %admin_url, "{role} ready");
    let (h, g) = tokio::join!(http_task, grpc_task);
    if let Some(gc) = gc {
        gc.abort();
    }
    h??;
    g??;
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    let started = Instant::now();
    match cli.cmd {
        Cmd::Serve { src, listen } => {
            let cfg = load(&src, &listen)?;
            cfg.check_exposure(Exposure::Gateway)?;
            let emb = embedder(&cfg)?;
            let backend = storage(&cfg).await?;
            let cache = cache(&cfg).await?;
            let parts = cfg.engine.partitions.clone();
            let engine = Arc::new(with_embedder(
                Engine::open_writers(
                    backend.store.clone(),
                    &cfg,
                    Some(&cache),
                    identity(String::new()),
                    &parts,
                )
                .await
                .map_err(|e| in_use_now(e, &cfg.storage.redacted_url()))?,
                &emb,
            ));
            let router = Router::new(
                Some(engine.clone()),
                Some(backend.store.clone()),
                parts,
                Vec::new(),
                String::new(),
            );
            let index = engine.spawn_vector_index();
            let consolidation = engine.spawn_consolidation();
            let audit = engine.spawn_audit(Some(AuditInbox::new(backend.store.clone())));
            let rx = shutdown_channel();
            let res = run_front_ends(
                &cfg,
                emb,
                backend.store.clone(),
                Arc::new(router),
                "serve",
                started,
                rx,
            )
            .await;
            for t in [index, consolidation, audit].into_iter().flatten() {
                t.abort();
            }
            engine.close().await?;
            cache.cache.close().await.ok();
            res
        }
        Cmd::Gateway { src, listen } => {
            let cfg = load(&src, &listen)?;
            cfg.check_exposure(Exposure::Gateway)?;
            let backend = storage(&cfg).await?;
            let router = Router::new(
                None,
                Some(backend.store.clone()),
                cfg.engine.partitions.clone(),
                cfg.gateway.reader_endpoints.clone(),
                cfg.gateway.engine_token.clone(),
            );
            let router = match service_tls(&cfg)? {
                Some(c) => router.with_tls(c),
                None => router,
            };
            run_front_ends(
                &cfg,
                embedder(&cfg)?,
                backend.store.clone(),
                Arc::new(router),
                "gateway",
                started,
                shutdown_channel(),
            )
            .await
        }
        Cmd::Writer {
            src,
            partition,
            listen,
        } => {
            let cfg = load(&src, &Listen::default())?;
            cfg.check_exposure(Exposure::EngineRole { listen: &listen })?;
            let emb = embedder(&cfg)?;
            let parts = partitions_or_all(&cfg, &partition)?;
            let backend = storage(&cfg).await?;
            let cache = cache(&cfg).await?;
            let (listener, addr) = bind(&listen).await?;
            let endpoint = advertised_endpoint(&cfg, addr)?;
            bamboo_storage::lease::ensure_catalog(&backend.store, &cfg.engine.partitions).await?;
            let engine = Arc::new(with_embedder(
                Engine::open_writers(
                    backend.store.clone(),
                    &cfg,
                    Some(&cache),
                    identity(endpoint.clone()),
                    &parts,
                )
                .await
                .map_err(|e| in_use_now(e, &cfg.storage.redacted_url()))?,
                &emb,
            ));
            let index = engine.spawn_vector_index();
            let consolidation = engine.spawn_consolidation();
            let audit = engine.spawn_audit(Some(AuditInbox::new(backend.store.clone())));
            let res = serve_engine(&cfg, engine.clone(), "writer", listener, started).await;
            for t in [index, consolidation, audit].into_iter().flatten() {
                t.abort();
            }
            res?;
            engine.close().await?;
            cache.cache.close().await.ok();
            Ok(())
        }
        Cmd::Reader {
            src,
            partition,
            listen,
        } => {
            let cfg = load(&src, &Listen::default())?;
            cfg.check_exposure(Exposure::EngineRole { listen: &listen })?;
            let emb = embedder(&cfg)?;
            let parts = partitions_or_all(&cfg, &partition)?;
            let backend = storage(&cfg).await?;
            let cache = cache(&cfg).await?;
            let (listener, _) = bind(&listen).await?;
            let engine = Arc::new(with_embedder(
                Engine::open_readers(
                    backend.store.clone(),
                    &cfg,
                    Some(&cache),
                    &parts,
                    Duration::from_secs(60),
                )
                .await?,
                &emb,
            ));
            serve_engine(&cfg, engine.clone(), "reader", listener, started).await?;
            engine.close().await?;
            cache.cache.close().await.ok();
            Ok(())
        }
        Cmd::Compactor {
            src,
            partition,
            gc_interval_secs,
        } => {
            let cfg = load(&src, &Listen::default())?;
            let parts = partitions_or_all(&cfg, &partition)?;
            let backend = storage(&cfg).await?;
            let rx = shutdown_channel();
            let mut tasks = Vec::new();
            for p in parts {
                let store = backend.store.clone();
                let rx = rx.clone();
                tasks.push(tokio::spawn(async move {
                    bamboo_engine::compactor::run_compactor_until(
                        store,
                        &p,
                        Duration::from_secs(gc_interval_secs.max(1)),
                        on_shutdown(rx),
                    )
                    .await
                }));
            }
            println!(
                "READY role=compactor startup_ms={}",
                started.elapsed().as_millis()
            );
            for t in tasks {
                t.await??;
            }
            Ok(())
        }
        Cmd::Conformance { src, json } => {
            let cfg = load(&src, &Listen::default())?;
            // No preflight here: the full suite reports each check itself.
            let backend = build_object_store(&cfg.storage)?;
            let report = bamboo_storage::conformance::run_conformance(backend.store.clone()).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.render());
            }
            if !report.passed() {
                bail!("storage backend failed conformance");
            }
            Ok(())
        }
        Cmd::Inspect {
            src,
            prefix,
            partition,
            limit,
        } => {
            let cfg = load(&src, &Listen::default())?;
            let backend = build_object_store(&cfg.storage)?;
            let p = match partition {
                Some(p) => p,
                None => cfg
                    .engine
                    .partitions
                    .first()
                    .cloned()
                    .context("no partitions configured")?,
            };
            let opts = bamboo_storage::db::DbOptions::default();
            let reader =
                bamboo_storage::db::open_reader(backend.store.clone(), &p, &opts, None).await?;
            let kv: &dyn bamboo_engine::kv::KvRead = &reader;
            let entries = kv.scan_prefix(prefix.as_bytes(), limit).await?;
            for (k, v) in &entries {
                println!("{}", inspect::describe(k, v));
            }
            eprintln!(
                "{} entr{} under `{prefix}` in {p}",
                entries.len(),
                if entries.len() == 1 { "y" } else { "ies" }
            );
            reader.close().await.ok();
            Ok(())
        }
        Cmd::Token { cmd } => token(cmd).await,
        Cmd::User { cmd } => user(cmd).await,
        Cmd::Audit { cmd } => audit(cmd).await,
        Cmd::Reembed {
            src,
            partition,
            batch,
            drop_without_text,
            json,
        } => reembed(src, partition, batch, drop_without_text, json).await,
        Cmd::Proxy {
            listen,
            upstream,
            memory,
            token,
            k,
            token_budget,
            remember,
            suggest,
            allow_remote,
        } => {
            if !bamboo_core::config::is_loopback(&listen) && !allow_remote {
                bail!(
                    "refusing to listen on `{listen}`: anyone who can reach it would use your memory. \
                     Bind to 127.0.0.1, or pass --allow-remote"
                );
            }
            let upstream = proxy::resolve_upstream(&upstream)?;
            let memory = memory.trim().trim_end_matches('/').to_string();
            let router = proxy::app(proxy::ProxyConfig {
                upstream: upstream.clone(),
                memory,
                token: token.filter(|t| !t.trim().is_empty()),
                k,
                token_budget,
                remember,
                suggest,
            })?;
            let (l, addr) = bind(&listen).await?;
            println!("READY role=proxy http={addr} upstream={upstream}");
            eprintln!(
                "Point your app's base URL at http://{addr}/v1 (it keeps using its own API key)."
            );
            let rx = shutdown_channel();
            axum::serve(l, router)
                .with_graceful_shutdown(on_shutdown(rx))
                .await?;
            Ok(())
        }
        Cmd::Connect {
            src,
            apps,
            url,
            tokens,
            principal,
            teams,
            company,
            dry_run,
            no_hook,
            remove,
            list,
        } => {
            connect_apps(ConnectArgs {
                src,
                apps,
                url,
                tokens,
                principal,
                teams,
                company,
                dry_run,
                no_hook,
                remove,
                list,
            })
            .await
        }
        Cmd::Guide { plain } => {
            use bamboo_gateway::mcp::{guide, SKILL};
            print!("{}", if plain { guide() } else { SKILL });
            Ok(())
        }
        Cmd::Recall {
            query,
            url,
            token,
            k,
            json,
            hook,
        } => {
            if hook {
                if let Some(text) = recall_hook(url, token, k).await {
                    println!("{text}");
                }
                return Ok(());
            }
            let m = memory::Memory::new(
                url.as_deref().unwrap_or(mcp_bridge::DEFAULT_URL),
                token,
                Duration::from_secs(120),
            )?;
            let answer = m.recall(&query.join(" "), k).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&answer)?);
            } else {
                println!("{}", memory::render(&answer));
            }
            Ok(())
        }
        Cmd::Remember {
            text,
            about,
            source,
            visibility,
            supersedes,
            url,
            token,
            json,
        } => {
            let m = memory::Memory::new(
                url.as_deref().unwrap_or(mcp_bridge::DEFAULT_URL),
                token,
                Duration::from_secs(120),
            )?;
            let answer = m
                .remember(&memory::remember_body(&memory::Remember {
                    text,
                    about,
                    source,
                    visibility,
                    supersedes,
                }))
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&answer)?);
            } else {
                println!("{}", memory::remembered(&answer));
            }
            Ok(())
        }
        Cmd::Service { cmd } => service_cmd(cmd),
        Cmd::Mcp { url, token } => {
            let bridge = mcp_bridge::Bridge::new(&url, token)?;
            bridge
                .run(
                    tokio::io::BufReader::new(tokio::io::stdin()),
                    tokio::io::stdout(),
                )
                .await
        }
        Cmd::Doctor { src, listen } => {
            let (report, healthy) = settings::doctor(&src, &listen).await;
            print!("{report}");
            if !healthy {
                bail!("bamboo doctor found problems (see [FAIL] lines above)");
            }
            Ok(())
        }
    }
}

/// Run a service-manager command, returning whether it succeeded.
fn run_manager(prog: &str, args: &[&str], quiet: bool) -> Result<bool> {
    let out = std::process::Command::new(prog)
        .args(args)
        .output()
        .with_context(|| format!("running `{prog}` (is it installed?)"))?;
    if !out.status.success() && !quiet {
        eprintln!(
            "`{prog} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.status.success())
}

fn user_id() -> Result<String> {
    let out = std::process::Command::new("id").arg("-u").output()?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn service_cmd(cmd: ServiceCmd) -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .context("HOME is not set")?;
    let macos = cfg!(target_os = "macos");
    let layout = service::Layout::new(&home, macos);
    match cmd {
        ServiceCmd::Install {
            env,
            no_start,
            print,
            serve_args,
        } => {
            // Catch typos now rather than in a crash-looping service.
            let mut check = vec!["bamboo".to_string(), "serve".to_string()];
            check.extend(serve_args.iter().cloned());
            if let Err(e) = Cli::try_parse_from(&check) {
                bail!("invalid arguments for `bamboo serve`: {e}");
            }
            let exe = service::stable_exe()?;
            let command = service::command(&exe, &layout.env_file, &serve_args);
            let unit = match &layout.log {
                Some(log) => service::launchd_plist(&command, log),
                None => service::systemd_unit(&command),
            };
            if print {
                print!("{unit}");
                return Ok(());
            }
            let mut vars = match std::fs::read_to_string(&layout.env_file) {
                Ok(t) => service::parse_env_file(&t)
                    .with_context(|| format!("in {}", layout.env_file.display()))?,
                Err(_) => Default::default(),
            };
            for name in &env {
                let v = std::env::var(name)
                    .with_context(|| format!("--env {name}: the variable is not set"))?;
                vars.insert(name.clone(), v);
            }
            if !layout.env_file.exists() || !env.is_empty() {
                service::write_file(&layout.env_file, &service::render_env_file(&vars), 0o600)?;
            }
            if let Some(log) = &layout.log {
                if let Some(d) = log.parent() {
                    std::fs::create_dir_all(d)?;
                }
            }
            service::write_file(&layout.unit, &unit, 0o644)?;
            println!("Installed {}", layout.unit.display());
            println!("Environment: {} (mode 0600)", layout.env_file.display());
            if no_start {
                return Ok(());
            }
            if macos {
                let target = format!("gui/{}", user_id()?);
                let _ = run_manager(
                    "launchctl",
                    &["bootout", &format!("{target}/{}", service::LABEL)],
                    true,
                );
                let plist = layout.unit.display().to_string();
                if !run_manager("launchctl", &["bootstrap", &target, &plist], false)? {
                    bail!("could not start the service; check {plist}");
                }
                println!(
                    "Started. Logs: {}",
                    layout
                        .log
                        .as_ref()
                        .map(|l| l.display().to_string())
                        .unwrap_or_default()
                );
            } else {
                run_manager("systemctl", &["--user", "daemon-reload"], false)?;
                if !run_manager(
                    "systemctl",
                    &["--user", "enable", "--now", service::UNIT],
                    false,
                )? {
                    bail!(
                        "could not start the service; see `systemctl --user status {}`",
                        service::UNIT
                    );
                }
                println!("Started. Logs: journalctl --user -u {}", service::UNIT);
                println!("To keep it running after you log out: loginctl enable-linger \"$USER\"");
            }
            Ok(())
        }
        ServiceCmd::Uninstall => {
            if macos {
                let target = format!("gui/{}/{}", user_id()?, service::LABEL);
                let _ = run_manager("launchctl", &["bootout", &target], true);
            } else {
                let _ = run_manager(
                    "systemctl",
                    &["--user", "disable", "--now", service::UNIT],
                    true,
                );
            }
            match std::fs::remove_file(&layout.unit) {
                Ok(()) => println!("Removed {}", layout.unit.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("The service was not installed.")
                }
                Err(e) => return Err(e.into()),
            }
            if !macos {
                let _ = run_manager("systemctl", &["--user", "daemon-reload"], true);
            }
            if layout.env_file.exists() {
                println!(
                    "Kept {} (delete it if you no longer need it).",
                    layout.env_file.display()
                );
            }
            Ok(())
        }
        ServiceCmd::Status => {
            if !layout.unit.exists() {
                println!("Not installed. Install with: bamboo service install");
                return Ok(());
            }
            println!("Installed: {}", layout.unit.display());
            let running = if macos {
                let target = format!("gui/{}/{}", user_id()?, service::LABEL);
                run_manager("launchctl", &["print", &target], true).unwrap_or(false)
            } else {
                run_manager(
                    "systemctl",
                    &["--user", "is-active", "--quiet", service::UNIT],
                    true,
                )
                .unwrap_or(false)
            };
            println!("Running: {}", if running { "yes" } else { "no" });
            Ok(())
        }
    }
}

/// `bamboo recall --hook`: the memory block for the prompt on stdin, or
/// `None` (no prompt, no match, or any error: a hook never blocks a prompt).
/// The URL and token come from the flags or environment, else from Claude
/// Code's Bamboo entry (written by `bamboo connect`).
async fn recall_hook(
    url: Option<String>,
    token: Option<String>,
    k: Option<usize>,
) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut input = String::new();
    tokio::io::stdin().read_to_string(&mut input).await.ok()?;
    let query = memory::hook_query(&input)?;
    let entry = std::env::var_os("HOME").and_then(|home| {
        let app = connect::App::by_id("claude-code")?;
        connect::current(&app, std::path::Path::new(&home), cfg!(target_os = "macos"))
    });
    let from_entry = |key: &str| {
        entry
            .as_ref()
            .and_then(|e| e.get("env")?.get(key)?.as_str().map(str::to_string))
    };
    let url = url
        .or_else(|| from_entry("BAMBOO_URL"))
        .unwrap_or_else(|| mcp_bridge::DEFAULT_URL.to_string());
    let token = token.or_else(|| from_entry("BAMBOO_TOKEN"));
    let m = memory::Memory::new(&url, token, memory::HOOK_TIMEOUT).ok()?;
    match m.recall(&query, k).await {
        Ok(answer) if !memory::facts(&answer).is_empty() => Some(memory::render(&answer)),
        Ok(_) => None,
        Err(e) => {
            eprintln!("bamboo recall --hook: {e:#}");
            None
        }
    }
}

/// What `bamboo connect` does with Claude Code's recall hook.
enum Hook {
    Add(connect::Pending),
    Remove(connect::Pending),
    /// Settings missing (nothing to remove) or unreadable (warned about).
    Leave,
}

fn warn(msg: String) {
    eprintln!("warning: {msg}");
}

struct ConnectArgs {
    src: Source,
    apps: Vec<String>,
    url: Option<String>,
    tokens: String,
    principal: Option<String>,
    teams: Vec<String>,
    company: bool,
    dry_run: bool,
    no_hook: bool,
    remove: bool,
    list: bool,
}

async fn connect_apps(a: ConnectArgs) -> Result<()> {
    use bamboo_storage::tokens::{NewToken, TokenStore};
    use connect::{App, APPS};
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .context("HOME is not set")?;
    let macos = cfg!(target_os = "macos");
    let chosen: Vec<App> = if a.apps.is_empty() {
        APPS.iter()
            .copied()
            .filter(|app| a.list || app.installed(&home, macos))
            .collect()
    } else {
        a.apps
            .iter()
            .map(|id| {
                App::by_id(id).with_context(|| {
                    let ids: Vec<&str> = APPS.iter().map(|x| x.id).collect();
                    format!("unknown app `{id}`; choose from {}", ids.join(", "))
                })
            })
            .collect::<Result<_>>()?
    };
    if a.list {
        println!(
            "{:<16}  {:<10}  {:<10}  CONFIG",
            "APP", "INSTALLED", "CONNECTED"
        );
        for app in &chosen {
            let (_, file) = app.paths(&home, macos);
            let yes = |b: bool| if b { "yes" } else { "no" };
            println!(
                "{:<16}  {:<10}  {:<10}  {}",
                app.id,
                yes(app.installed(&home, macos)),
                match (
                    connect::current(app, &home, macos).is_some(),
                    app.id == "claude-code" && connect::has_hook(&home),
                ) {
                    (true, true) => "yes+hook",
                    (false, true) => "hook only",
                    (mcp, false) => yes(mcp),
                },
                file.display()
            );
        }
        return Ok(());
    }
    if chosen.is_empty() {
        eprintln!(
            "No supported AI apps found. Name one with --app, or add Bamboo by hand: \
             {{\"mcpServers\": {{\"bamboo\": {{\"command\": \"bamboo\", \"args\": [\"mcp\"]}}}}}}"
        );
        return Ok(());
    }
    let cfg = load(&a.src, &Listen::default())?;
    let store =
        || -> Result<TokenStore> { Ok(TokenStore::new(build_object_store(&cfg.storage)?.store)) };
    if a.remove {
        for app in &chosen {
            if a.dry_run {
                println!("would remove Bamboo from {} and revoke its token", app.name);
                if app.id == "claude-code" {
                    println!(
                        "would remove the recall hook from {} and the skill {}",
                        connect::settings_path(&home).display(),
                        connect::skill_path(&home).display()
                    );
                }
                continue;
            }
            let mut removed = connect::remove(app, &home, macos)?;
            // Revoke before the best-effort cleanup below, so a broken
            // settings file never leaves the token active.
            let revoked = match store()?.revoke(app.id).await {
                Ok(_) => true,
                Err(bamboo_core::error::BambooError::NotFound(_)) => false,
                Err(e) => return Err(e.into()),
            };
            if app.id == "claude-code" {
                match connect::remove_hook(&home) {
                    Ok(r) => removed |= r,
                    Err(e) => warn(format!(
                        "the recall hook was not removed from {}: {e:#}",
                        connect::settings_path(&home).display()
                    )),
                }
                match connect::remove_skill(&home) {
                    Ok(r) => removed |= r,
                    Err(e) => warn(format!("the Bamboo skill was not removed: {e:#}")),
                }
            }
            println!(
                "{}: {}{}",
                app.name,
                if removed {
                    "removed"
                } else {
                    "was not connected"
                },
                if revoked { ", token revoked" } else { "" }
            );
        }
        return Ok(());
    }
    let url = a
        .url
        .clone()
        .unwrap_or_else(|| connect::url_for(&cfg.gateway.http_listen, cfg.gateway.tls()));
    let want_token = match a.tokens.as_str() {
        "always" => true,
        "never" => false,
        _ => !cfg.gateway.allow_anonymous,
    };
    let principal = a
        .principal
        .clone()
        .unwrap_or_else(|| cfg.gateway.anonymous_principal.clone());
    let exe = service::stable_exe()?;
    for app in &chosen {
        if a.dry_run {
            let entry = app.entry(&exe, &url, want_token.then_some("<new token>"));
            println!(
                "{} → {}\n{}",
                app.name,
                app.paths(&home, macos).1.display(),
                serde_json::to_string_pretty(&entry)?
            );
            if app.id == "claude-code" {
                println!("skill → {}", connect::skill_path(&home).display());
                if a.no_hook {
                    println!("no recall hook (--no-hook)");
                } else {
                    println!(
                        "UserPromptSubmit hook → {}\n{}",
                        connect::settings_path(&home).display(),
                        connect::hook_command(&exe)
                    );
                }
            }
            continue;
        }
        // Check the configs (and open their temp files) before touching
        // tokens, so a broken file never leaves the app with a revoked token.
        let pending = connect::prepare(app, &home, macos)?;
        // Claude Code's settings are checked up front too, but a broken file
        // only costs the hook: the app is still connected.
        let hook = if app.id != "claude-code" {
            Hook::Leave
        } else {
            let settings = connect::settings_path(&home);
            let prepared = if !a.no_hook || settings.is_file() {
                Some(connect::prepare_settings(&home))
            } else {
                None
            };
            match prepared {
                None => Hook::Leave,
                Some(Ok(p)) if a.no_hook => Hook::Remove(p),
                Some(Ok(p)) => Hook::Add(p),
                Some(Err(e)) => {
                    warn(format!(
                        "{}: the recall hook was {} ({e:#}). Fix {}, then run `bamboo connect --app {}{}` again.",
                        app.name,
                        if a.no_hook { "not removed" } else { "not added" },
                        settings.display(),
                        app.id,
                        if a.no_hook { " --no-hook" } else { "" }
                    ));
                    Hook::Leave
                }
            }
        };
        let token = if want_token {
            let ts = store()?;
            // Reconnecting replaces the app's previous token.
            match ts.revoke(app.id).await {
                Ok(_) | Err(bamboo_core::error::BambooError::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
            let issued = ts
                .create(NewToken {
                    name: app.id.to_string(),
                    principal: Some(principal.clone()),
                    teams: a.teams.clone(),
                    company: a.company,
                    admin: false,
                    partitions: Vec::new(),
                    read_only: false,
                    auditor: false,
                    owner: None,
                })
                .await?;
            Some(issued.token)
        } else {
            None
        };
        let file = match pending.commit(&app.entry(&exe, &url, token.as_deref())) {
            Ok(f) => f,
            Err(e) => {
                // Do not leave a new token active that is stored nowhere.
                if token.is_some() {
                    let _ = store()?.revoke(app.id).await;
                }
                return Err(e.context(format!(
                    "{} was not connected; run `bamboo connect --app {}` again",
                    app.name, app.id
                )));
            }
        };
        let with = if token.is_some() {
            format!(
                " with its own token (revoke: bamboo token revoke {})",
                app.id
            )
        } else {
            String::new()
        };
        let mut extras = String::new();
        if app.id == "claude-code" {
            // The app is connected (with a live token, if any) from here on:
            // what follows warns instead of failing.
            let mut parts = Vec::new();
            match connect::write_skill(&home, bamboo_gateway::mcp::SKILL) {
                Ok(_) => parts.push("the Bamboo skill"),
                Err(e) => warn(format!(
                    "{} is connected, but the Bamboo skill was not installed: {e:#}",
                    app.name
                )),
            }
            match hook {
                Hook::Add(p) => match p.set_hook(&connect::hook_command(&exe)) {
                    Ok(_) => parts.push("a hook that recalls before every prompt"),
                    Err(e) => warn(format!(
                        "{} is connected, but the recall hook was not added: {e:#}",
                        app.name
                    )),
                },
                Hook::Remove(p) => {
                    if let Err(e) = p.remove_hook() {
                        warn(format!("the recall hook was not removed: {e:#}"));
                    }
                }
                Hook::Leave => {}
            }
            if !parts.is_empty() {
                extras = format!(
                    "{}{}",
                    if with.is_empty() { " with " } else { ", plus " },
                    parts.join(" and ")
                );
            }
        }
        println!(
            "{}: connected{with}{extras}. Restart it to load Bamboo. ({})",
            app.name,
            file.display()
        );
    }
    eprintln!("Bamboo must be running for the apps to use it: `bamboo serve` (at {url}).");
    Ok(())
}

async fn token(cmd: TokenCmd) -> Result<()> {
    use bamboo_storage::tokens::{NewToken, TokenStore};
    let src = match &cmd {
        TokenCmd::Create { src, .. }
        | TokenCmd::List { src, .. }
        | TokenCmd::Revoke { src, .. } => src,
    };
    let cfg = load(src, &Listen::default())?;
    let os = build_object_store(&cfg.storage)?.store;
    let store = TokenStore::new(os.clone());
    match cmd {
        TokenCmd::Create {
            name,
            principal,
            teams,
            company,
            admin,
            partitions,
            read_only,
            ..
        } => {
            for p in &partitions {
                if !cfg.engine.partitions.contains(p) {
                    bail!("partition `{p}` is not configured in engine.partitions");
                }
            }
            let issued = store
                .create(NewToken {
                    name,
                    principal,
                    teams,
                    company,
                    admin,
                    partitions,
                    read_only,
                    auditor: false,
                    owner: None,
                })
                .await?;
            let r = &issued.record;
            record(
                &os,
                AuditEvent::new(CLI_ACTOR, "token_created")
                    .subject(&r.id)
                    .detail(cli_detail(bamboo_gateway::users::token_detail(r))),
            )
            .await;
            eprintln!(
                "Created token `{}` (id {}) for principal `{}`. It is shown only once; send it as `Authorization: Bearer <token>`.",
                r.name, r.id, r.principal
            );
            println!("{}", issued.token);
            Ok(())
        }
        TokenCmd::List { all, json, .. } => {
            let rows: Vec<_> = store
                .list()
                .await?
                .into_iter()
                .filter(|r| all || r.is_active())
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            println!(
                "{:<16}  {:<20}  {:<20}  {:<28}  {:<20}  STATUS",
                "ID", "NAME", "PRINCIPAL", "SCOPES", "CREATED"
            );
            for r in &rows {
                let mut scopes: Vec<String> = r.teams.iter().map(|t| format!("team:{t}")).collect();
                if r.company {
                    scopes.push("company".into());
                }
                if r.admin {
                    scopes.push("admin".into());
                }
                if r.read_only {
                    scopes.push("read-only".into());
                }
                if r.auditor {
                    scopes.push("auditor".into());
                }
                if !r.partitions.is_empty() {
                    scopes.push(format!("partitions={}", r.partitions.join(",")));
                }
                let scopes = if scopes.is_empty() {
                    "private only".to_string()
                } else {
                    scopes.join(" ")
                };
                let status = match &r.revoked_at {
                    Some(t) => format!("revoked {t}"),
                    None => "active".into(),
                };
                println!(
                    "{:<16}  {:<20}  {:<20}  {:<28}  {:<20}  {status}",
                    r.id, r.name, r.principal, scopes, r.created_at
                );
            }
            if rows.is_empty() {
                eprintln!("no tokens; create one with `bamboo token create <name>`");
            }
            Ok(())
        }
        TokenCmd::Revoke { id_or_name, .. } => {
            let r = store.revoke(&id_or_name).await?;
            record(
                &os,
                AuditEvent::new(CLI_ACTOR, "token_revoked")
                    .subject(&r.id)
                    .detail(cli_detail(bamboo_gateway::users::token_detail(&r))),
            )
            .await;
            eprintln!(
                "Revoked token `{}` (id {}); gateways stop accepting it within 30 seconds.",
                r.name, r.id
            );
            Ok(())
        }
    }
}

/// Actor of security events recorded by `bamboo token` and `bamboo user`.
const CLI_ACTOR: &str = "cli";

/// `text`, saying it was done with the CLI and by which local account.
fn cli_detail(text: String) -> String {
    match std::env::var("USER").or_else(|_| std::env::var("USERNAME")) {
        Ok(u) if !u.is_empty() => format!("{text} (bamboo CLI, local user {u})"),
        _ => format!("{text} (bamboo CLI)"),
    }
}

/// Put a security event in the bucket's audit inbox; a failure is a
/// warning, since the change itself is already made.
async fn record(os: &Arc<dyn bamboo_storage::object_store::ObjectStore>, ev: AuditEvent) {
    if let Err(e) = AuditInbox::new(os.clone()).record(&ev).await {
        warn(format!(
            "the change was made, but it could not be added to the audit trail: {e}"
        ));
    }
}

/// `bamboo audit export` and `bamboo audit verify`: read the trail through
/// readers of the bucket (no writer lease needed), as an administrator.
async fn audit(cmd: AuditCmd) -> Result<()> {
    use bamboo_gateway::audit::{export_page, ExportQuery};
    use std::io::Write;
    let (src, partition) = match &cmd {
        AuditCmd::Export { src, partition, .. } | AuditCmd::Verify { src, partition, .. } => {
            (src, partition.clone())
        }
    };
    let cfg = load(src, &Listen::default())?;
    let parts = match &partition {
        Some(p) if !cfg.engine.partitions.contains(p) => {
            bail!("partition `{p}` is not configured in engine.partitions")
        }
        Some(p) => vec![p.clone()],
        None => cfg.engine.partitions.clone(),
    };
    let backend = build_object_store(&cfg.storage)?;
    let engine = Engine::open_readers(
        backend.store.clone(),
        &cfg,
        None,
        &parts,
        Duration::from_secs(5),
    )
    .await
    .map_err(|e| anyhow::anyhow!("cannot open the audit trail: {e}"))?;
    let svc = EngineService::new(Arc::new(engine), "cli");
    let caller = bamboo_gateway::Caller {
        scope: bamboo_core::ScopeSet::admin(CLI_ACTOR),
        partitions: None,
    };
    match cmd {
        AuditCmd::Export {
            since,
            until,
            actor,
            action,
            out,
            ..
        } => {
            let q = ExportQuery {
                since,
                until,
                actor,
                action,
                partition: None,
            };
            let home = parts.first().cloned().unwrap_or_default();
            let mut w: Box<dyn Write> = match &out {
                Some(path) => Box::new(std::io::BufWriter::new(
                    std::fs::File::create(path)
                        .with_context(|| format!("cannot create {}", path.display()))?,
                )),
                None => Box::new(std::io::BufWriter::new(std::io::stdout().lock())),
            };
            let (mut after, mut n) = (Some(0u64), 0usize);
            while let Some(a) = after {
                let (rows, next) = export_page(&svc, &caller, &home, &q, a).await?;
                for r in rows {
                    serde_json::to_writer(&mut w, &serde_json::Value::Object(r))?;
                    w.write_all(b"\n")?;
                    n += 1;
                }
                after = next;
            }
            w.flush()?;
            if let Some(path) = out {
                eprintln!("Wrote {n} audit entries to {}.", path.display());
            }
            Ok(())
        }
        AuditCmd::Verify { json, .. } => {
            let mut reports = Vec::new();
            let mut broken = false;
            for p in &parts {
                let r = bamboo_gateway::QueryService::execute(
                    &svc,
                    &caller,
                    bamboo_gateway::CypherCall {
                        query: "CALL memory.auditVerify()".into(),
                        partitions: vec![p.clone()],
                        ..bamboo_gateway::CypherCall::default()
                    },
                )
                .await?;
                for row in r.rows {
                    let m: serde_json::Map<String, serde_json::Value> =
                        r.columns.iter().cloned().zip(row).collect();
                    broken |= m.get("ok") != Some(&serde_json::Value::Bool(true));
                    reports.push(m);
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&reports)?);
            } else {
                for m in &reports {
                    let get = |k: &str| m.get(k).cloned().unwrap_or(serde_json::Value::Null);
                    let text = |k: &str| match get(k) {
                        serde_json::Value::String(s) => s,
                        serde_json::Value::Null => "-".into(),
                        v => v.to_string(),
                    };
                    if get("ok") == serde_json::Value::Bool(true) {
                        println!(
                            "{}: ok, {} entries ({} chained, {} from before chaining){}; head {}",
                            text("partition"),
                            text("entries"),
                            text("verified"),
                            text("unchained"),
                            if get("starts_after_removed") == serde_json::Value::Bool(true) {
                                ", older entries removed by retention"
                            } else {
                                ""
                            },
                            text("head"),
                        );
                    } else {
                        println!(
                            "{}: BROKEN at seq {} (entry {}, {}): {}",
                            text("partition"),
                            text("broken_seq"),
                            text("broken_id"),
                            text("broken_at"),
                            text("reason"),
                        );
                    }
                }
            }
            if broken {
                bail!("the audit trail's hash chain is broken");
            }
            Ok(())
        }
    }
}

/// A new password: one line of stdin, or typed twice at a prompt.
fn read_password(from_stdin: bool) -> Result<String> {
    use std::io::{BufRead, IsTerminal};
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    if !std::io::stdin().is_terminal() {
        bail!("no terminal to ask for the password; pass it on stdin with --password-stdin");
    }
    let first = rpassword::prompt_password("Password: ")?;
    let again = rpassword::prompt_password("Repeat password: ")?;
    if first != again {
        bail!("the passwords do not match");
    }
    Ok(first)
}

async fn user(cmd: UserCmd) -> Result<()> {
    use bamboo_storage::tokens::TokenStore;
    use bamboo_storage::users::{NewUser, SessionStore, UserChange, UserStore};
    let src = match &cmd {
        UserCmd::Add { src, .. }
        | UserCmd::List { src, .. }
        | UserCmd::Disable { src, .. }
        | UserCmd::Enable { src, .. }
        | UserCmd::ResetPassword { src, .. }
        | UserCmd::RevokeTokens { src, .. } => src,
    };
    let cfg = load(src, &Listen::default())?;
    let os = build_object_store(&cfg.storage)?.store;
    let users = UserStore::new(os.clone());
    let sessions = SessionStore::new(os.clone());
    let tokens = TokenStore::new(os.clone());
    let event = |action: &str, subject: &str, detail: String| {
        AuditEvent::new(CLI_ACTOR, action)
            .subject(subject)
            .detail(cli_detail(detail))
    };
    let switch = |disabled: bool| UserChange {
        disabled: Some(disabled),
        ..UserChange::default()
    };
    match cmd {
        UserCmd::Add {
            name,
            role,
            teams,
            company,
            display_name,
            password_stdin,
            ..
        } => {
            bamboo_storage::users::validate_username(&name)?;
            if users.get(&name).await?.is_some() {
                bail!("user `{name}` already exists");
            }
            let password = read_password(password_stdin)?;
            let u = users
                .create(NewUser {
                    username: name,
                    display_name,
                    role,
                    teams,
                    company,
                    password,
                })
                .await?;
            record(
                &os,
                event(
                    "user_added",
                    &u.username,
                    bamboo_gateway::users::user_detail(&u),
                ),
            )
            .await;
            eprintln!(
                "Added `{}` ({}). They can sign in to the admin console with their username and password.",
                u.username, u.role
            );
        }
        UserCmd::List { json, .. } => {
            let list = users.list().await?;
            if json {
                let rows: Vec<_> = list.iter().map(|u| u.summary()).collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            println!(
                "{:<20}  {:<24}  {:<10}  {:<24}  STATUS",
                "USERNAME", "NAME", "ROLE", "TEAMS"
            );
            for u in &list {
                let s = u.summary();
                let mut teams = u.teams.join(",");
                if u.company {
                    teams = if teams.is_empty() {
                        "company".into()
                    } else {
                        format!("{teams},company")
                    };
                }
                let status = if u.disabled {
                    "disabled"
                } else if s.locked {
                    "locked"
                } else {
                    "active"
                };
                println!(
                    "{:<20}  {:<24}  {:<10}  {:<24}  {status}",
                    u.username,
                    u.display_name,
                    u.role.as_str(),
                    teams
                );
            }
            if list.is_empty() {
                eprintln!("no people yet; add one with `bamboo user add <name>`");
            }
        }
        UserCmd::Disable { name, .. } => {
            let before = users.get(&name).await?;
            users.change(&name, &switch(true)).await?;
            let ended = sessions.end_all(&name).await?.len();
            let what = bamboo_gateway::audit::describe_change(before.as_ref(), &switch(true));
            record(
                &os,
                event(
                    "user_changed",
                    &name,
                    format!("{what}; {ended} sessions ended"),
                ),
            )
            .await;
            eprintln!(
                "Disabled `{name}` and ended {ended} session(s). Their tokens stop working within 30 seconds."
            );
        }
        UserCmd::Enable { name, .. } => {
            let before = users.get(&name).await?;
            users.change(&name, &switch(false)).await?;
            let what = bamboo_gateway::audit::describe_change(before.as_ref(), &switch(false));
            record(&os, event("user_changed", &name, what)).await;
            eprintln!("Enabled `{name}`.");
        }
        UserCmd::ResetPassword {
            name,
            password_stdin,
            ..
        } => {
            if users.get(&name).await?.is_none() {
                bail!("no user `{name}`");
            }
            let password = read_password(password_stdin)?;
            users.set_password(&name, &password).await?;
            let ended = sessions.end_all(&name).await?.len();
            record(
                &os,
                event(
                    "password_reset",
                    &name,
                    format!("password set, lockout cleared, {ended} sessions ended"),
                ),
            )
            .await;
            eprintln!("Set a new password for `{name}` and ended {ended} session(s).");
        }
        UserCmd::RevokeTokens { name, .. } => {
            let mut n = 0;
            for t in tokens.list().await? {
                if t.is_active()
                    && (t.owner.as_deref() == Some(name.as_str()) || t.principal == name)
                {
                    let r = tokens.revoke(&t.id).await?;
                    record(
                        &os,
                        AuditEvent::new(CLI_ACTOR, "token_revoked")
                            .subject(&r.id)
                            .detail(cli_detail(bamboo_gateway::users::token_detail(&r))),
                    )
                    .await;
                    n += 1;
                }
            }
            eprintln!(
                "Revoked {n} token(s) of `{name}`; gateways stop accepting them within 30 seconds."
            );
        }
    }
    Ok(())
}

async fn serve_engine(
    cfg: &BambooConfig,
    engine: Arc<Engine>,
    role: &str,
    listener: tokio::net::TcpListener,
    started: Instant,
) -> Result<()> {
    if cfg.gateway.engine_token.is_empty() {
        // Only reachable on loopback (`check_exposure` refused anything else).
        tracing::warn!("no engine token: this {role} trusts any local caller's asserted principal");
    }
    let addr = listener.local_addr()?;
    let svc = Arc::new(EngineService::new(engine, role));
    let grpc = GrpcService::new(
        svc,
        GrpcAuth::Internal {
            engine_token: cfg.gateway.engine_token.clone(),
        },
        Arc::new(Metrics::default()),
    );
    let tls = if mutual_tls(cfg) {
        Some(bamboo_gateway::tls::server_config(
            &cfg.gateway.tls_cert,
            &cfg.gateway.tls_key,
            &cfg.gateway.tls_client_ca,
            true,
            &[b"h2"],
        )?)
    } else {
        None
    };
    println!(
        "READY role={role} grpc={addr} tls={} startup_ms={}",
        tls.is_some(),
        started.elapsed().as_millis()
    );
    match tls {
        Some(t) => {
            bamboo_gateway::tls::serve_grpc_tls(listener, grpc, t, on_shutdown(shutdown_channel()))
                .await?
        }
        None => serve_grpc(listener, grpc, on_shutdown(shutdown_channel())).await?,
    }
    Ok(())
}

/// Do services talk to each other over mutual TLS? Needs a certificate, its
/// key and the CA that signs every service's certificate.
fn mutual_tls(cfg: &BambooConfig) -> bool {
    cfg.gateway.tls() && !cfg.gateway.tls_client_ca.trim().is_empty()
}

/// The endpoint a writer records in its lease for gateways to reach it:
/// `gateway.advertise_endpoint`, or its listen address. Under mutual TLS
/// gateways check the name in the writer's certificate against that
/// endpoint, and a wildcard address such as `0.0.0.0` can be in no
/// certificate, so it must be set then.
fn advertised_endpoint(cfg: &BambooConfig, addr: std::net::SocketAddr) -> Result<String> {
    let set = cfg.gateway.advertise_endpoint.trim();
    if !set.is_empty() {
        return Ok(set.to_string());
    }
    if !mutual_tls(cfg) {
        return Ok(format!("http://{addr}"));
    }
    if addr.ip().is_unspecified() {
        bail!(
            "with mutual TLS, set gateway.advertise_endpoint (BAMBOO_ADVERTISE_ENDPOINT) to the \
             https:// address gateways use for this writer, with the name in its certificate; \
             it listens on {addr}, which no certificate can name"
        );
    }
    Ok(format!("https://{addr}"))
}

/// The gateway's side of service TLS: present its certificate to engines
/// and trust only engine certificates the CA signed.
fn service_tls(
    cfg: &BambooConfig,
) -> Result<Option<Arc<bamboo_gateway::tls::rustls::ClientConfig>>> {
    if !mutual_tls(cfg) {
        return Ok(None);
    }
    Ok(Some(bamboo_gateway::tls::client_config(
        &cfg.gateway.tls_cert,
        &cfg.gateway.tls_key,
        &cfg.gateway.tls_client_ca,
    )?))
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    // Before any thread starts, so setting variables is safe.
    if let Some(path) = &cli.env_file {
        match service::read_env_file(path) {
            Ok(vars) => {
                for (k, v) in vars {
                    std::env::set_var(k, v);
                }
            }
            Err(e) => {
                eprintln!("Error: {e:#}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,slatedb=warn,foyer=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start runtime: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(cli)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_lease_says_what_to_do() {
        let held = || BambooError::LeaseHeld {
            partition: "part-01".into(),
            holder: "laptop-4242-01a2".into(),
            expires_at_ms: 1_796_644_893_983,
        };
        let e = in_use(held(), "s3://***@team-bucket/memory", 1_796_644_581_000).to_string();
        assert!(
            e.contains("another Bamboo is using the memory at s3://***@team-bucket/memory"),
            "{e}"
        );
        assert!(
            e.contains("`laptop-4242-01a2` holds partition `part-01`"),
            "{e}"
        );
        // A crashed holder's long lease: say when it expires, not only "stop it".
        assert!(
            e.contains("stopped without releasing its lease, which expires in about 313 s"),
            "{e}"
        );
        assert!(e.contains("different storage with --storage"), "{e}");
        assert!(!e.contains("1796644893983"), "{e}");
        // An already expired lease still reads sensibly.
        let late = in_use(held(), "file:///x", 1_796_644_999_000).to_string();
        assert!(late.contains("expires in about 1 s"), "{late}");
        // Other errors pass through unchanged.
        let other = in_use(BambooError::Storage("disk full".into()), "file:///x", 0).to_string();
        assert_eq!(other, "storage error: disk full");
    }

    #[test]
    fn partitions_default_to_all_configured_and_must_exist() {
        let mut cfg = BambooConfig::in_memory();
        cfg.engine.partitions = vec!["p1".into(), "p2".into()];
        assert_eq!(partitions_or_all(&cfg, &[]).unwrap(), vec!["p1", "p2"]);
        assert_eq!(partitions_or_all(&cfg, &["p2".into()]).unwrap(), vec!["p2"]);
        let e = partitions_or_all(&cfg, &["p2".into(), "p9".into()]).unwrap_err();
        assert!(e.to_string().contains("`p9`"), "{e}");
    }

    #[test]
    fn writers_under_mutual_tls_need_a_nameable_endpoint() {
        let addr = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        let mut cfg = BambooConfig::in_memory();
        assert_eq!(
            advertised_endpoint(&cfg, addr("0.0.0.0:7000")).unwrap(),
            "http://0.0.0.0:7000"
        );
        cfg.gateway.tls_cert = "cert.pem".into();
        cfg.gateway.tls_key = "key.pem".into();
        cfg.gateway.tls_client_ca = "ca.pem".into();
        let e = advertised_endpoint(&cfg, addr("0.0.0.0:7000")).unwrap_err();
        assert!(e.to_string().contains("advertise_endpoint"), "{e}");
        assert!(advertised_endpoint(&cfg, addr("[::]:7000")).is_err());
        assert_eq!(
            advertised_endpoint(&cfg, addr("10.0.0.5:7000")).unwrap(),
            "https://10.0.0.5:7000"
        );
        cfg.gateway.advertise_endpoint = " https://writer.internal:7000 ".into();
        assert_eq!(
            advertised_endpoint(&cfg, addr("0.0.0.0:7000")).unwrap(),
            "https://writer.internal:7000"
        );
    }

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
