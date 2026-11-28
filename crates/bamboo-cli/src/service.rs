// SPDX-License-Identifier: Elastic-2.0
//! `bamboo service`: run `bamboo serve` in the background, started at login.
//!
//! * macOS: a launchd agent, `~/Library/LaunchAgents/bamboo.serve.plist`,
//!   logging to `~/Library/Logs/bamboo/serve.log`.
//! * Linux: a systemd user unit, `~/.config/systemd/user/bamboo.service`.
//!
//! Secrets never go into the unit: the service runs
//! `bamboo --env-file <file> serve …`, and the env file (mode 0600) holds
//! only the variables named with `--env`.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// launchd label and systemd unit name.
pub const LABEL: &str = "bamboo.serve";
pub const UNIT: &str = "bamboo.service";

/// Parse a `KEY=VALUE` env file (`#` comments, optional `export ` and quotes).
pub fn parse_env_file(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            bail!("line {}: expected KEY=VALUE", n + 1);
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("line {}: `{k}` is not a variable name", n + 1);
        }
        let v = v.trim();
        let v = match (v.chars().next(), v.chars().last()) {
            (Some('"'), Some('"')) | (Some('\''), Some('\'')) if v.len() >= 2 => &v[1..v.len() - 1],
            _ => v,
        };
        out.insert(k.to_string(), v.to_string());
    }
    Ok(out)
}

/// Read an env file; variables already set in the environment win.
pub fn read_env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(parse_env_file(&text)
        .with_context(|| format!("in {}", path.display()))?
        .into_iter()
        .filter(|(k, _)| std::env::var_os(k).is_none())
        .collect())
}

/// Render an env file holding `vars` (values quoted when needed).
pub fn render_env_file(vars: &BTreeMap<String, String>) -> String {
    let mut s = String::from(
        "# Environment for the Bamboo service (read with `bamboo --env-file`).\n\
         # KEY=VALUE per line; for example BAMBOO_STORAGE_URL, AWS_ACCESS_KEY_ID,\n\
         # AWS_SECRET_ACCESS_KEY, BAMBOO_EMBEDDING_URL, BAMBOO_EMBEDDING_API_KEY.\n",
    );
    for (k, v) in vars {
        if v.chars()
            .any(|c| c.is_whitespace() || c == '#' || c == '"' || c == '\'')
        {
            s.push_str(&format!("{k}='{}'\n", v.replace('\'', "")));
        } else {
            s.push_str(&format!("{k}={v}\n"));
        }
    }
    s
}

/// The path other programs should use to start this `bamboo`. A Homebrew
/// install runs from a versioned `…/Cellar/bamboo/<version>/bin/bamboo`,
/// which `brew upgrade` deletes, so point at the stable `…/bin/bamboo` link.
pub fn stable_path(exe: &Path) -> PathBuf {
    let s = exe.display().to_string();
    if let Some((prefix, rest)) = s.split_once("/Cellar/bamboo/") {
        let link = Path::new(prefix).join("bin/bamboo");
        if rest.ends_with("/bin/bamboo") {
            return link;
        }
    }
    exe.to_path_buf()
}

/// [`stable_path`] of the running executable.
pub fn stable_exe() -> Result<String> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("finding the bamboo executable")?;
    let stable = stable_path(&exe);
    // Use the link only if it exists (it always does after `brew install`).
    let chosen = if stable != exe && stable.exists() {
        stable
    } else {
        exe
    };
    Ok(chosen.display().to_string())
}

/// Where the service's files go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The launchd plist or systemd unit.
    pub unit: PathBuf,
    pub env_file: PathBuf,
    /// macOS log file (systemd uses the journal).
    pub log: Option<PathBuf>,
}

impl Layout {
    pub fn new(home: &Path, macos: bool) -> Self {
        if macos {
            Layout {
                unit: home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
                env_file: home.join("Library/Application Support/bamboo/bamboo.env"),
                log: Some(home.join("Library/Logs/bamboo/serve.log")),
            }
        } else {
            Layout {
                unit: home.join(format!(".config/systemd/user/{UNIT}")),
                env_file: home.join(".config/bamboo/bamboo.env"),
                log: None,
            }
        }
    }
}

/// The full command line the service runs.
pub fn command(exe: &str, env_file: &Path, serve_args: &[String]) -> Vec<String> {
    let mut c = vec![
        exe.to_string(),
        "--env-file".into(),
        env_file.display().to_string(),
        "serve".into(),
    ];
    c.extend(serve_args.iter().cloned());
    c
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The launchd agent.
pub fn launchd_plist(cmd: &[String], log: &Path) -> String {
    let args: String = cmd
        .iter()
        .map(|a| format!("    <string>{}</string>\n", xml(a)))
        .collect();
    let log = xml(&log.display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
  <key>Label</key>\n  <string>{LABEL}</string>\n\
  <key>ProgramArguments</key>\n  <array>\n{args}  </array>\n\
  <key>RunAtLoad</key>\n  <true/>\n\
  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n\
  <key>ThrottleInterval</key>\n  <integer>5</integer>\n\
  <key>ProcessType</key>\n  <string>Background</string>\n\
  <key>StandardOutPath</key>\n  <string>{log}</string>\n\
  <key>StandardErrorPath</key>\n  <string>{log}</string>\n\
</dict>\n</plist>\n"
    )
}

/// One systemd `ExecStart` word, quoted when needed.
fn systemd_word(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:=@,+".contains(c))
    {
        s.to_string()
    } else {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
                .replace('$', "$$")
        )
    }
}

/// The systemd user unit.
pub fn systemd_unit(cmd: &[String]) -> String {
    let exec: Vec<String> = cmd.iter().map(|w| systemd_word(w)).collect();
    format!(
        "[Unit]\n\
Description=Bamboo graph memory for AI agents\n\
Documentation=https://github.com/bambooo-labs/bamboo\n\
After=network-online.target\n\
Wants=network-online.target\n\
\n\
[Service]\n\
ExecStart={}\n\
Restart=on-failure\n\
RestartSec=2\n\
\n\
[Install]\n\
WantedBy=default.target\n",
        exec.join(" ")
    )
}

/// Write `text` to `path`, creating folders; `mode` on unix.
pub fn write_file(path: &Path, text: &str, mode: u32) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_round_trip() {
        let v = parse_env_file(
            "# c\n\nexport BAMBOO_STORAGE_URL=r2://acct/b\nAWS_SECRET_ACCESS_KEY=\"a b\"\nX='y'\nEMPTY=\n",
        )
        .unwrap();
        assert_eq!(v["BAMBOO_STORAGE_URL"], "r2://acct/b");
        assert_eq!(v["AWS_SECRET_ACCESS_KEY"], "a b");
        assert_eq!((v["X"].as_str(), v["EMPTY"].as_str()), ("y", ""));
        assert!(parse_env_file("no equals").is_err());
        assert!(parse_env_file("BAD-NAME=1").is_err());
        let back = parse_env_file(&render_env_file(&v)).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn homebrew_paths_survive_upgrades() {
        assert_eq!(
            stable_path(Path::new("/opt/homebrew/Cellar/bamboo/0.2.0/bin/bamboo")),
            Path::new("/opt/homebrew/bin/bamboo")
        );
        assert_eq!(
            stable_path(Path::new(
                "/home/linuxbrew/.linuxbrew/Cellar/bamboo/0.3.1_1/bin/bamboo"
            )),
            Path::new("/home/linuxbrew/.linuxbrew/bin/bamboo")
        );
        assert_eq!(
            stable_path(Path::new("/home/me/.local/bin/bamboo")),
            Path::new("/home/me/.local/bin/bamboo")
        );
    }

    #[test]
    fn units_are_rendered_safely() {
        let home = Path::new("/Users/me");
        let mac = Layout::new(home, true);
        assert_eq!(
            mac.unit,
            Path::new("/Users/me/Library/LaunchAgents/bamboo.serve.plist")
        );
        let cmd = command(
            "/opt/homebrew/bin/bamboo",
            &mac.env_file,
            &["--storage".into(), "file:///a b&c".into()],
        );
        let plist = launchd_plist(&cmd, mac.log.as_deref().unwrap());
        assert!(plist.contains("<string>--env-file</string>"));
        assert!(plist
            .contains("<string>/Users/me/Library/Application Support/bamboo/bamboo.env</string>"));
        assert!(
            plist.contains("<string>file:///a b&amp;c</string>"),
            "{plist}"
        );
        assert!(plist.contains("<key>RunAtLoad</key>"));

        let linux = Layout::new(Path::new("/home/me"), false);
        assert_eq!(
            linux.unit,
            Path::new("/home/me/.config/systemd/user/bamboo.service")
        );
        let unit = systemd_unit(&command(
            "/usr/bin/bamboo",
            &linux.env_file,
            &["--storage".into(), "file:///my data/$HOME%".into()],
        ));
        assert!(
            unit.contains("ExecStart=/usr/bin/bamboo --env-file /home/me/.config/bamboo/bamboo.env serve --storage \"file:///my data/$$HOME%%\""),
            "{unit}"
        );
        assert!(unit.contains("WantedBy=default.target"));
    }
}
