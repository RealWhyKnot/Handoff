use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use sha2::{Digest, Sha256};

use super::flags::{Def, FlagError, Options, parse_options};
use super::update_http::update_client;
pub use super::update_http::{MAX_DOWNLOAD_BYTES, MAX_MANIFEST_BYTES};
use crate::console::human_duration;
#[cfg(windows)]
pub use crate::update_prompt::CREATE_NEW_CONSOLE_FLAG;
pub use crate::update_prompt::{
    JUST_UPDATED_ENV, relaunch_command, replace_executable, spawn_relaunched, sweep_stale_update,
    sweep_stale_update_for,
};
use crate::update_state::{
    GITHUB_API_BASE, GITHUB_RELEASES_PATH, GitHubRelease, RELEASES_DOWNLOAD_PREFIX,
    ReleaseManifestSource, UpdateChannel, UpdateStateStore, pick_highest_release,
    resolve_binary_url, resolve_binary_url_with_prefix, select_release_source, should_update,
    validate_update_url,
};
pub use crate::update_state::{
    VersionCheck, VersionManifest, check_version, manual_download_url, part_exe_path,
    staged_exe_path,
};

pub const NO_UPDATE_CHECK_ENV: &str = "HANDOFF_NO_UPDATE_CHECK";
pub const QUICK_CHECK_TIMEOUT: Duration = Duration::from_secs(8);

const UPDATE_FLAGS: [Def; 7] = [
    Def::boolean(
        "beta",
        "switch update checks to the beta channel (pre-releases)",
    ),
    Def::boolean("check", "report what is available without downloading").alias_of("check"),
    Def::boolean("c", "report what is available without downloading").alias_of("check"),
    Def::boolean("force", "update even from an unversioned local build"),
    Def::boolean(
        "no-replace",
        "download only, leaving the current binary in place",
    ),
    Def::boolean(
        "relaunch",
        "relaunch Handoff in a new window after updating",
    ),
    Def::boolean("stable", "switch update checks back to the stable channel"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateRun {
    pub code: i32,
    pub relaunched: bool,
}

impl UpdateRun {
    const fn idle(code: i32) -> Self {
        Self {
            code,
            relaunched: false,
        }
    }
}

#[must_use]
pub fn get_current_version() -> String {
    crate::VERSION.to_string()
}

#[must_use]
pub fn original_cli_args() -> Vec<OsString> {
    std::env::args_os().skip(1).collect()
}

fn is_update_only_flag(arg: &str) -> bool {
    let trimmed = arg.trim_start_matches('-');
    let name = trimmed.split_once('=').map_or(trimmed, |(key, _)| key);
    matches!(
        name,
        "relaunch" | "force" | "check" | "c" | "no-replace" | "beta" | "stable"
    )
}

fn takes_shared_value(arg: &str) -> bool {
    let trimmed = arg.trim_start_matches('-');
    !trimmed.contains('=') && matches!(trimmed, "relay" | "log-dir" | "audit-dir" | "config")
}

#[must_use]
pub fn relaunch_args_from(raw: &[OsString]) -> Vec<OsString> {
    let Some(first) = raw.first() else {
        return Vec::new();
    };
    if first.to_string_lossy() != "update" {
        return raw.to_vec();
    }
    let mut kept = Vec::new();
    let mut index = 1;
    while index < raw.len() {
        let arg = &raw[index];
        let text = arg.to_string_lossy();
        if text == "--" {
            kept.extend_from_slice(&raw[index..]);
            break;
        }
        if takes_shared_value(&text) {
            kept.push(arg.clone());
            if index + 1 < raw.len() {
                index += 1;
                kept.push(raw[index].clone());
            }
            index += 1;
            continue;
        }
        if !is_update_only_flag(&text) {
            kept.push(arg.clone());
        }
        index += 1;
    }
    if kept.is_empty() {
        return kept;
    }
    let mut out = Vec::with_capacity(kept.len() + 1);
    out.push(OsString::from("menu"));
    out.append(&mut kept);
    out
}

const READ_IDLE: Duration = Duration::from_secs(30);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const NO_CHECKSUM: &str = concat!(
    "the update manifest has no sha256 checksum, ",
    "so Handoff won't install a download it can't verify"
);

async fn fetch_bytes(url: &str, timeout: Duration, github_api: bool) -> Result<Vec<u8>, String> {
    let _ = validate_update_url(url)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut request = update_client()?.get(url).timeout(timeout);
    if github_api {
        request = request.header("Accept", "application/vnd.github+json");
    }
    let mut resp = request
        .send()
        .await
        .map_err(|err| format!("fetch the update manifest: {err}"))?;
    if resp.status().as_u16() != 200 {
        return Err(format!("manifest fetch: {}", resp.status().as_u16()));
    }
    let max_u64 = u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX);
    if resp.content_length().is_some_and(|len| len > max_u64) {
        return Err(format!(
            "update manifest exceeds maximum size limit ({MAX_MANIFEST_BYTES} bytes)"
        ));
    }
    let mut out = Vec::new();
    loop {
        let next = tokio::time::timeout_at(deadline, resp.chunk())
            .await
            .map_err(|_elapsed| "read the update manifest: timed out".to_owned())?
            .map_err(|err| format!("read the update manifest: {err}"))?;
        let Some(chunk) = next else {
            break;
        };
        if out.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
            return Err(format!(
                "update manifest exceeds maximum size limit ({MAX_MANIFEST_BYTES} bytes)"
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub async fn fetch_manifest_with_timeout(
    url: &str,
    timeout: Duration,
) -> Result<VersionManifest, String> {
    let body = fetch_bytes(url, timeout, false).await?;
    let manifest: VersionManifest =
        serde_json::from_slice(&body).map_err(|err| format!("parse the update manifest: {err}"))?;
    if manifest.version.is_empty() {
        return Err("manifest has empty version".to_string());
    }
    Ok(manifest)
}

pub async fn fetch_manifest_quick(url: &str) -> Result<VersionManifest, String> {
    fetch_manifest_with_timeout(url, QUICK_CHECK_TIMEOUT).await
}

pub async fn fetch_beta_manifest_with_base(
    api_base: &str,
    download_prefix: &str,
    timeout: Duration,
) -> Result<VersionManifest, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let api_url = format!("{}{GITHUB_RELEASES_PATH}", api_base.trim_end_matches('/'));
    let body = fetch_bytes(&api_url, timeout, true).await?;
    let releases: Vec<GitHubRelease> =
        serde_json::from_slice(&body).map_err(|err| format!("parse GitHub releases: {err}"))?;
    let selected = pick_highest_release(&releases)
        .ok_or_else(|| "no matching releases found on GitHub".to_owned())?;
    match select_release_source(selected, download_prefix)? {
        ReleaseManifestSource::ManifestAsset(asset_url) => {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("timed out fetching release manifest".to_owned());
            }
            fetch_manifest_with_timeout(&asset_url, remaining).await
        }
        ReleaseManifestSource::ExecutableAsset(manifest) => Ok(manifest),
    }
}

pub async fn fetch_channel_manifest_with(
    relay: &str,
    channel: UpdateChannel,
    api_base: &str,
    download_prefix: &str,
    timeout: Duration,
) -> Result<VersionManifest, String> {
    match channel {
        UpdateChannel::Stable => {
            let url = format!("{relay}/dl/handoff-version.json");
            fetch_manifest_with_timeout(&url, timeout).await
        }
        UpdateChannel::Beta => {
            fetch_beta_manifest_with_base(api_base, download_prefix, timeout).await
        }
    }
}

pub async fn download_verified(url: &str, sha256_hex: &str, dst: &Path) -> Result<(), String> {
    let expected = sha256_hex.trim();
    if expected.is_empty() {
        return Err(NO_CHECKSUM.to_string());
    }
    let _ = validate_update_url(url)?;
    let resp = update_client()?
        .get(url)
        .send()
        .await
        .map_err(|err| format!("download the update: {err}"))?;
    if resp.status().as_u16() != 200 {
        return Err(resp.status().as_u16().to_string());
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_DOWNLOAD_BYTES)
    {
        return Err(format!(
            "download the update: file exceeds maximum size limit ({MAX_DOWNLOAD_BYTES} bytes)"
        ));
    }
    let body = futures_util::stream::unfold(resp, |mut resp| async move {
        match resp.chunk().await {
            Ok(Some(chunk)) => Some((Ok(chunk), resp)),
            Ok(None) => None,
            Err(err) => Some((Err(err), resp)),
        }
    });
    save_verified(body, expected, dst, READ_IDLE, MAX_DOWNLOAD_BYTES).await
}

pub async fn stage_verified_download_with_prefix(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
    channel: UpdateChannel,
    download_prefix: &str,
) -> Result<PathBuf, String> {
    if manifest.sha256.trim().is_empty() {
        return Err(NO_CHECKSUM.to_string());
    }
    let exe_url = resolve_binary_url_with_prefix(relay, manifest, channel, download_prefix)?;
    let part = part_exe_path(exe_path);
    if let Err(err) = download_verified(&exe_url, &manifest.sha256, &part).await {
        let _ = std::fs::remove_file(&part);
        return Err(err);
    }
    let dst = staged_exe_path(exe_path);
    if let Err(err) = std::fs::rename(&part, &dst) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("stage {}: {err}", dst.display()));
    }
    Ok(dst)
}

pub async fn stage_verified_download_for_channel(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
    channel: UpdateChannel,
) -> Result<PathBuf, String> {
    stage_verified_download_with_prefix(
        relay,
        manifest,
        exe_path,
        channel,
        RELEASES_DOWNLOAD_PREFIX,
    )
    .await
}

async fn save_verified<BodyStream, Chunk, Err>(
    body: BodyStream,
    expected: &str,
    dst: &Path,
    idle: Duration,
    max_bytes: u64,
) -> Result<(), String>
where
    BodyStream: Stream<Item = Result<Chunk, Err>>,
    Chunk: AsRef<[u8]>,
    Err: std::fmt::Display,
{
    let mut body = std::pin::pin!(body);
    let mut file =
        std::fs::File::create(dst).map_err(|err| format!("create {}: {err}", dst.display()))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    loop {
        let next = tokio::time::timeout(idle, body.next())
            .await
            .map_err(|_elapsed| {
                format!(
                    "download the update: no data for {}, giving up",
                    human_duration(idle)
                )
            })?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("download the update: {err}"))?;
        let bytes = chunk.as_ref();
        let chunk_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if written.saturating_add(chunk_len) > max_bytes {
            drop(file);
            let _ = std::fs::remove_file(dst);
            return Err(format!(
                "download the update: file exceeds maximum size limit ({max_bytes} bytes)"
            ));
        }
        file.write_all(bytes)
            .map_err(|err| format!("write {}: {err}", dst.display()))?;
        hasher.update(bytes);
        written += chunk_len;
    }
    file.flush()
        .map_err(|err| format!("write {}: {err}", dst.display()))?;
    drop(file);

    if written == 0 {
        return Err("empty body".to_string());
    }
    let got = hex(&hasher.finalize());
    if !got.eq_ignore_ascii_case(expected) {
        return Err(format!("sha256 mismatch (got {got}, expected {expected})"));
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
        out
    })
}

#[must_use]
pub fn update(args: &[String]) -> i32 {
    update_with_status(args).code
}

#[must_use]
pub fn update_with_status(args: &[String]) -> UpdateRun {
    let (opts, parsed) = match parse_options("update", args, &UPDATE_FLAGS) {
        Ok(value) => value,
        Err(FlagError::Help) => return UpdateRun::idle(0),
        Err(err) => {
            crate::errln!("{err}");
            return UpdateRun::idle(2);
        }
    };
    let want_beta = parsed.boolean("beta");
    let want_stable = parsed.boolean("stable");
    if want_beta && want_stable {
        crate::errln!("cannot pass both --beta and --stable");
        return UpdateRun::idle(2);
    }
    let channel_override = want_beta
        .then_some(UpdateChannel::Beta)
        .or_else(|| want_stable.then_some(UpdateChannel::Stable));
    let action = if parsed.boolean("check") {
        UpdateAction::CheckOnly
    } else if parsed.boolean("no-replace") {
        UpdateAction::StageOnly
    } else if parsed.boolean("relaunch") {
        UpdateAction::InstallAndRelaunch
    } else {
        UpdateAction::Install
    };
    let force = parsed.boolean("force");

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            crate::errln!("{err}");
            return UpdateRun::idle(1);
        }
    };
    let flags = UpdateFlags {
        action,
        force,
        channel_override,
    };
    runtime.block_on(run_update(&opts, flags))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateAction {
    CheckOnly,
    StageOnly,
    Install,
    InstallAndRelaunch,
}

#[derive(Clone, Copy)]
struct UpdateFlags {
    action: UpdateAction,
    force: bool,
    channel_override: Option<UpdateChannel>,
}

fn resolve_channel(
    store: &UpdateStateStore,
    channel_override: Option<UpdateChannel>,
) -> Result<UpdateChannel, String> {
    match channel_override {
        Some(next) => {
            store
                .set_include_prereleases(next.include_prereleases())
                .map_err(|err| format!("couldn't save update channel: {err}"))?;
            Ok(next)
        }
        None => Ok(UpdateChannel::from_include_prereleases(
            store.include_prereleases(),
        )),
    }
}

async fn run_update(opts: &Options, flags: UpdateFlags) -> UpdateRun {
    let store = UpdateStateStore::for_config(&opts.config);
    let channel = match resolve_channel(&store, flags.channel_override) {
        Ok(channel) => channel,
        Err(err) => {
            crate::errln!("{err}");
            return UpdateRun::idle(1);
        }
    };
    if flags.action != UpdateAction::CheckOnly
        && let Err(err) = store.clear_skipped_version()
    {
        tracing::debug!("could not clear skipped version: {err}");
    }

    let relay = opts.relay.as_str();
    let manifest_url = match channel {
        UpdateChannel::Stable => format!("{relay}/dl/handoff-version.json"),
        UpdateChannel::Beta => format!("{GITHUB_API_BASE}{GITHUB_RELEASES_PATH}"),
    };
    let current = get_current_version();
    crate::outln!("channel: {}", channel.label());
    crate::outln!("current: {current}");
    crate::outln!("checking: {manifest_url}");

    let manifest = match fetch_channel_manifest_with(
        relay,
        channel,
        GITHUB_API_BASE,
        RELEASES_DOWNLOAD_PREFIX,
        MANIFEST_TIMEOUT,
    )
    .await
    {
        Ok(manifest) => manifest,
        Err(err) => {
            crate::errln!("couldn't reach update manifest: {err}");
            return UpdateRun::idle(1);
        }
    };
    crate::outln!("latest:  {}", manifest.version);
    if let Some(notes) = crate::update_dialog::format_release_notes(&manifest.notes) {
        if notes.contains('\n') {
            crate::outln!("notes:");
            notes.lines().for_each(|line| crate::outln!("  {line}"));
        } else {
            crate::outln!("notes:   {notes}");
        }
    }

    if !should_update(&current, &manifest.version, flags.force) {
        return UpdateRun::idle(0);
    }
    if flags.action == UpdateAction::CheckOnly {
        crate::outln!("(check-only; not downloading)");
        return UpdateRun::idle(0);
    }
    install_update(relay, &manifest, flags.action, channel).await
}

async fn install_update(
    relay: &str,
    manifest: &VersionManifest,
    action: UpdateAction,
    channel: UpdateChannel,
) -> UpdateRun {
    if manifest.sha256.trim().is_empty() {
        crate::errln!("not updating: {NO_CHECKSUM}");
        return UpdateRun::idle(1);
    }
    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            crate::errln!("couldn't resolve current executable: {err}");
            return UpdateRun::idle(1);
        }
    };
    let exe_url = match resolve_binary_url(relay, manifest, channel) {
        Ok(url) => url,
        Err(err) => {
            crate::errln!("not updating: {err}");
            return UpdateRun::idle(1);
        }
    };
    let dst = staged_exe_path(&exe_path);

    crate::outln!("downloading: {exe_url} -> {}", dst.display());
    if let Err(err) = stage_verified_download_for_channel(relay, manifest, &exe_path, channel).await
    {
        crate::errln!("download failed: {err}");
        return UpdateRun::idle(1);
    }
    crate::outln!("downloaded.");

    if action == UpdateAction::StageOnly {
        crate::outln!();
        crate::outln!("To finish the update:");
        crate::outln!("  1) Close any running 'handoff' processes.");
        crate::outln!("  2) Replace {}", exe_path.display());
        crate::outln!("     with     {}", dst.display());
        crate::outln!("  3) Start a new session.");
        return UpdateRun::idle(0);
    }

    if let Err(err) = replace_executable(&exe_path, &dst) {
        crate::errln!("couldn't install the update: {err}");
        crate::errln!("the new build is at {}", dst.display());
        return UpdateRun::idle(1);
    }
    if action == UpdateAction::InstallAndRelaunch {
        crate::outln!("Relaunching Handoff {}...", manifest.version);
        let args = relaunch_args_from(&original_cli_args());
        if let Err(err) = spawn_relaunched(&exe_path, &args) {
            let version = &manifest.version;
            tracing::info!("couldn't relaunch Handoff {version}: {err}");
            crate::errln!(
                "Updated to {version}, but couldn't relaunch automatically: {err}. \
                 Start Handoff again to use {version}."
            );
            return UpdateRun::idle(1);
        }
        crate::supportlog::close();
        return UpdateRun {
            code: 0,
            relaunched: true,
        };
    }
    crate::outln!("updated. Restart handoff to use {}", manifest.version);
    UpdateRun::idle(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::convert::Infallible;
    use std::time::SystemTime;
    use tokio::sync::mpsc;

    #[test]
    fn should_update_cases() {
        let cases = [
            ("newer available", "2026.8.18.0", "2026.8.19.0", false, true),
            ("same version", "2026.8.18.0", "2026.8.18.0", false, false),
            ("local build stays put", "dev", "2026.8.19.0", false, false),
            ("local build with force", "dev", "2026.8.19.0", true, true),
            (
                "manifest is older",
                "2026.9.1.0",
                "2026.8.19.0",
                false,
                false,
            ),
            (
                "unreadable manifest",
                "2026.8.18.0",
                "garbage",
                false,
                false,
            ),
        ];
        for (name, current, latest, force, want) in cases {
            assert_eq!(should_update(current, latest, force), want, "{name}");
        }
    }

    #[test]
    fn runtime_version_override_is_gone() {
        // SAFETY: no other test reads or writes HANDOFF_VERSION, and the lookup below ignores it.
        unsafe { std::env::set_var("HANDOFF_VERSION", "9999.1.1.0") };
        assert_eq!(get_current_version(), crate::VERSION);
        assert_ne!(get_current_version(), "9999.1.1.0");
    }

    #[test]
    fn replace_executable_moves_the_staged_build_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let staged = dir.path().join("handoff.exe.new");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        replace_executable(&exe, &staged).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!staged.exists());
    }

    #[test]
    fn replace_executable_restores_the_original_when_staging_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        std::fs::write(&exe, b"old").unwrap();
        let err = replace_executable(&exe, &dir.path().join("absent")).unwrap_err();
        assert!(err.starts_with("install the new binary"), "{err}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn manifest_decodes_with_missing_fields() {
        let manifest: VersionManifest =
            serde_json::from_str(r#"{"version":"2026.8.19.0"}"#).unwrap();
        assert_eq!(manifest.version, "2026.8.19.0");
        assert_eq!(manifest.sha256, "");
    }

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0, 15, 255]), "000fff");
    }

    fn sha_of(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    fn channel_body(
        receiver: mpsc::Receiver<Vec<u8>>,
    ) -> impl Stream<Item = Result<Vec<u8>, Infallible>> {
        stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|chunk| (Ok(chunk), receiver))
        })
    }

    #[tokio::test]
    async fn a_manifest_without_a_checksum_is_refused_before_downloading() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        for missing in ["", "  "] {
            let err = download_verified("http://127.0.0.1:9/dl/handoff.exe", missing, &dst)
                .await
                .unwrap_err();
            assert_eq!(err, NO_CHECKSUM);
        }
        assert!(!dst.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_download_finishes_while_data_keeps_coming() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let pieces: Vec<Vec<u8>> = (0..5u8).map(|piece| vec![piece; 1024]).collect();
        let whole = pieces.concat();
        let (sender, receiver) = mpsc::channel(1);
        let save = tokio::spawn({
            let dst = dst.clone();
            let expected = sha_of(&whole);
            async move {
                save_verified(
                    channel_body(receiver),
                    &expected,
                    &dst,
                    READ_IDLE,
                    MAX_DOWNLOAD_BYTES,
                )
                .await
            }
        });
        let started = tokio::time::Instant::now();
        for piece in pieces {
            sender.send(piece).await.unwrap();
            tokio::time::advance(Duration::from_secs(20)).await;
        }
        drop(sender);
        save.await.unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_secs(100));
        assert_eq!(std::fs::read(&dst).unwrap(), whole);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_download_gives_up_after_the_idle_time() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let (sender, receiver) = mpsc::channel(1);
        sender.send(vec![1; 16]).await.unwrap();
        let started = tokio::time::Instant::now();
        let err = save_verified(
            channel_body(receiver),
            &sha_of(b"x"),
            &dst,
            READ_IDLE,
            MAX_DOWNLOAD_BYTES,
        )
        .await
        .unwrap_err();
        assert_eq!(err, "download the update: no data for 30 s, giving up");
        let waited = started.elapsed();
        assert!(waited >= READ_IDLE && waited < READ_IDLE + Duration::from_secs(1));
        drop(sender);
    }

    #[tokio::test]
    async fn a_wrong_checksum_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let body = stream::iter([Ok::<_, Infallible>(b"new build".to_vec())]);
        let err = save_verified(
            body,
            &sha_of(b"other build"),
            &dst,
            READ_IDLE,
            MAX_DOWNLOAD_BYTES,
        )
        .await
        .unwrap_err();
        assert!(err.starts_with("sha256 mismatch"), "{err}");
        let body = stream::iter([Ok::<_, Infallible>(b"new build".to_vec())]);
        let upper = sha_of(b"new build").to_uppercase();
        save_verified(body, &upper, &dst, READ_IDLE, MAX_DOWNLOAD_BYTES)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn save_verified_aborts_and_cleans_up_past_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let chunks = [
            Ok::<_, Infallible>(vec![b'a'; 40]),
            Ok::<_, Infallible>(vec![b'b'; 40]),
        ];
        let err = save_verified(stream::iter(chunks), &sha_of(b"x"), &dst, READ_IDLE, 64)
            .await
            .unwrap_err();
        assert!(err.contains("maximum size limit"), "{err}");
        assert!(!dst.exists());
    }

    #[test]
    fn sweep_stale_update_keeps_fresh_new_and_part_while_removing_old() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let old = dir.path().join("handoff.exe.old");
        let staged = staged_exe_path(&exe);
        let part = dir.path().join("handoff.exe.part.1234");
        assert_eq!(staged, dir.path().join("handoff.exe.new"));
        std::fs::write(&exe, b"live").unwrap();
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        std::fs::write(&part, b"part").unwrap();

        sweep_stale_update_for(&exe);
        assert!(exe.exists());
        assert!(!old.exists());
        assert!(staged.exists());
        assert!(part.exists());
    }

    #[test]
    fn sweep_stale_update_removes_expired_new_and_part_files() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let staged = staged_exe_path(&exe);
        let expired_part = dir.path().join("handoff.exe.part.expired");
        let fresh_part = dir.path().join("handoff.exe.part.fresh");
        let unrelated = dir.path().join("other.part.1");
        std::fs::write(&exe, b"live").unwrap();
        std::fs::write(&staged, b"stale-new").unwrap();
        std::fs::write(&expired_part, b"stale-part").unwrap();
        std::fs::write(&fresh_part, b"fresh-part").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        let expired_at = SystemTime::now() - Duration::from_secs(601);
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(expired_at)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&expired_part)
            .unwrap()
            .set_modified(expired_at)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&unrelated)
            .unwrap()
            .set_modified(expired_at)
            .unwrap();

        sweep_stale_update_for(&exe);
        assert!(exe.exists());
        assert!(!staged.exists());
        assert!(!expired_part.exists());
        assert!(fresh_part.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn relaunch_args_preserve_menu_flags_and_strip_update_flags() {
        let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(relaunch_args_from(&[]), Vec::<OsString>::new());
        assert_eq!(
            relaunch_args_from(&os(&["menu", "--relay", "https://r", "--config", "c.json"])),
            os(&["menu", "--relay", "https://r", "--config", "c.json"])
        );
        assert_eq!(
            relaunch_args_from(&os(&["update", "--relaunch"])),
            Vec::<OsString>::new()
        );
        assert_eq!(
            relaunch_args_from(&os(&[
                "update",
                "--relaunch",
                "--force",
                "--beta",
                "--stable=false",
                "--relay",
                "https://r",
                "--config",
                "c.json",
            ])),
            os(&["menu", "--relay", "https://r", "--config", "c.json"])
        );
    }

    #[test]
    fn check_version_is_silent_and_matches_should_update() {
        assert_eq!(
            check_version("2026.8.18.0", "2026.8.19.0", false),
            VersionCheck::UpdateAvailable
        );
        assert_eq!(
            check_version("2026.8.18.0", "2026.8.18.0", false),
            VersionCheck::UpToDate
        );
        assert_eq!(
            check_version("2026.9.1.0", "2026.8.19.0", false),
            VersionCheck::NewerLocal
        );
        assert_eq!(
            check_version("dev", "2026.8.19.0", false),
            VersionCheck::DevBuild
        );
        assert_eq!(
            check_version("dev", "2026.8.19.0", true),
            VersionCheck::UpdateAvailable
        );
        assert_eq!(
            check_version("2026.8.18.0", "garbage", false),
            VersionCheck::UnreadableRemote
        );
    }

    #[test]
    fn relaunch_command_preserves_args_and_sets_env() {
        let exe = Path::new("C:\\Tools\\handoff.exe");
        let args = vec![OsString::from("new"), OsString::from("--consent=deny")];
        let cmd = relaunch_command(exe, &args);
        assert_eq!(cmd.get_program(), exe);
        let cmd_args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
        assert_eq!(cmd_args, vec!["new", "--consent=deny"]);
        let just_updated = cmd
            .get_envs()
            .find(|(key, _)| *key == JUST_UPDATED_ENV)
            .and_then(|(_, val)| val);
        assert_eq!(just_updated, Some(std::ffi::OsStr::new("1")));
    }

    #[test]
    fn update_accepts_relaunch_flag_and_clears_skipped_version() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.json");
        let store = UpdateStateStore::at(dir.path().join("update-state.json"));
        store.set_skipped_version(Some("2026.8.19.0")).unwrap();
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));

        let args = vec![
            "--relay".to_string(),
            "http://127.0.0.1:9".to_string(),
            "--config".to_string(),
            cfg.display().to_string(),
            "--relaunch".to_string(),
        ];
        let run = update_with_status(&args);
        assert_eq!(run.code, 1);
        assert!(!run.relaunched);
        assert_eq!(store.skipped_version(), None);
    }

    #[test]
    fn update_check_preserves_skipped_version() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.json");
        let store = UpdateStateStore::at(dir.path().join("update-state.json"));
        store.set_skipped_version(Some("2026.8.19.0")).unwrap();

        let args = vec![
            "--relay".to_string(),
            "http://127.0.0.1:9".to_string(),
            "--config".to_string(),
            cfg.display().to_string(),
            "--check".to_string(),
        ];
        let run = update_with_status(&args);
        assert_eq!(run.code, 1);
        assert!(!run.relaunched);
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));
    }

    #[test]
    fn update_rejects_conflicting_beta_and_stable_flags() {
        let temp_directory = tempfile::tempdir().unwrap();
        let config_path = temp_directory.path().join("config.json");
        let store = UpdateStateStore::at(temp_directory.path().join("update-state.json"));
        store.set_include_prereleases(true).unwrap();

        let args = vec![
            "--config".to_string(),
            config_path.display().to_string(),
            "--beta".to_string(),
            "--stable".to_string(),
        ];
        let run = update_with_status(&args);
        assert_eq!(run.code, 2);
        assert!(!run.relaunched);
        assert!(store.include_prereleases());
    }

    #[test]
    fn resolve_channel_persists_overrides_and_stable_flag_clears_beta() {
        let temp_directory = tempfile::tempdir().unwrap();
        let config_path = temp_directory.path().join("config.json");
        let store = UpdateStateStore::at(temp_directory.path().join("update-state.json"));

        assert_eq!(resolve_channel(&store, None), Ok(UpdateChannel::Stable));
        assert_eq!(
            resolve_channel(&store, Some(UpdateChannel::Beta)),
            Ok(UpdateChannel::Beta)
        );
        assert!(store.include_prereleases());
        assert_eq!(resolve_channel(&store, None), Ok(UpdateChannel::Beta));

        let args = vec![
            "--relay".to_string(),
            "http://127.0.0.1:9".to_string(),
            "--config".to_string(),
            config_path.display().to_string(),
            "--stable".to_string(),
            "--check".to_string(),
        ];
        let run = update_with_status(&args);
        assert_eq!(run.code, 1);
        assert!(!store.include_prereleases());
    }

    fn spawn_mock_github(
        listener: tokio::net::TcpListener,
        releases_with_manifest: String,
        releases_fallback: String,
        asset_manifest: String,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let served_step = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 2048];
                let bytes_read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..bytes_read]);
                let first = request.lines().next().unwrap_or("");
                let body = if first.starts_with("GET /repos/RealWhyKnot/Handoff/releases?") {
                    let lower = request.to_ascii_lowercase();
                    assert!(
                        lower.contains("accept: application/vnd.github+json"),
                        "{request}"
                    );
                    assert!(lower.contains("user-agent: handoff/"), "{request}");
                    let index = served_step.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if index == 0 {
                        releases_with_manifest.clone()
                    } else {
                        releases_fallback.clone()
                    }
                } else if first.starts_with("GET /download/v2026.12.3.0-ABCD/handoff-version.json ")
                {
                    asset_manifest.clone()
                } else {
                    "{}".to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        })
    }

    #[tokio::test]
    async fn fetch_beta_manifest_checks_headers_asset_preference_and_digest_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let download_prefix = format!("{base}/download/");
        let sha = sha_of(b"beta-binary");
        let manifest_url = format!("{download_prefix}v2026.12.3.0-ABCD/handoff-version.json");
        let exe_url = format!("{download_prefix}v2026.12.3.0-ABCD/handoff.exe");
        let fallback_url = format!("{download_prefix}v2026.12.5.0-BEEF/handoff.exe");

        let releases_with_manifest = serde_json::json!([
            {"tag_name": "v2026.12.4.0-DRAFT", "draft": true, "prerelease": true, "assets": []},
            {
                "tag_name": "v2026.12.3.0-ABCD",
                "draft": false,
                "prerelease": true,
                "body": "fallback body",
                "assets": [
                    {"name": "handoff-version.json", "browser_download_url": manifest_url},
                    {"name": "handoff.exe", "browser_download_url": exe_url}
                ]
            }
        ])
        .to_string();
        let asset_manifest = serde_json::json!({
            "version": "2026.12.3.0-ABCD",
            "sha256": sha,
            "notes": "- From asset manifest",
            "url": exe_url
        })
        .to_string();
        let releases_fallback = serde_json::json!([{
            "tag_name": "v2026.12.5.0-BEEF",
            "draft": false,
            "prerelease": true,
            "body": "- From release body",
            "assets": [{
                "name": "handoff.exe",
                "browser_download_url": fallback_url,
                "digest": format!("sha256:{sha}")
            }]
        }])
        .to_string();

        let server = spawn_mock_github(
            listener,
            releases_with_manifest,
            releases_fallback,
            asset_manifest,
        );

        let from_asset =
            fetch_beta_manifest_with_base(&base, &download_prefix, QUICK_CHECK_TIMEOUT)
                .await
                .unwrap();
        assert_eq!(from_asset.version, "2026.12.3.0-ABCD");
        assert_eq!(from_asset.notes, "- From asset manifest");
        assert_eq!(from_asset.url, exe_url);

        let from_executable =
            fetch_beta_manifest_with_base(&base, &download_prefix, QUICK_CHECK_TIMEOUT)
                .await
                .unwrap();
        assert_eq!(from_executable.version, "2026.12.5.0-BEEF");
        assert_eq!(from_executable.sha256, sha);
        assert_eq!(from_executable.notes, "- From release body");
        assert_eq!(from_executable.url, fallback_url);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_non_loopback_http_update_urls() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let sha = sha_of(b"bin");
        let err = fetch_manifest_quick("http://relay.example/dl/handoff-version.json")
            .await
            .unwrap_err();
        assert!(err.contains("https"), "expected https error, got: {err}");
        let err = download_verified("http://relay.example/dl/handoff.exe", &sha, &dst)
            .await
            .unwrap_err();
        assert!(err.contains("https"), "expected https error, got: {err}");
        assert!(!dst.exists());
    }

    #[tokio::test]
    async fn rejects_oversized_manifest_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            let body = vec![b' '; 2 * 1024 * 1024];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });

        let url = format!("http://{addr}/dl/handoff-version.json");
        let err = fetch_manifest_quick(&url).await.unwrap_err();
        assert!(err.contains("size") || err.contains("large"), "{err}");
        server.abort();
    }

    #[tokio::test]
    async fn rejects_cross_host_redirect_during_manifest_fetch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut req = [0u8; 1024];
            let _ = socket.read(&mut req).await;
            let resp = concat!(
                "HTTP/1.1 302 Found\r\n",
                "Location: https://evil.example/handoff-version.json\r\n",
                "Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });

        let url = format!("http://{addr}/dl/handoff-version.json");
        let err = fetch_manifest_quick(&url).await.unwrap_err();
        assert!(err.contains("redirect"), "{err}");
        server.abort();
    }
}
