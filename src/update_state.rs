use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::util;

const STATE_FILE_NAME: &str = "update-state.json";
const MAX_STATE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct UpdateState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped_version: Option<String>,
}

#[must_use]
pub fn normalize_version(tag: &str) -> &str {
    tag.trim().trim_start_matches(['v', 'V'])
}

#[must_use]
pub fn same_version(left: &str, right: &str) -> bool {
    let left_norm = normalize_version(left);
    let right_norm = normalize_version(right);
    !left_norm.is_empty() && left_norm.eq_ignore_ascii_case(right_norm)
}

fn sibling_state_path(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(STATE_FILE_NAME),
        _ => PathBuf::from(STATE_FILE_NAME),
    }
}

#[must_use]
pub fn state_path_for(explicit_config: &str, env: &dyn Fn(&str) -> String) -> Option<PathBuf> {
    let explicit = explicit_config.trim();
    if !explicit.is_empty() {
        return Some(sibling_state_path(Path::new(explicit)));
    }
    let from_env = env("HANDOFF_CONFIG");
    let from_env = from_env.trim();
    if !from_env.is_empty() {
        return Some(sibling_state_path(Path::new(from_env)));
    }
    util::user_config_dir_from(env)
        .map(|dir| dir.join("whyknot").join("handoff").join(STATE_FILE_NAME))
}

#[derive(Debug, Clone)]
pub struct UpdateStateStore {
    path: Option<PathBuf>,
}

impl UpdateStateStore {
    #[must_use]
    pub fn for_config(explicit_config: &str) -> Self {
        Self::for_config_with(explicit_config, &util::env_var)
    }

    #[must_use]
    pub fn for_config_with(explicit_config: &str, env: &dyn Fn(&str) -> String) -> Self {
        Self {
            path: state_path_for(explicit_config, env),
        }
    }

    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    #[must_use]
    pub fn skipped_version(&self) -> Option<String> {
        let state = self.load();
        state
            .skipped_version
            .as_deref()
            .map(normalize_version)
            .filter(|version| !version.is_empty())
            .map(str::to_owned)
    }

    #[must_use]
    pub fn is_skipped(&self, version: &str) -> bool {
        self.skipped_version()
            .is_some_and(|skipped| same_version(&skipped, version))
    }

    pub fn set_skipped_version(&self, version: Option<&str>) -> io::Result<()> {
        let normalized = version
            .map(normalize_version)
            .filter(|item| !item.is_empty())
            .map(str::to_owned);
        let mut state = self.load();
        state.skipped_version = normalized;
        self.save(&state)
    }

    pub fn clear_skipped_version(&self) -> io::Result<()> {
        if self.skipped_version().is_none() {
            return Ok(());
        }
        self.set_skipped_version(None)
    }

    fn load(&self) -> UpdateState {
        let Some(path) = self.path.as_deref() else {
            return UpdateState::default();
        };
        let Ok(meta) = fs::metadata(path) else {
            return UpdateState::default();
        };
        if meta.len() > MAX_STATE_BYTES {
            tracing::debug!("ignoring oversized update state file {}", path.display());
            return UpdateState::default();
        }
        let Ok(bytes) = fs::read(path) else {
            return UpdateState::default();
        };
        match serde_json::from_slice::<Option<UpdateState>>(&bytes) {
            Ok(Some(state)) => state,
            Ok(None) => UpdateState::default(),
            Err(error) => {
                tracing::debug!(
                    "ignoring malformed update state file {}: {error}",
                    path.display()
                );
                UpdateState::default()
            }
        }
    }

    fn save(&self, state: &UpdateState) -> io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "could not resolve update state directory",
            ));
        };
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mut temp_os = path.as_os_str().to_owned();
        temp_os.push(".new");
        let temp_path = PathBuf::from(temp_os);
        let payload = serde_json::to_vec(state).map_err(io::Error::other)?;
        fs::write(&temp_path, payload)?;
        if let Err(error) = fs::rename(&temp_path, path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> String + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |key| map.get(key).cloned().unwrap_or_default()
    }

    #[test]
    fn normalize_and_compare_versions() {
        assert_eq!(normalize_version("  v2026.8.19.0 "), "2026.8.19.0");
        assert_eq!(normalize_version("V2026.8.19.0-Beta1"), "2026.8.19.0-Beta1");
        assert!(same_version("v2026.8.19.0-beta1", "V2026.8.19.0-BETA1"));
        assert!(!same_version("", ""));
        assert!(!same_version("v", "v"));
    }

    #[test]
    fn state_path_follows_config_precedence() {
        let env = env_of(&[
            ("HANDOFF_CONFIG", "C:\\env\\config.json"),
            ("APPDATA", "C:\\appdata"),
        ]);
        assert_eq!(
            state_path_for("D:\\explicit\\config.json", &env),
            Some(PathBuf::from("D:\\explicit\\update-state.json"))
        );
        assert_eq!(
            state_path_for("", &env),
            Some(PathBuf::from("C:\\env\\update-state.json"))
        );
        let default_env = env_of(&[("APPDATA", "C:\\appdata")]);
        assert_eq!(
            state_path_for("", &default_env),
            Some(
                PathBuf::from("C:\\appdata")
                    .join("whyknot")
                    .join("handoff")
                    .join("update-state.json")
            )
        );
    }

    #[test]
    fn store_round_trips_and_clears_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("update-state.json");
        let store = UpdateStateStore::at(path.clone());

        assert_eq!(store.skipped_version(), None);
        store.clear_skipped_version().unwrap();
        assert!(!path.exists());

        store.set_skipped_version(Some("v2026.8.19.0")).unwrap();
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));
        assert!(store.is_skipped("V2026.8.19.0"));
        assert!(!store.is_skipped("2026.8.20.0"));
        assert!(
            !dir.path()
                .join("nested")
                .join("update-state.json.new")
                .exists()
        );

        store.clear_skipped_version().unwrap();
        assert_eq!(store.skipped_version(), None);
    }

    #[test]
    fn store_handles_malformed_or_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update-state.json");
        fs::write(&path, b"{not valid json").unwrap();
        let store = UpdateStateStore::at(path.clone());
        assert_eq!(store.skipped_version(), None);

        fs::write(&path, vec![b' '; 70 * 1024]).unwrap();
        assert_eq!(store.skipped_version(), None);
    }
}
