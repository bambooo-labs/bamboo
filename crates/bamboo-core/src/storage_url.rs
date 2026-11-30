// SPDX-License-Identifier: Elastic-2.0
//! Storage connection strings.
//!
//! One string says where the memory lives:
//!
//! | Connection string | Storage |
//! |---|---|
//! | `file:///abs/path` or `/abs/path` | Local folder |
//! | `memory://` | In-process memory (tests) |
//! | `s3://bucket/prefix?region=us-east-1` | AWS S3 |
//! | `r2://ACCOUNT_ID/bucket/prefix` | Cloudflare R2 (endpoint and `region=auto` filled in) |
//! | `s3://bucket/prefix?endpoint=http://host:8333&path_style=true` | SeaweedFS, RustFS, MinIO |
//!
//! Query parameters (`region`, `endpoint`, `path_style`, `allow_http`)
//! override the matching `[storage]` fields. Credentials normally come from
//! the environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, instance or
//! workload roles); `s3://KEY:SECRET@bucket/…` is accepted for convenience
//! (percent-encode `/` and `+` in the secret) and is always redacted when
//! printed. Parsing does no I/O.

use crate::config::StorageConfig;
use crate::error::{BambooError, Result};
use percent_encoding::percent_decode_str;
use std::fmt;
use std::path::PathBuf;

/// Where a partition's data lives, resolved from the connection string.
#[derive(Clone, Debug, PartialEq)]
pub enum StorageLocation {
    Memory,
    Local { root: PathBuf },
    S3(S3Location),
}

/// An S3-compatible bucket (AWS S3, Cloudflare R2, SeaweedFS, RustFS, …).
#[derive(Clone, Debug, PartialEq)]
pub struct S3Location {
    pub bucket: String,
    /// Key prefix inside the bucket (no leading or trailing `/`).
    pub prefix: String,
    pub region: String,
    /// Custom endpoint; `None` means AWS.
    pub endpoint: Option<String>,
    pub path_style: bool,
    pub allow_http: bool,
    /// Inline credentials from the URL; `None` means the environment chain.
    pub credentials: Option<S3Credentials>,
}

/// Inline S3 credentials. `Debug` never shows them.
#[derive(Clone, PartialEq)]
pub struct S3Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("S3Credentials(***)")
    }
}

const QUERY_KEYS: [&str; 4] = ["region", "endpoint", "path_style", "allow_http"];

fn err(msg: impl Into<String>) -> BambooError {
    BambooError::Config(msg.into())
}

fn parse_bool(key: &str, v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(err(format!(
            "storage URL parameter `{key}` must be true or false, got `{v}`"
        ))),
    }
}

fn decode(s: &str, what: &str) -> Result<String> {
    percent_decode_str(s)
        .decode_utf8()
        .map(|c| c.into_owned())
        .map_err(|_| err(format!("{what} in the storage URL is not valid UTF-8")))
}

fn validate_bucket(b: &str, url: &str) -> Result<()> {
    if b.is_empty() {
        return Err(err(format!("missing bucket in `{}`", redact(url))));
    }
    if !b
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
    {
        return Err(err(format!(
            "invalid bucket name `{b}` (letters, digits, `-`, `.` and `_` only)"
        )));
    }
    Ok(())
}

impl StorageConfig {
    /// Resolve the connection string (plus the `[storage]` fields it does not
    /// override) into a concrete location.
    pub fn resolve(&self) -> Result<StorageLocation> {
        let url = self.url.trim();
        if url.is_empty() {
            return Err(err(
                "no storage configured: pass --storage, set BAMBOO_STORAGE_URL, or set [storage].url",
            ));
        }
        if url == "memory://" || url == "memory:" {
            return Ok(StorageLocation::Memory);
        }
        if url.starts_with('/') {
            return Ok(StorageLocation::Local {
                root: PathBuf::from(url),
            });
        }
        if let Some(path) = url.strip_prefix("file://") {
            if !path.starts_with('/') {
                return Err(err(format!(
                    "file:// URLs must be absolute (file:///abs/path), got `{url}`"
                )));
            }
            return Ok(StorageLocation::Local {
                root: PathBuf::from(decode(path, "the path")?),
            });
        }
        let (scheme, rest) = match url.split_once("://") {
            Some((s, r)) if s.eq_ignore_ascii_case("s3") || s.eq_ignore_ascii_case("r2") => {
                (s.to_ascii_lowercase(), r)
            }
            _ => {
                return Err(err(format!(
                    "unsupported storage URL `{}` (expected file://, s3://, r2:// or memory://)",
                    redact(url)
                )))
            }
        };
        if self.conditional_put != "etag" {
            return Err(err(format!(
                "storage.conditional_put must be \"etag\" (got `{}`); lease fencing requires If-Match",
                self.conditional_put
            )));
        }
        // Split `[userinfo@]host[/path][?query]`.
        let (rest, query) = match rest.split_once('?') {
            Some((r, q)) => (r, Some(q)),
            None => (rest, None),
        };
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, p),
            None => (rest, ""),
        };
        let (userinfo, host) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let credentials = match userinfo {
            None => None,
            Some(u) => {
                let (k, s) = u.split_once(':').ok_or_else(|| {
                    err("inline storage credentials must be KEY:SECRET@ (both parts)")
                })?;
                let (k, s) = (decode(k, "the access key")?, decode(s, "the secret")?);
                if k.is_empty() || s.is_empty() {
                    return Err(err(
                        "inline storage credentials must be KEY:SECRET@ (both parts)",
                    ));
                }
                Some(S3Credentials {
                    access_key_id: k,
                    secret_access_key: s,
                })
            }
        };

        let mut loc = S3Location {
            bucket: String::new(),
            prefix: String::new(),
            region: self.region.clone(),
            endpoint: (!self.endpoint.is_empty()).then(|| self.endpoint.clone()),
            path_style: self.path_style,
            allow_http: self.allow_http,
            credentials,
        };
        for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = decode(v, "a parameter")?;
            match k {
                "region" => loc.region = v,
                "endpoint" => loc.endpoint = (!v.is_empty()).then_some(v),
                "path_style" => loc.path_style = parse_bool(k, &v)?,
                "allow_http" => loc.allow_http = parse_bool(k, &v)?,
                other => {
                    return Err(err(format!(
                        "unknown storage URL parameter `{other}` (expected one of {})",
                        QUERY_KEYS.join(", ")
                    )))
                }
            }
        }

        let path = path.trim_matches('/');
        if scheme == "r2" {
            if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(err(format!(
                    "r2:// URLs are r2://ACCOUNT_ID/bucket[/prefix]; `{host}` is not an account id"
                )));
            }
            let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
            validate_bucket(bucket, url)?;
            loc.bucket = bucket.to_string();
            loc.prefix = prefix.trim_matches('/').to_string();
            if loc.endpoint.is_none() {
                loc.endpoint = Some(format!("https://{host}.r2.cloudflarestorage.com"));
            }
        } else {
            validate_bucket(host, url)?;
            loc.bucket = host.to_string();
            loc.prefix = path.to_string();
        }
        if let Some(ep) = &loc.endpoint {
            if ep.starts_with("http://") {
                // An explicit plain-HTTP endpoint is a deliberate choice
                // (local SeaweedFS/RustFS/MinIO).
                loc.allow_http = true;
            } else if !ep.starts_with("https://") {
                return Err(err(format!(
                    "storage endpoint `{ep}` must start with https:// or http://"
                )));
            }
        }
        if loc.region.is_empty() {
            loc.region = "auto".into();
        }
        Ok(StorageLocation::S3(loc))
    }

    /// The connection string with any inline credentials replaced by `***`,
    /// safe for logs and error messages.
    pub fn redacted_url(&self) -> String {
        redact(&self.url)
    }
}

/// Replace `user:pass@` in a URL with `***@`.
pub fn redact(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let after = &url[scheme_end + 3..];
    let authority_end = after.find(['/', '?']).unwrap_or(after.len());
    match after[..authority_end].rfind('@') {
        Some(at) => format!("{}***@{}", &url[..scheme_end + 3], &after[at + 1..]),
        None => url.to_string(),
    }
}

impl StorageLocation {
    /// `true` when data leaves the machine (and the network can fail).
    pub fn is_remote(&self) -> bool {
        matches!(self, StorageLocation::S3(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(url: &str) -> StorageConfig {
        StorageConfig {
            url: url.into(),
            ..StorageConfig::default()
        }
    }

    fn s3(url: &str) -> S3Location {
        match cfg(url).resolve().unwrap() {
            StorageLocation::S3(l) => l,
            other => panic!("expected S3, got {other:?}"),
        }
    }

    #[test]
    fn local_and_memory() {
        assert_eq!(cfg("memory://").resolve().unwrap(), StorageLocation::Memory);
        assert_eq!(
            cfg("file:///var/lib/bamboo").resolve().unwrap(),
            StorageLocation::Local {
                root: "/var/lib/bamboo".into()
            }
        );
        assert_eq!(
            cfg("/Users/me/Library/Application Support/bamboo/data")
                .resolve()
                .unwrap(),
            StorageLocation::Local {
                root: "/Users/me/Library/Application Support/bamboo/data".into()
            }
        );
        assert_eq!(
            cfg("file:///tmp/with%20space").resolve().unwrap(),
            StorageLocation::Local {
                root: "/tmp/with space".into()
            }
        );
        assert!(cfg("file://relative").resolve().is_err());
        assert!(cfg("").resolve().is_err());
        assert!(cfg("ftp://x").resolve().is_err());
    }

    #[test]
    fn aws_s3_with_parameters() {
        let l = s3("s3://my-bucket/team/prod/?region=us-east-1");
        assert_eq!(l.bucket, "my-bucket");
        assert_eq!(l.prefix, "team/prod");
        assert_eq!(l.region, "us-east-1");
        assert_eq!(l.endpoint, None);
        assert!(!l.path_style && !l.allow_http && l.credentials.is_none());
        let l = s3("s3://b");
        assert_eq!((l.prefix.as_str(), l.region.as_str()), ("", "auto"));
    }

    #[test]
    fn cloudflare_r2_expands_endpoint() {
        let l = s3("r2://0123abcd/bamboo-memory/prod");
        assert_eq!(l.bucket, "bamboo-memory");
        assert_eq!(l.prefix, "prod");
        assert_eq!(l.region, "auto");
        assert_eq!(
            l.endpoint.as_deref(),
            Some("https://0123abcd.r2.cloudflarestorage.com")
        );
        assert!(cfg("r2://acct").resolve().is_err(), "bucket required");
        assert!(cfg("r2://not-hex!/b").resolve().is_err());
    }

    #[test]
    fn s3_compatible_stores() {
        let l = s3("s3://bucket/p?endpoint=http://127.0.0.1:8333&path_style=true");
        assert_eq!(l.endpoint.as_deref(), Some("http://127.0.0.1:8333"));
        assert!(l.path_style);
        assert!(l.allow_http, "explicit http:// endpoint implies allow_http");
        assert!(cfg("s3://b?endpoint=ftp://x").resolve().is_err());
        assert!(cfg("s3://b?path_style=maybe").resolve().is_err());
        assert!(
            cfg("s3://b?regoin=x").resolve().is_err(),
            "typos are rejected"
        );
    }

    #[test]
    fn url_overrides_config_fields() {
        let c = StorageConfig {
            url: "s3://b?region=eu-west-1".into(),
            region: "us-east-1".into(),
            endpoint: "https://s3.example.com".into(),
            path_style: true,
            ..StorageConfig::default()
        };
        let StorageLocation::S3(l) = c.resolve().unwrap() else {
            panic!()
        };
        assert_eq!(l.region, "eu-west-1");
        assert_eq!(l.endpoint.as_deref(), Some("https://s3.example.com"));
        assert!(l.path_style);
    }

    #[test]
    fn inline_credentials_are_decoded_and_redacted() {
        let url = "s3://AKIDEXAMPLE:wJalr%2FK7MDENG%2BbPx@bucket/p";
        let l = s3(url);
        let c = l.credentials.clone().unwrap();
        assert_eq!(c.access_key_id, "AKIDEXAMPLE");
        assert_eq!(c.secret_access_key, "wJalr/K7MDENG+bPx");
        assert_eq!(format!("{c:?}"), "S3Credentials(***)");
        assert!(!format!("{l:?}").contains("wJalr"));
        assert_eq!(cfg(url).redacted_url(), "s3://***@bucket/p");
        assert_eq!(redact("r2://acct/b"), "r2://acct/b");
        assert_eq!(redact("s3://k:s@b?endpoint=x"), "s3://***@b?endpoint=x");
        assert!(cfg("s3://onlykey@b").resolve().is_err());
        assert!(cfg("s3://:secret@b").resolve().is_err());
        // Errors never echo the secret.
        let e = cfg("s3://k:topsecret@").resolve().unwrap_err().to_string();
        assert!(!e.contains("topsecret"), "{e}");
    }

    #[test]
    fn conditional_put_must_be_etag() {
        let c = StorageConfig {
            url: "s3://b".into(),
            conditional_put: "disabled".into(),
            ..StorageConfig::default()
        };
        assert!(c.resolve().is_err());
    }

    #[test]
    fn remote_flag() {
        assert!(cfg("r2://a/b").resolve().unwrap().is_remote());
        assert!(!cfg("/x").resolve().unwrap().is_remote());
    }
}
