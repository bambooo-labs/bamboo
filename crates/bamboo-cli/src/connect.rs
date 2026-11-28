// SPDX-License-Identifier: Elastic-2.0
//! `bamboo connect`: register Bamboo's MCP server with the AI apps installed
//! on this machine, issuing each its own token when the server needs one.
//!
//! Each app is found by its config folder and gets an entry that runs
//! `bamboo mcp` (by absolute path, since desktop apps start without the
//! shell's PATH). The original file is backed up once to
//! `<file>.bamboo-backup`, other settings are kept in order, and files that
//! hold a token are written with mode 0600.

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value as J};
use std::path::{Path, PathBuf};

/// The entry name in every app's config.
pub const SERVER_NAME: &str = "bamboo";

/// An AI app Bamboo knows how to connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct App {
    pub id: &'static str,
    pub name: &'static str,
    /// Top-level key that holds MCP servers.
    key: &'static str,
    /// Whether entries carry `"type": "stdio"`.
    typed: bool,
}

pub const APPS: [App; 5] = [
    App {
        id: "claude-desktop",
        name: "Claude Desktop",
        key: "mcpServers",
        typed: false,
    },
    App {
        id: "claude-code",
        name: "Claude Code",
        key: "mcpServers",
        typed: true,
    },
    App {
        id: "cursor",
        name: "Cursor",
        key: "mcpServers",
        typed: false,
    },
    App {
        id: "windsurf",
        name: "Windsurf",
        key: "mcpServers",
        typed: false,
    },
    App {
        id: "vscode",
        name: "VS Code",
        key: "servers",
        typed: true,
    },
];

impl App {
    pub fn by_id(id: &str) -> Option<App> {
        APPS.iter().copied().find(|a| a.id == id)
    }

    /// `(folder that shows the app is installed, config file)`.
    pub fn paths(&self, home: &Path, macos: bool) -> (PathBuf, PathBuf) {
        let app_support = |rest: &str| {
            if macos {
                home.join("Library/Application Support").join(rest)
            } else {
                home.join(".config").join(rest)
            }
        };
        match self.id {
            "claude-desktop" => {
                let d = app_support("Claude");
                (d.clone(), d.join("claude_desktop_config.json"))
            }
            "claude-code" => (home.join(".claude"), home.join(".claude.json")),
            "cursor" => (home.join(".cursor"), home.join(".cursor/mcp.json")),
            "windsurf" => {
                let d = home.join(".codeium/windsurf");
                (d.clone(), d.join("mcp_config.json"))
            }
            _ => {
                let d = app_support("Code/User");
                (d.clone(), d.join("mcp.json"))
            }
        }
    }

    pub fn installed(&self, home: &Path, macos: bool) -> bool {
        let (dir, file) = self.paths(home, macos);
        dir.is_dir() || file.is_file()
    }

    /// The MCP server entry for this app.
    pub fn entry(&self, exe: &str, url: &str, token: Option<&str>) -> J {
        let mut env = Map::new();
        env.insert("BAMBOO_URL".into(), J::String(url.into()));
        if let Some(t) = token {
            env.insert("BAMBOO_TOKEN".into(), J::String(t.into()));
        }
        let mut e = Map::new();
        if self.typed {
            e.insert("type".into(), json!("stdio"));
        }
        e.insert("command".into(), J::String(exe.into()));
        e.insert("args".into(), json!(["mcp"]));
        e.insert("env".into(), J::Object(env));
        J::Object(e)
    }
}

fn read_config(path: &Path) -> Result<J> {
    match std::fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        Ok(s) => {
            let v: J = serde_json::from_str(&s).with_context(|| {
                format!(
                    "{} is not valid JSON; fix it or move it aside, then run again",
                    path.display()
                )
            })?;
            if !v.is_object() {
                bail!("{} must hold a JSON object", path.display());
            }
            Ok(v)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write via a temporary file and rename, keeping a one-time backup.
fn write_config(path: &Path, v: &J, private: bool) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let backup = PathBuf::from(format!("{}.bamboo-backup", path.display()));
    if path.is_file() && !backup.exists() {
        std::fs::copy(path, &backup).with_context(|| format!("backing up {}", path.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.bamboo-tmp", path.display()));
    let mut text = serde_json::to_string_pretty(v)?;
    text.push('\n');
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if private {
            0o600
        } else {
            std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o644)
        };
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = private;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Add or replace the Bamboo entry. Returns the file written.
pub fn add(app: &App, home: &Path, macos: bool, entry: &J) -> Result<PathBuf> {
    let (_, file) = app.paths(home, macos);
    let mut cfg = read_config(&file)?;
    let servers = cfg
        .as_object_mut()
        .map(|o| o.entry(app.key).or_insert_with(|| json!({})))
        .and_then(J::as_object_mut)
        .with_context(|| format!("`{}` in {} is not an object", app.key, file.display()))?;
    servers.insert(SERVER_NAME.into(), entry.clone());
    let private = entry.pointer("/env/BAMBOO_TOKEN").is_some();
    write_config(&file, &cfg, private)?;
    Ok(file)
}

/// Remove the Bamboo entry. Returns whether there was one.
pub fn remove(app: &App, home: &Path, macos: bool) -> Result<bool> {
    let (_, file) = app.paths(home, macos);
    if !file.is_file() {
        return Ok(false);
    }
    let mut cfg = read_config(&file)?;
    let removed = cfg
        .get_mut(app.key)
        .and_then(J::as_object_mut)
        .and_then(|s| s.remove(SERVER_NAME))
        .is_some();
    if removed {
        write_config(&file, &cfg, false)?;
    }
    Ok(removed)
}

/// The current Bamboo entry, if any.
pub fn current(app: &App, home: &Path, macos: bool) -> Option<J> {
    let (_, file) = app.paths(home, macos);
    read_config(&file)
        .ok()?
        .get(app.key)?
        .get(SERVER_NAME)
        .cloned()
}

/// The URL apps should use for a server listening on `listen`.
pub fn url_for(listen: &str, tls: bool) -> String {
    let (host, port) = listen.rsplit_once(':').unwrap_or((listen, "8080"));
    let host = match host {
        "0.0.0.0" | "" => "127.0.0.1",
        "[::]" => "[::1]",
        h => h,
    };
    format!("{}://{host}:{port}", if tls { "https" } else { "http" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_replaces_and_removes_entries() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let desktop = App::by_id("claude-desktop").unwrap();
        let (dir, file) = desktop.paths(h, true);
        assert!(file.ends_with("Library/Application Support/Claude/claude_desktop_config.json"));
        assert!(!desktop.installed(h, true));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &file,
            r#"{"theme": "dark", "mcpServers": {"other": {"command": "x"}}, "zoom": 2}"#,
        )
        .unwrap();
        assert!(desktop.installed(h, true));

        let e = desktop.entry(
            "/usr/local/bin/bamboo",
            "http://127.0.0.1:8080",
            Some("bmb_x"),
        );
        add(&desktop, h, true, &e).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        let v: J = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v["mcpServers"]["other"]["command"], "x",
            "other servers are kept"
        );
        assert_eq!(v["mcpServers"]["bamboo"]["args"], json!(["mcp"]));
        assert_eq!(v["mcpServers"]["bamboo"]["env"]["BAMBOO_TOKEN"], "bmb_x");
        assert!(v["mcpServers"]["bamboo"].get("type").is_none());
        assert!(
            text.find("theme").unwrap() < text.find("zoom").unwrap(),
            "key order is kept"
        );
        let backup = std::fs::read_to_string(format!("{}.bamboo-backup", file.display())).unwrap();
        assert!(backup.contains("\"zoom\": 2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Reconnecting replaces the entry; the first backup is kept.
        let e2 = desktop.entry("/bin/bamboo", "http://127.0.0.1:9000", None);
        add(&desktop, h, true, &e2).unwrap();
        assert_eq!(
            current(&desktop, h, true).unwrap()["env"],
            json!({"BAMBOO_URL": "http://127.0.0.1:9000"})
        );
        assert!(
            std::fs::read_to_string(format!("{}.bamboo-backup", file.display()))
                .unwrap()
                .contains("\"zoom\": 2")
        );

        assert!(remove(&desktop, h, true).unwrap());
        assert!(!remove(&desktop, h, true).unwrap());
        let v: J = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["mcpServers"], json!({"other": {"command": "x"}}));
    }

    #[test]
    fn per_app_formats_and_bad_files() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let vscode = App::by_id("vscode").unwrap();
        let (_, f) = vscode.paths(h, false);
        assert!(f.ends_with(".config/Code/User/mcp.json"));
        add(&vscode, h, false, &vscode.entry("/b", "http://u", None)).unwrap();
        let v: J = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["servers"]["bamboo"]["type"], "stdio");

        let code = App::by_id("claude-code").unwrap();
        assert!(code.paths(h, false).1.ends_with(".claude.json"));
        let cursor = App::by_id("cursor").unwrap();
        let (_, cf) = cursor.paths(h, false);
        std::fs::create_dir_all(cf.parent().unwrap()).unwrap();
        std::fs::write(&cf, "{ not json").unwrap();
        let err = add(&cursor, h, false, &cursor.entry("/b", "http://u", None)).unwrap_err();
        assert!(format!("{err:#}").contains("not valid JSON"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(&cf).unwrap(),
            "{ not json",
            "a broken file is never overwritten"
        );
        std::fs::write(&cf, r#"{"mcpServers": []}"#).unwrap();
        assert!(add(&cursor, h, false, &cursor.entry("/b", "http://u", None)).is_err());
        assert!(App::by_id("nope").is_none());
        assert!(App::by_id("windsurf")
            .unwrap()
            .paths(h, true)
            .1
            .ends_with(".codeium/windsurf/mcp_config.json"));
    }

    #[test]
    fn urls() {
        assert_eq!(url_for("127.0.0.1:8080", false), "http://127.0.0.1:8080");
        assert_eq!(url_for("0.0.0.0:443", true), "https://127.0.0.1:443");
        assert_eq!(url_for("[::]:8080", false), "http://[::1]:8080");
    }
}
