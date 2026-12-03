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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: String::new(),
            connections: 16,
            max_speed: String::new(),
            theme: Theme::System,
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
        out
    }
}

fn path(work_dir: &Path) -> PathBuf {
    work_dir.join("settings.json")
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
        };
        save(&dir, &s).unwrap();
        assert_eq!(load(&dir), s);
        let _ = std::fs::remove_dir_all(&dir);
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
