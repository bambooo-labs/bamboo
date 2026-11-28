// SPDX-License-Identifier: Elastic-2.0
//! TOML configuration: storage backend, foyer cache, engine and gateway.

use crate::error::{BambooError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Root configuration document.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BambooConfig {
    pub storage: StorageConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub engine: EngineConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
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

    pub fn validate(&self) -> Result<()> {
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
    fn shipped_profiles_parse_and_validate() {
        let local =
            BambooConfig::from_toml_str(include_str!("../../../config/local-dev.toml")).unwrap();
        assert_eq!(local.storage.url, "file:///tmp/bamboo-local-dev");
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
    fn storage_section_is_required() {
        assert!(matches!(
            BambooConfig::from_toml_str(""),
            Err(BambooError::Config(_))
        ));
        assert!(matches!(
            BambooConfig::from_toml_str("[storage]\n"),
            Err(BambooError::Config(_))
        ));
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
