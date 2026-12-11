// SPDX-License-Identifier: Elastic-2.0
//! `bamboo audit export`: download the audit trail from a running Bamboo
//! (`GET /v1/admin/audit/export`) as newline-delimited JSON, to stdout or a
//! file, without holding it in memory.

use anyhow::{bail, Context, Result};
use serde_json::Value as J;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// Filters of an export.
#[derive(Clone, Debug, Default)]
pub struct Filters {
    pub since: Option<String>,
    pub until: Option<String>,
    pub actor: Option<String>,
    pub action: Option<String>,
}

/// Percent-encode a query value (everything but RFC 3986 unreserved).
fn encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The export URL for `base` and `f`.
pub fn export_url(base: &str, f: &Filters) -> Result<String> {
    let base = base.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        bail!("the Bamboo URL must start with http:// or https://, got `{base}`");
    }
    let q: Vec<String> = [
        ("since", &f.since),
        ("until", &f.until),
        ("actor", &f.actor),
        ("action", &f.action),
    ]
    .into_iter()
    .filter_map(|(k, v)| {
        v.as_deref()
            .filter(|v| !v.trim().is_empty())
            .map(|v| format!("{k}={}", encode(v.trim())))
    })
    .collect();
    let mut url = format!("{base}/v1/admin/audit/export");
    if !q.is_empty() {
        url.push('?');
        url.push_str(&q.join("&"));
    }
    Ok(url)
}

/// Download the export into `out` (stdout when `None`); returns the number
/// of entries written. An error line from the server fails the command
/// after the entries before it were written.
pub async fn export(
    base: &str,
    token: Option<&str>,
    f: &Filters,
    out: Option<&Path>,
) -> Result<u64> {
    let url = export_url(base, f)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(300))
        .build()?;
    let mut req = client.get(&url);
    if let Some(t) = token.filter(|t| !t.trim().is_empty()) {
        req = req.bearer_auth(t.trim());
    }
    let mut resp = req
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .with_context(|| format!("Bamboo is not reachable at {}", base.trim()))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<J>(&text)
            .ok()
            .and_then(|j| j["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| text.chars().take(200).collect());
        bail!("Bamboo answered {status}: {msg}");
    }
    let mut sink: Box<dyn Write> = match out {
        Some(p) => Box::new(std::io::BufWriter::new(
            std::fs::File::create(p).with_context(|| format!("cannot write {}", p.display()))?,
        )),
        None => Box::new(std::io::BufWriter::new(std::io::stdout().lock())),
    };
    let mut line: Vec<u8> = Vec::new();
    let mut n = 0u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("the export was cut off")?
    {
        for &b in chunk.iter() {
            line.push(b);
            if b == b'\n' {
                write_line(&mut sink, &line, &mut n)?;
                line.clear();
            }
        }
    }
    if !line.is_empty() {
        line.push(b'\n');
        write_line(&mut sink, &line, &mut n)?;
    }
    sink.flush()?;
    Ok(n)
}

/// Write one entry, or fail on the server's error line.
fn write_line(sink: &mut dyn Write, line: &[u8], n: &mut u64) -> Result<()> {
    if line.starts_with(b"{\"error\"") {
        let msg = serde_json::from_slice::<J>(line)
            .ok()
            .and_then(|j| j["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_default();
        bail!("the export stopped after {n} entries: {msg}");
    }
    sink.write_all(line)?;
    *n += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_carry_the_filters() {
        let f = Filters {
            since: Some("2026-01-01T00:00:00+01:00".into()),
            actor: Some("ana lima".into()),
            action: Some(" ".into()),
            ..Filters::default()
        };
        assert_eq!(
            export_url("http://127.0.0.1:8080/", &f).unwrap(),
            "http://127.0.0.1:8080/v1/admin/audit/export?since=2026-01-01T00%3A00%3A00%2B01%3A00&actor=ana%20lima"
        );
        assert_eq!(
            export_url("https://b.example", &Filters::default()).unwrap(),
            "https://b.example/v1/admin/audit/export"
        );
        assert!(export_url("b.example", &Filters::default()).is_err());
    }

    #[test]
    fn an_error_line_stops_the_export() {
        let mut out = Vec::new();
        let mut n = 0;
        write_line(&mut out, b"{\"id\":1}\n", &mut n).unwrap();
        let e = write_line(
            &mut out,
            b"{\"error\":{\"code\":\"UNAVAILABLE\",\"message\":\"gone\"}}\n",
            &mut n,
        )
        .unwrap_err();
        assert_eq!(e.to_string(), "the export stopped after 1 entries: gone");
        assert_eq!(out, b"{\"id\":1}\n");
    }
}
