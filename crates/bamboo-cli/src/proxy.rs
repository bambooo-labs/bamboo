// SPDX-License-Identifier: Elastic-2.0
//! `bamboo proxy`: give an existing app memory by changing its API base URL.
//!
//! The app points its OpenAI or Anthropic client at the proxy. For
//! `POST …/chat/completions` (OpenAI-compatible) and `POST …/messages`
//! (Anthropic), the proxy recalls memory for the latest user message and
//! adds the `<memory>` block as system context, then forwards the request,
//! with the app's own API key, to the real provider and streams the answer
//! back unchanged. Every other request passes through untouched.
//!
//! * If Bamboo is unreachable, requests are forwarded without memory
//!   (`x-bamboo-memory: unavailable`), so the app keeps working.
//! * `x-bamboo-token` on a request selects whose memory to use (multi-user
//!   apps); otherwise `--token`. `x-bamboo-memory: off` skips memory.
//! * `--remember` also stores each latest user message as a private memory.
//! * `--suggest` holds it as a suggested memory instead; nothing is stored
//!   until the person approves it (`GET /v1/suggestions` on Bamboo).

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::TryStreamExt;
use serde_json::{json, Value as J};
use std::sync::Arc;
use std::time::Duration;

/// Largest request body the proxy reads (images in chat requests are big).
pub const MAX_BODY: usize = 64 * 1024 * 1024;
/// Longest query text sent to recall.
const MAX_QUERY_CHARS: usize = 2_000;
/// Recall must not slow the app down much.
const RECALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Expand `openai` / `anthropic` or take a base URL (including `/v1`).
pub fn resolve_upstream(s: &str) -> anyhow::Result<String> {
    let s = s.trim().trim_end_matches('/');
    let url = match s.to_ascii_lowercase().as_str() {
        "openai" => "https://api.openai.com/v1".to_string(),
        "anthropic" => "https://api.anthropic.com/v1".to_string(),
        _ if s.starts_with("http://") || s.starts_with("https://") => s.to_string(),
        _ => anyhow::bail!(
            "--upstream must be `openai`, `anthropic` or an http(s) base URL, got `{s}`"
        ),
    };
    Ok(url)
}

/// What the proxy does.
#[derive(Clone, Debug)]
pub struct ProxyConfig {
    /// Provider base URL, e.g. `https://api.openai.com/v1`.
    pub upstream: String,
    /// Bamboo's HTTP address.
    pub memory: String,
    /// Default Bamboo token (requests may override with `x-bamboo-token`).
    pub token: Option<String>,
    pub k: usize,
    pub token_budget: usize,
    /// Store each latest user message as a memory.
    pub remember: bool,
    /// Hold each latest user message as a suggested memory instead.
    pub suggest: bool,
}

/// Longest message held as a suggestion: suggestions are single facts.
const MAX_SUGGESTION_BYTES: usize = 2_048;

struct Proxy {
    cfg: ProxyConfig,
    client: reqwest::Client,
}

/// The proxy app.
pub fn app(cfg: ProxyConfig) -> anyhow::Result<axum::Router> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?;
    let p = Arc::new(Proxy { cfg, client });
    Ok(axum::Router::new().fallback(handle).with_state(p))
}

/// Which API a request speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    OpenAi,
    Anthropic,
    Other,
}

fn kind_of(method: &axum::http::Method, path: &str) -> Kind {
    if method != axum::http::Method::POST {
        return Kind::Other;
    }
    if path.ends_with("/chat/completions") {
        Kind::OpenAi
    } else if path.ends_with("/messages") {
        Kind::Anthropic
    } else {
        Kind::Other
    }
}

/// Text of a message's `content` (a string or a list of parts).
fn content_text(c: &J) -> String {
    match c {
        J::String(s) => s.clone(),
        J::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                J::String(s) => Some(s.clone()),
                _ if p.get("type").and_then(J::as_str) == Some("text") => {
                    p.get("text").and_then(J::as_str).map(str::to_string)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The latest user message's text.
fn last_user_text(body: &J) -> Option<String> {
    let msgs = body.get("messages")?.as_array()?;
    // Skip user turns that only carry tool results (Anthropic tool loops).
    msgs.iter()
        .rev()
        .filter(|m| m.get("role").and_then(J::as_str) == Some("user"))
        .find_map(|m| {
            let t = content_text(m.get("content")?);
            let t = t.trim();
            (!t.is_empty()).then(|| t.chars().take(MAX_QUERY_CHARS).collect())
        })
}

/// Does the request end with a new user message? Tool-calling round trips
/// (OpenAI `tool` messages, Anthropic `tool_result` blocks) and retries
/// resend old history, which must not be remembered again.
fn ends_with_user_text(body: &J) -> bool {
    let Some(last) = body
        .get("messages")
        .and_then(J::as_array)
        .and_then(|m| m.last())
    else {
        return false;
    };
    last.get("role").and_then(J::as_str) == Some("user")
        && last
            .get("content")
            .is_some_and(|c| !content_text(c).trim().is_empty())
}

/// Idempotency key for remembering `text` for `token`: the same message
/// from the same caller is stored once, however often it is resent.
fn remember_key(token: Option<&str>, text: &str) -> String {
    let d = ring::digest::digest(
        &ring::digest::SHA256,
        format!("{}\n{text}", token.unwrap_or("")).as_bytes(),
    );
    let hex: String = d
        .as_ref()
        .iter()
        .take(20)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("proxy-{hex}")
}

/// Add the memory block as system context.
fn inject(kind: Kind, body: &mut J, block: &str) {
    match kind {
        Kind::OpenAi => {
            if let Some(msgs) = body.get_mut("messages").and_then(J::as_array_mut) {
                // After the app's own leading system/developer messages.
                let at = msgs
                    .iter()
                    .take_while(|m| {
                        matches!(
                            m.get("role").and_then(J::as_str),
                            Some("system" | "developer")
                        )
                    })
                    .count();
                msgs.insert(at, json!({"role": "system", "content": block}));
            }
        }
        Kind::Anthropic => {
            let Some(obj) = body.as_object_mut() else {
                return;
            };
            let next = match obj.remove("system") {
                None | Some(J::Null) => J::String(block.to_string()),
                Some(J::String(s)) if s.trim().is_empty() => J::String(block.to_string()),
                Some(J::String(s)) => J::String(format!("{s}\n\n{block}")),
                Some(J::Array(mut parts)) => {
                    parts.push(json!({"type": "text", "text": block}));
                    J::Array(parts)
                }
                Some(other) => other,
            };
            obj.insert("system".into(), next);
        }
        Kind::Other => {}
    }
}

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn forwardable(name: &HeaderName) -> bool {
    let n = name.as_str();
    !(HOP_BY_HOP.contains(&n) || n == "host" || n == "content-length" || n.starts_with("x-bamboo-"))
}

impl Proxy {
    fn bamboo_token<'a>(&'a self, headers: &'a HeaderMap) -> Option<&'a str> {
        headers
            .get("x-bamboo-token")
            .and_then(|v| v.to_str().ok())
            .or(self.cfg.token.as_deref())
    }

    /// `(block, facts)` or `None` when Bamboo is unreachable.
    async fn recall(&self, query: &str, token: Option<&str>) -> Option<(String, usize)> {
        let mut req = self
            .client
            .post(format!("{}/v1/recall", self.cfg.memory))
            .timeout(RECALL_TIMEOUT)
            .json(&json!({"query": query, "k": self.cfg.k, "token_budget": self.cfg.token_budget}));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                tracing::warn!("memory recall failed: Bamboo returned {}", r.status());
                return None;
            }
            Err(e) => {
                tracing::warn!("memory recall failed: {}", e.without_url());
                return None;
            }
        };
        let v: J = resp.json().await.ok()?;
        let facts = v.get("facts").and_then(J::as_array).map_or(0, Vec::len);
        Some((v.get("context")?.as_str()?.to_string(), facts))
    }

    fn remember(&self, text: String, model: String, token: Option<String>) {
        let source = format!("proxy://{model}");
        let req = if self.cfg.suggest {
            // Too long for one fact, or cut short for recall.
            if text.len() > MAX_SUGGESTION_BYTES || text.chars().count() >= MAX_QUERY_CHARS {
                return;
            }
            // Suggestions are deduplicated by text, so retries are harmless.
            self.client
                .post(format!("{}/v1/suggestions", self.cfg.memory))
                .json(&json!({"suggestions": [{"text": text, "source": source}]}))
        } else {
            let key = remember_key(token.as_deref(), &text);
            self.client
                .post(format!("{}/v1/remember", self.cfg.memory))
                .json(&json!({"text": text, "source": source, "idempotency_key": key}))
        }
        .timeout(RECALL_TIMEOUT);
        let req = match token {
            Some(t) => req.bearer_auth(t),
            None => req,
        };
        tokio::spawn(async move {
            match req.send().await {
                Ok(r) if r.status().is_success() => {}
                Ok(r) => tracing::warn!("remember failed: Bamboo returned {}", r.status()),
                Err(e) => tracing::warn!("remember failed: {}", e.without_url()),
            }
        });
    }
}

fn bad_gateway(msg: String) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        axum::Json(json!({"error": {"type": "bamboo_proxy_error", "message": msg}})),
    )
        .into_response()
}

async fn handle(State(p): State<Arc<Proxy>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_string();
    let query = parts
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let mut bytes = match axum::body::to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) => return bad_gateway(format!("reading the request body: {e}")),
    };
    let kind = kind_of(&parts.method, &path);
    let wants_memory = parts
        .headers
        .get("x-bamboo-memory")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| !v.eq_ignore_ascii_case("off"));
    let mut status_header = None;
    if kind != Kind::Other && wants_memory {
        if let Ok(mut json_body) = serde_json::from_slice::<J>(&bytes) {
            if let Some(text) = last_user_text(&json_body) {
                let token = p.bamboo_token(&parts.headers).map(str::to_string);
                match p.recall(&text, token.as_deref()).await {
                    Some((block, facts)) if facts > 0 => {
                        inject(kind, &mut json_body, &block);
                        if let Ok(b) = serde_json::to_vec(&json_body) {
                            bytes = b.into();
                        }
                        status_header = Some(format!("facts={facts}"));
                    }
                    Some(_) => status_header = Some("facts=0".into()),
                    None => status_header = Some("unavailable".into()),
                }
                if (p.cfg.remember || p.cfg.suggest) && ends_with_user_text(&json_body) {
                    let model = json_body
                        .get("model")
                        .and_then(J::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    p.remember(text, model, token);
                }
            }
        }
    }

    let rel = path.strip_prefix("/v1").unwrap_or(&path);
    let url = format!("{}{rel}{query}", p.cfg.upstream);
    let mut up = p.client.request(parts.method.clone(), &url).body(bytes);
    for (name, value) in &parts.headers {
        if forwardable(name) {
            up = up.header(name, value);
        }
    }
    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            return bad_gateway(format!(
                "cannot reach {}: {}",
                p.cfg.upstream,
                e.without_url()
            ))
        }
    };
    let mut out = Response::builder().status(resp.status().as_u16());
    for (name, value) in resp.headers() {
        if forwardable(name) {
            out = out.header(name, value);
        }
    }
    if let Some(s) = status_header.and_then(|s| HeaderValue::from_str(&s).ok()) {
        out = out.header("x-bamboo-memory", s);
    }
    let stream = resp.bytes_stream().map_err(std::io::Error::other);
    out.body(Body::from_stream(stream))
        .unwrap_or_else(|e| bad_gateway(format!("building the response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use std::sync::Mutex;

    type Seen = Arc<Mutex<Vec<(HeaderMap, J, String)>>>;

    async fn serve(router: axum::Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, router).await });
        format!("http://{addr}")
    }

    /// A provider that records requests; streams SSE when asked to.
    async fn upstream(seen: Seen) -> String {
        let r = axum::Router::new().fallback(move |req: Request| {
            let seen = seen.clone();
            async move {
                let (parts, body) = req.into_parts();
                let b = axum::body::to_bytes(body, MAX_BODY).await.unwrap();
                let j: J = serde_json::from_slice(&b).unwrap_or(J::Null);
                let stream = j.get("stream").and_then(J::as_bool).unwrap_or(false);
                seen.lock().unwrap().push((
                    parts.headers,
                    j,
                    format!(
                        "{}{}",
                        parts.uri.path(),
                        parts
                            .uri
                            .query()
                            .map(|q| format!("?{q}"))
                            .unwrap_or_default()
                    ),
                ));
                if stream {
                    (
                        [("content-type", "text/event-stream")],
                        "data: {\"delta\":\"hi\"}\n\ndata: [DONE]\n\n",
                    )
                        .into_response()
                } else {
                    axum::Json(json!({"id": "resp-1", "ok": true})).into_response()
                }
            }
        });
        serve(r).await
    }

    /// A Bamboo stand-in: one fact for any query, records remembers.
    async fn bamboo(facts: usize, remembered: Seen) -> String {
        let r = axum::Router::new()
            .route(
                "/v1/recall",
                post(move |headers: HeaderMap, axum::Json(b): axum::Json<J>| async move {
                    let who = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("none").to_string();
                    let facts: Vec<J> = (0..facts).map(|i| json!({"n": i + 1})).collect();
                    axum::Json(json!({
                        "context": format!("<memory query=\"{}\" who=\"{who}\">[1] Alex prefers tea</memory>", b["query"].as_str().unwrap()),
                        "facts": facts,
                    }))
                }),
            )
            .route(
                "/v1/remember",
                post({
                    let remembered = remembered.clone();
                    move |headers: HeaderMap, axum::Json(b): axum::Json<J>| {
                        let remembered = remembered.clone();
                        async move {
                            remembered.lock().unwrap().push((headers, b, "remember".into()));
                            axum::Json(json!({"id": "x"}))
                        }
                    }
                }),
            )
            .route(
                "/v1/suggestions",
                post(move |headers: HeaderMap, axum::Json(b): axum::Json<J>| {
                    let remembered = remembered.clone();
                    async move {
                        remembered.lock().unwrap().push((headers, b, "suggest".into()));
                        axum::Json(json!({"results": []}))
                    }
                }),
            );
        serve(r).await
    }

    async fn proxy(up: &str, memory: &str, remember: bool) -> String {
        proxy_with(up, memory, remember, false).await
    }

    async fn proxy_with(up: &str, memory: &str, remember: bool, suggest: bool) -> String {
        serve(
            app(ProxyConfig {
                upstream: up.into(),
                memory: memory.into(),
                token: Some("bmb_default".into()),
                k: 5,
                token_budget: 800,
                remember,
                suggest,
            })
            .unwrap(),
        )
        .await
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn openai_requests_get_memory_and_keep_their_key() {
        let seen: Seen = Arc::default();
        let remembered: Seen = Arc::default();
        let up = upstream(seen.clone()).await;
        let mem = bamboo(1, remembered.clone()).await;
        let px = proxy(&format!("{up}/v1"), &mem, true).await;
        let r = client()
            .post(format!("{px}/v1/chat/completions?api-version=1"))
            .header("authorization", "Bearer sk-app-key")
            .json(&json!({"model": "gpt-x", "messages": [
                {"role": "system", "content": "You are helpful."},
                {"role": "user", "content": "old question"},
                {"role": "assistant", "content": "old answer"},
                {"role": "user", "content": [{"type": "text", "text": "what does Alex drink?"}, {"type": "image_url", "image_url": {"url": "x"}}]}
            ]}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["x-bamboo-memory"], "facts=1");
        assert_eq!(r.json::<J>().await.unwrap()["id"], "resp-1");
        let (h, body, path) = seen.lock().unwrap()[0].clone();
        assert_eq!(path, "/v1/chat/completions?api-version=1");
        assert_eq!(
            h["authorization"], "Bearer sk-app-key",
            "the app's key goes to the provider"
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0]["content"], "You are helpful.");
        assert_eq!(
            msgs[1]["role"], "system",
            "memory follows the app's system prompt"
        );
        let block = msgs[1]["content"].as_str().unwrap();
        assert!(
            block.contains("query=\"what does Alex drink?\"")
                && block.contains("Bearer bmb_default"),
            "{block}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rem = remembered.lock().unwrap();
        assert_eq!(rem[0].1["text"], "what does Alex drink?");
        assert_eq!(rem[0].1["source"], "proxy://gpt-x");
        assert!(rem[0].1["idempotency_key"]
            .as_str()
            .unwrap()
            .starts_with("proxy-"));
    }

    #[tokio::test]
    async fn anthropic_system_prompts_and_streaming() {
        let seen: Seen = Arc::default();
        let up = upstream(seen.clone()).await;
        let mem = bamboo(2, Arc::default()).await;
        let px = proxy(&up, &mem, false).await;
        let send = |body: J| {
            client()
                .post(format!("{px}/v1/messages"))
                .header("x-api-key", "sk-ant")
                .header("x-bamboo-token", "bmb_user42")
                .json(&body)
                .send()
        };
        send(json!({"model": "c", "system": "Be brief.", "messages": [{"role": "user", "content": "tea?"}]})).await.unwrap();
        send(json!({"model": "c", "system": [{"type": "text", "text": "Be brief."}], "messages": [{"role": "user", "content": "tea?"}]})).await.unwrap();
        let r = send(json!({"model": "c", "stream": true, "messages": [{"role": "user", "content": "tea?"}]})).await.unwrap();
        assert_eq!(r.headers()["content-type"], "text/event-stream");
        assert_eq!(
            r.text().await.unwrap(),
            "data: {\"delta\":\"hi\"}\n\ndata: [DONE]\n\n"
        );
        let seen = seen.lock().unwrap();
        let s0 = seen[0].1["system"].as_str().unwrap();
        assert!(
            s0.starts_with("Be brief.\n\n<memory") && s0.contains("Bearer bmb_user42"),
            "{s0}"
        );
        assert_eq!(seen[1].1["system"][1]["type"], "text");
        assert!(seen[2].1["system"].as_str().unwrap().starts_with("<memory"));
        assert_eq!(seen[0].2, "/messages", "base URL without /v1");
        assert_eq!(seen[0].0["x-api-key"], "sk-ant");
        assert!(
            seen[0].0.get("x-bamboo-token").is_none(),
            "Bamboo headers stay with the proxy"
        );
    }

    #[tokio::test]
    async fn fails_open_and_passes_other_calls_through() {
        let seen: Seen = Arc::default();
        let up = upstream(seen.clone()).await;
        let px = proxy(&format!("{up}/v1"), "http://127.0.0.1:9", false).await;
        let body = json!({"model": "m", "messages": [{"role": "user", "content": "hello"}]});
        let r = client()
            .post(format!("{px}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            (
                r.status().as_u16(),
                r.headers()["x-bamboo-memory"].to_str().unwrap()
            ),
            (200, "unavailable")
        );
        let none = bamboo(0, Arc::default()).await;
        let px0 = proxy(&format!("{up}/v1"), &none, false).await;
        let r = client()
            .post(format!("{px0}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.headers()["x-bamboo-memory"], "facts=0");
        let r = client()
            .post(format!("{px0}/v1/chat/completions"))
            .header("x-bamboo-memory", "off")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert!(r.headers().get("x-bamboo-memory").is_none());
        client()
            .get(format!("{px0}/v1/models"))
            .send()
            .await
            .unwrap();
        {
            let seen = seen.lock().unwrap();
            for i in 0..3 {
                assert_eq!(seen[i].1, body, "unchanged when there is no memory to add");
            }
            assert_eq!(seen[3].2, "/v1/models");
        }

        let dead = proxy("http://127.0.0.1:9/v1", &none, false).await;
        let r = client()
            .post(format!("{dead}/v1/chat/completions"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 502);
    }

    #[tokio::test]
    async fn remember_only_new_user_turns() {
        let seen: Seen = Arc::default();
        let remembered: Seen = Arc::default();
        let up = upstream(seen.clone()).await;
        let mem = bamboo(1, remembered.clone()).await;
        let px = proxy(&format!("{up}/v1"), &mem, true).await;
        let ask = json!({"model": "m", "messages": [{"role": "user", "content": "book a table for two"}]});
        // The same turn sent twice (a client retry).
        for _ in 0..2 {
            client()
                .post(format!("{px}/v1/chat/completions"))
                .json(&ask)
                .send()
                .await
                .unwrap();
        }
        // A tool-calling round trip resends the history and ends with a tool result.
        let tool_round = json!({"model": "m", "messages": [
            {"role": "user", "content": "book a table for two"},
            {"role": "assistant", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "book", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "booked"}
        ]});
        client()
            .post(format!("{px}/v1/chat/completions"))
            .json(&tool_round)
            .send()
            .await
            .unwrap();
        // Anthropic: a user turn that only carries a tool result.
        let anthropic_round = json!({"model": "c", "messages": [
            {"role": "user", "content": "book a table for two"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "book", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "booked"}]}
        ]});
        client()
            .post(format!("{px}/v1/messages"))
            .json(&anthropic_round)
            .send()
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let rem = remembered.lock().unwrap().clone();
        assert_eq!(rem.len(), 2, "only the two copies of the real user turn");
        assert_eq!(
            rem[0].1["idempotency_key"], rem[1].1["idempotency_key"],
            "a resend carries the same key, so Bamboo stores it once"
        );
        // Memory is still added on the tool rounds.
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[2].1["messages"][0]["role"], "system");
        assert!(seen[3].1["system"]
            .as_str()
            .unwrap()
            .contains("book a table for two"));
        assert_ne!(remember_key(Some("a"), "t"), remember_key(Some("b"), "t"));
        assert!(!ends_with_user_text(&json!({"messages": []})));
    }

    #[tokio::test]
    async fn suggest_holds_user_turns_for_approval() {
        let seen: Seen = Arc::default();
        let held: Seen = Arc::default();
        let up = upstream(seen.clone()).await;
        let mem = bamboo(1, held.clone()).await;
        let px = proxy_with(&format!("{up}/v1"), &mem, false, true).await;
        for text in [
            "deploys go out on Tuesdays",
            &"x".repeat(MAX_SUGGESTION_BYTES + 1),
        ] {
            client()
                .post(format!("{px}/v1/chat/completions"))
                .header("x-bamboo-token", "bmb_alice")
                .json(&json!({"model": "m", "messages": [{"role": "user", "content": text}]}))
                .send()
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let held = held.lock().unwrap().clone();
        assert_eq!(held.len(), 1, "too long for one fact: not suggested");
        let (headers, body, route) = &held[0];
        assert_eq!(route, "suggest", "suggested, not stored");
        assert_eq!(
            body["suggestions"][0],
            json!({"text": "deploys go out on Tuesdays", "source": "proxy://m"})
        );
        assert_eq!(headers["authorization"], "Bearer bmb_alice");
    }

    #[test]
    fn upstreams_and_helpers() {
        assert_eq!(
            resolve_upstream("OpenAI").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            resolve_upstream("anthropic").unwrap(),
            "https://api.anthropic.com/v1"
        );
        assert_eq!(
            resolve_upstream("http://localhost:11434/v1/").unwrap(),
            "http://localhost:11434/v1"
        );
        assert!(resolve_upstream("ftp://x").is_err());
        assert_eq!(last_user_text(&json!({"messages": []})), None);
        assert_eq!(
            last_user_text(&json!({"messages": [{"role": "user", "content": "  "}]})),
            None
        );
        let long = "x".repeat(5_000);
        assert_eq!(
            last_user_text(&json!({"messages": [{"role": "user", "content": long}]}))
                .unwrap()
                .len(),
            MAX_QUERY_CHARS
        );
        assert_eq!(
            kind_of(&axum::http::Method::GET, "/v1/chat/completions"),
            Kind::Other
        );
    }
}
