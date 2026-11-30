// SPDX-License-Identifier: Elastic-2.0
//! Server-side embeddings, so AIs send text and never vectors.
//!
//! [`HttpEmbedder`] calls any OpenAI-compatible `POST …/embeddings`
//! endpoint (OpenAI, Ollama, LM Studio, vLLM, llama.cpp) configured in
//! `[embedding]`. The engine uses it for `memory.recall` calls without a
//! query vector; the gateway uses it for `POST /v1/remember`.

use async_trait::async_trait;
use bamboo_core::config::EmbeddingEndpoint;
use bamboo_core::error::{BambooError, Result};
use serde::Deserialize;
use std::time::Duration;

/// Most texts sent in one request.
pub const MAX_BATCH: usize = 64;
/// Longest error body quoted back to the caller.
const MAX_ERROR_BODY: usize = 300;

/// Turns texts into vectors of [`Embedder::dims`] dimensions.
#[async_trait]
pub trait Embedder: Send + Sync + std::fmt::Debug {
    fn dims(&self) -> usize;
    /// Short description for logs and `doctor` (never includes a key).
    fn describe(&self) -> String;
    /// One vector per text, in order.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}

/// Embed one text.
pub async fn embed_one(e: &dyn Embedder, text: &str) -> Result<Vec<f32>> {
    e.embed(&[text.to_string()])
        .await?
        .pop()
        .ok_or_else(|| BambooError::Unavailable("embedding service returned no vector".into()))
}

/// OpenAI-compatible HTTP embedder.
pub struct HttpEmbedder {
    client: reqwest::Client,
    endpoint: EmbeddingEndpoint,
    dims: usize,
}

impl std::fmt::Debug for HttpEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpEmbedder")
            .field("endpoint", &self.endpoint)
            .field("dims", &self.dims)
            .finish()
    }
}

#[derive(Deserialize)]
struct EmbeddingsResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

impl HttpEmbedder {
    pub fn new(endpoint: EmbeddingEndpoint, dims: usize) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(endpoint.timeout_ms))
            .build()
            .map_err(|e| BambooError::Config(format!("embedding HTTP client: {e}")))?;
        Ok(HttpEmbedder {
            client,
            endpoint,
            dims,
        })
    }

    /// Build from `[embedding]`; `Ok(None)` when embeddings are off.
    pub fn from_config(
        cfg: &bamboo_core::config::EmbeddingConfig,
        dims: usize,
    ) -> Result<Option<Self>> {
        cfg.resolve()?.map(|e| Self::new(e, dims)).transpose()
    }

    async fn call(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut body = serde_json::json!({
            "model": self.endpoint.model,
            "input": texts,
            "encoding_format": "float",
        });
        if self.endpoint.send_dimensions {
            body["dimensions"] = serde_json::json!(self.dims);
        }
        let mut req = self.client.post(&self.endpoint.url).json(&body);
        if let Some(k) = &self.endpoint.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req.send().await.map_err(|e| {
            let what = if e.is_timeout() {
                "timed out"
            } else {
                "unreachable"
            };
            BambooError::Unavailable(format!(
                "embedding service {} {what}: {}",
                self.endpoint.url,
                e.without_url()
            ))
        })?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| {
            BambooError::Unavailable(format!("embedding service response: {}", e.without_url()))
        })?;
        if !status.is_success() {
            let mut detail = String::from_utf8_lossy(&bytes).trim().to_string();
            if detail.len() > MAX_ERROR_BODY {
                let mut cut = MAX_ERROR_BODY;
                while !detail.is_char_boundary(cut) {
                    cut -= 1;
                }
                detail.truncate(cut);
                detail.push('…');
            }
            let msg = format!(
                "embedding service {} returned {status}: {detail}",
                self.endpoint.url
            );
            // Client errors (bad key, unknown model) will not fix themselves.
            return Err(if status.is_client_error() && status.as_u16() != 429 {
                BambooError::Config(msg)
            } else {
                BambooError::Unavailable(msg)
            });
        }
        let parsed: EmbeddingsResponse = serde_json::from_slice(&bytes).map_err(|e| {
            BambooError::Unavailable(format!(
                "embedding service returned an unexpected response: {e}"
            ))
        })?;
        let mut items = parsed.data;
        if items.len() != texts.len() {
            return Err(BambooError::Unavailable(format!(
                "embedding service returned {} vectors for {} texts",
                items.len(),
                texts.len()
            )));
        }
        if items.iter().all(|i| i.index.is_some()) {
            items.sort_by_key(|i| i.index);
        }
        let mut out = Vec::with_capacity(items.len());
        for i in items {
            if i.embedding.len() != self.dims {
                return Err(BambooError::Config(format!(
                    "embedding model `{}` returns {} dimensions but engine.default_vec_dims is {}; \
                     set BAMBOO_VECTOR_DIMS={} before storing data, or use a model with {} dimensions",
                    self.endpoint.model,
                    i.embedding.len(),
                    self.dims,
                    i.embedding.len(),
                    self.dims
                )));
            }
            out.push(i.embedding);
        }
        Ok(out)
    }
}

#[async_trait]
impl Embedder for HttpEmbedder {
    fn dims(&self) -> usize {
        self.dims
    }

    fn describe(&self) -> String {
        format!(
            "{} at {} ({} dimensions)",
            self.endpoint.model, self.endpoint.url, self.dims
        )
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(MAX_BATCH) {
            out.extend(self.call(chunk).await?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::Json;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<(Option<String>, serde_json::Value)>>>;

    /// A local OpenAI-compatible server: echoes `dims`-long vectors in
    /// reverse index order, or fails with `status`.
    async fn server(dims: usize, status: u16) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let app = axum::Router::new()
            .route(
                "/v1/embeddings",
                post(
                    move |State(seen): State<Seen>,
                          headers: HeaderMap,
                          Json(b): Json<serde_json::Value>| async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        seen.lock().unwrap().push((auth, b.clone()));
                        if status != 200 {
                            return (
                                StatusCode::from_u16(status).unwrap(),
                                Json(serde_json::json!({"error": "x".repeat(400)})),
                            );
                        }
                        let n = b["input"].as_array().map_or(0, Vec::len);
                        let data: Vec<_> = (0..n)
                            .rev()
                            .map(|i| {
                                let mut v = vec![0.0f32; dims];
                                v[i % dims] = 1.0;
                                serde_json::json!({"index": i, "embedding": v})
                            })
                            .collect();
                        (StatusCode::OK, Json(serde_json::json!({"data": data})))
                    },
                ),
            )
            .with_state(seen.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await });
        (format!("http://{addr}/v1"), seen)
    }

    fn embedder(url: &str, dims: usize, key: Option<&str>, send_dims: bool) -> HttpEmbedder {
        let cfg = bamboo_core::config::EmbeddingConfig {
            url: url.into(),
            model: "test-model".into(),
            send_dimensions: Some(send_dims),
            timeout_ms: Some(2_000),
            api_key: key.map(str::to_string),
        };
        HttpEmbedder::from_config(&cfg, dims).unwrap().unwrap()
    }

    #[tokio::test]
    async fn embeds_in_order_with_batches_and_key() {
        let (url, seen) = server(4, 200).await;
        let e = embedder(&url, 4, Some("sk-test"), true);
        let texts: Vec<String> = (0..MAX_BATCH + 3).map(|i| format!("t{i}")).collect();
        let v = e.embed(&texts).await.unwrap();
        assert_eq!(v.len(), texts.len());
        assert_eq!(v[1], vec![0.0, 1.0, 0.0, 0.0], "sorted by index");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2, "split into batches of {MAX_BATCH}");
            assert_eq!(seen[0].0.as_deref(), Some("Bearer sk-test"));
            assert_eq!(seen[0].1["model"], "test-model");
            assert_eq!(seen[0].1["dimensions"], 4);
        }
        assert!(!format!("{e:?}{}", e.describe()).contains("sk-test"));
        assert_eq!(embed_one(&e, "x").await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn explains_failures() {
        let (url, seen) = server(3, 200).await;
        let e = embedder(&url, 4, None, false);
        let err = e.embed(&["a".into()]).await.unwrap_err();
        assert!(matches!(err, BambooError::Config(_)), "{err}");
        assert!(err.to_string().contains("BAMBOO_VECTOR_DIMS=3"), "{err}");
        assert!(seen.lock().unwrap()[0].1.get("dimensions").is_none());
        assert!(seen.lock().unwrap()[0].0.is_none(), "no key, no header");

        let (url, _) = server(4, 401).await;
        let err = embedder(&url, 4, None, false)
            .embed(&["a".into()])
            .await
            .unwrap_err();
        assert!(matches!(err, BambooError::Config(_)), "{err}");
        assert!(
            err.to_string().contains("401") && err.to_string().len() < 500,
            "{err}"
        );

        let (url, _) = server(4, 503).await;
        let err = embedder(&url, 4, None, false)
            .embed(&["a".into()])
            .await
            .unwrap_err();
        assert!(err.is_retryable(), "{err}");

        let err = embedder("http://127.0.0.1:9/v1", 4, None, false)
            .embed(&["a".into()])
            .await
            .unwrap_err();
        assert!(
            err.is_retryable() && err.to_string().contains("unreachable"),
            "{err}"
        );
        assert!(HttpEmbedder::from_config(&Default::default(), 4)
            .unwrap()
            .is_none());
    }
}
