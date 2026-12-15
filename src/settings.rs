//! User preferences shared by the GUI, CLI and MCP paths.
//!
//! Stored next to `tasks.json` so a single `--dir` moves the whole workspace.
//! The file is deliberately small and contains no secrets: a GitHub token is
//! still entered per submission and is never written here.
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    System,
    Light,
    Dark,
}

impl Default for Theme {
    fn default() -> Self {
        Self::System
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    System,
    Chinese,
    English,
}

impl Default for Language {
    fn default() -> Self {
        Self::System
    }
}

/// What the delete button does by default. Files are NEVER removed silently:
/// even `RecordsAndFiles` is opt-in and the GUI still names the paths first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoveAction {
    /// Confirm with a dialog; default to records-only. Safe default.
    Ask,
    /// Only drop the record, never touch the file.
    RecordsOnly,
    /// Drop the record and offer the file in the same confirmation.
    AskFiles,
}

impl Default for RemoveAction {
    fn default() -> Self {
        Self::Ask
    }
}

/// What to do when the derived output path already exists on SUBMIT. This is a
/// naming decision only - it must not change the engine's resume behaviour:
/// an existing task still overwrites its own chunks in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExistingFile {
    /// Add `-1`, `-2`, ... before the extension. Safe default for GUI adds.
    Rename,
    /// Reuse the name (CLI/MCP semantics; overwrites on resume).
    Overwrite,
    /// Let the user decide in the Add dialog.
    Ask,
}

impl Default for ExistingFile {
    fn default() -> Self {
        Self::Rename
    }
}

/// Global speed profile driven by the three-way slider in the status bar.
/// `Smart` uses `max_speed`; `Throttle` uses `speed_throttle`; `Turbo` is
/// unlimited and raises the connection count for NEW tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedProfile {
    Throttle,
    Smart,
    Turbo,
}

impl Default for SpeedProfile {
    fn default() -> Self {
        Self::Smart
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Base directory for relative outputs. Empty means the state directory.
    pub download_dir: String,
    /// Default number of parallel Range connections.
    pub connections: usize,
    /// Default aggregate speed cap, e.g. `5M`; empty means unlimited.
    pub max_speed: String,
    pub theme: Theme,
    /// GUI language override. System follows the CJK-font detection.
    pub language: Language,
    /// Delete-button policy. `Ask` is the safe default.
    pub remove_action: RemoveAction,
    /// Naming policy for a NEW submission whose output path already exists.
    pub existing_file: ExistingFile,
    /// Slider position; drives `max_speed` and `connections` for new tasks.
    pub speed_profile: SpeedProfile,
    /// Cap used by the turtle position. Empty falls back to `512K`.
    pub speed_throttle: String,
    /// Proxy for every request: `http://127.0.0.1:7890`, `socks5://…`.
    /// Empty means "use the process environment" (reqwest reads HTTP(S)_PROXY).
    pub proxy: String,
    /// Accept invalid or self-signed certificates. Needed behind a MITM proxy
    /// whose CA is not in the keychain, and for self-hosted NAS endpoints.
    pub insecure_tls: bool,
    /// Save `text/html` responses instead of refusing them. Off by default:
    /// a page link is not a file, and "complete" on an HTML page is a lie.
    pub allow_html: bool,
    /// Extra PEM bundle of root certificates (private CA not in the system store).
    pub ca_bundle: String,
    /// Let repository downloads try the codeload archive (one stream, verified
    /// file by file) before falling back to one request per file. Off means the
    /// old path only; useful when a proxy mangles long-lived streams.
    pub repo_archive: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: String::new(),
            connections: 16,
            max_speed: String::new(),
            theme: Theme::System,
            language: Language::System,
            remove_action: RemoveAction::Ask,
            existing_file: ExistingFile::Rename,
            speed_profile: SpeedProfile::Smart,
            speed_throttle: String::new(),
            proxy: String::new(),
            insecure_tls: false,
            allow_html: false,
            ca_bundle: String::new(),
            repo_archive: true,
        }
    }
}

impl Settings {
    /// Keep hand-edited files from producing a nonsense concurrency or cap.
    pub fn sanitized(&self) -> Self {
        let mut out = self.clone();
        out.connections = self.connections.clamp(1, 64);
        out.max_speed = self.max_speed.trim().to_string();
        out.download_dir = self.download_dir.trim().to_string();
        out.speed_throttle = self.speed_throttle.trim().to_string();
        out.proxy = self.proxy.trim().to_string();
        out.ca_bundle = self.ca_bundle.trim().to_string();
        // The turbo position always means "all connections"; storing 64 here
        // keeps new submissions consistent with what the slider advertises.
        if out.speed_profile == SpeedProfile::Turbo {
            out.connections = 64;
        }
        out
    }

    /// Effective aggregate cap for the current slider position.
    #[allow(dead_code)] // called by the optional GUI feature
    pub fn profile_speed(&self) -> &str {
        self.profile_speed_for(self.speed_profile)
    }

    /// Cap for an explicit slider position. `Throttle` uses the configurable
    /// turtle cap (default 512K), `Smart` uses the global `max_speed`, `Turbo`
    /// is unlimited.
    #[allow(dead_code)] // called by the optional GUI feature
    pub fn profile_speed_for(&self, profile: SpeedProfile) -> &str {
        match profile {
            SpeedProfile::Throttle => {
                if self.speed_throttle.is_empty() { "512K" } else { &self.speed_throttle }
            }
            SpeedProfile::Smart => &self.max_speed,
            SpeedProfile::Turbo => "",
        }
    }
}

fn path(work_dir: &Path) -> PathBuf {
    work_dir.join("settings.json")
}

/// Whether repository tasks may use the archive fast path.
///
/// Precedence mirrors the network options: `settings.json` first, then
/// `HAULER_NO_ARCHIVE=1` as the per-process escape hatch (a container or CI run
/// can disable it without editing the user's config).
pub fn repo_archive_enabled(work_dir: &Path) -> bool {
    let env_off = std::env::var("HAULER_NO_ARCHIVE")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes"
        })
        .unwrap_or(false);
    if env_off {
        return false;
    }
    load(work_dir).repo_archive
}

pub fn load(work_dir: &Path) -> Settings {
    std::fs::read(path(work_dir))
        .ok()
        .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
        .unwrap_or_default()
        .sanitized()
}

/// Where a relative output actually lands.
pub fn effective_download_dir(work_dir: &Path) -> PathBuf {
    let s = load(work_dir);
    if s.download_dir.is_empty() {
        return work_dir.to_path_buf();
    }
    let p = PathBuf::from(&s.download_dir);
    if p.is_absolute() { p } else { work_dir.join(p) }
}

/// Write atomically with a pid-suffixed temp file, like `tasks.json`.
#[allow(dead_code)] // called by the optional GUI feature and by tests
pub fn save(work_dir: &Path, settings: &Settings) -> std::io::Result<()> {
    std::fs::create_dir_all(work_dir)?;
    let final_path = path(work_dir);
    let tmp = work_dir.join(format!(
        "settings.json.tmp.{}",
        std::process::id()
    ));
    let bytes = serde_json::to_vec_pretty(&settings.sanitized())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(&bytes)?;
    f.flush()?;
    drop(f);
    std::fs::rename(&tmp, &final_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe() {
        let s = Settings::default().sanitized();
        assert!(s.download_dir.is_empty());
        assert_eq!(s.connections, 16);
        assert_eq!(s.theme, Theme::System);
        assert!(s.repo_archive, "the verified archive path is on by default");
    }

    #[test]
    fn roundtrip_preserves_every_field() {
        let dir = std::env::temp_dir().join(format!("hauler-settings-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let s = Settings {
            download_dir: "/tmp/dl".into(),
            connections: 32,
            max_speed: "5M".into(),
            theme: Theme::Dark,
            language: Language::English,
            remove_action: RemoveAction::RecordsOnly,
            existing_file: ExistingFile::Ask,
            speed_profile: SpeedProfile::Throttle,
            speed_throttle: "1M".into(),
            proxy: "http://127.0.0.1:7890".into(),
            insecure_tls: true,
            allow_html: true,
            ca_bundle: "/tmp/ca.pem".into(),
            repo_archive: false,
        };
        save(&dir, &s).unwrap();
        assert_eq!(load(&dir), s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_settings_file_gains_new_fields_with_safe_defaults() {
        // A v0.2.8 settings.json has only the original four keys. It must keep
        // working after an in-place upgrade - no migration, no data loss.
        let dir = std::env::temp_dir().join(format!("hauler-settings-old-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(
            path(&dir),
            r#"{"download_dir":"/tmp/old","connections":8,"max_speed":"2M","theme":"light"}"#,
        )
        .unwrap();
        let s = load(&dir);
        assert_eq!(s.download_dir, "/tmp/old");
        assert_eq!(s.connections, 8);
        assert_eq!(s.language, Language::System);
        assert_eq!(s.remove_action, RemoveAction::Ask);
        assert_eq!(s.existing_file, ExistingFile::Rename);
        assert_eq!(s.speed_profile, SpeedProfile::Smart);
        assert_eq!(s.profile_speed(), "2M");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turbo_uses_full_connections_and_no_cap() {
        let s = Settings {
            speed_profile: SpeedProfile::Turbo,
            connections: 4,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(s.connections, 64);
        assert!(s.profile_speed().is_empty());
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let s = Settings { connections: 999, ..Default::default() }.sanitized();
        assert_eq!(s.connections, 64);
        let s = Settings { connections: 0, ..Default::default() }.sanitized();
        assert_eq!(s.connections, 1);
    }

    #[test]
    fn relative_download_dir_is_based_on_work_dir() {
        let dir = std::env::temp_dir().join(format!("hauler-settings-rel-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        save(&dir, &Settings { download_dir: "files".into(), ..Default::default() }).unwrap();
        assert_eq!(effective_download_dir(&dir), dir.join("files"));
        assert_eq!(effective_download_dir(Path::new("/nonexistent")), Path::new("/nonexistent"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
