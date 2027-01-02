use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::cmd::version::{compare_versions, parse_version};
use crate::util;

const STATE_FILE_NAME: &str = "update-state.json";
const MAX_STATE_BYTES: u64 = 64 * 1024;
pub const GITHUB_API_BASE: &str = "https://api.github.com";
pub const GITHUB_RELEASES_PATH: &str = "/repos/RealWhyKnot/Handoff/releases?per_page=10";
pub const RELEASES_DOWNLOAD_PREFIX: &str =
    "https://github.com/RealWhyKnot/Handoff/releases/download/";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
struct UpdateState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped_version: Option<String>,
    #[serde(default)]
    include_prereleases: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Stable,
    Beta,
}

impl UpdateChannel {
    #[must_use]
    pub const fn from_include_prereleases(include_prereleases: bool) -> Self {
        if include_prereleases {
            Self::Beta
        } else {
            Self::Stable
        }
    }

    #[must_use]
    pub const fn include_prereleases(self) -> bool {
        matches!(self, Self::Beta)
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta (pre-releases)",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct VersionManifest {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionCheck {
    UpdateAvailable,
    UpToDate,
    NewerLocal,
    DevBuild,
    UnreadableRemote,
}

#[must_use]
pub fn check_version(current: &str, latest: &str, force: bool) -> VersionCheck {
    let current_version = parse_version(current);
    let Some(next) = parse_version(latest) else {
        return VersionCheck::UnreadableRemote;
    };
    let Some(current_version) = current_version else {
        return if force {
            VersionCheck::UpdateAvailable
        } else {
            VersionCheck::DevBuild
        };
    };

    match compare_versions(&current_version, &next) {
        0 => VersionCheck::UpToDate,
        1 => VersionCheck::NewerLocal,
        _ => VersionCheck::UpdateAvailable,
    }
}

#[must_use]
pub fn should_update(current: &str, latest: &str, force: bool) -> bool {
    match check_version(current, latest, force) {
        VersionCheck::UpdateAvailable => true,
        VersionCheck::UnreadableRemote => {
            crate::outln!("the update source published an unreadable version; not updating");
            false
        }
        VersionCheck::DevBuild => {
            crate::outln!("this is a development build; not updating (use --force)");
            false
        }
        VersionCheck::UpToDate => {
            crate::outln!("up to date");
            false
        }
        VersionCheck::NewerLocal => {
            crate::outln!("already newer than the published build ({current} > {latest})");
            false
        }
    }
}

#[must_use]
pub fn staged_exe_path(exe_path: &Path) -> PathBuf {
    let mut staged = exe_path.as_os_str().to_owned();
    staged.push(".new");
    PathBuf::from(staged)
}

#[must_use]
pub fn part_exe_path(exe_path: &Path) -> PathBuf {
    let mut part = exe_path.as_os_str().to_owned();
    part.push(format!(".part.{}", std::process::id()));
    PathBuf::from(part)
}

#[must_use]
pub fn manual_download_url(relay: &str) -> String {
    format!("{relay}/dl/handoff.exe")
}

#[must_use]
pub fn is_loopback_url(parsed: &Url) -> bool {
    match parsed.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(addr)) => addr.is_loopback(),
        Some(Host::Ipv6(addr)) => {
            addr.is_loopback() || addr.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        None => false,
    }
}

pub fn validate_update_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid update URL: {err}"))?;
    if parsed.host().is_none() {
        return Err("update URL is missing a host".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("update URL must not contain credentials".to_owned());
    }
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if is_loopback_url(&parsed) => Ok(parsed),
        "http" => Err(format!(
            "update URL must use https for non-loopback hosts: {trimmed}"
        )),
        other => Err(format!("update URL uses unsupported scheme {other}")),
    }
}

#[must_use]
pub fn is_allowed_download_url(url: &str) -> bool {
    is_allowed_download_url_with_prefix(url, RELEASES_DOWNLOAD_PREFIX)
}

#[must_use]
pub fn is_allowed_download_url_with_prefix(url: &str, prefix: &str) -> bool {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix(prefix) else {
        return false;
    };
    let Some((tag, asset)) = rest.split_once('/') else {
        return false;
    };
    if tag.is_empty()
        || asset.is_empty()
        || tag == "."
        || tag == ".."
        || asset == "."
        || asset == ".."
        || asset.contains('/')
        || rest.contains(['?', '#', '\\'])
        || rest.chars().any(char::is_whitespace)
    {
        return false;
    }
    tag.chars()
        .any(|character| character.is_ascii_alphanumeric())
        && tag
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "._+-".contains(character))
}

pub fn resolve_binary_url(
    relay: &str,
    manifest: &VersionManifest,
    channel: UpdateChannel,
) -> Result<String, String> {
    resolve_binary_url_with_prefix(relay, manifest, channel, RELEASES_DOWNLOAD_PREFIX)
}

pub fn resolve_binary_url_with_prefix(
    relay: &str,
    manifest: &VersionManifest,
    channel: UpdateChannel,
    download_prefix: &str,
) -> Result<String, String> {
    match channel {
        UpdateChannel::Stable => {
            let url = manual_download_url(relay);
            let _ = validate_update_url(&url)?;
            Ok(url)
        }
        UpdateChannel::Beta => {
            let url = manifest.url.trim();
            if is_allowed_download_url_with_prefix(url, download_prefix) {
                let _ = validate_update_url(url)?;
                Ok(url.to_owned())
            } else {
                Err(format!("disallowed download URL: {url}"))
            }
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct GitHubAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct GitHubRelease {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub assets: Vec<GitHubAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseManifestSource {
    ManifestAsset(String),
    ExecutableAsset(VersionManifest),
}

#[must_use]
pub fn parse_sha256_digest(digest: Option<&str>) -> Option<String> {
    let trimmed = digest?.trim();
    let prefix = "sha256:";
    if trimmed.len() < prefix.len() || !trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let sha = trimmed[prefix.len()..].trim();
    (sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
}

#[must_use]
pub fn pick_highest_release(releases: &[GitHubRelease]) -> Option<&GitHubRelease> {
    let mut best: Option<(crate::cmd::version::ParsedVersion, &GitHubRelease)> = None;
    for release in releases {
        if release.draft {
            continue;
        }
        let Some(version) = parse_version(normalize_version(&release.tag_name)) else {
            continue;
        };
        if let Some((best_version, best_release)) = &best {
            let order = compare_versions(&version, best_version);
            if order < 0 {
                continue;
            }
            if order == 0 && (release.prerelease || !best_release.prerelease) {
                continue;
            }
        }
        best = Some((version, release));
    }
    best.map(|(_, release)| release)
}

pub fn select_release_source(
    release: &GitHubRelease,
    download_prefix: &str,
) -> Result<ReleaseManifestSource, String> {
    if let Some(asset) = release
        .assets
        .iter()
        .find(|item| item.name.eq_ignore_ascii_case("handoff-version.json"))
    {
        let url = asset.browser_download_url.trim();
        if !is_allowed_download_url_with_prefix(url, download_prefix) {
            return Err(format!("disallowed release manifest URL: {url}"));
        }
        return Ok(ReleaseManifestSource::ManifestAsset(url.to_owned()));
    }
    let Some(executable) = release
        .assets
        .iter()
        .find(|item| item.name.eq_ignore_ascii_case("handoff.exe"))
    else {
        return Err(format!(
            "release {} has no handoff-version.json or handoff.exe asset",
            release.tag_name
        ));
    };
    let url = executable.browser_download_url.trim();
    if !is_allowed_download_url_with_prefix(url, download_prefix) {
        return Err(format!("disallowed release asset URL: {url}"));
    }
    let version = normalize_version(&release.tag_name).to_owned();
    if version.is_empty() {
        return Err("selected release has empty tag_name".to_owned());
    }
    Ok(ReleaseManifestSource::ExecutableAsset(VersionManifest {
        version,
        sha256: parse_sha256_digest(executable.digest.as_deref()).unwrap_or_default(),
        notes: release.body.clone().unwrap_or_default(),
        url: url.to_owned(),
    }))
}

#[must_use]
pub fn normalize_version(tag: &str) -> &str {
    tag.trim().trim_start_matches(['v', 'V'])
}

#[must_use]
pub fn same_version(left: &str, right: &str) -> bool {
    let left_normalized = normalize_version(left);
    let right_normalized = normalize_version(right);
    !left_normalized.is_empty() && left_normalized.eq_ignore_ascii_case(right_normalized)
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

    #[must_use]
    pub fn include_prereleases(&self) -> bool {
        self.load().include_prereleases
    }

    pub fn set_include_prereleases(&self, include_prereleases: bool) -> io::Result<()> {
        let mut state = self.load();
        state.include_prereleases = include_prereleases;
        self.save(&state)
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
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let temp_path = parent.join(format!(".update-state.{}.tmp", util::unique_id("s")));
        let payload = serde_json::to_vec(state).map_err(io::Error::other)?;
        let write_result = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .and_then(|mut file| {
                file.write_all(&payload)?;
                file.sync_all()
            });
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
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
        let temp_directory = tempfile::tempdir().unwrap();
        let path = temp_directory
            .path()
            .join("nested")
            .join("update-state.json");
        let store = UpdateStateStore::at(path.clone());

        assert_eq!(store.skipped_version(), None);
        store.clear_skipped_version().unwrap();
        assert!(!path.exists());

        store.set_skipped_version(Some("v2026.8.19.0")).unwrap();
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));
        assert!(store.is_skipped("V2026.8.19.0"));
        assert!(!store.is_skipped("2026.8.20.0"));
        assert!(
            !temp_directory
                .path()
                .join("nested")
                .join("update-state.json.new")
                .exists()
        );

        store.clear_skipped_version().unwrap();
        assert_eq!(store.skipped_version(), None);
    }

    #[test]
    fn store_handles_malformed_or_oversized_files() {
        let temp_directory = tempfile::tempdir().unwrap();
        let path = temp_directory.path().join("update-state.json");
        fs::write(&path, b"{not valid json").unwrap();
        let store = UpdateStateStore::at(path.clone());
        assert_eq!(store.skipped_version(), None);

        fs::write(&path, vec![b' '; 70 * 1024]).unwrap();
        assert_eq!(store.skipped_version(), None);
    }

    #[test]
    fn store_preserves_skipped_version_and_channel_and_reads_legacy_json() {
        let temp_directory = tempfile::tempdir().unwrap();
        let path = temp_directory.path().join("update-state.json");
        fs::write(&path, br#"{"skipped_version":"2026.8.19.0"}"#).unwrap();

        let store = UpdateStateStore::at(path);
        assert!(!store.include_prereleases());
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));

        store.set_include_prereleases(true).unwrap();
        assert!(store.include_prereleases());
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));

        store.set_skipped_version(Some("2026.12.2.0-ABCD")).unwrap();
        assert!(store.include_prereleases());
        assert_eq!(store.skipped_version().as_deref(), Some("2026.12.2.0-ABCD"));

        store.clear_skipped_version().unwrap();
        assert!(store.include_prereleases());
        assert_eq!(store.skipped_version(), None);

        store.set_include_prereleases(false).unwrap();
        assert!(!store.include_prereleases());
    }

    #[derive(Clone, Copy)]
    enum ReleaseKind {
        Stable,
        Prerelease,
        Draft,
    }

    fn release(
        tag_name: &str,
        kind: ReleaseKind,
        body: Option<&str>,
        assets: Vec<GitHubAsset>,
    ) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag_name.to_owned(),
            draft: matches!(kind, ReleaseKind::Draft),
            prerelease: matches!(kind, ReleaseKind::Prerelease | ReleaseKind::Draft),
            body: body.map(str::to_owned),
            assets,
        }
    }

    fn asset(name: &str, url: &str, digest: Option<&str>) -> GitHubAsset {
        GitHubAsset {
            name: name.to_owned(),
            browser_download_url: url.to_owned(),
            digest: digest.map(str::to_owned),
        }
    }

    #[test]
    fn pick_highest_release_orders_versions_prefers_stable_and_skips_drafts() {
        let releases = vec![
            release("latest", ReleaseKind::Stable, None, vec![]),
            release("v2026.12.5.0-ABCD", ReleaseKind::Draft, None, vec![]),
            release("v2026.12.2.0-ABCD", ReleaseKind::Prerelease, None, vec![]),
            release("v2026.12.2.0", ReleaseKind::Stable, None, vec![]),
        ];
        assert_eq!(
            pick_highest_release(&releases).map(|item| item.tag_name.as_str()),
            Some("v2026.12.2.0")
        );

        let with_newer_beta = vec![
            release("v2026.12.2.0", ReleaseKind::Stable, None, vec![]),
            release("v2026.12.3.0-BEEF", ReleaseKind::Prerelease, None, vec![]),
            release("v2026.12.3.0-ABCD", ReleaseKind::Prerelease, None, vec![]),
        ];
        assert_eq!(
            pick_highest_release(&with_newer_beta).map(|item| item.tag_name.as_str()),
            Some("v2026.12.3.0-BEEF")
        );
    }

    #[test]
    fn select_release_source_prefers_manifest_else_exe_digest_and_rejects_bad_urls() {
        let tag = "v2026.12.2.0-ABCD";
        let manifest_url = format!("{RELEASES_DOWNLOAD_PREFIX}{tag}/handoff-version.json");
        let exe_url = format!("{RELEASES_DOWNLOAD_PREFIX}{tag}/handoff.exe");
        let sha = "a".repeat(64);
        let with_manifest = release(
            tag,
            ReleaseKind::Prerelease,
            Some("notes"),
            vec![
                asset("handoff.exe", &exe_url, Some(&format!("sha256:{sha}"))),
                asset("handoff-version.json", &manifest_url, None),
            ],
        );
        assert_eq!(
            select_release_source(&with_manifest, RELEASES_DOWNLOAD_PREFIX),
            Ok(ReleaseManifestSource::ManifestAsset(manifest_url))
        );

        let without_manifest = release(
            tag,
            ReleaseKind::Prerelease,
            Some("- Beta change"),
            vec![asset(
                "handoff.exe",
                &exe_url,
                Some(&format!("sha256:{}", sha.to_uppercase())),
            )],
        );
        assert_eq!(
            select_release_source(&without_manifest, RELEASES_DOWNLOAD_PREFIX),
            Ok(ReleaseManifestSource::ExecutableAsset(VersionManifest {
                version: "2026.12.2.0-ABCD".to_owned(),
                sha256: sha,
                notes: "- Beta change".to_owned(),
                url: exe_url.clone(),
            }))
        );

        let evil_manifest = release(
            tag,
            ReleaseKind::Prerelease,
            None,
            vec![asset(
                "handoff-version.json",
                "https://evil.example/handoff-version.json",
                None,
            )],
        );
        assert!(select_release_source(&evil_manifest, RELEASES_DOWNLOAD_PREFIX).is_err());

        let evil_executable = release(
            tag,
            ReleaseKind::Prerelease,
            None,
            vec![asset(
                "handoff.exe",
                "https://evil.example/handoff.exe",
                None,
            )],
        );
        assert!(select_release_source(&evil_executable, RELEASES_DOWNLOAD_PREFIX).is_err());

        assert!(is_allowed_download_url(&exe_url));
        assert!(!is_allowed_download_url("https://evil.example/handoff.exe"));
        assert!(!is_allowed_download_url(&format!(
            "{RELEASES_DOWNLOAD_PREFIX}../handoff.exe"
        )));

        let bad_manifest = VersionManifest {
            version: "2026.12.2.0-ABCD".to_owned(),
            sha256: "abc".to_owned(),
            notes: String::new(),
            url: "https://evil.example/handoff.exe".to_owned(),
        };
        assert!(
            resolve_binary_url(
                "https://handoff.whyknot.dev",
                &bad_manifest,
                UpdateChannel::Beta
            )
            .is_err()
        );
    }
}
