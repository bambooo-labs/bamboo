// SPDX-License-Identifier: Elastic-2.0
//! `bamboo connect`: register Bamboo's MCP server with the AI apps installed
//! on this machine, issuing each its own token when the server needs one.
//!
//! Each app is found by its config folder and gets an entry that runs
//! `bamboo mcp` (by absolute path, since desktop apps start without the
//! shell's PATH). The original file is backed up once to
//! `<file>.bamboo-backup`, other settings are kept in order, and files that
//! hold a token are written with mode 0600.
//!
//! Claude Code also gets two things MCP alone cannot give it: the skill file
//! `~/.claude/skills/bamboo/SKILL.md` (how to use the memory), and a
//! `UserPromptSubmit` hook in `~/.claude/settings.json` that runs
//! `bamboo recall --hook` before every prompt, so recall happens whether or
//! not the model thinks to call the tool. The hook holds no token: it reads
//! the URL and token from Claude Code's MCP entry when it runs.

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

/// A config file about to be rewritten. The temporary file next to it is
/// already open, created fresh with mode 0600, so a failure to write shows
/// up before anything else (such as issuing a token) happens. Dropping it
/// without [`Pending::commit`] removes the temporary file.
pub struct Pending {
    file: PathBuf,
    tmp: PathBuf,
    handle: Option<std::fs::File>,
    cfg: J,
    key: &'static str,
}

fn open_private(path: &Path) -> Result<std::fs::File> {
    // A leftover from an interrupted run; never follow a planted symlink.
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
        .with_context(|| format!("creating {}", path.display()))
}

/// Check that `file` can be rewritten: it parses, `key` holds an object
/// (or is absent), and the temporary file can be created.
fn prepare_file(file: PathBuf, key: &'static str) -> Result<Pending> {
    let cfg = read_config(&file)?;
    if cfg.get(key).is_some_and(|v| !v.is_object()) {
        bail!(
            "`{key}` in {} is not an object; fix it, then run again",
            file.display()
        );
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.bamboo-tmp", file.display()));
    let handle = Some(open_private(&tmp)?);
    Ok(Pending {
        file,
        tmp,
        handle,
        cfg,
        key,
    })
}

/// Validate an app's config and open its temporary file (see [`Pending`]).
pub fn prepare(app: &App, home: &Path, macos: bool) -> Result<Pending> {
    prepare_file(app.paths(home, macos).1, app.key)
}

impl Pending {
    fn servers(&mut self) -> Result<&mut Map<String, J>> {
        let (key, file) = (self.key, self.file.display().to_string());
        self.cfg
            .as_object_mut()
            .map(|o| o.entry(key).or_insert_with(|| json!({})))
            .and_then(J::as_object_mut)
            .with_context(|| format!("`{key}` in {file} is not an object"))
    }

    /// Add or replace the Bamboo entry and write the file. Returns its path.
    pub fn commit(mut self, entry: &J) -> Result<PathBuf> {
        self.servers()?.insert(SERVER_NAME.into(), entry.clone());
        let private = entry.pointer("/env/BAMBOO_TOKEN").is_some();
        self.finish(private)
    }

    /// Remove the Bamboo entry (if present) and write the file.
    pub fn remove(mut self) -> Result<bool> {
        let removed = self.servers()?.remove(SERVER_NAME).is_some();
        if removed {
            self.finish(false)?;
        }
        Ok(removed)
    }

    /// Add Bamboo's `UserPromptSubmit` hook running `command`, replacing an
    /// earlier one, and write the file (Claude Code settings only).
    pub fn set_hook(mut self, command: &str) -> Result<PathBuf> {
        let hooks = self.servers()?;
        strip_hooks(hooks);
        let groups = hooks
            .entry("UserPromptSubmit")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .context("`hooks.UserPromptSubmit` is not a list")?;
        groups.push(json!({"hooks": [{
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECS,
        }]}));
        self.finish(false)
    }

    /// Remove Bamboo's hook (if present) and write the file.
    pub fn remove_hook(mut self) -> Result<bool> {
        let hooks = self.servers()?;
        let removed = strip_hooks(hooks);
        if hooks.is_empty() {
            if let Some(o) = self.cfg.as_object_mut() {
                o.remove(self.key);
            }
        }
        if removed {
            self.finish(false)?;
        }
        Ok(removed)
    }

    fn finish(&mut self, private: bool) -> Result<PathBuf> {
        use std::io::Write;
        let backup = PathBuf::from(format!("{}.bamboo-backup", self.file.display()));
        if self.file.is_file() && !backup.exists() {
            std::fs::copy(&self.file, &backup)
                .with_context(|| format!("backing up {}", self.file.display()))?;
        }
        let mut text = serde_json::to_string_pretty(&self.cfg)?;
        text.push('\n');
        let mut handle = self
            .handle
            .take()
            .with_context(|| format!("{} was already written", self.tmp.display()))?;
        handle
            .write_all(text.as_bytes())
            .and_then(|()| handle.sync_all())
            .with_context(|| format!("writing {}", self.tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Files that hold no token keep their original permissions.
            let mode = if private {
                0o600
            } else {
                std::fs::metadata(&self.file)
                    .map(|m| m.permissions().mode() & 0o777)
                    .unwrap_or(0o644)
            };
            handle.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = private;
        drop(handle);
        std::fs::rename(&self.tmp, &self.file)
            .with_context(|| format!("replacing {}", self.file.display()))?;
        Ok(self.file.clone())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.handle = None;
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

/// Add or replace the Bamboo entry in one step (tests; the CLI prepares
/// first so it can issue a token in between).
#[cfg(test)]
pub fn add(app: &App, home: &Path, macos: bool, entry: &J) -> Result<PathBuf> {
    prepare(app, home, macos)?.commit(entry)
}

/// Remove the Bamboo entry. Returns whether there was one.
pub fn remove(app: &App, home: &Path, macos: bool) -> Result<bool> {
    let (_, file) = app.paths(home, macos);
    if !file.is_file() {
        return Ok(false);
    }
    prepare(app, home, macos)?.remove()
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

/// Arguments of the Claude Code hook command (after the executable).
pub const HOOK_ARGS: &str = "recall --hook";

/// Seconds Claude Code lets the hook run.
pub const HOOK_TIMEOUT_SECS: u64 = 10;

/// Claude Code's user skill file for Bamboo.
pub fn skill_path(home: &Path) -> PathBuf {
    home.join(".claude/skills")
        .join(SERVER_NAME)
        .join("SKILL.md")
}

/// Claude Code's user settings, which hold hooks.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(".claude/settings.json")
}

/// The hook command: `<exe> recall --hook`, quoted for the shell when the
/// path needs it.
pub fn hook_command(exe: &str) -> String {
    let plain = !exe.is_empty()
        && exe
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@".contains(c));
    let exe = if plain {
        exe.to_string()
    } else {
        format!("'{}'", exe.replace('\'', "'\\''"))
    };
    format!("{exe} {HOOK_ARGS}")
}

/// One shell word without its quotes (`'…'`, `"…"`, `\x`); `None` when
/// `s` is several words or its quotes do not close.
fn shell_word(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    ch => out.push(ch),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => out.push(chars.next()?),
                    ch => out.push(ch),
                }
            },
            '\\' => out.push(chars.next()?),
            c if c.is_whitespace() => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

/// Whether a hook entry is Bamboo's: `<…/bamboo> recall --hook`. Another
/// tool's `recall --hook` is left alone.
fn is_bamboo_hook(h: &J) -> bool {
    let Some(exe) = h
        .get("command")
        .and_then(J::as_str)
        .and_then(|c| c.trim().strip_suffix(HOOK_ARGS))
        .filter(|rest| rest.ends_with(char::is_whitespace))
        .and_then(|rest| shell_word(rest.trim()))
    else {
        return false;
    };
    Path::new(&exe)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "bamboo" || n == "bamboo.exe")
}

/// Check Claude Code's settings and open their temporary file.
pub fn prepare_settings(home: &Path) -> Result<Pending> {
    let p = prepare_file(settings_path(home), "hooks")?;
    if p.cfg
        .pointer("/hooks/UserPromptSubmit")
        .is_some_and(|v| !v.is_array())
    {
        bail!(
            "`hooks.UserPromptSubmit` in {} is not a list; fix it, then run again",
            p.file.display()
        );
    }
    Ok(p)
}

/// Remove Bamboo's hooks from a `hooks` object; drops groups and the event
/// list when they end up empty. Returns whether anything was removed.
fn strip_hooks(hooks: &mut Map<String, J>) -> bool {
    let Some(J::Array(groups)) = hooks.get_mut("UserPromptSubmit") else {
        return false;
    };
    let mut removed = false;
    groups.retain_mut(|g| {
        let Some(J::Array(list)) = g.get_mut("hooks") else {
            return true;
        };
        let before = list.len();
        list.retain(|h| !is_bamboo_hook(h));
        removed |= list.len() != before;
        !(list.is_empty() && before > 0)
    });
    if groups.is_empty() {
        hooks.remove("UserPromptSubmit");
    }
    removed
}

/// Install the skill file. Returns its path.
pub fn write_skill(home: &Path, text: &str) -> Result<PathBuf> {
    let path = skill_path(home);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Remove the skill file (and its folder when empty). Returns whether it
/// was there.
pub fn remove_skill(home: &Path) -> Result<bool> {
    let path = skill_path(home);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Remove Bamboo's hook from Claude Code's settings. Returns whether there
/// was one.
pub fn remove_hook(home: &Path) -> Result<bool> {
    if !settings_path(home).is_file() {
        return Ok(false);
    }
    prepare_settings(home)?.remove_hook()
}

/// Whether Claude Code's settings hold Bamboo's hook.
pub fn has_hook(home: &Path) -> bool {
    read_config(&settings_path(home))
        .ok()
        .and_then(|c| c.pointer("/hooks/UserPromptSubmit").cloned())
        .and_then(|g| g.as_array().cloned())
        .is_some_and(|groups| {
            groups.iter().any(|g| {
                g.get("hooks")
                    .and_then(J::as_array)
                    .is_some_and(|l| l.iter().any(is_bamboo_hook))
            })
        })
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

    #[cfg(unix)]
    #[test]
    fn temp_file_is_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let cursor = App::by_id("cursor").unwrap();
        let (_, file) = cursor.paths(home.path(), false);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // A leftover temp file (or a planted symlink) is replaced, not followed.
        let tmp = PathBuf::from(format!("{}.bamboo-tmp", file.display()));
        let target = home.path().join("elsewhere");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, &tmp).unwrap();
        let pending = prepare(&cursor, home.path(), false).unwrap();
        let meta = std::fs::symlink_metadata(&tmp).unwrap();
        assert!(meta.file_type().is_file(), "the symlink was replaced");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        drop(pending);
        assert!(!tmp.exists(), "an unused temp file is removed");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let e = cursor.entry("/b", "http://u", Some("bmb_x"));
        prepare(&cursor, home.path(), false)
            .unwrap()
            .commit(&e)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!tmp.exists());
    }

    #[test]
    fn bad_configs_fail_before_anything_is_written() {
        let home = tempfile::tempdir().unwrap();
        let cursor = App::by_id("cursor").unwrap();
        let (_, file) = cursor.paths(home.path(), false);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        for bad in [r#"{"mcpServers": []}"#, "{ nope", "[1]"] {
            std::fs::write(&file, bad).unwrap();
            assert!(prepare(&cursor, home.path(), false).is_err(), "{bad}");
            assert!(!PathBuf::from(format!("{}.bamboo-tmp", file.display())).exists());
        }
    }

    #[test]
    fn claude_code_hook_is_added_replaced_and_removed() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        assert!(!has_hook(h));
        assert!(!remove_hook(h).unwrap(), "no settings file yet");
        let file = settings_path(h);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"model": "opus", "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "say done"}]}],
                "UserPromptSubmit": [
                    {"hooks": [{"type": "command", "command": "date"}, {"type": "command", "command": "/old/bamboo recall --hook"}]},
                    {"hooks": [{"type": "command", "command": "/older/bamboo recall --hook"}]}
                ]}}"#,
        )
        .unwrap();
        assert!(has_hook(h));

        let cmd = hook_command("/opt/homebrew/bin/bamboo");
        assert_eq!(cmd, "/opt/homebrew/bin/bamboo recall --hook");
        prepare_settings(h).unwrap().set_hook(&cmd).unwrap();
        let v: J = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        assert_eq!(
            v["hooks"]["UserPromptSubmit"],
            json!([
                {"hooks": [{"type": "command", "command": "date"}]},
                {"hooks": [{"type": "command", "command": cmd, "timeout": HOOK_TIMEOUT_SECS}]}
            ]),
            "earlier Bamboo hooks are replaced, other hooks kept"
        );
        // Running it again changes nothing.
        prepare_settings(h).unwrap().set_hook(&cmd).unwrap();
        let again: J = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(again, v);

        assert!(remove_hook(h).unwrap());
        assert!(!remove_hook(h).unwrap());
        assert!(!has_hook(h));
        let v: J = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            v["hooks"]["UserPromptSubmit"],
            json!([{"hooks": [{"type": "command", "command": "date"}]}])
        );

        // A settings file with only our hook ends up without `hooks`.
        std::fs::write(&file, "{}").unwrap();
        prepare_settings(h).unwrap().set_hook(&cmd).unwrap();
        assert!(remove_hook(h).unwrap());
        let v: J = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v, json!({}));

        for bad in [r#"{"hooks": []}"#, r#"{"hooks": {"UserPromptSubmit": {}}}"#] {
            std::fs::write(&file, bad).unwrap();
            assert!(prepare_settings(h).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_bamboo_hooks_are_recognised() {
        let hook = |c: &str| json!({"type": "command", "command": c});
        for ours in [
            "bamboo recall --hook",
            "/opt/homebrew/bin/bamboo recall --hook",
            "  /usr/local/bin/bamboo   recall --hook ",
            "\"/Users/a b/bamboo\" recall --hook",
        ] {
            assert!(is_bamboo_hook(&hook(ours)), "{ours}");
        }
        for exe in [
            "/usr/local/bin/bamboo",
            "/Users/a b/bin/bamboo",
            "/it's/bamboo",
        ] {
            assert!(is_bamboo_hook(&hook(&hook_command(exe))), "{exe}");
        }
        for other in [
            "/usr/local/bin/mem recall --hook",
            "bamboo-old recall --hook",
            "bamboo recall",
            "bamboo xrecall --hook",
            "env X=1 bamboo recall --hook",
            "'/unclosed/bamboo recall --hook",
            "recall --hook",
        ] {
            assert!(!is_bamboo_hook(&hook(other)), "{other}");
        }
        assert!(!is_bamboo_hook(&json!({"type": "command"})));
    }

    #[test]
    fn hook_commands_are_quoted_for_the_shell() {
        assert_eq!(
            hook_command("/Users/a b/bin/bamboo"),
            "'/Users/a b/bin/bamboo' recall --hook"
        );
        assert_eq!(
            hook_command("/it's/bamboo"),
            r"'/it'\''s/bamboo' recall --hook"
        );
        assert_eq!(hook_command(""), "'' recall --hook");
    }

    #[test]
    fn skill_file_is_written_and_removed() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        assert!(!remove_skill(h).unwrap());
        let p = write_skill(h, "---\nname: bamboo\n---\n").unwrap();
        assert!(p.ends_with(".claude/skills/bamboo/SKILL.md"));
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "---\nname: bamboo\n---\n"
        );
        assert!(remove_skill(h).unwrap());
        assert!(!p.parent().unwrap().exists(), "the empty folder goes too");
        assert!(
            h.join(".claude/skills").is_dir(),
            "other skills are untouched"
        );
    }

    #[test]
    fn urls() {
        assert_eq!(url_for("127.0.0.1:8080", false), "http://127.0.0.1:8080");
        assert_eq!(url_for("0.0.0.0:443", true), "https://127.0.0.1:443");
        assert_eq!(url_for("[::]:8080", false), "http://[::1]:8080");
    }
}
