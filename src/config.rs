//! User settings, kept in `~/.config/plinx/config.json`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::plaud::Result;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Root folder of the notes.
    pub notes_root: PathBuf,
    /// Subfolder of the root where new notes go.
    pub target_folder: PathBuf,
    /// The `plaud` executable to run; empty to find it automatically.
    pub plaud_bin: PathBuf,
    /// Whether to download everything not saved yet once the recordings are listed.
    pub download_all_at_start: bool,
    /// The command that starts the ACP agent (Claude); empty for none.
    pub agent_command: String,
    /// The Claude model, such as `opus`; empty for the agent's default.
    pub agent_model: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            notes_root: default_notes_root(),
            target_folder: PathBuf::new(),
            plaud_bin: PathBuf::new(),
            download_all_at_start: true,
            agent_command: crate::acp::DEFAULT_AGENT_COMMAND.to_owned(),
            agent_model: crate::acp::DEFAULT_MODEL.to_owned(),
        }
    }
}

impl Config {
    /// `$XDG_CONFIG_HOME/plinx/config.json`, else `~/.config/plinx/config.json`.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".config")))?;
        Some(base.join("plinx").join("config.json"))
    }

    /// The saved settings, or the defaults when there are none or they can't be read.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, json + "\n")
            .map_err(|e| format!("cannot save settings to {}: {e}", path.display()))
    }
}

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// `~/notes` → `$HOME/notes`.
pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~"), home()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

fn default_notes_root() -> PathBuf {
    home().map_or_else(
        || PathBuf::from("plaud-notes"),
        |h| h.join("Documents").join("Plaud"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sub/config.json");
        assert_eq!(Config::load(&path), Config::default());
        let config = Config {
            notes_root: "/data/notes".into(),
            target_folder: "Projects/X".into(),
            plaud_bin: "/opt/plaud/bin/plaud".into(),
            download_all_at_start: false,
            agent_command: "my-agent --acp".into(),
            agent_model: String::new(),
        };
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path), config);
        // Settings missing from an older file get their default.
        std::fs::write(&path, r#"{"notes_root": "/n"}"#).unwrap();
        let old = Config::load(&path);
        assert_eq!(old.plaud_bin, PathBuf::new());
        assert!(old.download_all_at_start);
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Config::load(&path), Config::default());
    }
}
