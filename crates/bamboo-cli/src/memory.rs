// SPDX-License-Identifier: Elastic-2.0
//! `bamboo recall` and `bamboo remember`: memory from a terminal, for people,
//! scripts and agents that run shell commands but do not speak MCP.
//!
//! Both call a running Bamboo over HTTP (`POST /v1/recall`,
//! `POST /v1/remember`). `bamboo recall --hook` is the Claude Code
//! `UserPromptSubmit` hook that `bamboo connect` installs: it reads the hook's
//! JSON on stdin, recalls for the prompt and prints the memory block, which
//! Claude Code adds to the conversation. A hook never fails the prompt: on
//! any error it prints nothing and exits 0.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value as J};
use std::time::Duration;

/// Longest prompt prefix the hook recalls for, in characters.
pub const MAX_HOOK_QUERY: usize = 2_000;

/// How long the hook waits for Bamboo.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Memory {
    client: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Memory {
    pub fn new(url: &str, token: Option<String>, timeout: Duration) -> Result<Self> {
        let base = url.trim().trim_end_matches('/');
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            bail!("the Bamboo URL must start with http:// or https://, got `{url}`");
        }
        Ok(Memory {
            client: reqwest::Client::builder().timeout(timeout).build()?,
            base: base.to_string(),
            token: token.filter(|t| !t.trim().is_empty()),
        })
    }

    async fn post(&self, path: &str, body: &J) -> Result<J> {
        let mut req = self.client.post(format!("{}{path}", self.base)).json(body);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.with_context(|| {
            format!(
                "Bamboo is not reachable at {}; start it with `bamboo serve`",
                self.base
            )
        })?;
        let status = resp.status();
        let text = resp.text().await?;
        let parsed: Option<J> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            let error = parsed.as_ref().and_then(|v| v.get("error"));
            match error.and_then(|e| e.get("message")).and_then(J::as_str) {
                Some(m) => {
                    let code = error
                        .and_then(|e| e.get("code"))
                        .and_then(J::as_str)
                        .unwrap_or("");
                    bail!("{code}: {m}")
                }
                None => bail!("Bamboo answered {status}: {}", snippet(&text)),
            }
        }
        parsed.with_context(|| {
            format!(
                "{} answered {status} with a body that is not JSON (is this Bamboo?): {}",
                self.base,
                snippet(&text)
            )
        })
    }

    /// `POST /v1/recall`; returns the JSON answer (`context`, `facts`, …).
    pub async fn recall(&self, query: &str, k: Option<usize>) -> Result<J> {
        let mut body = json!({"query": query});
        if let Some(k) = k {
            body["k"] = json!(k);
        }
        self.post("/v1/recall", &body).await
    }

    /// `POST /v1/remember` with a body built by [`remember_body`].
    pub async fn remember(&self, body: &J) -> Result<J> {
        self.post("/v1/remember", body).await
    }
}

/// The first 200 characters of a response body, on one line.
fn snippet(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// The memory block of a recall answer, followed by the fact ids (to pass
/// as `--supersedes`), as the MCP `recall` tool shows them.
pub fn render(recalled: &J) -> String {
    let mut out = recalled
        .get("context")
        .and_then(J::as_str)
        .unwrap_or_default()
        .to_string();
    let ids: Vec<String> = facts(recalled)
        .iter()
        .filter_map(|f| {
            Some(format!(
                "[{}] {}",
                f.get("n")?.as_u64()?,
                f.get("id")?.as_str()?
            ))
        })
        .collect();
    if !ids.is_empty() {
        out.push_str(&format!(
            "\nFact ids (for `supersedes`): {}",
            ids.join(", ")
        ));
    }
    out
}

/// The facts of a recall answer.
pub fn facts(recalled: &J) -> &[J] {
    recalled
        .get("facts")
        .and_then(J::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The prompt in a Claude Code hook's stdin, trimmed and cut to
/// [`MAX_HOOK_QUERY`] characters. `None` when there is nothing to recall for.
pub fn hook_query(stdin: &str) -> Option<String> {
    let v: J = serde_json::from_str(stdin).ok()?;
    let prompt = v.get("prompt")?.as_str()?.trim();
    if prompt.is_empty() {
        return None;
    }
    Some(prompt.chars().take(MAX_HOOK_QUERY).collect())
}

/// What `bamboo remember` sends.
pub struct Remember {
    pub text: String,
    pub about: Vec<String>,
    pub source: Option<String>,
    pub visibility: Option<String>,
    pub supersedes: Option<String>,
}

/// The `POST /v1/remember` body (absent options are left out).
pub fn remember_body(r: &Remember) -> J {
    let mut body = json!({"text": r.text});
    if !r.about.is_empty() {
        body["about"] = json!(r.about);
    }
    for (key, value) in [
        ("source", &r.source),
        ("visibility", &r.visibility),
        ("supersedes", &r.supersedes),
    ] {
        if let Some(v) = value {
            body[key] = json!(v);
        }
    }
    body
}

/// One line for a person, from a `POST /v1/remember` answer.
pub fn remembered(answer: &J) -> String {
    let id = answer.get("id").and_then(J::as_str).unwrap_or("?");
    let mut line = if answer.get("deduplicated").and_then(J::as_bool) == Some(true) {
        format!("Already remembered as {id}.")
    } else {
        format!("Remembered as {id}.")
    };
    if answer.get("embedded").and_then(J::as_bool) == Some(false) {
        line.push_str(" (No embedding model is set, so it is found by words, not meaning.)");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_checked() {
        let e = Memory::new("localhost:8080", None, HOOK_TIMEOUT)
            .err()
            .unwrap()
            .to_string();
        assert!(e.starts_with("the Bamboo URL must start with"), "{e}");
        let m = Memory::new(" http://127.0.0.1:8080/ ", Some(" ".into()), HOOK_TIMEOUT).unwrap();
        assert_eq!(m.base, "http://127.0.0.1:8080");
        assert!(m.token.is_none(), "a blank token is no token");
    }

    /// Answer one HTTP request with `status` and `body`; returns the URL.
    fn answer_once(status: &'static str, body: &'static str) -> String {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = c.read(&mut buf);
            let _ = write!(
                c,
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        url
    }

    #[tokio::test]
    async fn answers_that_are_not_bamboo_are_errors() {
        let url = answer_once("200 OK", "<html>sign in to the wifi</html>");
        let m = Memory::new(&url, None, HOOK_TIMEOUT).unwrap();
        let e = m.recall("q", None).await.unwrap_err().to_string();
        assert!(
            e.contains("not JSON") && e.contains("sign in to the wifi"),
            "{e}"
        );

        let url = answer_once(
            "401 Unauthorized",
            r#"{"error": {"code": "UNAUTHENTICATED", "message": "a token is required"}}"#,
        );
        let m = Memory::new(&url, None, HOOK_TIMEOUT).unwrap();
        let e = m
            .remember(&json!({"text": "t"}))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(e, "UNAUTHENTICATED: a token is required");

        let url = answer_once("502 Bad Gateway", "upstream\n  down");
        let m = Memory::new(&url, None, HOOK_TIMEOUT).unwrap();
        let e = m.recall("q", Some(3)).await.unwrap_err().to_string();
        assert!(e.ends_with("502 Bad Gateway: upstream down"), "{e}");

        let url = answer_once("200 OK", r#"{"context": "c", "facts": []}"#);
        let m = Memory::new(&url, Some("bmb_x".into()), HOOK_TIMEOUT).unwrap();
        assert_eq!(m.recall("q", None).await.unwrap()["context"], "c");
    }

    #[test]
    fn rendering_adds_fact_ids() {
        let r = json!({"context": "<memory>…</memory>", "facts": [
            {"n": 1, "id": "a"}, {"n": 2, "id": "b"}
        ]});
        assert_eq!(
            render(&r),
            "<memory>…</memory>\nFact ids (for `supersedes`): [1] a, [2] b"
        );
        let none = json!({"context": "<memory facts=\"0\"></memory>", "facts": []});
        assert_eq!(render(&none), "<memory facts=\"0\"></memory>");
        assert!(facts(&json!({})).is_empty());
    }

    #[test]
    fn hook_input() {
        assert_eq!(
            hook_query(r#"{"session_id": "s", "prompt": "  why did checkout fail?\n"}"#),
            Some("why did checkout fail?".into())
        );
        assert_eq!(hook_query(r#"{"prompt": "   "}"#), None);
        assert_eq!(hook_query(r#"{"session_id": "s"}"#), None);
        assert_eq!(hook_query("not json"), None);
        let long = format!(r#"{{"prompt": "{}"}}"#, "é".repeat(MAX_HOOK_QUERY + 10));
        assert_eq!(hook_query(&long).unwrap().chars().count(), MAX_HOOK_QUERY);
    }

    #[test]
    fn remember_bodies_and_answers() {
        let mut r = Remember {
            text: "t".into(),
            about: vec![],
            source: None,
            visibility: None,
            supersedes: None,
        };
        assert_eq!(remember_body(&r), json!({"text": "t"}));
        r.about = vec!["x".into()];
        r.source = Some("s".into());
        r.visibility = Some("company".into());
        r.supersedes = Some("old".into());
        assert_eq!(
            remember_body(&r),
            json!({"text": "t", "about": ["x"], "source": "s", "visibility": "company", "supersedes": "old"})
        );
        assert_eq!(
            remembered(&json!({"id": "i", "deduplicated": false, "embedded": true})),
            "Remembered as i."
        );
        assert!(
            remembered(&json!({"id": "i", "deduplicated": true, "embedded": false}))
                .starts_with("Already remembered as i. (No embedding")
        );
    }
}
