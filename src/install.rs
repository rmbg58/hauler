//! `hauler install` - wire hauler into whatever agents this machine already has.
//!
//! Why a command and not just documentation: the two things that actually make
//! an agent able to use a downloader are mechanical, and every one of them is a
//! place a beginner gets stuck:
//!
//!   1. **The binary must be at an absolute path.** Agents spawn MCP servers
//!      without a login shell, so `hauler` on `$PATH` is not enough - the config
//!      needs the full path.
//!   2. **The download directory must be absolute too.** The default is
//!      `./downloads`, and for an agent-spawned process "current directory" is
//!      whatever the client happened to start in.
//!
//! Two integration channels, because agents differ:
//!
//!   * **MCP** (`hauler mcp`) is the one that works everywhere: the agent gets
//!     structured tools (`download_submit`, `download_wait`, ...) with JSON
//!     results, and never has to shell out. This is what Claude Desktop, Cursor,
//!     Windsurf, Cline and Codex speak.
//!   * **A skill** (`SKILL.md` + the CLI) is for agents that run commands. It
//!     carries the when-to-use guidance an MCP tool cannot express, and it still
//!     works when the client has no MCP support at all.
//!
//! So the installer does both, and only where the corresponding client already
//! exists: an install that creates config for clients you do not have is just
//! litter. Every write is a merge into an existing file with a `.bak` next to
//! it - these configs hold other tools' settings and must survive us.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// One place hauler can be registered.
#[derive(Debug, Clone)]
pub struct Target {
    pub name: &'static str,
    pub path: PathBuf,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `{"mcpServers": {"hauler": {...}}}` - the de-facto standard shape.
    JsonMcpServers,
    /// Codex CLI: TOML with a `[mcp_servers.hauler]` table.
    CodexToml,
    /// A directory that receives `hauler/SKILL.md`.
    SkillDir,
}

impl Target {
    fn status(&self) -> Status {
        match self.kind {
            Kind::SkillDir => {
                if self.path.exists() {
                    Status::Ready
                } else {
                    Status::Absent
                }
            }
            _ => {
                if self.path.exists() {
                    Status::Ready
                } else if self.path.parent().map(|p| p.exists()).unwrap_or(false) {
                    // The client is installed but has no config file yet.
                    Status::Creatable
                } else {
                    Status::Absent
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Config exists - we will merge into it.
    Ready,
    /// Parent directory exists, file does not - safe to create.
    Creatable,
    /// Client not installed here.
    Absent,
}

pub struct Options {
    pub dry_run: bool,
    pub uninstall: bool,
    /// Where the agent's downloads should land. Absolute.
    pub download_dir: PathBuf,
    /// Absolute path of the hauler binary to register.
    pub binary: PathBuf,
    pub extra_skill_dirs: Vec<PathBuf>,
    pub skip_mcp: bool,
    pub skip_skill: bool,
}

pub struct Report {
    pub lines: Vec<String>,
    pub changed: usize,
    pub skipped: usize,
}

/// `~/Downloads/hauler` - a place a person can actually find afterwards.
pub fn default_download_dir() -> PathBuf {
    home().join("Downloads").join("hauler")
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(target_os = "macos")]
fn app_support() -> PathBuf {
    home().join("Library").join("Application Support")
}

#[cfg(target_os = "windows")]
fn app_support() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home().join("AppData/Roaming"))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn app_support() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

/// Every client we know how to register, whether or not it is installed.
/// Detection is "does its directory exist", never guesswork.
pub fn targets(extra_skill_dirs: &[PathBuf]) -> Vec<Target> {
    let home = home();
    let mut v = Vec::new();

    // --- MCP clients -------------------------------------------------------
    v.push(Target {
        name: "Claude Desktop",
        path: app_support().join("Claude").join("claude_desktop_config.json"),
        kind: Kind::JsonMcpServers,
    });
    v.push(Target {
        name: "Cursor",
        path: home.join(".cursor").join("mcp.json"),
        kind: Kind::JsonMcpServers,
    });
    v.push(Target {
        name: "Windsurf",
        path: home.join(".codeium").join("windsurf").join("mcp_config.json"),
        kind: Kind::JsonMcpServers,
    });
    v.push(Target {
        name: "Cline (VS Code)",
        path: app_support()
            .join("Code")
            .join("User")
            .join("globalStorage")
            .join("saoudrizwan.claude-dev")
            .join("settings")
            .join("cline_mcp_settings.json"),
        kind: Kind::JsonMcpServers,
    });
    v.push(Target {
        name: "Codex CLI",
        path: home.join(".codex").join("config.toml"),
        kind: Kind::CodexToml,
    });
    v.push(Target {
        name: "WorkBuddy MCP",
        path: home.join(".workbuddy").join("mcp.json"),
        kind: Kind::JsonMcpServers,
    });
    v.push(Target {
        name: "Gemini CLI",
        path: home.join(".gemini").join("settings.json"),
        kind: Kind::JsonMcpServers,
    });
    // Claude Code reads a project-scoped file; registering in the current
    // directory is the least surprising thing an installer can do.
    if let Ok(cwd) = std::env::current_dir() {
        v.push(Target { name: "Claude Code (project)", path: cwd.join(".mcp.json"), kind: Kind::JsonMcpServers });
    }

    // --- skill directories -------------------------------------------------
    for (name, dir) in [
        ("Claude Code skills", home.join(".claude").join("skills")),
        ("WorkBuddy skills", home.join(".workbuddy").join("skills")),
        ("Agents skills", home.join(".config").join("agents").join("skills")),
    ] {
        v.push(Target { name, path: dir, kind: Kind::SkillDir });
    }
    for d in extra_skill_dirs {
        v.push(Target { name: "Skill dir", path: d.clone(), kind: Kind::SkillDir });
    }

    v
}

/// The MCP server entry, as agents expect it.
pub fn mcp_entry(opts: &Options) -> serde_json::Value {
    serde_json::json!({
        "command": opts.binary.to_string_lossy(),
        "args": ["--dir", opts.download_dir.to_string_lossy(), "mcp"]
    })
}

/// Merge `mcpServers.hauler` into an existing config document.
///
/// Returns `Ok(false)` when the key was already exactly what we want, so a
/// second run does not touch the file (and does not create a pointless `.bak`).
pub fn merge_json_config(doc: &mut serde_json::Value, entry: &serde_json::Value) -> Result<bool> {
    let obj = doc
        .as_object_mut()
        .context("config root is not a JSON object; refusing to modify it")?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| serde_json::json!({}));
    let servers = servers
        .as_object_mut()
        .context("\"mcpServers\" is not an object; refusing to modify it")?;
    if servers.get("hauler") == Some(entry) {
        return Ok(false);
    }
    servers.insert("hauler".into(), entry.clone());
    Ok(true)
}

pub fn remove_json_config(doc: &mut serde_json::Value) -> bool {
    doc.get_mut("mcpServers")
        .and_then(|v| v.as_object_mut())
        .and_then(|m| m.remove("hauler"))
        .is_some()
}

/// Codex stores MCP servers as a TOML table. We append a well-delimited block
/// rather than round-tripping the file: a TOML parser would drop the user's
/// comments, and this file is hand-edited by most people who have one.
pub fn codex_block(opts: &Options) -> String {
    format!(
        "\n# >>> hauler (added by `hauler install`) >>>\n[mcp_servers.hauler]\ncommand = \"{}\"\nargs = [\"--dir\", \"{}\", \"mcp\"]\n# <<< hauler <<<\n",
        opts.binary.to_string_lossy().replace('\\', "\\\\"),
        opts.download_dir.to_string_lossy().replace('\\', "\\\\"),
    )
}

pub fn codex_has_block(text: &str) -> bool {
    // Tolerate the header the way a human writes it (`[mcp_servers.hauler]  # mine`).
    // Appending our block on top of an existing table would produce a duplicate
    // key and Codex would refuse to start - a config edit must never do that.
    text.lines().any(|l| l.split('#').next().unwrap_or("").trim() == "[mcp_servers.hauler]")
}

/// Strip our block, leaving every other line untouched.
pub fn codex_remove_block(text: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("# >>> hauler") {
            skipping = true;
            continue;
        }
        if t.starts_with("# <<< hauler") {
            skipping = false;
            continue;
        }
        if skipping {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

const SKILL_MD: &str = include_str!("skill.md");

/// Single-quote a path for a POSIX shell only when it is not obviously safe,
/// so the rendered command works when the download dir contains spaces.
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:@%=".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn write_skill(dir: &Path, opts: &Options) -> Result<PathBuf> {
    let skill_dir = dir.join("hauler");
    let path = skill_dir.join("SKILL.md");
    std::fs::create_dir_all(&skill_dir)?;
    // The skill text carries the download dir so the agent does not have to
    // invent one (and so every invocation agrees on where files land).
    //
    // Every command example uses `{{HAULER_CMD}}`, which already pins `--dir`:
    // the old template told agents to call `hauler submit ...` with no --dir,
    // so from an agent's cwd (`/` or a random project) hauler silently created
    // `./downloads` there - or failed on a read-only cwd - instead of using
    // the directory registered at install time.
    let hauler_cmd = format!(
        "{} --dir {}",
        shell_quote(&opts.binary.to_string_lossy()),
        shell_quote(&opts.download_dir.to_string_lossy())
    );
    let body = SKILL_MD
        .replace("{{HAULER_CMD}}", &hauler_cmd)
        .replace("{{HAULER_BIN}}", &opts.binary.to_string_lossy())
        .replace("{{DOWNLOAD_DIR}}", &opts.download_dir.to_string_lossy());
    std::fs::write(&path, body)?;
    Ok(path)
}

pub fn run(opts: &Options) -> Result<Report> {
    let mut report = Report { lines: Vec::new(), changed: 0, skipped: 0 };
    let entry = mcp_entry(opts);

    for t in targets(&opts.extra_skill_dirs) {
        let is_skill = t.kind == Kind::SkillDir;
        if opts.skip_mcp && !is_skill {
            continue;
        }
        if opts.skip_skill && is_skill {
            continue;
        }
        let status = t.status();
        if status == Status::Absent {
            report.skipped += 1;
            continue;
        }

        match t.kind {
            Kind::SkillDir => {
                if opts.uninstall {
                    let d = t.path.join("hauler");
                    if d.exists() {
                        if !opts.dry_run {
                            std::fs::remove_dir_all(&d)?;
                        }
                        report.changed += 1;
                        report.lines.push(format!("- {:26} removed {}", t.name, d.display()));
                    }
                    continue;
                }
                if opts.dry_run {
                    report.lines.push(format!(
                        "+ {:26} skill -> {}",
                        t.name,
                        t.path.join("hauler").join("SKILL.md").display()
                    ));
                    report.changed += 1;
                    continue;
                }
                let p = write_skill(&t.path, opts)?;
                report.changed += 1;
                report.lines.push(format!("+ {:26} skill -> {}", t.name, p.display()));
            }
            Kind::JsonMcpServers => {
                let path = &t.path;
                let mut doc = if status == Status::Ready {
                    let text = std::fs::read_to_string(path).unwrap_or_default();
                    if text.trim().is_empty() {
                        serde_json::json!({})
                    } else {
                        match serde_json::from_str::<serde_json::Value>(&text) {
                            Ok(v) => v,
                            Err(e) => {
                                // Their file is broken; do not "fix" it for them.
                                report.lines.push(format!(
                                    "! {:26} {} is not valid JSON ({}); skipped - run `hauler install --print` and paste it in",
                                    t.name,
                                    path.display(),
                                    e
                                ));
                                report.skipped += 1;
                                continue;
                            }
                        }
                    }
                } else {
                    serde_json::json!({})
                };

                let changed = if opts.uninstall {
                    remove_json_config(&mut doc)
                } else {
                    merge_json_config(&mut doc, &entry)?
                };
                if !changed {
                    let msg = if opts.uninstall { "not configured" } else { "already configured" };
                    report.lines.push(format!("= {:26} {}", t.name, msg));
                    continue;
                }
                // Same line for dry-run and real: the only difference is whether
                // the write below happened, which the header already states.
                let sign = if opts.uninstall { '-' } else { '+' };
                if opts.dry_run {
                    report.lines.push(format!("{} {:26} {}", sign, t.name, path.display()));
                    report.changed += 1;
                    continue;
                }
                if status == Status::Ready {
                    let bak = path.with_extension("json.bak");
                    std::fs::copy(path, &bak).ok();
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
                report.changed += 1;
                report.lines.push(format!("{} {:26} {}", sign, t.name, path.display()));
            }
            Kind::CodexToml => {
                let text = if status == Status::Ready {
                    std::fs::read_to_string(&t.path).unwrap_or_default()
                } else {
                    String::new()
                };
                let has = codex_has_block(&text);
                if opts.uninstall {
                    if !has {
                        report.lines.push(format!("= {:26} not configured", t.name));
                        continue;
                    }
                    if !opts.dry_run {
                        std::fs::copy(&t.path, t.path.with_extension("toml.bak")).ok();
                        std::fs::write(&t.path, codex_remove_block(&text))?;
                    }
                    report.changed += 1;
                    report.lines.push(format!("- {:26} removed", t.name));
                    continue;
                }
                if has {
                    report.lines.push(format!("= {:26} already configured", t.name));
                    continue;
                }
                if opts.dry_run {
                    report.lines.push(format!("+ {:26} append to {}", t.name, t.path.display()));
                    report.changed += 1;
                    continue;
                }
                if let Some(parent) = t.path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if status == Status::Ready {
                    std::fs::copy(&t.path, t.path.with_extension("toml.bak")).ok();
                }
                let mut out = text;
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&codex_block(opts));
                std::fs::write(&t.path, out)?;
                report.changed += 1;
                report.lines.push(format!("+ {:26} {}", t.name, t.path.display()));
            }
        }
    }
    Ok(report)
}

/// Put the running binary somewhere stable and return that path.
///
/// Agents spawn MCP servers without a login shell, so what we register has to
/// be an absolute path that exists after the terminal closes.
pub fn install_binary(dest_dir: &Path, dry_run: bool) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate the running binary")?;
    let name = if cfg!(windows) { "hauler.exe" } else { "hauler" };
    let dest = dest_dir.join(name);
    if exe == dest {
        return Ok(dest);
    }
    if !dry_run {
        std::fs::create_dir_all(dest_dir)?;
        // Copy to a temp name then rename: replacing a running binary in place
        // fails on Windows and can truncate on Unix.
        let tmp = dest.with_extension("new");
        std::fs::copy(&exe, &tmp).with_context(|| format!("copy {} -> {}", exe.display(), tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
        }
        std::fs::rename(&tmp, &dest)?;
    }
    Ok(dest)
}

/// Default bin directory: `~/.local/bin` (or `%LOCALAPPDATA%\hauler\bin`).
pub fn default_bin_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(home)
            .join("hauler")
            .join("bin")
    }
    #[cfg(not(windows))]
    {
        home().join(".local").join("bin")
    }
}

/// Is `dir` already on PATH (best effort)?
pub fn on_path(dir: &Path) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|e| e == dir))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Options {
        Options {
            dry_run: false,
            uninstall: false,
            download_dir: PathBuf::from("/tmp/dl"),
            binary: PathBuf::from("/usr/local/bin/hauler"),
            extra_skill_dirs: vec![],
            skip_mcp: false,
            skip_skill: false,
        }
    }

    #[test]
    fn merge_keeps_other_servers_and_is_idempotent() {
        let mut doc = serde_json::json!({
            "mcpServers": {"other": {"command": "x"}},
            "theme": "dark"
        });
        let entry = mcp_entry(&opts());
        assert!(merge_json_config(&mut doc, &entry).unwrap());
        assert_eq!(doc["mcpServers"]["other"]["command"], "x", "must not drop other servers");
        assert_eq!(doc["theme"], "dark", "must not drop unrelated keys");
        assert!(doc["mcpServers"]["hauler"]["args"].is_array());
        assert!(!merge_json_config(&mut doc, &entry).unwrap(), "second run is a no-op");
    }

    #[test]
    fn merge_creates_the_servers_map_when_missing() {
        let mut doc = serde_json::json!({});
        assert!(merge_json_config(&mut doc, &mcp_entry(&opts())).unwrap());
        assert!(doc["mcpServers"]["hauler"].is_object());
    }

    #[test]
    fn merge_refuses_a_non_object_root() {
        let mut doc = serde_json::json!([1, 2, 3]);
        assert!(merge_json_config(&mut doc, &mcp_entry(&opts())).is_err());
    }

    #[test]
    fn remove_takes_out_only_hauler() {
        let mut doc = serde_json::json!({
            "mcpServers": {"hauler": {"command": "h"}, "other": {"command": "x"}}
        });
        assert!(remove_json_config(&mut doc));
        assert!(doc["mcpServers"].get("hauler").is_none());
        assert_eq!(doc["mcpServers"]["other"]["command"], "x");
        assert!(!remove_json_config(&mut doc), "second removal is a no-op");
    }

    #[test]
    fn codex_block_detects_and_removes_cleanly() {
        let mut text = String::from("[model]\nname = \"gpt-5\"\n");
        assert!(!codex_has_block(&text));
        text.push_str(&codex_block(&opts()));
        assert!(codex_has_block(&text));
        let back = codex_remove_block(&text);
        assert_eq!(back.trim_end(), "[model]\nname = \"gpt-5\"");
        assert!(!codex_has_block(&back));
    }

    #[test]
    fn codex_detects_a_hand_written_table() {
        let text = "[model]\nname = \"x\"\n\n[mcp_servers.hauler]   # added by hand\ncommand = \"h\"\n";
        assert!(codex_has_block(text), "a hand-written table must not be duplicated");
        assert!(!codex_has_block("[mcp_servers.other]\ncommand = \"h\"\n"));
    }

    #[test]
    fn mcp_entry_uses_absolute_paths() {
        let e = mcp_entry(&opts());
        assert_eq!(e["command"], "/usr/local/bin/hauler");
        assert_eq!(e["args"][0], "--dir");
        assert_eq!(e["args"][1], "/tmp/dl");
        assert_eq!(e["args"][2], "mcp");
    }
}
