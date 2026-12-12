// SPDX-License-Identifier: Elastic-2.0
//! TOML configuration: storage backend, foyer cache, engine and gateway.

use crate::error::{BambooError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Root configuration document.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BambooConfig {
    /// Optional: without it the connection string comes from `--storage`,
    /// `BAMBOO_STORAGE_URL`, or the platform data folder.
    #[serde(default = "StorageConfig::unset")]
    pub storage: StorageConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub engine: EngineConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub embedding: EmbeddingConfig,
    /// `[audit]`: how long the audit trail is kept and how often security
    /// events are taken in.
    #[serde(default)]
    pub audit: AuditConfig,
}

/// `[embedding]`: turn text into vectors on the server, through any
/// OpenAI-compatible `/embeddings` endpoint (OpenAI, Ollama, LM Studio,
/// vLLM, llama.cpp). Off when `url` is empty. Vectors must have
/// `engine.default_vec_dims` dimensions.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EmbeddingConfig {
    /// Base URL (the part before `/embeddings`), or a preset: `openai`
    /// (`https://api.openai.com/v1`) or `ollama` (`http://127.0.0.1:11434/v1`).
    #[serde(default)]
    pub url: String,
    /// Model name; presets default to `text-embedding-3-small` and `embeddinggemma`.
    #[serde(default)]
    pub model: String,
    /// Ask for `engine.default_vec_dims` dimensions (models that can shorten
    /// their vectors, like OpenAI's `text-embedding-3-*`). On for `openai`.
    #[serde(default)]
    pub send_dimensions: Option<bool>,
    /// Request timeout (default 10 s).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Text put before each search query. Unset = the model's known prefix
    /// (see [`known_prefixes`]); `""` sends queries as they are.
    #[serde(default)]
    pub query_prefix: Option<String>,
    /// Text put before each stored memory. Unset = the model's known prefix.
    #[serde(default)]
    pub document_prefix: Option<String>,
    /// API key. Only ever read from `BAMBOO_EMBEDDING_API_KEY`, never from a file.
    #[serde(skip)]
    pub api_key: Option<String>,
}

/// Instruction used by BGE-style models for short search queries.
const SEARCH_INSTRUCTION: &str = "Represent this sentence for searching relevant passages: ";

/// The task prefixes a model was trained with, as `(query, document)`.
///
/// Models trained with prefixes lose accuracy without them, and servers
/// such as Ollama do not add them. Unknown models get none.
pub fn known_prefixes(model: &str) -> (&'static str, &'static str) {
    let m = model.to_ascii_lowercase();
    if m.contains("embeddinggemma") {
        ("task: search result | query: ", "title: none | text: ")
    } else if m.contains("nomic-embed-text") {
        ("search_query: ", "search_document: ")
    } else if m.contains("snowflake-arctic-embed2")
        || (m.contains("snowflake-arctic-embed") && m.contains("v2"))
    {
        // Version 2 was trained with `query: `, not the BGE instruction.
        ("query: ", "")
    } else if m.contains("e5-") && m.contains("instruct") {
        // Instruction-style E5 needs a task sentence; no safe default.
        ("", "")
    } else if m.contains("e5-") {
        ("query: ", "passage: ")
    } else if (m.contains("bge-") && m.contains("-en"))
        || m.contains("mxbai-embed-large")
        || m.contains("snowflake-arctic-embed")
    {
        (SEARCH_INSTRUCTION, "")
    } else {
        ("", "")
    }
}

impl std::fmt::Debug for EmbeddingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingConfig")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("send_dimensions", &self.send_dimensions)
            .field("timeout_ms", &self.timeout_ms)
            .field("query_prefix", &self.query_prefix)
            .field("document_prefix", &self.document_prefix)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .finish()
    }
}

/// A resolved `[embedding]` section.
#[derive(Clone, PartialEq, Eq)]
pub struct EmbeddingEndpoint {
    /// Full URL of the embeddings call (`…/embeddings`).
    pub url: String,
    pub model: String,
    pub send_dimensions: bool,
    pub timeout_ms: u64,
    /// Put before search queries.
    pub query_prefix: String,
    /// Put before stored memories.
    pub document_prefix: String,
    pub api_key: Option<String>,
}

impl EmbeddingEndpoint {
    /// A non-zero tag naming the model, vector size and document prefix.
    /// Vectors carry it, so vectors from different models are never
    /// compared. The query prefix is left out: stored vectors never see it,
    /// so changing it alone needs no re-embedding.
    pub fn model_tag(&self, dims: usize) -> u64 {
        // FNV-1a 64: stable across builds and platforms.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for part in [
            "bamboo-vector-v1",
            self.model.as_str(),
            &dims.to_string(),
            self.document_prefix.as_str(),
        ] {
            for b in part.bytes().chain(std::iter::once(0)) {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        h.max(1)
    }
}

impl std::fmt::Debug for EmbeddingEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingEndpoint")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("send_dimensions", &self.send_dimensions)
            .field("timeout_ms", &self.timeout_ms)
            .field("query_prefix", &self.query_prefix)
            .field("document_prefix", &self.document_prefix)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .finish()
    }
}

/// Default embedding request timeout.
pub const DEFAULT_EMBEDDING_TIMEOUT_MS: u64 = 10_000;

impl EmbeddingConfig {
    pub fn enabled(&self) -> bool {
        !self.url.trim().is_empty()
    }

    /// Expand presets and check the section. `Ok(None)` when off.
    pub fn resolve(&self) -> Result<Option<EmbeddingEndpoint>> {
        let url = self.url.trim();
        if url.is_empty() {
            return Ok(None);
        }
        let (base, model, dims) = match url.to_ascii_lowercase().as_str() {
            "openai" => ("https://api.openai.com/v1", "text-embedding-3-small", true),
            "ollama" => ("http://127.0.0.1:11434/v1", "embeddinggemma", false),
            _ => (url, "", false),
        };
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(BambooError::Config(format!(
                "embedding.url must be `openai`, `ollama` or an http(s):// URL, got `{url}`"
            )));
        }
        let model = match self.model.trim() {
            "" if model.is_empty() => return Err(BambooError::Config(
                "embedding.model is required with a custom embedding.url (BAMBOO_EMBEDDING_MODEL)"
                    .into(),
            )),
            "" => model.to_string(),
            m => m.to_string(),
        };
        let base = base.trim_end_matches('/');
        let url = if base.ends_with("/embeddings") {
            base.to_string()
        } else {
            format!("{base}/embeddings")
        };
        let (qp, dp) = known_prefixes(&model);
        Ok(Some(EmbeddingEndpoint {
            url,
            query_prefix: self.query_prefix.clone().unwrap_or_else(|| qp.to_string()),
            document_prefix: self
                .document_prefix
                .clone()
                .unwrap_or_else(|| dp.to_string()),
            model,
            send_dimensions: self.send_dimensions.unwrap_or(dims),
            timeout_ms: self
                .timeout_ms
                .filter(|t| *t > 0)
                .unwrap_or(DEFAULT_EMBEDDING_TIMEOUT_MS),
            api_key: self.api_key.clone().filter(|k| !k.is_empty()),
        }))
    }
}

impl BambooConfig {
    pub fn from_toml_str(s: &str) -> Result<Self> {
        let cfg: BambooConfig =
            toml::from_str(s).map_err(|e| BambooError::Config(format!("invalid TOML: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        let s = std::fs::read_to_string(p)
            .map_err(|e| BambooError::Config(format!("cannot read {}: {e}", p.display())))?;
        Self::from_toml_str(&s)
    }

    /// In-memory configuration for tests.
    pub fn in_memory() -> Self {
        BambooConfig {
            storage: StorageConfig {
                url: "memory://".into(),
                ..StorageConfig::default()
            },
            ..BambooConfig::default()
        }
    }

    /// Defaults with no storage chosen yet (the starting point when no
    /// config file is given). Unlike `Default`, storage is not `memory://`.
    pub fn unconfigured() -> Self {
        BambooConfig {
            storage: StorageConfig::unset(),
            ..BambooConfig::default()
        }
    }

    /// Overlay `BAMBOO_*` environment variables (see [`ENV_VARS`]).
    /// `get` is the environment lookup, so this stays free of I/O.
    /// Returns the names of the variables that were applied.
    pub fn apply_env(&mut self, get: &dyn Fn(&str) -> Option<String>) -> Result<Vec<&'static str>> {
        let mut applied = Vec::new();
        let mut take = |name: &'static str| -> Option<String> {
            let v = get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            if v.is_some() {
                applied.push(name);
            }
            v
        };
        if let Some(v) = take("BAMBOO_STORAGE_URL") {
            self.storage.url = v;
        }
        if let Some(v) = take("BAMBOO_HTTP_LISTEN") {
            self.gateway.http_listen = v;
        }
        if let Some(v) = take("BAMBOO_GRPC_LISTEN") {
            self.gateway.grpc_listen = v;
        }
        if let Some(v) = take("BAMBOO_ENGINE_TOKEN") {
            self.gateway.engine_token = v;
        }
        if let Some(v) = take("BAMBOO_ADVERTISE_ENDPOINT") {
            self.gateway.advertise_endpoint = v;
        }
        if let Some(v) = take("BAMBOO_PARTITIONS") {
            self.engine.partitions = v
                .split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
        }
        if let Some(v) = take("BAMBOO_TLS_CERT") {
            self.gateway.tls_cert = v;
        }
        if let Some(v) = take("BAMBOO_TLS_KEY") {
            self.gateway.tls_key = v;
        }
        if let Some(v) = take("BAMBOO_PUBLIC_URL") {
            self.gateway.public_url = v;
        }
        if let Some(v) = take("BAMBOO_OIDC_ISSUER") {
            self.gateway.oidc.issuer = v;
        }
        if let Some(v) = take("BAMBOO_OIDC_CLIENT_ID") {
            self.gateway.oidc.client_id = v;
        }
        if let Some(v) = take("BAMBOO_OIDC_CLIENT_SECRET") {
            self.gateway.oidc.client_secret = v;
        }
        if let Some(v) = take("BAMBOO_ALERTS_WEBHOOK_URL") {
            self.gateway.alerts.webhook_url = v;
        }
        if let Some(v) = take("BAMBOO_EMBEDDING_URL") {
            self.embedding.url = v;
        }
        if let Some(v) = take("BAMBOO_EMBEDDING_MODEL") {
            self.embedding.model = v;
        }
        if let Some(v) = take("BAMBOO_EMBEDDING_API_KEY") {
            self.embedding.api_key = Some(v);
        }
        if let Some(v) = take("BAMBOO_EMBEDDING_QUERY_PREFIX") {
            self.embedding.query_prefix = Some(env_prefix(&v));
        }
        if let Some(v) = take("BAMBOO_EMBEDDING_DOCUMENT_PREFIX") {
            self.embedding.document_prefix = Some(env_prefix(&v));
        }
        if let Some(v) = take("BAMBOO_VECTOR_DIMS") {
            self.engine.default_vec_dims = v.parse().map_err(|_| {
                BambooError::Config(format!(
                    "BAMBOO_VECTOR_DIMS must be a whole number, got `{v}`"
                ))
            })?;
        }
        if let Some(v) = take("BAMBOO_REQUIRE_TOKEN") {
            self.gateway.allow_anonymous = !parse_bool("BAMBOO_REQUIRE_TOKEN", &v)?;
        }
        if let Some(v) = take("BAMBOO_SUGGESTIONS") {
            self.engine.suggestions.enabled = parse_bool("BAMBOO_SUGGESTIONS", &v)?;
        }
        if let Some(v) = take("BAMBOO_ORGANISATION_MODE") {
            self.engine.organisation_mode = parse_bool("BAMBOO_ORGANISATION_MODE", &v)?;
        }
        if let Some(v) = take("BAMBOO_STALE_AFTER_DAYS") {
            self.engine.consolidation.stale_after_days = v.parse().map_err(|_| {
                BambooError::Config(format!(
                    "BAMBOO_STALE_AFTER_DAYS must be a whole number of days, got `{v}`"
                ))
            })?;
        }
        let cache_gb = take("BAMBOO_CACHE_GB");
        if let Some(dir) = take("BAMBOO_CACHE_DIR") {
            self.cache.foyer.nvme_path = Some(dir);
            if self.cache.foyer.nvme_capacity_bytes() == 0 && cache_gb.is_none() {
                self.cache.foyer.nvme_capacity_gb = DEFAULT_CACHE_GB;
            }
        }
        if let Some(gb) = cache_gb {
            self.cache.foyer.nvme_capacity_gb = gb.parse().map_err(|_| {
                BambooError::Config(format!(
                    "BAMBOO_CACHE_GB must be a whole number, got `{gb}`"
                ))
            })?;
            self.cache.foyer.nvme_capacity_mb = 0;
        }
        Ok(applied)
    }

    /// Fill in local storage under `data_dir` when no connection string was
    /// given anywhere. Returns `true` if it did.
    pub fn default_storage_to(&mut self, data_dir: &Path) -> bool {
        if !self.storage.url.trim().is_empty() {
            return false;
        }
        self.storage.url = format!("file://{}", data_dir.join("data").display());
        true
    }

    /// Refuse configurations that would expose memory to the network
    /// without authentication.
    ///
    /// * `serve` / `gateway`: anonymous access is only allowed when both the
    ///   HTTP and gRPC listeners are on loopback, unless
    ///   `gateway.allow_anonymous_remote` is set.
    /// * `writer` / `reader` on a non-loopback `listen` address must have an
    ///   engine token, since they trust the principal a gateway asserts.
    pub fn check_exposure(&self, role: Exposure<'_>) -> Result<()> {
        match role {
            Exposure::Gateway => {
                let g = &self.gateway;
                if !g.allow_anonymous || g.allow_anonymous_remote {
                    return Ok(());
                }
                for (what, addr) in [("HTTP", &g.http_listen), ("gRPC", &g.grpc_listen)] {
                    if !is_loopback(addr) {
                        return Err(BambooError::Config(format!(
                            "refusing to start: anonymous access is on and the {what} listener `{addr}` is reachable from other machines. \
                             Add [[gateway.tokens]] and set gateway.allow_anonymous = false, bind to 127.0.0.1, \
                             or set gateway.allow_anonymous_remote = true if this is intended"
                        )));
                    }
                }
                Ok(())
            }
            Exposure::EngineRole { listen } => {
                if self.gateway.engine_token.is_empty() && !is_loopback(listen) {
                    return Err(BambooError::Config(format!(
                        "refusing to start: `{listen}` is reachable from other machines but no engine token is set. \
                         Set BAMBOO_ENGINE_TOKEN (or gateway.engine_token) to the secret your gateways use"
                    )));
                }
                Ok(())
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.embedding.resolve()?;
        let g = &self.gateway;
        if g.tls_cert.trim().is_empty() != g.tls_key.trim().is_empty() {
            return Err(BambooError::Config(
                "HTTPS needs both gateway.tls_cert and gateway.tls_key (BAMBOO_TLS_CERT, BAMBOO_TLS_KEY)"
                    .into(),
            ));
        }
        let p = g.public_url.trim();
        if !p.is_empty() && !(p.starts_with("https://") || p.starts_with("http://")) {
            return Err(BambooError::Config(format!(
                "gateway.public_url must start with https:// or http://, got `{p}`"
            )));
        }
        let o = &g.oidc;
        if o.enabled() {
            let i = o.issuer.trim();
            let loopback = ["http://localhost", "http://127.0.0.1", "http://[::1]"]
                .iter()
                .any(|l| {
                    i.strip_prefix(l)
                        .is_some_and(|r| r.is_empty() || r.starts_with([':', '/']))
                });
            if !(i.starts_with("https://") || loopback) {
                return Err(BambooError::Config(format!(
                    "gateway.oidc.issuer must be an https:// URL, got `{i}`"
                )));
            }
            if o.client_id.trim().is_empty() {
                return Err(BambooError::Config(
                    "company sign-in needs gateway.oidc.client_id (BAMBOO_OIDC_CLIENT_ID)".into(),
                ));
            }
            if o.principal_claim.trim().is_empty()
                || !o.scopes.split_whitespace().any(|s| s == "openid")
            {
                return Err(BambooError::Config(
                    "gateway.oidc needs a principal_claim, and scopes must include `openid`".into(),
                ));
            }
        }
        if !g.tls_client_ca.trim().is_empty() && !g.tls() {
            return Err(BambooError::Config(
                "gateway.tls_client_ca needs HTTPS (gateway.tls_cert and tls_key)".into(),
            ));
        }
        for c in &g.cert_principals {
            if c.common_name.trim().is_empty() || c.principal.trim().is_empty() {
                return Err(BambooError::Config(
                    "each gateway.cert_principals entry needs a common_name and a principal".into(),
                ));
            }
        }
        for q in &g.team_quotas {
            if q.team.trim().is_empty() || q.requests_per_minute == 0 {
                return Err(BambooError::Config(format!(
                    "gateway.team_quotas: `{}` needs a team name and requests_per_minute above 0",
                    q.team
                )));
            }
        }
        g.alerts.validate()?;
        if self.engine.partitions.is_empty() {
            return Err(BambooError::Config(
                "engine.partitions must not be empty".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.engine.partitions {
            crate::keys::validate_token("partition", p)
                .map_err(|e| BambooError::Config(e.to_string()))?;
            if !seen.insert(p) {
                return Err(BambooError::Config(format!(
                    "partition `{p}` is listed more than once"
                )));
            }
            if p.starts_with('_') {
                return Err(BambooError::Config(format!(
                    "partition `{p}` must not start with `_` (reserved for _catalog)"
                )));
            }
        }
        if self.engine.default_vec_dims == 0 || self.engine.default_vec_dims > 8192 {
            return Err(BambooError::Config(
                "engine.default_vec_dims must be 1..=8192".into(),
            ));
        }
        if self.engine.lease_ttl_ms == 0 {
            return Err(BambooError::Config(
                "engine.lease_ttl_ms must be > 0 (a zero TTL expires every lease at once)".into(),
            ));
        }
        let vi = &self.engine.vector_index;
        if vi.probe_dims > self.engine.default_vec_dims {
            return Err(BambooError::Config(format!(
                "engine.vector_index.probe_dims must be 0 (all) or at most default_vec_dims ({})",
                self.engine.default_vec_dims
            )));
        }
        if vi.nprobe > 65_536 || vi.train_sample == 0 || vi.check_secs == 0 {
            return Err(BambooError::Config(
                "engine.vector_index: nprobe must be 0..=65536, train_sample and check_secs > 0"
                    .into(),
            ));
        }
        if self.audit.inbox_poll_ms == 0 {
            return Err(BambooError::Config(
                "audit.inbox_poll_ms must be greater than 0".into(),
            ));
        }
        let co = &self.engine.consolidation;
        if !(co.similarity.is_finite() && co.similarity > 0.0 && co.similarity <= 1.0)
            || co.neighbours == 0
            || co.batch == 0
        {
            return Err(BambooError::Config(
                "engine.consolidation: similarity must be in (0, 1], neighbours and batch > 0"
                    .into(),
            ));
        }
        if !(vi.retrain_growth.is_finite() && vi.retrain_growth > 1.0) {
            return Err(BambooError::Config(
                "engine.vector_index.retrain_growth must be a number above 1".into(),
            ));
        }
        let f = &self.cache.foyer;
        // `nvme_capacity_mb` takes precedence over `_gb` (see
        // `nvme_capacity_bytes`), so either one enables the L2 tier.
        if f.nvme_capacity_bytes() > 0 && f.nvme_path.as_deref().unwrap_or("").is_empty() {
            return Err(BambooError::Config(
                "cache.foyer.nvme_path is required when nvme_capacity_gb or nvme_capacity_mb > 0"
                    .into(),
            ));
        }
        let mut tokens = std::collections::HashSet::new();
        for t in &self.gateway.tokens {
            if t.token.trim().is_empty() {
                return Err(BambooError::Config(format!(
                    "gateway token for principal `{}` is empty",
                    t.principal
                )));
            }
            if t.principal.is_empty() {
                return Err(BambooError::Config(
                    "gateway token principal is empty".into(),
                ));
            }
            // A duplicate token would silently authenticate as whichever
            // entry comes first.
            if !tokens.insert(t.token.as_str()) {
                return Err(BambooError::Config(format!(
                    "gateway token for principal `{}` duplicates another token",
                    t.principal
                )));
            }
        }
        Ok(())
    }
}

/// Disk cache size used when only `BAMBOO_CACHE_DIR` is given.
pub const DEFAULT_CACHE_GB: u64 = 10;

/// Environment variables understood by [`BambooConfig::apply_env`].
pub const ENV_VARS: [(&str, &str); 22] = [
    ("BAMBOO_CONFIG", "path of the TOML config file (optional)"),
    (
        "BAMBOO_STORAGE_URL",
        "storage connection string (file://, s3://, r2://)",
    ),
    (
        "BAMBOO_HTTP_LISTEN",
        "HTTP listen address, e.g. 127.0.0.1:8080",
    ),
    (
        "BAMBOO_GRPC_LISTEN",
        "gRPC listen address, e.g. 127.0.0.1:9090",
    ),
    (
        "BAMBOO_ENGINE_TOKEN",
        "shared secret between gateways and writer/reader roles",
    ),
    (
        "BAMBOO_ADVERTISE_ENDPOINT",
        "gRPC endpoint a writer advertises in its lease",
    ),
    ("BAMBOO_PARTITIONS", "comma-separated partition names"),
    (
        "BAMBOO_CACHE_DIR",
        "local disk cache folder (enables a 10 GB cache)",
    ),
    ("BAMBOO_CACHE_GB", "disk cache size in GB"),
    ("BAMBOO_TLS_CERT", "PEM certificate chain: serve HTTPS"),
    ("BAMBOO_TLS_KEY", "PEM private key for HTTPS"),
    (
        "BAMBOO_PUBLIC_URL",
        "public base URL, e.g. https://memory.example.com",
    ),
    (
        "BAMBOO_EMBEDDING_URL",
        "embeddings endpoint: openai, ollama, or an OpenAI-compatible base URL",
    ),
    ("BAMBOO_EMBEDDING_MODEL", "embedding model name"),
    (
        "BAMBOO_EMBEDDING_API_KEY",
        "API key for the embeddings endpoint (never stored in files)",
    ),
    (
        "BAMBOO_EMBEDDING_QUERY_PREFIX",
        "text put before search queries (default: the model's known prefix)",
    ),
    (
        "BAMBOO_EMBEDDING_DOCUMENT_PREFIX",
        "text put before stored memories (default: the model's known prefix)",
    ),
    (
        "BAMBOO_VECTOR_DIMS",
        "vector dimensions (engine.default_vec_dims, default 768)",
    ),
    (
        "BAMBOO_REQUIRE_TOKEN",
        "true turns anonymous access off: every request needs a bearer token",
    ),
    (
        "BAMBOO_SUGGESTIONS",
        "on lets AI agents suggest memories for a person to approve",
    ),
    (
        "BAMBOO_ORGANISATION_MODE",
        "on makes new memories company-wide unless the writer names a visibility",
    ),
    (
        "BAMBOO_STALE_AFTER_DAYS",
        "flag memories nobody has confirmed for this many days (0 = off)",
    ),
];

/// A prefix from the environment, where surrounding spaces are trimmed:
/// `none` turns the prefix off, anything else gets one trailing space.
fn env_prefix(v: &str) -> String {
    if v.eq_ignore_ascii_case("none") {
        String::new()
    } else {
        format!("{v} ")
    }
}

/// Parse a boolean environment value (`true/false`, `1/0`, `yes/no`, `on/off`).
fn parse_bool(name: &str, v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(BambooError::Config(format!(
            "{name} must be true or false, got `{v}`"
        ))),
    }
}

/// Which listener an exposure check is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exposure<'a> {
    /// `serve` or `gateway`: user-facing HTTP and gRPC.
    Gateway,
    /// `writer` or `reader`: internal gRPC on `listen`.
    EngineRole { listen: &'a str },
}

/// Is a `host:port` listen address only reachable from this machine?
pub fn is_loopback(addr: &str) -> bool {
    let host = match addr.rsplit_once(':') {
        Some((h, _)) => h,
        None => addr,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// The platform's per-user data folder for Bamboo:
///
/// * `BAMBOO_DATA_DIR` if set;
/// * macOS: `~/Library/Application Support/bamboo`;
/// * Linux and others: `$XDG_DATA_HOME/bamboo`, else `~/.local/share/bamboo`.
///
/// `get` is the environment lookup; `None` when `HOME` is unknown.
pub fn default_data_dir(
    get: &dyn Fn(&str) -> Option<String>,
    macos: bool,
) -> Option<std::path::PathBuf> {
    let nonempty = |k: &str| get(k).filter(|v| !v.trim().is_empty());
    if let Some(d) = nonempty("BAMBOO_DATA_DIR") {
        return Some(d.into());
    }
    if !macos {
        if let Some(x) = nonempty("XDG_DATA_HOME") {
            return Some(std::path::Path::new(&x).join("bamboo"));
        }
    }
    let home = std::path::PathBuf::from(nonempty("HOME")?);
    Some(if macos {
        home.join("Library/Application Support/bamboo")
    } else {
        home.join(".local/share/bamboo")
    })
}

/// `[storage]`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Connection string: `file:///abs/path`, `s3://bucket/prefix`,
    /// `r2://ACCOUNT_ID/bucket/prefix` or `memory://` (see
    /// [`crate::storage_url`]). Empty means "not configured yet".
    #[serde(default)]
    pub url: String,
    /// Custom S3 endpoint (Cloudflare R2, SeaweedFS, RustFS). Empty for AWS.
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_region")]
    pub region: String,
    #[serde(default)]
    pub path_style: bool,
    /// Conditional-put mode; only `etag` is supported.
    #[serde(default = "default_conditional_put")]
    pub conditional_put: String,
    /// Allow plain `http://` endpoints (local SeaweedFS/RustFS).
    #[serde(default)]
    pub allow_http: bool,
}

fn default_region() -> String {
    "auto".into()
}

fn default_conditional_put() -> String {
    "etag".into()
}

impl StorageConfig {
    /// `[storage]` with no connection string yet.
    pub fn unset() -> Self {
        StorageConfig {
            url: String::new(),
            ..StorageConfig::default()
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig {
            url: "memory://".into(),
            endpoint: String::new(),
            region: default_region(),
            path_style: false,
            conditional_put: default_conditional_put(),
            allow_http: false,
        }
    }
}

/// `[cache]`
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    #[serde(default)]
    pub foyer: FoyerCacheConfig,
}

/// Foyer L2 admission policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionPolicy {
    #[default]
    WriteOnEviction,
    WriteOnInsertion,
}

/// `[cache.foyer]`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoyerCacheConfig {
    #[serde(default = "default_memory_mb")]
    pub memory_capacity_mb: u64,
    #[serde(default)]
    pub nvme_path: Option<String>,
    /// `0` disables the L2 disk tier (Tier 1 local default).
    #[serde(default)]
    pub nvme_capacity_gb: u64,
    /// Override for tests: L2 capacity in MiB (takes precedence when > 0).
    #[serde(default)]
    pub nvme_capacity_mb: u64,
    #[serde(default)]
    pub admission_policy: AdmissionPolicy,
}

fn default_memory_mb() -> u64 {
    256
}

impl Default for FoyerCacheConfig {
    fn default() -> Self {
        FoyerCacheConfig {
            memory_capacity_mb: default_memory_mb(),
            nvme_path: None,
            nvme_capacity_gb: 0,
            nvme_capacity_mb: 0,
            admission_policy: AdmissionPolicy::default(),
        }
    }
}

impl FoyerCacheConfig {
    /// L2 capacity in bytes (0 = disabled).
    pub fn nvme_capacity_bytes(&self) -> u64 {
        if self.nvme_capacity_mb > 0 {
            self.nvme_capacity_mb * 1024 * 1024
        } else {
            self.nvme_capacity_gb * 1024 * 1024 * 1024
        }
    }
}

/// `[engine]`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    #[serde(default = "default_partitions")]
    pub partitions: Vec<String>,
    /// WAL group-commit interval.
    #[serde(default = "default_wal_flush_ms")]
    pub wal_flush_ms: u64,
    #[serde(default = "default_lease_ttl_ms")]
    pub lease_ttl_ms: u64,
    /// Reject ad-hoc string/list literals in queries.
    #[serde(default, alias = "require_parameters")]
    pub require_params: bool,
    #[serde(default = "default_vec_dims")]
    pub default_vec_dims: usize,
    #[serde(default = "default_manifest_poll_ms")]
    pub manifest_poll_ms: u64,
    /// How long `TX/` idempotency records are honoured.
    #[serde(default = "default_tx_ttl_secs")]
    pub tx_ttl_secs: u64,
    /// Time allowed for a commit to become durable before `OutcomeUnknown`.
    #[serde(default = "default_durability_timeout_ms")]
    pub durability_timeout_ms: u64,
    /// Run the SlateDB compactor inside the writer process.
    #[serde(default = "default_true")]
    pub embedded_compactor: bool,
    #[serde(default)]
    pub limits: QueryLimits,
    /// Suggested memories (`[engine.suggestions]`).
    #[serde(default)]
    pub suggestions: SuggestionsConfig,
    /// Merging near-duplicate memories (`[engine.consolidation]`).
    #[serde(default)]
    pub consolidation: ConsolidationConfig,
    /// IVF vector index (`[engine.vector_index]`).
    #[serde(default)]
    pub vector_index: VectorIndexConfig,
    /// Organisation mode: a new object whose writer names no visibility is
    /// `company` (when the writer may publish there) instead of `private`.
    /// An explicit visibility always wins.
    #[serde(default, alias = "organization_mode")]
    pub organisation_mode: bool,
}

/// The audit trail: how long entries are kept and how often security
/// events are taken in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditConfig {
    /// Delete entries older than this many days; 0 keeps them for ever.
    #[serde(default = "default_audit_retention_days")]
    pub retention_days: u32,
    /// How often the writer of the home partition takes in security events
    /// from the audit inbox.
    #[serde(default = "default_inbox_poll_ms")]
    pub inbox_poll_ms: u64,
}

fn default_audit_retention_days() -> u32 {
    365
}
fn default_inbox_poll_ms() -> u64 {
    2_000
}

impl Default for AuditConfig {
    fn default() -> Self {
        AuditConfig {
            retention_days: default_audit_retention_days(),
            inbox_poll_ms: default_inbox_poll_ms(),
        }
    }
}

/// The `VI/` IVF vector index: search looks in the nearest clusters only
/// instead of scanning every vector.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorIndexConfig {
    /// Train and use the index. Off: every search is an exact scan.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Vectors needed before the index is trained; smaller stores are
    /// scanned exactly, which is faster at that size.
    #[serde(default = "default_ivf_min_vectors")]
    pub min_vectors: u64,
    /// Components compared with the cluster centres; 0 = all of them. A
    /// smaller number only suits models trained to be truncated (Matryoshka
    /// models); the full vector is always used for the final scores.
    #[serde(default)]
    pub probe_dims: usize,
    /// Clusters searched per query; 0 picks an eighth of them (at least 8).
    #[serde(default)]
    pub nprobe: usize,
    /// Vectors sampled to learn the centres.
    #[serde(default = "default_ivf_train_sample")]
    pub train_sample: usize,
    /// Retrain once the store has grown by this factor since training.
    #[serde(default = "default_ivf_retrain_growth")]
    pub retrain_growth: f64,
    /// How often the writer checks whether to train, in seconds.
    #[serde(default = "default_ivf_check_secs")]
    pub check_secs: u64,
}

/// Merging near-duplicate memories (`memory.consolidate`). Off by default;
/// dry runs work either way.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationConfig {
    /// Allow real runs, and run in the writer every `interval_secs`.
    #[serde(default)]
    pub enabled: bool,
    /// Vector similarity (cosine) from which two memories are compared.
    #[serde(default = "default_consolidation_similarity")]
    pub similarity: f64,
    /// Nearest memories compared with each one.
    #[serde(default = "default_consolidation_neighbours")]
    pub neighbours: usize,
    /// Most memories examined per run (the newest first).
    #[serde(default = "default_consolidation_batch")]
    pub batch: usize,
    /// Seconds between automatic runs while enabled; 0 = only on request.
    #[serde(default = "default_consolidation_interval")]
    pub interval_secs: u64,
    /// Compare each new fact with its nearest memories as it is written:
    /// a contradiction is flagged for review and a repeat by another person
    /// counts as a confirmation. Works whether or not `enabled` is set.
    #[serde(default = "default_true")]
    pub check_on_write: bool,
    /// Nearest memories compared with a new fact on write.
    #[serde(default = "default_check_neighbours")]
    pub check_neighbours: usize,
    /// Days after which a memory nobody has written or confirmed since is
    /// flagged as stale; 0 = never.
    #[serde(default)]
    pub stale_after_days: u32,
}

fn default_check_neighbours() -> usize {
    5
}

fn default_consolidation_similarity() -> f64 {
    0.9
}
fn default_consolidation_neighbours() -> usize {
    10
}
fn default_consolidation_batch() -> usize {
    1_000
}
fn default_consolidation_interval() -> u64 {
    3_600
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        ConsolidationConfig {
            enabled: false,
            similarity: default_consolidation_similarity(),
            neighbours: default_consolidation_neighbours(),
            batch: default_consolidation_batch(),
            interval_secs: default_consolidation_interval(),
            check_on_write: true,
            check_neighbours: default_check_neighbours(),
            stale_after_days: 0,
        }
    }
}

fn default_ivf_min_vectors() -> u64 {
    5_000
}
fn default_ivf_train_sample() -> usize {
    50_000
}
fn default_ivf_retrain_growth() -> f64 {
    2.0
}
fn default_ivf_check_secs() -> u64 {
    600
}

impl Default for VectorIndexConfig {
    fn default() -> Self {
        VectorIndexConfig {
            enabled: true,
            min_vectors: default_ivf_min_vectors(),
            probe_dims: 0,
            nprobe: 0,
            train_sample: default_ivf_train_sample(),
            retrain_growth: default_ivf_retrain_growth(),
            check_secs: default_ivf_check_secs(),
        }
    }
}

/// Suggested memories: facts an AI proposes and a person approves before
/// anything is stored. Off until a workspace turns it on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionsConfig {
    /// Accept new suggestions and approvals. Listing and dismissing held
    /// suggestions always works, so people can clear them after turning
    /// this off.
    #[serde(default)]
    pub enabled: bool,
    /// Days an unapproved suggestion is kept before it expires.
    #[serde(default = "default_suggestion_ttl_days")]
    pub ttl_days: u32,
    /// Most suggestions held for one person at a time.
    #[serde(default = "default_max_pending")]
    pub max_pending: usize,
    /// Confidence given to approved suggestions (at most this).
    #[serde(default = "default_suggestion_confidence")]
    pub confidence: f64,
}

fn default_suggestion_ttl_days() -> u32 {
    14
}
fn default_max_pending() -> usize {
    50
}
fn default_suggestion_confidence() -> f64 {
    0.6
}

impl Default for SuggestionsConfig {
    fn default() -> Self {
        SuggestionsConfig {
            enabled: false,
            ttl_days: default_suggestion_ttl_days(),
            max_pending: default_max_pending(),
            confidence: default_suggestion_confidence(),
        }
    }
}

fn default_partitions() -> Vec<String> {
    vec!["part-01".into()]
}
fn default_wal_flush_ms() -> u64 {
    10
}
fn default_lease_ttl_ms() -> u64 {
    10_000
}
fn default_vec_dims() -> usize {
    768
}
fn default_manifest_poll_ms() -> u64 {
    250
}
fn default_tx_ttl_secs() -> u64 {
    24 * 3600
}
fn default_durability_timeout_ms() -> u64 {
    30_000
}
fn default_true() -> bool {
    true
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            partitions: default_partitions(),
            wal_flush_ms: default_wal_flush_ms(),
            lease_ttl_ms: default_lease_ttl_ms(),
            require_params: false,
            default_vec_dims: default_vec_dims(),
            manifest_poll_ms: default_manifest_poll_ms(),
            tx_ttl_secs: default_tx_ttl_secs(),
            durability_timeout_ms: default_durability_timeout_ms(),
            embedded_compactor: true,
            limits: QueryLimits::default(),
            suggestions: SuggestionsConfig::default(),
            vector_index: VectorIndexConfig::default(),
            consolidation: ConsolidationConfig::default(),
            organisation_mode: false,
        }
    }
}

/// Per-query resource caps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryLimits {
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_rows")]
    pub max_rows: usize,
    #[serde(default = "default_max_hops")]
    pub max_hops: u32,
    #[serde(default = "default_max_scanned_keys")]
    pub max_scanned_keys: u64,
    #[serde(default = "default_max_postings")]
    pub max_postings_per_term: usize,
}

fn default_timeout_ms() -> u64 {
    30_000
}
fn default_max_rows() -> usize {
    100_000
}
fn default_max_hops() -> u32 {
    3
}
fn default_max_scanned_keys() -> u64 {
    5_000_000
}
fn default_max_postings() -> usize {
    5_000
}

impl Default for QueryLimits {
    fn default() -> Self {
        QueryLimits {
            timeout_ms: default_timeout_ms(),
            max_rows: default_max_rows(),
            max_hops: default_max_hops(),
            max_scanned_keys: default_max_scanned_keys(),
            max_postings_per_term: default_max_postings(),
        }
    }
}

/// A static bearer token mapped to a principal and its scopes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenConfig {
    pub token: String,
    pub principal: String,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    #[serde(default)]
    pub admin: bool,
    /// Partitions this principal may query (empty = all).
    #[serde(default)]
    pub partitions: Vec<String>,
}

/// `[gateway]`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    #[serde(default = "default_http")]
    pub http_listen: String,
    #[serde(default = "default_grpc")]
    pub grpc_listen: String,
    /// When no tokens match, treat callers as `anonymous_principal` (local dev).
    #[serde(default = "default_true")]
    pub allow_anonymous: bool,
    #[serde(default = "default_anon")]
    pub anonymous_principal: String,
    /// Anonymous callers are administrators (single-user local dev only).
    #[serde(default = "default_true")]
    pub anonymous_admin: bool,
    /// Allow anonymous access on non-loopback addresses. Off by default:
    /// `serve`/`gateway` refuse to start otherwise (see
    /// [`BambooConfig::check_exposure`]).
    #[serde(default)]
    pub allow_anonymous_remote: bool,
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
    /// How long a console session from a password sign-in lasts, in hours.
    #[serde(default = "default_session_hours")]
    pub session_hours: u64,
    /// gRPC endpoints of stateless readers (disaggregated mode).
    #[serde(default)]
    pub reader_endpoints: Vec<String>,
    /// Endpoint this process advertises in its writer lease (writer role).
    #[serde(default)]
    pub advertise_endpoint: String,
    /// Shared secret the gateway presents to engine roles.
    #[serde(default)]
    pub engine_token: String,
    /// Public base URL (e.g. `https://memory.example.com`), used in OAuth
    /// metadata and allowed as a browser `Origin`.
    #[serde(default)]
    pub public_url: String,
    /// Extra browser origins allowed to call the API (`https://app.example.com`).
    /// Requests with any other non-loopback `Origin` are refused, which stops
    /// DNS-rebinding attacks on a localhost server.
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    /// PEM certificate chain for HTTPS on `http_listen` (with `tls_key`).
    #[serde(default)]
    pub tls_cert: String,
    /// PEM private key for HTTPS.
    #[serde(default)]
    pub tls_key: String,
    /// PEM certificates of the authority that signs service certificates.
    /// When set (with HTTPS), the gateway asks clients for a certificate,
    /// and a request that presents one signed by this authority, without a
    /// bearer token, acts as the matching `[[gateway.cert_principals]]`.
    #[serde(default)]
    pub tls_client_ca: String,
    /// Who a client certificate is, by its subject common name (mTLS).
    #[serde(default)]
    pub cert_principals: Vec<CertPrincipal>,
    /// Sign-in through the company's identity provider (OpenID Connect).
    #[serde(default)]
    pub oidc: OidcConfig,
    /// Request rates per team: a caller is held to the quota of each team it
    /// belongs to (through its token).
    #[serde(default)]
    pub team_quotas: Vec<TeamQuota>,
    /// `[gateway.alerts]`: when to raise security alerts, and where to send
    /// them.
    #[serde(default)]
    pub alerts: AlertsConfig,
}

/// `[gateway.alerts]`: security alerts. Each is logged at warn, recorded in
/// the audit trail (action `alert`) and, with `webhook_url`, posted as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AlertsConfig {
    /// Where to POST each alert (`https://`, or `http://` for a local
    /// receiver); empty sends none. Also `BAMBOO_ALERTS_WEBHOOK_URL`.
    pub webhook_url: String,
    /// Alert when this many sign-ins fail for one account, or from one
    /// address, within `window_minutes` (0: never).
    pub failed_sign_ins: u32,
    /// The window for `failed_sign_ins`, and how long one alert covers.
    pub window_minutes: u32,
    /// Alert when one statement deletes at least this many nodes (0: never).
    pub bulk_delete: u64,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        AlertsConfig {
            webhook_url: String::new(),
            failed_sign_ins: 10,
            window_minutes: 10,
            bulk_delete: 100,
        }
    }
}

impl AlertsConfig {
    /// Check the settings: a webhook must be an `http(s)://` URL with a
    /// host, and the window at least a minute.
    pub fn validate(&self) -> Result<()> {
        let w = self.webhook_url.trim();
        if !w.is_empty() {
            let rest = w
                .strip_prefix("https://")
                .or_else(|| w.strip_prefix("http://"));
            let host = rest
                .and_then(|r| r.split(['/', '?', '#']).next())
                .map(|h| h.rsplit_once('@').map_or(h, |(_, h)| h))
                .unwrap_or("");
            if host.is_empty() || w.chars().any(char::is_whitespace) {
                return Err(BambooError::Config(
                    "gateway.alerts.webhook_url must be an https:// (or http://) URL with a host"
                        .into(),
                ));
            }
        }
        if self.window_minutes == 0 {
            return Err(BambooError::Config(
                "gateway.alerts.window_minutes must be at least 1".into(),
            ));
        }
        Ok(())
    }
}

/// `[[gateway.cert_principals]]`: the principal a client certificate acts as.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertPrincipal {
    /// The certificate's subject common name (CN).
    pub common_name: String,
    pub principal: String,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    #[serde(default)]
    pub admin: bool,
    /// Partitions it may use (empty = all).
    #[serde(default)]
    pub partitions: Vec<String>,
}

/// `[gateway.oidc]`: company sign-in. Off while `issuer` is empty.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OidcConfig {
    /// The provider's issuer URL; its `/.well-known/openid-configuration`
    /// names the other endpoints.
    pub issuer: String,
    pub client_id: String,
    /// Also `BAMBOO_OIDC_CLIENT_SECRET`; empty for a public client.
    pub client_secret: String,
    /// ID-token claim that names the person (`email`, `sub`, ...).
    pub principal_claim: String,
    /// ID-token claim listing the person's teams (a string or a list).
    pub teams_claim: String,
    /// People who sign in this way read and publish company-wide memories.
    pub company: bool,
    /// Scopes requested from the provider.
    pub scopes: String,
}

impl Default for OidcConfig {
    fn default() -> Self {
        OidcConfig {
            issuer: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            principal_claim: "email".into(),
            teams_claim: "groups".into(),
            company: true,
            scopes: "openid email profile".into(),
        }
    }
}

impl OidcConfig {
    pub fn enabled(&self) -> bool {
        !self.issuer.trim().is_empty()
    }
}

/// `[[gateway.team_quotas]]`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamQuota {
    pub team: String,
    /// Requests per minute shared by the team's members (bursts up to this).
    pub requests_per_minute: u32,
}

impl GatewayConfig {
    /// Is HTTPS configured?
    pub fn tls(&self) -> bool {
        !self.tls_cert.trim().is_empty()
    }
}

fn default_http() -> String {
    "127.0.0.1:8080".into()
}
fn default_grpc() -> String {
    "127.0.0.1:9090".into()
}
fn default_session_hours() -> u64 {
    12
}

fn default_anon() -> String {
    "local".into()
}

impl Default for GatewayConfig {
    fn default() -> Self {
        GatewayConfig {
            http_listen: default_http(),
            grpc_listen: default_grpc(),
            allow_anonymous: true,
            anonymous_principal: default_anon(),
            anonymous_admin: true,
            allow_anonymous_remote: false,
            tokens: Vec::new(),
            session_hours: default_session_hours(),
            reader_endpoints: Vec::new(),
            advertise_endpoint: String::new(),
            engine_token: String::new(),
            public_url: String::new(),
            allowed_origins: Vec::new(),
            tls_cert: String::new(),
            tls_key: String::new(),
            tls_client_ca: String::new(),
            cert_principals: Vec::new(),
            oidc: OidcConfig::default(),
            team_quotas: Vec::new(),
            alerts: AlertsConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_profile() {
        let cfg = BambooConfig::from_toml_str(
            r#"
[storage]
url = "file:///tmp/bamboo-local-dev"

[cache.foyer]
memory_capacity_mb = 1024
nvme_capacity_gb   = 0

[engine]
partitions        = ["part-01"]
wal_flush_ms      = 10
lease_ttl_ms      = 10000
require_params    = false
default_vec_dims  = 768

[gateway]
http_listen       = "127.0.0.1:8080"
grpc_listen       = "127.0.0.1:9090"
"#,
        )
        .unwrap();
        assert_eq!(cfg.cache.foyer.nvme_capacity_bytes(), 0);
        assert_eq!(cfg.engine.default_vec_dims, 768);
        assert_eq!(cfg.engine.limits.max_hops, 3);
    }

    #[test]
    fn rejects_l2_without_path_and_bad_partitions() {
        let e = BambooConfig::from_toml_str(
            "[storage]\nurl='memory://'\n[cache.foyer]\nnvme_capacity_gb=5\n",
        );
        assert!(e.is_err());
        let e = BambooConfig::from_toml_str(
            "[storage]\nurl='memory://'\n[engine]\npartitions=['_catalog']\n",
        );
        assert!(e.is_err());
    }

    fn parse(extra: &str) -> Result<BambooConfig> {
        BambooConfig::from_toml_str(&format!("[storage]\nurl = 'memory://'\n{extra}"))
    }

    #[track_caller]
    fn config_err(extra: &str) -> String {
        match parse(extra) {
            Err(BambooError::Config(m)) => m,
            other => panic!("expected a config error for {extra:?}, got {other:?}"),
        }
    }

    #[test]
    fn vector_index_settings_are_checked() {
        let c = parse("[engine.vector_index]\nenabled = false\nmin_vectors = 5\nprobe_dims = 64\n")
            .unwrap();
        assert_eq!(
            (
                c.engine.vector_index.enabled,
                c.engine.vector_index.min_vectors,
                c.engine.vector_index.probe_dims
            ),
            (false, 5, 64)
        );
        assert!(config_err("[engine.vector_index]\nprobe_dims = 100000\n").contains("probe_dims"));
        assert!(config_err("[engine.vector_index]\nnprobe = 70000\n").contains("nprobe"));
        assert!(config_err("[engine.vector_index]\ncheck_secs = 0\n").contains("check_secs"));
        assert!(
            config_err("[engine.vector_index]\nretrain_growth = 1.0\n").contains("retrain_growth")
        );
        assert!(config_err("[engine.vector_index]\nbogus = 1\n").contains("bogus"));
        let c = parse("[engine.consolidation]\nenabled = true\nsimilarity = 0.8\n").unwrap();
        assert!(c.engine.consolidation.enabled);
        assert_eq!(c.engine.consolidation.interval_secs, 3_600);
        assert!(config_err("[engine.consolidation]\nsimilarity = 1.5\n").contains("similarity"));
        assert!(config_err("[engine.consolidation]\nbatch = 0\n").contains("batch"));
    }

    #[test]
    fn shipped_profiles_parse_and_validate() {
        let local =
            BambooConfig::from_toml_str(include_str!("../../../config/local-dev.toml")).unwrap();
        assert_eq!(
            local.storage.url, "",
            "local profile uses the platform data folder"
        );
        assert_eq!(local.cache.foyer.nvme_capacity_bytes(), 0);
        assert!(local.gateway.allow_anonymous);
        assert!(!local.engine.require_params);

        let cloud = BambooConfig::from_toml_str(include_str!("../../../config/cloudflare-r2.toml"))
            .unwrap();
        assert_eq!(cloud.storage.url, "s3://bamboo-memory/prod");
        assert_eq!(cloud.storage.region, "auto");
        assert_eq!(cloud.storage.conditional_put, "etag");
        assert_eq!(
            cloud.cache.foyer.nvme_path.as_deref(),
            Some("/var/cache/bamboo-foyer")
        );
        assert_eq!(cloud.cache.foyer.nvme_capacity_bytes(), 50 << 30);
        assert_eq!(
            cloud.cache.foyer.admission_policy,
            AdmissionPolicy::WriteOnEviction
        );
        assert!(cloud.engine.require_params);
        assert!(!cloud.engine.embedded_compactor);
        assert!(!cloud.gateway.allow_anonymous);
        assert_eq!(cloud.gateway.reader_endpoints.len(), 2);
        assert_eq!(cloud.gateway.tokens[0].principal, "ticket-agent");
        assert_eq!(cloud.gateway.tokens[0].teams, vec!["sre"]);
        assert!(cloud.gateway.tokens[0].company && !cloud.gateway.tokens[0].admin);
    }

    #[test]
    fn defaults() {
        let c = parse("").unwrap();
        assert_eq!(c.cache, CacheConfig::default());
        assert_eq!(c.engine, EngineConfig::default());
        assert_eq!(c.gateway, GatewayConfig::default());
        assert_eq!(c.storage.region, "auto");
        assert_eq!(c.storage.conditional_put, "etag");
        assert!(!c.storage.path_style && !c.storage.allow_http);
        assert_eq!(c.cache.foyer.memory_capacity_mb, 256);
        assert_eq!(c.engine.partitions, vec!["part-01"]);
        assert_eq!(c.engine.wal_flush_ms, 10);
        assert_eq!(c.engine.lease_ttl_ms, 10_000);
        assert_eq!(c.engine.tx_ttl_secs, 86_400);
        assert!(c.engine.embedded_compactor);
        assert_eq!(
            c.engine.limits,
            QueryLimits {
                timeout_ms: 30_000,
                max_rows: 100_000,
                max_hops: 3,
                max_scanned_keys: 5_000_000,
                max_postings_per_term: 5_000
            }
        );
        // Local development is open by default; production configs must opt out.
        assert!(c.gateway.allow_anonymous && c.gateway.anonymous_admin);
        assert_eq!(c.gateway.anonymous_principal, "local");
        assert_eq!(BambooConfig::in_memory().validate(), Ok(()));
    }

    #[test]
    fn storage_section_is_optional() {
        for doc in ["", "[storage]\n"] {
            let c = BambooConfig::from_toml_str(doc).unwrap();
            assert_eq!(c.storage.url, "");
            assert!(
                c.storage.resolve().is_err(),
                "unset storage must not resolve"
            );
        }
        assert_eq!(BambooConfig::unconfigured().storage.url, "");
        // `Default` keeps the in-memory store used by tests.
        assert_eq!(BambooConfig::default().storage.url, "memory://");
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn organisation_settings_are_checked() {
        let mut c = parse(
            r#"
[gateway.oidc]
issuer = "https://login.acme.example"
client_id = "bamboo"

[[gateway.cert_principals]]
common_name = "indexer-svc"
principal = "indexer"
teams = ["ops"]

[[gateway.team_quotas]]
team = "ops"
requests_per_minute = 600
"#,
        )
        .unwrap();
        c.validate().unwrap();
        assert!(c.gateway.oidc.enabled() && c.gateway.oidc.company);
        assert_eq!(c.gateway.oidc.principal_claim, "email");
        assert_eq!(c.gateway.cert_principals[0].teams, vec!["ops"]);
        c.apply_env(&env(&[
            ("BAMBOO_OIDC_ISSUER", "http://localhost:9000/realms/acme"),
            ("BAMBOO_OIDC_CLIENT_ID", "bamboo-dev"),
            ("BAMBOO_OIDC_CLIENT_SECRET", "x"),
        ]))
        .unwrap();
        assert_eq!(c.gateway.oidc.client_id, "bamboo-dev");
        assert_eq!(c.gateway.oidc.client_secret, "x");
        c.validate().unwrap();

        let bad = |f: &dyn Fn(&mut BambooConfig)| {
            let mut x = c.clone();
            f(&mut x);
            x.validate().unwrap_err().to_string()
        };
        assert!(bad(&|x| x.gateway.oidc.issuer = "http://idp.example".into()).contains("https"));
        assert!(bad(&|x| x.gateway.oidc.issuer = "http://localhost.evil".into()).contains("https"));
        assert!(bad(&|x| x.gateway.oidc.client_id.clear()).contains("client_id"));
        assert!(bad(&|x| x.gateway.oidc.scopes = "email".into()).contains("openid"));
        assert!(bad(&|x| x.gateway.tls_client_ca = "/ca.pem".into()).contains("HTTPS"));
        assert!(bad(&|x| x.gateway.cert_principals[0].principal.clear()).contains("principal"));
        assert!(bad(&|x| x.gateway.team_quotas[0].requests_per_minute = 0).contains("ops"));
        assert!(parse("[gateway.oidc]\nissuer = 'x'\nunknown = 1\n").is_err());
    }

    #[test]
    fn environment_overlays_the_file() {
        let mut c = parse("[gateway]\nhttp_listen = '127.0.0.1:1'\n").unwrap();
        let applied = c
            .apply_env(&env(&[
                ("BAMBOO_STORAGE_URL", "r2://acct/bucket"),
                ("BAMBOO_HTTP_LISTEN", "0.0.0.0:8080"),
                ("BAMBOO_ENGINE_TOKEN", "s3cret"),
                ("BAMBOO_PARTITIONS", " p1, p2 ,"),
                ("BAMBOO_CACHE_DIR", "/var/cache/bamboo"),
                ("BAMBOO_GRPC_LISTEN", "   "),
                ("UNRELATED", "x"),
            ]))
            .unwrap();
        assert_eq!(c.storage.url, "r2://acct/bucket");
        assert_eq!(c.gateway.http_listen, "0.0.0.0:8080");
        assert_eq!(
            c.gateway.grpc_listen, "127.0.0.1:9090",
            "blank values are ignored"
        );
        assert_eq!(c.gateway.engine_token, "s3cret");
        assert_eq!(c.engine.partitions, vec!["p1", "p2"]);
        assert_eq!(
            c.cache.foyer.nvme_path.as_deref(),
            Some("/var/cache/bamboo")
        );
        assert_eq!(c.cache.foyer.nvme_capacity_gb, DEFAULT_CACHE_GB);
        assert_eq!(applied.len(), 5);
        assert!(!applied.contains(&"BAMBOO_GRPC_LISTEN"));
        c.validate().unwrap();

        let mut c = BambooConfig::unconfigured();
        c.apply_env(&env(&[
            ("BAMBOO_CACHE_DIR", "/c"),
            ("BAMBOO_CACHE_GB", "3"),
        ]))
        .unwrap();
        assert_eq!(c.cache.foyer.nvme_capacity_bytes(), 3 << 30);
        assert!(BambooConfig::unconfigured()
            .apply_env(&env(&[("BAMBOO_CACHE_GB", "lots")]))
            .is_err());

        let mut c = BambooConfig::unconfigured();
        assert!(c.gateway.allow_anonymous);
        c.apply_env(&env(&[("BAMBOO_REQUIRE_TOKEN", "Yes")]))
            .unwrap();
        assert!(!c.gateway.allow_anonymous);
        c.apply_env(&env(&[("BAMBOO_REQUIRE_TOKEN", "0")])).unwrap();
        assert!(c.gateway.allow_anonymous);
        assert!(c
            .apply_env(&env(&[("BAMBOO_REQUIRE_TOKEN", "maybe")]))
            .is_err());
        assert!(!c.engine.suggestions.enabled, "off by default");
        c.apply_env(&env(&[("BAMBOO_SUGGESTIONS", "on")])).unwrap();
        assert!(c.engine.suggestions.enabled);
        assert!(!c.engine.organisation_mode, "private by default");
        assert_eq!(c.engine.consolidation.stale_after_days, 0);
        assert!(c.engine.consolidation.check_on_write);
        c.apply_env(&env(&[
            ("BAMBOO_ORGANISATION_MODE", "on"),
            ("BAMBOO_STALE_AFTER_DAYS", "90"),
        ]))
        .unwrap();
        assert!(c.engine.organisation_mode);
        assert_eq!(c.engine.consolidation.stale_after_days, 90);
        assert!(c
            .apply_env(&env(&[("BAMBOO_STALE_AFTER_DAYS", "soon")]))
            .is_err());
        let t: BambooConfig = toml::from_str(
            "[engine]\norganization_mode = true\n[engine.consolidation]\ncheck_on_write = false\nstale_after_days = 30\n",
        )
        .unwrap();
        assert!(t.engine.organisation_mode);
        assert!(!t.engine.consolidation.check_on_write);
        assert_eq!(t.engine.consolidation.stale_after_days, 30);
    }

    #[test]
    fn embedding_presets_and_environment() {
        let mut c = BambooConfig::unconfigured();
        assert!(c.embedding.resolve().unwrap().is_none());
        let applied = c
            .apply_env(&env(&[
                ("BAMBOO_EMBEDDING_URL", "openai"),
                ("BAMBOO_EMBEDDING_API_KEY", "sk-test"),
                ("BAMBOO_VECTOR_DIMS", "512"),
            ]))
            .unwrap();
        assert_eq!(applied.len(), 3);
        let e = c.embedding.resolve().unwrap().unwrap();
        assert_eq!(e.url, "https://api.openai.com/v1/embeddings");
        assert_eq!(e.model, "text-embedding-3-small");
        assert!(e.send_dimensions);
        assert_eq!(e.timeout_ms, DEFAULT_EMBEDDING_TIMEOUT_MS);
        assert_eq!(e.api_key.as_deref(), Some("sk-test"));
        assert_eq!(c.engine.default_vec_dims, 512);
        assert!(
            !format!("{c:?}{e:?}").contains("sk-test"),
            "key is redacted"
        );

        let mut o = parse("[embedding]\nurl = 'Ollama'\nmodel = 'mxbai-embed-large'\n").unwrap();
        let e = o.embedding.resolve().unwrap().unwrap();
        assert_eq!(
            (e.url.as_str(), e.model.as_str(), e.send_dimensions),
            (
                "http://127.0.0.1:11434/v1/embeddings",
                "mxbai-embed-large",
                false
            )
        );
        o.embedding.url = "http://gpu:8000/v1/embeddings/".into();
        o.embedding.timeout_ms = Some(500);
        let e = o.embedding.resolve().unwrap().unwrap();
        assert_eq!(
            (e.url.as_str(), e.timeout_ms),
            ("http://gpu:8000/v1/embeddings", 500)
        );

        assert!(config_err("[embedding]\nurl = 'http://x/v1'\n").contains("embedding.model"));
        assert!(config_err("[embedding]\nurl = 'ftp://x'\nmodel = 'm'\n").contains("http(s)"));
        assert!(config_err("[embedding]\napi_key = 'sk'\n").contains("unknown field"));
    }

    #[test]
    fn embedding_prefixes_follow_the_model() {
        assert_eq!(
            known_prefixes("nomic-embed-text:v1.5"),
            ("search_query: ", "search_document: ")
        );
        assert_eq!(
            known_prefixes("EmbeddingGemma-300m"),
            ("task: search result | query: ", "title: none | text: ")
        );
        assert_eq!(known_prefixes("BAAI/bge-base-en-v1.5").1, "");
        assert!(known_prefixes("bge-base-en-v1.5")
            .0
            .starts_with("Represent"));
        assert_eq!(
            known_prefixes("intfloat/multilingual-e5-large"),
            ("query: ", "passage: ")
        );
        assert_eq!(known_prefixes("text-embedding-3-small"), ("", ""));
        for v2 in [
            "snowflake-arctic-embed2",
            "Snowflake/snowflake-arctic-embed-l-v2.0",
        ] {
            assert_eq!(known_prefixes(v2), ("query: ", ""), "{v2}");
        }
        assert!(known_prefixes("snowflake-arctic-embed:m")
            .0
            .starts_with("Represent"));
        assert_eq!(known_prefixes("intfloat/e5-mistral-7b-instruct"), ("", ""));

        let mut c = parse("[embedding]\nurl = 'ollama'\n").unwrap();
        let e = c.embedding.resolve().unwrap().unwrap();
        assert_eq!(e.query_prefix, "task: search result | query: ");
        assert_eq!(e.document_prefix, "title: none | text: ");
        let tag = e.model_tag(768);
        assert_ne!(tag, 0);
        assert_eq!(tag, e.model_tag(768), "stable");
        assert_ne!(tag, e.model_tag(512), "vector size is part of the tag");

        // An explicit empty prefix turns it off. Only the document prefix
        // changes the tag: stored vectors never see the query prefix.
        c.embedding.query_prefix = Some(String::new());
        let off = c.embedding.resolve().unwrap().unwrap();
        assert_eq!(off.query_prefix, "");
        assert_eq!(off.model_tag(768), tag);
        c.embedding.document_prefix = Some(String::new());
        let doc_off = c.embedding.resolve().unwrap().unwrap();
        assert_ne!(doc_off.model_tag(768), tag);
        c.embedding.document_prefix = None;

        let applied = c
            .apply_env(&env(&[
                ("BAMBOO_EMBEDDING_QUERY_PREFIX", " ask: "),
                ("BAMBOO_EMBEDDING_DOCUMENT_PREFIX", "NONE"),
            ]))
            .unwrap();
        assert_eq!(applied.len(), 2);
        let e = c.embedding.resolve().unwrap().unwrap();
        assert_eq!(
            (e.query_prefix.as_str(), e.document_prefix.as_str()),
            ("ask: ", "")
        );
        assert!(format!("{e:?}").contains("ask: "));
        assert!(BambooConfig::unconfigured()
            .apply_env(&env(&[("BAMBOO_VECTOR_DIMS", "big")]))
            .is_err());
    }

    #[test]
    fn default_storage_goes_to_the_data_folder() {
        let mut c = BambooConfig::unconfigured();
        assert!(c.default_storage_to(Path::new("/home/me/.local/share/bamboo")));
        assert_eq!(c.storage.url, "file:///home/me/.local/share/bamboo/data");
        assert!(
            !c.default_storage_to(Path::new("/elsewhere")),
            "never overrides"
        );
    }

    #[test]
    fn platform_data_folders() {
        let home = env(&[("HOME", "/Users/me")]);
        assert_eq!(
            default_data_dir(&home, true).unwrap(),
            Path::new("/Users/me/Library/Application Support/bamboo")
        );
        assert_eq!(
            default_data_dir(&env(&[("HOME", "/home/me")]), false).unwrap(),
            Path::new("/home/me/.local/share/bamboo")
        );
        assert_eq!(
            default_data_dir(
                &env(&[("HOME", "/home/me"), ("XDG_DATA_HOME", "/data")]),
                false
            )
            .unwrap(),
            Path::new("/data/bamboo")
        );
        assert_eq!(
            default_data_dir(
                &env(&[("HOME", "/h"), ("BAMBOO_DATA_DIR", "/srv/bamboo")]),
                true
            )
            .unwrap(),
            Path::new("/srv/bamboo")
        );
        assert!(default_data_dir(&env(&[]), false).is_none());
    }

    #[test]
    fn loopback_detection() {
        for a in ["127.0.0.1:8080", "localhost:1", "[::1]:9090", "127.1.2.3:0"] {
            assert!(is_loopback(a), "{a}");
        }
        for a in [
            "0.0.0.0:8080",
            "[::]:1",
            "10.0.0.5:80",
            "example.com:443",
            "bad",
        ] {
            assert!(!is_loopback(a), "{a}");
        }
    }

    #[test]
    fn exposure_rules() {
        let mut c = BambooConfig::in_memory();
        c.check_exposure(Exposure::Gateway).unwrap();
        c.gateway.http_listen = "0.0.0.0:8080".into();
        let e = c.check_exposure(Exposure::Gateway).unwrap_err().to_string();
        assert!(e.contains("anonymous") && e.contains("0.0.0.0:8080"), "{e}");
        c.gateway.allow_anonymous_remote = true;
        c.check_exposure(Exposure::Gateway).unwrap();
        c.gateway.allow_anonymous_remote = false;
        c.gateway.allow_anonymous = false;
        c.check_exposure(Exposure::Gateway).unwrap();

        let c = BambooConfig::in_memory();
        c.check_exposure(Exposure::EngineRole {
            listen: "127.0.0.1:9092",
        })
        .unwrap();
        let e = c
            .check_exposure(Exposure::EngineRole {
                listen: "0.0.0.0:9092",
            })
            .unwrap_err()
            .to_string();
        assert!(e.contains("BAMBOO_ENGINE_TOKEN"), "{e}");
        let mut c = c;
        c.gateway.engine_token = "t".into();
        c.check_exposure(Exposure::EngineRole {
            listen: "0.0.0.0:9092",
        })
        .unwrap();
    }

    #[test]
    fn unknown_fields_are_rejected_in_every_section() {
        for extra in [
            "typo = 1",
            "[cache]\ntypo = 1",
            "[cache.foyer]\ntypo = 1",
            "[engine]\ntypo = 1",
            "[engine.limits]\ntypo = 1",
            "[gateway]\ntypo = 1",
            "[[gateway.tokens]]\ntoken = 't'\nprincipal = 'p'\ntypo = 1",
            "[nonsense]\na = 1",
        ] {
            let m = config_err(extra);
            assert!(m.contains("invalid TOML"), "{extra}: {m}");
        }
        let m = BambooConfig::from_toml_str("[storage]\nurl = 'memory://'\nendpont = 'x'\n")
            .unwrap_err()
            .to_string();
        assert!(m.contains("endpont"), "{m}");
    }

    #[test]
    fn wrong_types_and_bad_toml_are_config_errors() {
        for extra in [
            "[engine]\npartitions = 'part-01'",
            "[engine]\nlease_ttl_ms = -1",
            "[engine]\nrequire_params = 'yes'",
            "[cache.foyer]\nadmission_policy = 'lru'",
            "[gateway]\ntokens = 'x'",
            "[engine\n",
        ] {
            config_err(extra);
        }
    }

    #[test]
    fn partition_names_are_validated() {
        assert!(config_err("[engine]\npartitions = []").contains("must not be empty"));
        for bad in ["a/b", "", "a\\u0000b", "_catalog", "_x"] {
            config_err(&format!("[engine]\npartitions = [\"{bad}\"]"));
        }
        assert!(config_err("[engine]\npartitions = ['p1', 'p2', 'p1']").contains("more than once"));
        let c = parse("[engine]\npartitions = ['p1', 'p2', 'tenant-a.b_c']").unwrap();
        assert_eq!(c.engine.partitions.len(), 3);
    }

    #[test]
    fn vector_dimensions_are_bounded() {
        for bad in [0, 8193, 100_000] {
            assert!(config_err(&format!("[engine]\ndefault_vec_dims = {bad}")).contains("1..=8192"));
        }
        for ok in [1, 768, 8192] {
            assert_eq!(
                parse(&format!("[engine]\ndefault_vec_dims = {ok}"))
                    .unwrap()
                    .engine
                    .default_vec_dims,
                ok
            );
        }
    }

    #[test]
    fn lease_ttl_must_be_positive() {
        assert!(config_err("[engine]\nlease_ttl_ms = 0").contains("lease_ttl_ms"));
        assert!(parse("[engine]\nlease_ttl_ms = 1").is_ok());
    }

    #[test]
    fn l2_cache_needs_a_path_whichever_unit_is_used() {
        assert!(config_err("[cache.foyer]\nnvme_capacity_gb = 1").contains("nvme_path"));
        // Regression: only `_gb` was validated, so `_mb` without a path
        // passed validation and failed later at cache construction.
        assert!(config_err("[cache.foyer]\nnvme_capacity_mb = 64").contains("nvme_path"));
        assert!(
            config_err("[cache.foyer]\nnvme_capacity_mb = 64\nnvme_path = ''")
                .contains("nvme_path")
        );
        let c = parse("[cache.foyer]\nnvme_capacity_mb = 64\nnvme_path = '/tmp/x'").unwrap();
        assert_eq!(c.cache.foyer.nvme_capacity_bytes(), 64 << 20);
        // An unused path is harmless.
        assert!(parse("[cache.foyer]\nnvme_path = '/tmp/x'").is_ok());
    }

    #[test]
    fn nvme_capacity_mb_takes_precedence_over_gb() {
        let f = FoyerCacheConfig {
            nvme_capacity_gb: 2,
            nvme_capacity_mb: 3,
            ..FoyerCacheConfig::default()
        };
        assert_eq!(f.nvme_capacity_bytes(), 3 << 20);
        let f = FoyerCacheConfig {
            nvme_capacity_gb: 2,
            ..FoyerCacheConfig::default()
        };
        assert_eq!(f.nvme_capacity_bytes(), 2 << 30);
    }

    #[test]
    fn admission_policies_parse() {
        for (s, want) in [
            ("write_on_eviction", AdmissionPolicy::WriteOnEviction),
            ("write_on_insertion", AdmissionPolicy::WriteOnInsertion),
        ] {
            let c = parse(&format!("[cache.foyer]\nadmission_policy = '{s}'")).unwrap();
            assert_eq!(c.cache.foyer.admission_policy, want);
        }
    }

    #[test]
    fn require_parameters_alias() {
        assert!(
            parse("[engine]\nrequire_parameters = true")
                .unwrap()
                .engine
                .require_params
        );
    }

    #[test]
    fn gateway_tokens_are_validated() {
        let tok =
            |t: &str, p: &str| format!("[[gateway.tokens]]\ntoken = '{t}'\nprincipal = '{p}'\n");
        let c = parse(&(tok("a", "agent-a") + &tok("b", "agent-b"))).unwrap();
        assert_eq!(c.gateway.tokens.len(), 2);
        assert!(c.gateway.tokens[0].partitions.is_empty() && !c.gateway.tokens[0].admin);
        assert!(config_err(&(tok("same", "a") + &tok("same", "b"))).contains("duplicates"));
        assert!(config_err(&tok("", "a")).contains("empty"));
        assert!(config_err(&tok("   ", "a")).contains("empty"));
        assert!(config_err(&tok("t", "")).contains("principal"));
        config_err("[[gateway.tokens]]\nprincipal = 'p'"); // token is required
    }

    #[test]
    fn alerts_are_validated() {
        let c = parse("").unwrap();
        assert_eq!(c.gateway.alerts, AlertsConfig::default());
        assert_eq!(
            (
                c.gateway.alerts.failed_sign_ins,
                c.gateway.alerts.window_minutes
            ),
            (10, 10)
        );
        assert_eq!(c.gateway.alerts.bulk_delete, 100);
        let ok = parse(
            "[gateway.alerts]\nwebhook_url = 'https://hooks.example.com/x?y=1'\nfailed_sign_ins = 3\n",
        )
        .unwrap();
        assert_eq!(ok.gateway.alerts.failed_sign_ins, 3);
        assert!(parse("[gateway.alerts]\nwebhook_url = 'http://127.0.0.1:9/a'\n").is_ok());
        for bad in ["ftp://x", "https://", "hooks.example.com", "https://a b"] {
            assert!(
                config_err(&format!("[gateway.alerts]\nwebhook_url = '{bad}'\n"))
                    .contains("webhook_url"),
                "{bad}"
            );
        }
        assert!(config_err("[gateway.alerts]\nwindow_minutes = 0\n").contains("window_minutes"));
        config_err("[gateway.alerts]\nunknown = 1\n");
    }

    #[test]
    fn load_reports_missing_files() {
        let e = BambooConfig::load("/definitely/not/here.toml").unwrap_err();
        assert!(
            matches!(&e, BambooError::Config(m) if m.contains("/definitely/not/here.toml")),
            "{e}"
        );
    }

    #[test]
    fn config_round_trips_through_toml() {
        let c = BambooConfig::from_toml_str(include_str!("../../../config/cloudflare-r2.toml"))
            .unwrap();
        let s = toml::to_string(&c).unwrap();
        assert_eq!(BambooConfig::from_toml_str(&s).unwrap(), c);
    }
}
