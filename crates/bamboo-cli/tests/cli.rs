// SPDX-License-Identifier: Elastic-2.0
//! Single-binary smoke tests: `bamboo serve` must start and answer a recall in
//! under two seconds on local disk; `conformance` and `inspect` work offline.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_bamboo")
}

fn write_config(dir: &std::path::Path) -> std::path::PathBuf {
    let cfg = format!(
        r#"
[storage]
url = "file://{}"

[cache.foyer]
memory_capacity_mb = 64
nvme_capacity_gb = 0

[engine]
partitions = ["part-01"]
default_vec_dims = 4
lease_ttl_ms = 2000

[gateway]
http_listen = "127.0.0.1:0"
grpc_listen = "127.0.0.1:0"
"#,
        dir.join("data").display()
    );
    let p = dir.join("bamboo.toml");
    std::fs::write(&p, cfg).unwrap();
    p
}

struct Serve {
    child: Child,
    http: String,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_serve(cfg: &std::path::Path) -> (Serve, Duration) {
    let started = Instant::now();
    let mut child = Command::new(bin())
        .args(["serve", "--config"])
        .arg(cfg)
        .env("RUST_LOG", "warn")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let ready = loop {
        let line = lines.next().expect("serve exited before READY").unwrap();
        if line.starts_with("READY") {
            break line;
        }
    };
    let http = ready
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("http="))
        .unwrap()
        .to_string();
    assert!(
        ready.contains(&format!(" mcp=http://{http}/mcp ")),
        "the READY line names the MCP URL: {ready}"
    );
    assert!(
        ready.contains(&format!(" admin=http://{http}/admin ")),
        "the READY line names the admin console: {ready}"
    );
    (Serve { child, http }, started.elapsed())
}

/// Minimal HTTP/1.1 GET; returns the raw response, head and body.
fn get_raw(addr: &str, path: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    resp
}

/// Minimal HTTP/1.1 JSON POST.
fn post(addr: &str, path: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
    send(addr, path, body, "")
}

/// [`post`] with a bearer token.
fn post_auth(
    addr: &str,
    path: &str,
    body: &serde_json::Value,
    token: &str,
) -> (u16, serde_json::Value) {
    send(
        addr,
        path,
        body,
        &format!("Authorization: Bearer {token}\r\n"),
    )
}

fn send(
    addr: &str,
    path: &str,
    body: &serde_json::Value,
    headers: &str,
) -> (u16, serde_json::Value) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let b = body.to_string();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{b}",
        b.len()
    )
    .unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let (head, body) = resp.split_once("\r\n\r\n").unwrap();
    let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_string()
    };
    (status, serde_json::from_str(&body).unwrap())
}

/// Decode an HTTP/1.1 chunked body.
fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.push_str(&rest[..n]);
        s = &rest[n + 2..];
    }
    out
}

#[test]
fn serve_starts_and_recalls_in_under_two_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());
    let t0 = Instant::now();
    let (serve, ready_after) = start_serve(&cfg);
    let (s, created) = post(
        &serve.http,
        "/v1/cypher",
        &serde_json::json!({
            "query": "CREATE (f:Fact {text: $t, embedding: $e, visibility: 'company'})-[:FROM]->(:Episode {source_uri: $src, visibility: 'company'}) RETURN id(f) AS id",
            "params": {"t": "Alex increased checkout-api timeout to 30 seconds after ERR_504", "e": [0.1, 0.9, 0.0, 0.2], "src": "jira://OPS-482"},
            "idempotency_key": "smoke-1"
        }),
    );
    assert_eq!(s, 200, "{created}");
    let (s, recalled) = post(
        &serve.http,
        "/v1/cypher",
        &serde_json::json!({
            "query": "CALL memory.recall($q, $v) YIELD id, sources, via RETURN id, sources, via",
            "params": {"q": "ERR_504", "v": [0.1, 0.9, 0.0, 0.2]}
        }),
    );
    let total = t0.elapsed();
    assert_eq!(s, 200, "{recalled}");
    assert_eq!(recalled["rows"][0][0], created["rows"][0][0]);
    assert_eq!(
        recalled["rows"][0][1],
        serde_json::json!(["jira://OPS-482"])
    );
    assert_eq!(
        recalled["rows"][0][2],
        serde_json::json!(["bm25", "vector"])
    );
    assert!(
        total < Duration::from_secs(2),
        "serve + smoke recall took {total:?} (ready after {ready_after:?})"
    );
    drop(serve);

    // Restart on the same directory: state survives, idempotency too.
    let (serve, _) = start_serve(&cfg);
    let (_, again) = post(
        &serve.http,
        "/v1/cypher",
        &serde_json::json!({
            "query": "CREATE (f:Fact {text: $t}) RETURN id(f) AS id",
            "params": {"t": "ignored"},
            "idempotency_key": "smoke-1"
        }),
    );
    assert_eq!(again["deduplicated"], serde_json::json!(true));
    assert_eq!(again["rows"], created["rows"]);
    // MCP answers at the URL the READY line printed.
    let (s, tools) = post(
        &serve.http,
        "/mcp",
        &serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    );
    assert_eq!(s, 200, "{tools}");
    assert_eq!(tools["result"]["tools"][0]["name"], "recall");
    // So does the admin console, and its API sees what was written.
    let page = get_raw(&serve.http, "/admin");
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(
        page.to_ascii_lowercase()
            .contains("content-security-policy:"),
        "{page}"
    );
    assert!(page.contains("/admin/app.js"), "{page}");
    let overview = get_raw(&serve.http, "/v1/admin/overview");
    assert!(overview.starts_with("HTTP/1.1 200"), "{overview}");
    assert!(
        overview.contains("\"current_facts\":") && !overview.contains("\"current_facts\":0"),
        "{overview}"
    );
    drop(serve);

    // `inspect` decodes keys read-only.
    let out = Command::new(bin())
        .args(["inspect", "--config"])
        .arg(&cfg)
        .args(["--prefix", "VEC/"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("QuantizedVec { scale:"), "{text}");
    assert!(text.contains("bytes: 8"), "{text}");
}

#[test]
fn conformance_command_passes_on_local_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path());
    let out = Command::new(bin())
        .args(["conformance", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("8/8 checks passed"), "{text}");
    let out = Command::new(bin())
        .args(["conformance", "--json", "--config"])
        .arg(&cfg)
        .output()
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["checks"].as_array().unwrap().len(), 8);
}

#[test]
fn rejects_bad_config() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("bad.toml");
    std::fs::write(&p, "[storage]\nurl = \"ftp://nope\"\n").unwrap();
    let out = Command::new(bin())
        .args(["conformance", "--config"])
        .arg(&p)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unsupported storage URL"));
}

// ----- zero-config start, connection strings and safe defaults -------------

/// A `bamboo` command with every `BAMBOO_*` and data-folder variable cleared,
/// so tests never pick up the developer's own environment.
fn clean_cmd(args: &[&str]) -> Command {
    let mut c = Command::new(bin());
    c.args(args).env("RUST_LOG", "warn");
    for k in [
        "BAMBOO_CONFIG",
        "BAMBOO_STORAGE_URL",
        "BAMBOO_HTTP_LISTEN",
        "BAMBOO_GRPC_LISTEN",
        "BAMBOO_ENGINE_TOKEN",
        "BAMBOO_ADVERTISE_ENDPOINT",
        "BAMBOO_PARTITIONS",
        "BAMBOO_CACHE_DIR",
        "BAMBOO_CACHE_GB",
        "BAMBOO_DATA_DIR",
        "XDG_DATA_HOME",
    ] {
        c.env_remove(k);
    }
    c
}

/// Start a configured command and wait for its READY line.
fn start_ready(mut cmd: Command) -> Serve {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let ready = loop {
        let line = lines.next().expect("exited before READY").unwrap();
        if line.starts_with("READY") {
            break line;
        }
    };
    let http = ready
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("http="))
        .unwrap_or_default()
        .to_string();
    Serve { child, http }
}

#[test]
fn serve_needs_no_config_file() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("file://{}", dir.path().join("viaenv").display());
    let mut cmd = clean_cmd(&["serve"]);
    cmd.env("BAMBOO_STORAGE_URL", &url)
        .env("BAMBOO_HTTP_LISTEN", "127.0.0.1:0")
        .env("BAMBOO_GRPC_LISTEN", "127.0.0.1:0")
        .env("HOME", dir.path());
    let serve = start_ready(cmd);
    let (s, r) = post(
        &serve.http,
        "/v1/cypher",
        &serde_json::json!({"query": "CREATE (f:Fact {text: $t}) RETURN id(f) AS id", "params": {"t": "no config"}}),
    );
    assert_eq!(s, 200, "{r}");
    drop(serve);
    assert!(
        dir.path().join("viaenv/part-01").is_dir(),
        "data went to BAMBOO_STORAGE_URL"
    );
}

#[test]
fn default_data_folder_is_used_when_no_storage_is_given() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = clean_cmd(&["serve", "--http", "127.0.0.1:0", "--grpc", "127.0.0.1:0"]);
    cmd.env("HOME", home.path());
    let serve = start_ready(cmd);
    drop(serve);
    let expected = if cfg!(target_os = "macos") {
        home.path()
            .join("Library/Application Support/bamboo/data/part-01")
    } else {
        home.path().join(".local/share/bamboo/data/part-01")
    };
    assert!(expected.is_dir(), "expected data in {}", expected.display());
}

#[test]
fn anonymous_access_is_refused_off_localhost() {
    let dir = tempfile::tempdir().unwrap();
    let out = clean_cmd(&["serve", "--http", "0.0.0.0:0", "--grpc", "127.0.0.1:0"])
        .args(["--storage", &format!("file://{}", dir.path().display())])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("refusing to start") && err.contains("0.0.0.0:0"),
        "{err}"
    );

    let out = clean_cmd(&["writer", "--listen", "0.0.0.0:0"])
        .args(["--storage", &format!("file://{}", dir.path().display())])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("BAMBOO_ENGINE_TOKEN"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn doctor_reports_on_the_setup() {
    let dir = tempfile::tempdir().unwrap();
    let out = clean_cmd(&["doctor", "--http", "127.0.0.1:0", "--grpc", "127.0.0.1:0"])
        .args([
            "--storage",
            &format!("file://{}", dir.path().join("d").display()),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    for want in [
        "[ OK ] storage",
        "local folder",
        "conditional writes work",
        "[ OK ] HTTP",
        "[ OK ] access",
    ] {
        assert!(text.contains(want), "missing `{want}` in:\n{text}");
    }

    // A mistyped connection string fails with a clear reason and no secret.
    let out = clean_cmd(&["doctor", "--storage", "s3://key:hunter2@bucket?regoin=x"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("[FAIL] config") && text.contains("regoin"),
        "{text}"
    );
    assert!(!text.contains("hunter2"), "secret leaked:\n{text}");
}

#[test]
fn people_from_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let storage = format!("file://{}", dir.path().join("d").display());
    let exec = |args: &[&str], stdin: &str| {
        let mut child = clean_cmd(args)
            .args(["--storage", &storage])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command may exit before reading stdin; a closed pipe is fine.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    };
    let run = |args: &[&str], stdin: &str| {
        let out = exec(args, stdin);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let fails = |args: &[&str], stdin: &str| {
        let out = exec(args, stdin);
        assert!(!out.status.success(), "{args:?} should fail");
        String::from_utf8(out.stderr).unwrap()
    };

    let (_, err) = run(&["user", "list"], "");
    assert!(err.contains("no people yet"), "{err}");
    let add = [
        "user",
        "add",
        "alice",
        "--role",
        "admin",
        "--team",
        "support",
        "--company",
        "--display-name",
        "Alice A",
        "--password-stdin",
    ];
    let (_, err) = run(&add, "correct horse battery\n");
    assert!(err.contains("Added `alice` (admin)"), "{err}");
    assert!(fails(&add, "correct horse battery\n").contains("already exists"));
    let short = ["user", "add", "bob", "--password-stdin"];
    assert!(fails(&short, "short\n").contains("at least 12"));
    let long_name = "x".repeat(33);
    let bad = fails(&["user", "add", &long_name, "--password-stdin"], "");
    assert!(bad.contains("32"), "{bad}");
    assert!(fails(&["user", "add", "bob", "--role", "boss"], "").contains("unknown role"));
    // Without a terminal and without --password-stdin it explains what to do.
    assert!(fails(&["user", "add", "bob"], "").contains("--password-stdin"));

    let (out, _) = run(&["user", "list"], "");
    assert!(
        out.contains("alice") && out.contains("Alice A") && out.contains("support,company"),
        "{out}"
    );
    assert!(out.contains("active"), "{out}");
    assert!(!out.contains("argon2"), "hashes are never listed: {out}");

    let (_, err) = run(&["user", "disable", "alice"], "");
    assert!(err.contains("Disabled `alice`"), "{err}");
    let (out, _) = run(&["user", "list", "--json"], "");
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json[0]["username"], "alice");
    assert_eq!(json[0]["disabled"], true);
    assert!(!out.contains("argon2"), "{out}");
    run(&["user", "enable", "alice"], "");
    assert!(run(&["user", "list"], "").0.contains("active"));

    let (_, err) = run(
        &["user", "reset-password", "alice", "--password-stdin"],
        "a brand new passphrase\n",
    );
    assert!(err.contains("Set a new password for `alice`"), "{err}");
    let missing = fails(
        &["user", "reset-password", "nobody", "--password-stdin"],
        "",
    );
    assert!(missing.contains("no user `nobody`"), "{missing}");

    run(&["token", "create", "alice"], "");
    run(&["token", "create", "agent-b"], "");
    let (_, err) = run(&["user", "revoke-tokens", "alice"], "");
    assert!(err.contains("Revoked 1 token(s) of `alice`"), "{err}");
    let (list, _) = run(&["token", "list"], "");
    assert!(
        !list.contains("alice") && list.contains("agent-b"),
        "{list}"
    );
}

#[test]
fn issued_tokens_from_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let storage = format!("file://{}", dir.path().join("d").display());
    let run = |args: &[&str]| {
        let out = clean_cmd(args)
            .args(["--storage", &storage])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let token = run(&["token", "create", "agent-a", "--team", "support"]);
    let token = token.trim().to_string();
    assert!(token.starts_with("bmb_"), "{token}");
    let list = run(&["token", "list"]);
    assert!(
        list.contains("agent-a") && list.contains("team:support"),
        "{list}"
    );
    assert!(!list.contains(&token[20..]), "the secret is never listed");

    let mut cmd = clean_cmd(&[
        "serve",
        "--require-token",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    cmd.args(["--storage", &storage]);
    let serve = start_ready(cmd);
    let body = serde_json::json!({"query": "CREATE (f:Fact {text: 'x'}) RETURN f.owner AS owner"});
    let (s, r) = post(&serve.http, "/v1/cypher", &body);
    assert_eq!(s, 401, "anonymous refused with --require-token: {r}");
    let (s, r) = post_auth(&serve.http, "/v1/cypher", &body, &token);
    assert_eq!(s, 200, "{r}");
    assert_eq!(r["rows"], serde_json::json!([["agent-a"]]));
    // The server sees client addresses: a sixth registration in a row is refused.
    let reg = serde_json::json!({"redirect_uris": ["https://app.example/cb"]});
    let statuses: Vec<u16> = (0..6)
        .map(|_| post(&serve.http, "/oauth/register", &reg).0)
        .collect();
    assert_eq!(statuses, [201, 201, 201, 201, 201, 429]);
    drop(serve);

    run(&["token", "revoke", "agent-a"]);
    assert!(!run(&["token", "list"]).contains("agent-a"));
    assert!(run(&["token", "list", "--all"]).contains("revoked"));
    let json: serde_json::Value =
        serde_json::from_str(&run(&["token", "list", "--all", "--json"])).unwrap();
    assert_eq!(json[0]["name"], "agent-a");
    assert!(json[0]["secret_sha256"].is_string());
}

/// A one-thread OpenAI-compatible embeddings server: texts mentioning
/// "card" or "checkout" point one way, everything else another.
fn fake_embeddings() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            if r.read_exact(&mut body).is_err() {
                continue;
            }
            let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let data: Vec<_> = req["input"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let t = t.as_str().unwrap_or("").to_lowercase();
                    let v = if t.contains("card") || t.contains("checkout") {
                        [1.0, 0.0, 0.0, 0.0]
                    } else {
                        [0.0, 1.0, 0.0, 0.0]
                    };
                    serde_json::json!({"index": i, "embedding": v})
                })
                .collect();
            let out = serde_json::json!({"data": data}).to_string();
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
        }
    });
    format!("http://{addr}/v1")
}

#[test]
fn text_only_memory_with_server_side_embeddings() {
    let dir = tempfile::tempdir().unwrap();
    let url = fake_embeddings();
    let storage = format!("file://{}", dir.path().join("d").display());
    let with_env = |mut c: Command| {
        c.env("BAMBOO_EMBEDDING_URL", &url)
            .env("BAMBOO_EMBEDDING_MODEL", "fake")
            .env("BAMBOO_VECTOR_DIMS", "4")
            .args(["--storage", &storage]);
        c
    };
    let out = with_env(clean_cmd(&[
        "doctor",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]))
    .output()
    .unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    assert!(
        report.contains("[ OK ] embeddings") && report.contains("fake at http://127.0.0.1"),
        "{report}"
    );

    let serve = start_ready(with_env(clean_cmd(&[
        "serve",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ])));
    for text in [
        "Card charges were declined at the till",
        "It rained all weekend",
    ] {
        let (s, r) = post(
            &serve.http,
            "/v1/remember",
            &serde_json::json!({"text": text, "confidence": if text.starts_with("Card") { 1.0 } else { 0.5 }}),
        );
        assert_eq!((s, r["embedded"].as_bool()), (200, Some(true)), "{r}");
    }
    let (s, r) = post(
        &serve.http,
        "/v1/recall",
        &serde_json::json!({"query": "checkout trouble", "k": 1}),
    );
    assert_eq!(s, 200, "{r}");
    assert_eq!(
        r["facts"][0]["text"], "Card charges were declined at the till",
        "{r}"
    );
    assert_eq!(r["facts"][0]["via"], serde_json::json!(["vector"]));

    // Rebuilding vectors needs the writer lease: refused while serving.
    let out = with_env(clean_cmd(&["reembed"])).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("in use by a running Bamboo"), "{err}");

    // Change the document prefix: the old vectors no longer match the model
    // (the query prefix alone would not: stored vectors never see it).
    #[cfg(unix)]
    {
        let stopped = Command::new("kill")
            .args(["-TERM", &serve.child.id().to_string()])
            .status()
            .unwrap();
        assert!(stopped.success());
        let mut serve = serve;
        serve.child.wait().unwrap();
        let prefixed = |args: &[&str]| {
            let mut c = with_env(clean_cmd(args));
            c.env("BAMBOO_EMBEDDING_DOCUMENT_PREFIX", "doc:");
            c
        };
        let out = prefixed(&["reembed"]).output().unwrap();
        let report = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && report.contains("2 rebuilt, 0 added, 0 already current"),
            "{report}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let serve = start_ready(prefixed(&[
            "serve",
            "--http",
            "127.0.0.1:0",
            "--grpc",
            "127.0.0.1:0",
        ]));
        let (s, r) = post(
            &serve.http,
            "/v1/recall",
            &serde_json::json!({"query": "checkout trouble", "k": 1}),
        );
        assert_eq!(s, 200, "{r}");
        assert_eq!(r["facts"][0]["via"], serde_json::json!(["vector"]), "{r}");
    }
}

#[test]
fn mcp_over_stdio_like_a_desktop_app() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = clean_cmd(&["serve", "--http", "127.0.0.1:0", "--grpc", "127.0.0.1:0"]);
    cmd.args([
        "--storage",
        &format!("file://{}", dir.path().join("d").display()),
    ]);
    let serve = start_ready(cmd);
    let mut mcp = clean_cmd(&["mcp", "--url", &format!("http://{}", serve.http)])
        .env_remove("BAMBOO_URL")
        .env_remove("BAMBOO_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut out = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut ask = |msg: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{msg}").unwrap();
        serde_json::from_str(&out.next().unwrap().unwrap()).unwrap()
    };
    let init = ask(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "bamboo", "{init}");
    let saved = ask(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "remember", "arguments": {"text": "Release trains leave every Tuesday", "about": ["releases"]}}}),
    );
    assert!(
        saved["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Saved memory"),
        "{saved}"
    );
    let found = ask(
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "recall", "arguments": {"query": "when do release trains leave?"}}}),
    );
    let text = found["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("[1] Release trains leave every Tuesday"),
        "{text}"
    );
    drop(stdin);
    assert!(
        mcp.wait().unwrap().success(),
        "bamboo mcp exits cleanly on EOF"
    );
}

#[test]
fn https_and_sign_in_from_flags() {
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.key_pair.serialize_pem()).unwrap();
    let mut cmd = clean_cmd(&[
        "serve",
        "--require-token",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    cmd.args([
        "--storage",
        &format!("file://{}", dir.path().join("d").display()),
    ])
    .args([
        "--tls-cert",
        cert.to_str().unwrap(),
        "--tls-key",
        key.to_str().unwrap(),
    ])
    .args(["--public-url", "https://memory.example.com"]);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = loop {
        let l = lines.next().expect("exited before READY").unwrap();
        if l.starts_with("READY") {
            break l;
        }
    };
    assert!(ready.contains("scheme=https"), "{ready}");
    let port = ready
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("http="))
        .and_then(|a| a.rsplit_once(':'))
        .map(|(_, p)| p.to_string())
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (health, md) = rt.block_on(async {
        let c = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(ck.cert.pem().as_bytes()).unwrap())
            .no_proxy()
            .build()
            .unwrap();
        let base = format!("https://localhost:{port}");
        let h = c
            .get(format!("{base}/v1/health"))
            .send()
            .await
            .unwrap()
            .status();
        let md: serde_json::Value = c
            .get(format!("{base}/.well-known/oauth-authorization-server"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // HTTPS connections carry the client address too.
        let mut regs = Vec::new();
        for _ in 0..6 {
            let r = c
                .post(format!("{base}/oauth/register"))
                .json(&serde_json::json!({"redirect_uris": ["https://app.example/cb"]}))
                .send()
                .await
                .unwrap();
            regs.push(r.status().as_u16());
        }
        assert_eq!(regs, [201, 201, 201, 201, 201, 429]);
        (h, md)
    });
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(health, 200);
    assert_eq!(md["issuer"], "https://memory.example.com");
}

/// A one-thread HTTP server that records request bodies and answers `{}`.
fn capture_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let rec = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = r.read_exact(&mut body);
            rec.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).into_owned());
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}");
        }
    });
    (format!("http://{addr}/v1"), seen)
}

#[test]
fn proxy_adds_memory_to_an_existing_app() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = clean_cmd(&["serve", "--http", "127.0.0.1:0", "--grpc", "127.0.0.1:0"]);
    cmd.args([
        "--storage",
        &format!("file://{}", dir.path().join("d").display()),
    ]);
    let serve = start_ready(cmd);
    let (s, r) = post(
        &serve.http,
        "/v1/remember",
        &serde_json::json!({"text": "The staging database password rotates every Monday", "about": ["staging"]}),
    );
    assert_eq!(s, 200, "{r}");
    let (upstream, seen) = capture_server();
    let proxy = start_ready({
        let mut c = clean_cmd(&["proxy", "--listen", "127.0.0.1:0", "--upstream", &upstream]);
        c.args(["--memory", &format!("http://{}", serve.http)]);
        c
    });
    let (s, _) = post(
        &proxy.http,
        "/v1/chat/completions",
        &serde_json::json!({"model": "m", "messages": [{"role": "user", "content": "when does the staging database password rotate?"}]}),
    );
    assert_eq!(s, 200);
    let body: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()[0]).unwrap();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.starts_with("<memory") && system.contains("rotates every Monday"),
        "{system}"
    );
    assert_eq!(body["messages"][1]["role"], "user");

    let out = clean_cmd(&["proxy", "--listen", "0.0.0.0:0"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--allow-remote"));
}

#[test]
fn connect_registers_apps_that_work() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let desktop_dir = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Claude")
    } else {
        home.join(".config/Claude")
    };
    std::fs::create_dir_all(&desktop_dir).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    std::fs::write(
        home.join(".cursor/mcp.json"),
        r#"{"mcpServers": {"git": {"command": "git-mcp"}}}"#,
    )
    .unwrap();
    let storage = format!("file://{}", dir.path().join("d").display());
    let run = |args: &[&str]| {
        let out = clean_cmd(args)
            .args(["--storage", &storage])
            .env("HOME", &home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let listed = run(&["connect", "--list"]);
    assert!(
        listed.contains("cursor") && listed.contains("windsurf"),
        "{listed}"
    );
    let dry = run(&["connect", "--dry-run", "--tokens", "always"]);
    assert!(dry.contains("<new token>"), "{dry}");
    assert!(
        !home.join(".cursor/mcp.json.bamboo-backup").exists(),
        "dry run writes nothing"
    );

    let out = run(&[
        "connect",
        "--tokens",
        "always",
        "--url",
        "http://127.0.0.1:1",
    ]);
    assert!(
        out.contains("Claude Desktop: connected") && out.contains("Cursor: connected"),
        "{out}"
    );
    assert!(!out.contains("Windsurf"), "only installed apps");
    let cursor: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap())
            .unwrap();
    assert_eq!(cursor["mcpServers"]["git"]["command"], "git-mcp");
    let entry = &cursor["mcpServers"]["bamboo"];
    assert!(entry["command"].as_str().unwrap().ends_with("bamboo"));
    let first = entry["env"]["BAMBOO_TOKEN"].as_str().unwrap().to_string();

    // Reconnecting replaces the token; the old one is revoked.
    run(&[
        "connect",
        "--app",
        "cursor",
        "--tokens",
        "always",
        "--url",
        "http://127.0.0.1:1",
    ]);
    let tokens = run(&["token", "list"]);
    assert_eq!(tokens.matches("cursor").count(), 1, "{tokens}");
    let cursor: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap())
            .unwrap();
    let token = cursor["mcpServers"]["bamboo"]["env"]["BAMBOO_TOKEN"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(token, first);

    // The registered command and environment work against a token-only server.
    let mut cmd = clean_cmd(&[
        "serve",
        "--require-token",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    cmd.args(["--storage", &storage]);
    let serve = start_ready(cmd);
    let mut mcp = Command::new(cursor["mcpServers"]["bamboo"]["command"].as_str().unwrap())
        .arg("mcp")
        .env("BAMBOO_URL", format!("http://{}", serve.http))
        .env("BAMBOO_TOKEN", &token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"remember","arguments":{{"text":"connected from cursor"}}}}}}"#).unwrap();
    let mut line = String::new();
    BufReader::new(mcp.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.contains("Saved memory"), "{line}");
    drop(stdin);
    let _ = mcp.wait();
    drop(serve);

    // A broken config fails before any token changes: the app keeps its token.
    let good = std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap();
    std::fs::write(home.join(".cursor/mcp.json"), r#"{"mcpServers": []}"#).unwrap();
    let failed = clean_cmd(&["connect", "--app", "cursor", "--tokens", "always"])
        .args(["--storage", &storage])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("not an object"));
    let tokens = run(&["token", "list", "--json"]);
    let active: Vec<serde_json::Value> = serde_json::from_str::<Vec<serde_json::Value>>(&tokens)
        .unwrap()
        .into_iter()
        .filter(|t| t["name"] == "cursor")
        .collect();
    assert_eq!(active.len(), 1, "{tokens}");
    assert!(
        token.contains(active[0]["id"].as_str().unwrap()),
        "the app's token is still the active one"
    );
    std::fs::write(home.join(".cursor/mcp.json"), good).unwrap();

    let out = run(&["connect", "--remove"]);
    assert!(out.contains("Cursor: removed, token revoked"), "{out}");
    let cursor: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap())
            .unwrap();
    assert!(cursor["mcpServers"].get("bamboo").is_none());
    assert!(!run(&["token", "list"]).contains("cursor"));
}

#[test]
fn claude_code_gets_the_skill_and_a_recall_hook() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        r#"{"model": "opus", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "true"}]}]}}"#,
    )
    .unwrap();
    let storage = format!("file://{}", dir.path().join("d").display());
    let mut cmd = clean_cmd(&[
        "serve",
        "--require-token",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    cmd.args(["--storage", &storage]);
    let serve = start_ready(cmd);
    let url = format!("http://{}", serve.http);
    let run = |args: &[&str], env: &[(&str, &str)], stdin: &str| {
        let mut c = clean_cmd(args);
        c.env("HOME", &home)
            .env_remove("BAMBOO_URL")
            .env_remove("BAMBOO_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            c.env(k, v);
        }
        let mut child = c.spawn().unwrap();
        // The command may exit before reading stdin; a closed pipe is fine.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    };
    let ok = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let guide = ok(run(&["guide"], &[], ""));
    assert!(guide.starts_with("---\nname: bamboo\n"), "{guide}");
    let plain = ok(run(&["guide", "--plain"], &[], ""));
    assert!(plain.starts_with("# Bamboo memory"), "{plain}");

    let out = ok(run(
        &[
            "connect",
            "--app",
            "claude-code",
            "--tokens",
            "always",
            "--url",
            &url,
            "--storage",
            &storage,
        ],
        &[],
        "",
    ));
    assert!(
        out.contains("Claude Code: connected")
            && out.contains("a hook that recalls before every prompt"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".claude/skills/bamboo/SKILL.md")).unwrap(),
        guide
    );
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings["model"], "opus");
    assert_eq!(settings["hooks"]["Stop"][0]["hooks"][0]["command"], "true");
    let hook = settings["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(hook.ends_with("bamboo recall --hook"), "{hook}");
    assert!(!hook.contains("bmb_"), "the hook holds no token");
    let entry: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    let token = entry["mcpServers"]["bamboo"]["env"]["BAMBOO_TOKEN"]
        .as_str()
        .unwrap()
        .to_string();
    let listed = ok(run(&["connect", "--list", "--app", "claude-code"], &[], ""));
    assert!(listed.contains("yes+hook"), "{listed}");

    // Terminal commands: the server wants a token.
    let refused = run(&["remember", "nope"], &[("BAMBOO_URL", &url)], "");
    assert!(!refused.status.success());
    let auth = [
        ("BAMBOO_URL", url.as_str()),
        ("BAMBOO_TOKEN", token.as_str()),
    ];
    let saved = ok(run(
        &[
            "remember",
            "The checkout-api timeout is 30 seconds since INC-1234.",
            "--about",
            "checkout-api",
            "--source",
            "ticket://INC-1234",
        ],
        &auth,
        "",
    ));
    assert!(saved.starts_with("Remembered as "), "{saved}");
    let recalled = ok(run(&["recall", "checkout-api", "timeout"], &auth, ""));
    assert!(
        recalled.contains("[1] The checkout-api timeout is 30 seconds")
            && recalled.contains("Fact ids (for `supersedes`): [1] "),
        "{recalled}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&ok(run(&["recall", "checkout-api", "--json"], &auth, ""))).unwrap();
    assert_eq!(json["facts"][0]["sources"][0], "ticket://INC-1234");

    // The hook, run the way Claude Code runs it: by the shell, with the
    // prompt on stdin and no Bamboo variables; URL and token come from the
    // Claude Code entry.
    let shell = |stdin: &str| {
        let mut child = Command::new("sh")
            .args(["-c", &hook])
            .env("HOME", &home)
            .env_remove("BAMBOO_URL")
            .env_remove("BAMBOO_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        ok(child.wait_with_output().unwrap())
    };
    let block = shell(r#"{"session_id": "s", "prompt": "what is the checkout-api timeout?"}"#);
    assert!(
        block.contains("30 seconds") && block.contains("<memory"),
        "{block}"
    );
    assert_eq!(shell(r#"{"prompt": "zzqx"}"#), "", "no match, no output");
    assert_eq!(shell("not json"), "");

    // --no-hook takes the hook out and keeps the skill; --remove takes both.
    ok(run(
        &[
            "connect",
            "--app",
            "claude-code",
            "--tokens",
            "never",
            "--no-hook",
            "--url",
            &url,
            "--storage",
            &storage,
        ],
        &[],
        "",
    ));
    assert!(!std::fs::read_to_string(home.join(".claude/settings.json"))
        .unwrap()
        .contains("recall --hook"));
    assert!(home.join(".claude/skills/bamboo/SKILL.md").is_file());
    let out = ok(run(
        &[
            "connect",
            "--app",
            "claude-code",
            "--remove",
            "--storage",
            &storage,
        ],
        &[],
        "",
    ));
    assert!(out.contains("Claude Code: removed"), "{out}");
    assert!(!home.join(".claude/skills/bamboo").exists());
    drop(serve);
}

#[test]
fn a_broken_claude_code_settings_file_costs_only_the_hook() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    let settings = home.join(".claude/settings.json");
    let broken = r#"{"hooks": []}"#;
    std::fs::write(&settings, broken).unwrap();
    let storage = format!("file://{}", dir.path().join("d").display());
    let run = |args: &[&str]| {
        let out = clean_cmd(args)
            .args(["--storage", &storage])
            .env("HOME", &home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let url = "http://127.0.0.1:1";

    // Claude Code and Cursor are both connected; only the hook is skipped.
    let (out, err) = run(&["connect", "--tokens", "always", "--url", url]);
    assert!(
        out.contains("Claude Code: connected") && out.contains("Cursor: connected"),
        "{out}"
    );
    assert!(out.contains("plus the Bamboo skill."), "{out}");
    assert!(
        err.contains("the recall hook was not added") && err.contains("settings.json"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), broken);
    assert!(home.join(".claude/skills/bamboo/SKILL.md").is_file());

    // --no-hook with the same file warns too, and still connects.
    let (out, err) = run(&[
        "connect",
        "--app",
        "claude-code",
        "--no-hook",
        "--tokens",
        "always",
        "--url",
        url,
    ]);
    assert!(out.contains("Claude Code: connected"), "{out}");
    assert!(err.contains("the recall hook was not removed"), "{err}");

    // Another tool's `recall --hook` is not Bamboo's: it survives.
    std::fs::write(
        &settings,
        r#"{"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "/usr/local/bin/mem recall --hook"}]}]}}"#,
    )
    .unwrap();
    run(&[
        "connect",
        "--app",
        "claude-code",
        "--tokens",
        "never",
        "--url",
        url,
    ]);
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
    let commands: Vec<&str> = v["hooks"]["UserPromptSubmit"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["hooks"][0]["command"].as_str().unwrap())
        .collect();
    assert_eq!(commands.len(), 2, "{v}");
    assert_eq!(commands[0], "/usr/local/bin/mem recall --hook");
    assert!(commands[1].ends_with("bamboo recall --hook"), "{v}");

    // The dry run of --remove names the hook and the skill.
    let (out, _) = run(&["connect", "--app", "claude-code", "--remove", "--dry-run"]);
    assert!(
        out.contains("would remove the recall hook from") && out.contains("SKILL.md"),
        "{out}"
    );

    // --remove with a broken settings file still revokes the token.
    run(&[
        "connect",
        "--app",
        "claude-code",
        "--tokens",
        "always",
        "--url",
        url,
    ]);
    assert!(run(&["token", "list"]).0.contains("claude-code"));
    std::fs::write(&settings, broken).unwrap();
    let (out, err) = run(&["connect", "--app", "claude-code", "--remove"]);
    assert!(out.contains("Claude Code: removed, token revoked"), "{out}");
    assert!(err.contains("the recall hook was not removed"), "{err}");
    assert!(!run(&["token", "list"]).0.contains("claude-code"));
    assert!(!home.join(".claude/skills/bamboo").exists());
}

#[test]
fn service_install_writes_a_unit_that_runs() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let data = format!("file://{}", dir.path().join("svc-data").display());
    let run = |args: &[&str]| {
        clean_cmd(args)
            .env("HOME", &home)
            .env("BAMBOO_STORAGE_URL", &data)
            .output()
            .unwrap()
    };
    let bad = run(&["service", "install", "--no-start", "--", "--stroage", "x"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("invalid arguments"));

    let printed = run(&[
        "service",
        "install",
        "--print",
        "--",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    let unit = String::from_utf8(printed.stdout).unwrap();
    assert!(
        unit.contains("--env-file") && unit.contains("serve"),
        "{unit}"
    );

    let out = run(&[
        "service",
        "install",
        "--no-start",
        "--env",
        "BAMBOO_STORAGE_URL",
        "--",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (unit_path, env_path) = if cfg!(target_os = "macos") {
        (
            home.join("Library/LaunchAgents/bamboo.serve.plist"),
            home.join("Library/Application Support/bamboo/bamboo.env"),
        )
    } else {
        (
            home.join(".config/systemd/user/bamboo.service"),
            home.join(".config/bamboo/bamboo.env"),
        )
    };
    assert!(unit_path.is_file());
    let env_text = std::fs::read_to_string(&env_path).unwrap();
    assert!(
        env_text.contains(&format!("BAMBOO_STORAGE_URL={data}")),
        "{env_text}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&env_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // The command the service runs: the storage comes only from the env file.
    let mut cmd = clean_cmd(&[
        "--env-file",
        env_path.to_str().unwrap(),
        "serve",
        "--http",
        "127.0.0.1:0",
        "--grpc",
        "127.0.0.1:0",
    ]);
    cmd.env("HOME", &home);
    let serve = start_ready(cmd);
    drop(serve);
    assert!(
        dir.path().join("svc-data/part-01").is_dir(),
        "storage came from the env file"
    );

    let out = run(&["service", "uninstall"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!unit_path.exists());
    assert!(env_path.exists(), "the env file is kept");
    let status = String::from_utf8(run(&["service", "status"]).stdout).unwrap();
    assert!(status.contains("Not installed"), "{status}");
}

/// `bamboo user` and `bamboo token` record security events; a running
/// server takes them into the audit trail, which `bamboo audit export`
/// writes oldest first and `bamboo audit verify` checks.
#[test]
fn cli_changes_are_audited_and_the_trail_exports() {
    let dir = tempfile::tempdir().unwrap();
    let storage = format!("file://{}", dir.path().join("d").display());
    let exec = |args: &[&str], stdin: &str| {
        let mut child = clean_cmd(args)
            .args(["--storage", &storage])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    };
    let run = |args: &[&str], stdin: &str| {
        let out = exec(args, stdin);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let pw = "correct horse battery\n";
    run(
        &["user", "add", "alice", "--team", "ops", "--password-stdin"],
        pw,
    );
    run(&["user", "disable", "alice"], "");
    run(&["user", "enable", "alice"], "");
    run(&["user", "reset-password", "alice", "--password-stdin"], pw);
    run(&["token", "create", "agent-a"], "");
    run(&["token", "revoke", "agent-a"], "");

    let mut cmd = clean_cmd(&["serve", "--http", "127.0.0.1:0", "--grpc", "127.0.0.1:0"]);
    cmd.args(["--storage", &storage]);
    let serve = start_ready(cmd);
    let deadline = Instant::now() + Duration::from_secs(30);
    let export = loop {
        let out = run(&["audit", "export", "--action", "token_revoked"], "");
        if !out.is_empty() || Instant::now() > deadline {
            break out;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(export.lines().count(), 1, "{export}");
    drop(serve);

    let file = dir.path().join("trail.ndjson");
    let out = exec(
        &[
            "audit",
            "export",
            "--actor",
            "cli",
            "--out",
            file.to_str().unwrap(),
        ],
        "",
    );
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Wrote 6 audit entries"));
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let actions: Vec<&str> = lines
        .iter()
        .map(|l| l["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        [
            "user_added",
            "user_changed",
            "user_changed",
            "password_reset",
            "token_created",
            "token_revoked"
        ]
    );
    assert_eq!(
        lines[1]["detail"].as_str().unwrap().split(';').next(),
        Some("disabled")
    );
    assert!(lines[2]["detail"].as_str().unwrap().starts_with("enabled"));
    assert_eq!(lines[0]["subject"], "alice");
    assert!(!std::fs::read_to_string(&file).unwrap().contains("horse"));

    let ok = run(&["audit", "verify"], "");
    assert!(ok.contains("part-01: ok") || ok.contains(": ok,"), "{ok}");
    let json: serde_json::Value =
        serde_json::from_str(&run(&["audit", "verify", "--json"], "")).unwrap();
    assert_eq!(json[0]["ok"], true);
    let bad = exec(&["audit", "verify", "--partition", "nope"], "");
    assert!(!bad.status.success());
}
