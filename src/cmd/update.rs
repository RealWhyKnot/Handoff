use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::flags::{Def, FlagError, Options, parse_options};
use super::version::{compare_versions, parse_version};
use crate::console::human_duration;
use crate::update_state::UpdateStateStore;
use crate::util;

pub const JUST_UPDATED_ENV: &str = "HANDOFF_JUST_UPDATED";
pub const NO_UPDATE_CHECK_ENV: &str = "HANDOFF_NO_UPDATE_CHECK";
pub const QUICK_CHECK_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(windows)]
pub const CREATE_NEW_CONSOLE_FLAG: u32 = 0x0000_0010;

const UPDATE_FLAGS: [Def; 5] = [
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
];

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
pub fn check_version(current: &str, latest: &str, force: bool) -> VersionCheck {
    let cur = parse_version(current);
    let Some(next) = parse_version(latest) else {
        return VersionCheck::UnreadableRemote;
    };
    let Some(cur) = cur else {
        return if force {
            VersionCheck::UpdateAvailable
        } else {
            VersionCheck::DevBuild
        };
    };

    match compare_versions(&cur, &next) {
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
            crate::outln!("the relay published an unreadable version; not updating");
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

pub fn replace_executable(exe_path: &Path, staged: &Path) -> Result<(), String> {
    let mut old = exe_path.as_os_str().to_owned();
    old.push(".old");
    let old = PathBuf::from(old);
    let _ = std::fs::remove_file(&old);

    if let Err(err) = std::fs::rename(exe_path, &old) {
        return Err(format!("move the current binary aside: {err}"));
    }
    if let Err(err) = std::fs::rename(staged, exe_path) {
        if let Err(restore) = std::fs::rename(&old, exe_path) {
            return Err(format!(
                "install failed ({err}) and the original could not be restored from {}: {restore}",
                old.display()
            ));
        }
        return Err(format!("install the new binary: {err}"));
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

const STALE_STAGE_MAX_AGE: Duration = Duration::from_secs(600);

fn is_stale_file(path: &Path, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > STALE_STAGE_MAX_AGE)
}

pub fn sweep_stale_update_for(exe_path: &Path) {
    let mut old = exe_path.as_os_str().to_owned();
    old.push(".old");
    let _ = std::fs::remove_file(old);

    let now = SystemTime::now();
    let staged = staged_exe_path(exe_path);
    if is_stale_file(&staged, now) {
        let _ = std::fs::remove_file(staged);
    }

    let Some(exe_name) = exe_path.file_name() else {
        return;
    };
    let dir = exe_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut part_prefix = exe_name.to_os_string();
    part_prefix.push(".part.");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let is_part = entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(part_prefix.as_encoded_bytes());
            if is_part && is_stale_file(&entry.path(), now) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

pub fn sweep_stale_update() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    sweep_stale_update_for(&exe);
}

#[must_use]
pub fn original_cli_args() -> Vec<OsString> {
    std::env::args_os().skip(1).collect()
}

fn is_update_only_flag(arg: &str) -> bool {
    let trimmed = arg.trim_start_matches('-');
    let name = trimmed.split_once('=').map_or(trimmed, |(key, _)| key);
    matches!(name, "relaunch" | "force" | "check" | "c" | "no-replace")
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

#[must_use]
pub fn relaunch_command(exe_path: &Path, args: &[OsString]) -> Command {
    let mut command = Command::new(exe_path);
    command.args(args).env(JUST_UPDATED_ENV, "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NEW_CONSOLE_FLAG);
    }
    command
}

pub fn spawn_relaunched(exe_path: &Path, args: &[OsString]) -> Result<(), String> {
    let mut command = relaunch_command(exe_path, args);
    command
        .spawn()
        .map(|_child| ())
        .map_err(|err| format!("relaunch {}: {err}", exe_path.display()))
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_IDLE: Duration = Duration::from_secs(30);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const NO_CHECKSUM: &str = concat!(
    "the update manifest has no sha256 checksum, ",
    "so Handoff won't install a download it can't verify"
);

fn client() -> Result<reqwest::Client, String> {
    util::install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_IDLE)
        .build()
        .map_err(|err| format!("build the HTTP client: {err}"))
}

pub async fn fetch_manifest_with_timeout(
    url: &str,
    timeout: Duration,
) -> Result<VersionManifest, String> {
    let resp = client()?
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| format!("fetch the update manifest: {err}"))?;
    if resp.status().as_u16() != 200 {
        return Err(format!("manifest fetch: {}", resp.status().as_u16()));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|err| format!("read the update manifest: {err}"))?;
    let manifest: VersionManifest =
        serde_json::from_slice(&body).map_err(|err| format!("parse the update manifest: {err}"))?;
    if manifest.version.is_empty() {
        return Err("manifest has empty version".to_string());
    }
    Ok(manifest)
}

pub async fn fetch_manifest(url: &str) -> Result<VersionManifest, String> {
    fetch_manifest_with_timeout(url, MANIFEST_TIMEOUT).await
}

pub async fn fetch_manifest_quick(url: &str) -> Result<VersionManifest, String> {
    fetch_manifest_with_timeout(url, QUICK_CHECK_TIMEOUT).await
}

pub async fn download_verified(url: &str, sha256_hex: &str, dst: &Path) -> Result<(), String> {
    let expected = sha256_hex.trim();
    if expected.is_empty() {
        return Err(NO_CHECKSUM.to_string());
    }
    let resp = client()?
        .get(url)
        .send()
        .await
        .map_err(|err| format!("download the update: {err}"))?;
    if resp.status().as_u16() != 200 {
        return Err(resp.status().as_u16().to_string());
    }
    let body = futures_util::stream::unfold(resp, |mut resp| async move {
        match resp.chunk().await {
            Ok(Some(chunk)) => Some((Ok(chunk), resp)),
            Ok(None) => None,
            Err(err) => Some((Err(err), resp)),
        }
    });
    save_verified(body, expected, dst, READ_IDLE).await
}

pub async fn stage_verified_download(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
) -> Result<PathBuf, String> {
    if manifest.sha256.trim().is_empty() {
        return Err(NO_CHECKSUM.to_string());
    }
    let exe_url = manual_download_url(relay);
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

async fn save_verified<S, C, E>(
    body: S,
    expected: &str,
    dst: &Path,
    idle: Duration,
) -> Result<(), String>
where
    S: Stream<Item = Result<C, E>>,
    C: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut body = std::pin::pin!(body);
    let mut file =
        std::fs::File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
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
        file.write_all(bytes)
            .map_err(|err| format!("write {}: {err}", dst.display()))?;
        hasher.update(bytes);
        written += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    }
    file.flush()
        .map_err(|e| format!("write {}: {e}", dst.display()))?;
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
    bytes.iter().fold(String::new(), |mut out, b| {
        write!(out, "{b:02x}").expect("writing to a String cannot fail");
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
    let flags = UpdateFlags { action, force };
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
}

async fn run_update(opts: &Options, flags: UpdateFlags) -> UpdateRun {
    if flags.action != UpdateAction::CheckOnly
        && let Err(err) = UpdateStateStore::for_config(&opts.config).clear_skipped_version()
    {
        tracing::debug!("could not clear skipped version: {err}");
    }

    let relay = opts.relay.as_str();
    let manifest_url = format!("{relay}/dl/handoff-version.json");
    let current = get_current_version();
    crate::outln!("current: {current}");
    crate::outln!("checking: {manifest_url}");

    let man = match fetch_manifest(&manifest_url).await {
        Ok(manifest) => manifest,
        Err(err) => {
            crate::errln!("couldn't reach update manifest: {err}");
            return UpdateRun::idle(1);
        }
    };
    crate::outln!("latest:  {}", man.version);
    if let Some(notes) = crate::update_dialog::format_release_notes(&man.notes) {
        if notes.contains('\n') {
            crate::outln!("notes:");
            notes.lines().for_each(|line| crate::outln!("  {line}"));
        } else {
            crate::outln!("notes:   {notes}");
        }
    }

    if !should_update(&current, &man.version, flags.force) {
        return UpdateRun::idle(0);
    }
    if flags.action == UpdateAction::CheckOnly {
        crate::outln!("(check-only; not downloading)");
        return UpdateRun::idle(0);
    }
    install_update(relay, &man, flags.action).await
}

async fn install_update(relay: &str, man: &VersionManifest, action: UpdateAction) -> UpdateRun {
    if man.sha256.trim().is_empty() {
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
    let exe_url = manual_download_url(relay);
    let dst = staged_exe_path(&exe_path);

    crate::outln!("downloading: {exe_url} -> {}", dst.display());
    if let Err(err) = stage_verified_download(relay, man, &exe_path).await {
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
        crate::outln!("Relaunching Handoff {}...", man.version);
        let args = relaunch_args_from(&original_cli_args());
        if let Err(err) = spawn_relaunched(&exe_path, &args) {
            let version = &man.version;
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
    crate::outln!("updated. Restart handoff to use {}", man.version);
    UpdateRun::idle(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::convert::Infallible;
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
        let m: VersionManifest = serde_json::from_str(r#"{"version":"2026.8.19.0"}"#).unwrap();
        assert_eq!(m.version, "2026.8.19.0");
        assert_eq!(m.sha256, "");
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
            async move { save_verified(channel_body(receiver), &expected, &dst, READ_IDLE).await }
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
        let err = save_verified(channel_body(receiver), &sha_of(b"x"), &dst, READ_IDLE)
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
        let err = save_verified(body, &sha_of(b"other build"), &dst, READ_IDLE)
            .await
            .unwrap_err();
        assert!(err.starts_with("sha256 mismatch"), "{err}");
        let body = stream::iter([Ok::<_, Infallible>(b"new build".to_vec())]);
        let upper = sha_of(b"new build").to_uppercase();
        save_verified(body, &upper, &dst, READ_IDLE).await.unwrap();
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
}
