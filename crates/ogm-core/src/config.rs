// SPDX-License-Identifier: Elastic-2.0
//! TOML configuration: storage backend, foyer cache, engine and gateway.

use crate::error::{OgmError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Root configuration document.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OgmConfig {
    pub storage: StorageConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub engine: EngineConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
}

impl OgmConfig {
    pub fn from_toml_str(s: &str) -> Result<Self> {
        let cfg: OgmConfig =
            toml::from_str(s).map_err(|e| OgmError::Config(format!("invalid TOML: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        let s = std::fs::read_to_string(p)
            .map_err(|e| OgmError::Config(format!("cannot read {}: {e}", p.display())))?;
        Self::from_toml_str(&s)
    }

    /// In-memory configuration for tests.
    pub fn in_memory() -> Self {
        OgmConfig {
            storage: StorageConfig {
                url: "memory://".into(),
                ..StorageConfig::default()
            },
            ..OgmConfig::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.engine.partitions.is_empty() {
            return Err(OgmError::Config(
                "engine.partitions must not be empty".into(),
            ));
        }
        for p in &self.engine.partitions {
            crate::keys::validate_token("partition", p)
                .map_err(|e| OgmError::Config(e.to_string()))?;
            if p.starts_with('_') {
                return Err(OgmError::Config(format!(
                    "partition `{p}` must not start with `_` (reserved for _catalog)"
                )));
            }
        }
        if self.engine.default_vec_dims == 0 || self.engine.default_vec_dims > 8192 {
            return Err(OgmError::Config(
                "engine.default_vec_dims must be 1..=8192".into(),
            ));
        }
        let f = &self.cache.foyer;
        if f.nvme_capacity_gb > 0 && f.nvme_path.as_deref().unwrap_or("").is_empty() {
            return Err(OgmError::Config(
                "cache.foyer.nvme_path is required when nvme_capacity_gb > 0".into(),
            ));
        }
        Ok(())
    }
}

/// `[storage]`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// `file:///abs/path`, `s3://bucket/prefix` or `memory://`.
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
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
    /// gRPC endpoints of stateless readers (disaggregated mode).
    #[serde(default)]
    pub reader_endpoints: Vec<String>,
    /// Endpoint this process advertises in its writer lease (writer role).
    #[serde(default)]
    pub advertise_endpoint: String,
    /// Shared secret the gateway presents to engine roles.
    #[serde(default)]
    pub engine_token: String,
}

fn default_http() -> String {
    "127.0.0.1:8080".into()
}
fn default_grpc() -> String {
    "127.0.0.1:9090".into()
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
            tokens: Vec::new(),
            reader_endpoints: Vec::new(),
            advertise_endpoint: String::new(),
            engine_token: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_profile() {
        let cfg = OgmConfig::from_toml_str(
            r#"
[storage]
url = "file:///tmp/ogm-local-dev"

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
        let e = OgmConfig::from_toml_str(
            "[storage]\nurl='memory://'\n[cache.foyer]\nnvme_capacity_gb=5\n",
        );
        assert!(e.is_err());
        let e = OgmConfig::from_toml_str(
            "[storage]\nurl='memory://'\n[engine]\npartitions=['_catalog']\n",
        );
        assert!(e.is_err());
    }
}
