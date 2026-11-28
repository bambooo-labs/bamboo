// SPDX-License-Identifier: Elastic-2.0
//! `bamboo mcp`: the stdio transport of the MCP server.
//!
//! Desktop apps start `bamboo mcp` and speak newline-delimited JSON-RPC on
//! its stdin/stdout. Each message is forwarded to a running Bamboo's
//! `POST /mcp`, so the tools behave exactly as over HTTP. Logs go to stderr;
//! stdout carries protocol messages only.

use serde_json::{json, Value as J};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Default Bamboo address when neither `--url` nor `BAMBOO_URL` is set.
pub const DEFAULT_URL: &str = "http://127.0.0.1:8080";

/// JSON-RPC error code for "Bamboo is unreachable or refused the call".
const SERVER_ERROR: i64 = -32000;

pub struct Bridge {
    client: reqwest::Client,
    endpoint: String,
    token: Option<String>,
}

impl Bridge {
    pub fn new(url: &str, token: Option<String>) -> anyhow::Result<Self> {
        let base = url.trim().trim_end_matches('/');
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            anyhow::bail!("--url must start with http:// or https://, got `{url}`");
        }
        let endpoint = if base.ends_with("/mcp") {
            base.to_string()
        } else {
            format!("{base}/mcp")
        };
        Ok(Bridge {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()?,
            endpoint,
            token: token.filter(|t| !t.trim().is_empty()),
        })
    }

    /// Forward one line; returns the line to print, if any.
    pub async fn forward(&self, line: &str) -> Option<String> {
        let parsed: Option<J> = serde_json::from_str(line).ok();
        let id = parsed.as_ref().and_then(|m| m.get("id")).cloned();
        let fail = |msg: String| -> Option<String> {
            tracing::warn!("{msg}");
            // Only requests (with an id) get an answer; notifications are dropped.
            id.clone().map(|id| {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": SERVER_ERROR, "message": msg}})
                    .to_string()
            })
        };
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(line.to_string());
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                return fail(format!(
                    "cannot reach Bamboo at {}: {} (is `bamboo serve` running?)",
                    self.endpoint,
                    e.without_url()
                ))
            }
        };
        let status = resp.status();
        let body = resp.bytes().await.unwrap_or_default();
        if status == reqwest::StatusCode::ACCEPTED || (status.is_success() && body.is_empty()) {
            return None;
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return fail(
                "Bamboo refused the request: set BAMBOO_TOKEN to a token from `bamboo token create`"
                    .into(),
            );
        }
        match serde_json::from_slice::<J>(&body) {
            // JSON-RPC replies (including parse errors) pass through on one line.
            Ok(v) if v.get("jsonrpc").is_some() || v.is_array() => Some(v.to_string()),
            Ok(v) => fail(format!(
                "Bamboo returned {status}: {}",
                v.pointer("/error/message")
                    .and_then(J::as_str)
                    .unwrap_or("unexpected response")
            )),
            Err(_) => fail(format!("Bamboo returned {status} with a non-JSON body")),
        }
    }

    /// Pump `input` lines to Bamboo and replies to `output` until EOF.
    pub async fn run(
        &self,
        input: impl AsyncBufRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
    ) -> anyhow::Result<()> {
        let mut lines = input.lines();
        while let Some(line) = lines.next_line().await? {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(reply) = self.forward(line).await {
                output.write_all(reply.as_bytes()).await?;
                output.write_all(b"\n").await?;
                output.flush().await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::Json;

    /// A stand-in for Bamboo's `/mcp`: echoes requests, 202s notifications,
    /// 401s without the right token.
    async fn server() -> String {
        let app = axum::Router::new().route(
            "/mcp",
            post(|headers: HeaderMap, Json(m): Json<J>| async move {
                let authed = headers.get("authorization").and_then(|v| v.to_str().ok())
                    == Some("Bearer bmb_ok");
                let r: Response = if !authed {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": {"code": "UNAUTHENTICATED"}})),
                    )
                        .into_response()
                } else if let Some(id) = m.get("id") {
                    Json(json!({"jsonrpc": "2.0", "id": id, "result": {"echo": m["method"]}}))
                        .into_response()
                } else {
                    StatusCode::ACCEPTED.into_response()
                };
                r
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await });
        format!("http://{addr}")
    }

    async fn pump(b: &Bridge, input: &str) -> Vec<J> {
        let mut out = Vec::new();
        b.run(tokio::io::BufReader::new(input.as_bytes()), &mut out)
            .await
            .unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn forwards_lines_and_reports_failures() {
        let url = server().await;
        let ok = Bridge::new(&format!("{url}/"), Some("bmb_ok".into())).unwrap();
        let out = pump(
            &ok,
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":\"b\",\"method\":\"tools/list\"}\n",
        )
        .await;
        assert_eq!(out.len(), 2, "the notification gets no reply: {out:?}");
        assert_eq!(out[0]["result"]["echo"], "ping");
        assert_eq!(out[1]["id"], "b");

        let anon = Bridge::new(&url, None).unwrap();
        let out = pump(
            &anon,
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n",
        )
        .await;
        assert_eq!(out[0]["id"], 7);
        assert!(out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("BAMBOO_TOKEN"));

        let down = Bridge::new("http://127.0.0.1:9", None).unwrap();
        let out = pump(
            &down,
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/x\"}\n",
        )
        .await;
        assert_eq!(out.len(), 1);
        assert!(out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("bamboo serve"));
        assert!(Bridge::new("ftp://x", None).is_err());
    }
}
