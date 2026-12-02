use std::ffi::OsString;
use std::future::Future;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

use crate::cmd::pause::stdin_is_terminal;
use crate::cmd::update::{
    NO_UPDATE_CHECK_ENV, QUICK_CHECK_TIMEOUT, fetch_channel_manifest_with,
    stage_verified_download_with_prefix,
};
use crate::console;
use crate::update_dialog::{RestartImpact, UpdateDecision, ask};
use crate::update_state::{
    GITHUB_API_BASE, RELEASES_DOWNLOAD_PREFIX, UpdateChannel, UpdateStateStore, VersionCheck,
    VersionManifest, check_version, manual_download_url, normalize_version, part_exe_path,
    staged_exe_path,
};
use crate::util;

pub const JUST_UPDATED_ENV: &str = "HANDOFF_JUST_UPDATED";
#[cfg(windows)]
pub const CREATE_NEW_CONSOLE_FLAG: u32 = 0x0000_0010;
const STALE_STAGE_MAX_AGE: Duration = Duration::from_secs(600);

pub type AskFn = Arc<
    dyn Fn(&VersionManifest, &str, RestartImpact, &CancellationToken) -> UpdateDecision
        + Send
        + Sync,
>;

const FLIGHT_IDLE: u8 = 0;
const FLIGHT_CHECKING: u8 = 1;
const FLIGHT_PROMPTING: u8 = 2;

static STARTUP_FLIGHT: OnceLock<CheckFlight> = OnceLock::new();
static PROMPTED_THIS_RUN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Default)]
pub struct CheckFlight {
    state: Arc<AtomicU8>,
}

pub struct CheckTicket {
    state: Arc<AtomicU8>,
}

impl CheckTicket {
    pub fn mark_prompting(&self) {
        self.state.store(FLIGHT_PROMPTING, Ordering::Release);
    }
}

impl Drop for CheckTicket {
    fn drop(&mut self) {
        self.state.store(FLIGHT_IDLE, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlightState {
    Idle,
    Checking,
    Prompting,
}

impl CheckFlight {
    #[must_use]
    pub fn try_enter(&self) -> Option<CheckTicket> {
        self.state
            .compare_exchange(
                FLIGHT_IDLE,
                FLIGHT_CHECKING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()?;
        Some(CheckTicket {
            state: Arc::clone(&self.state),
        })
    }

    #[must_use]
    pub fn state(&self) -> FlightState {
        match self.state.load(Ordering::Acquire) {
            FLIGHT_CHECKING => FlightState::Checking,
            FLIGHT_PROMPTING => FlightState::Prompting,
            _ => FlightState::Idle,
        }
    }
}

#[must_use]
pub fn global_flight() -> &'static CheckFlight {
    STARTUP_FLIGHT.get_or_init(CheckFlight::default)
}

#[must_use]
pub fn already_prompted_this_run() -> bool {
    PROMPTED_THIS_RUN.load(Ordering::Acquire)
}

pub fn mark_prompted_this_run() {
    PROMPTED_THIS_RUN.store(true, Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMode {
    Plain,
    Console,
}

pub fn say(mode: OutputMode, message: &str) {
    match mode {
        OutputMode::Plain => crate::outln!("{message}"),
        OutputMode::Console => console::line(message),
    }
}

pub fn warn(mode: OutputMode, message: &str) {
    match mode {
        OutputMode::Plain => crate::errln!("{message}"),
        OutputMode::Console => console::eline(message),
    }
}

fn is_truthy_flag(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
}

#[must_use]
pub fn should_skip_startup_check(current: &str, json: bool, env: &dyn Fn(&str) -> String) -> bool {
    if json {
        return true;
    }
    if is_truthy_flag(&env(NO_UPDATE_CHECK_ENV)) || is_truthy_flag(&env(JUST_UPDATED_ENV)) {
        return true;
    }
    crate::cmd::version::parse_version(current).is_none()
}

#[must_use]
pub fn is_interactive_terminal() -> bool {
    stdin_is_terminal() && std::io::stdout().is_terminal()
}

#[must_use]
pub fn default_ask() -> AskFn {
    Arc::new(ask)
}

#[derive(Clone)]
pub struct StartupConfig {
    pub relay: String,
    pub current: String,
    pub json: bool,
    pub interactive: bool,
    pub impact: RestartImpact,
    pub store: UpdateStateStore,
    pub flight: CheckFlight,
    pub closing: CancellationToken,
    pub output: OutputMode,
    pub ask: AskFn,
}

impl StartupConfig {
    #[must_use]
    pub fn for_session(
        relay: String,
        config_path: &str,
        json: bool,
        impact: RestartImpact,
        closing: CancellationToken,
        output: OutputMode,
    ) -> Self {
        Self {
            relay,
            current: crate::VERSION.to_owned(),
            json,
            interactive: is_interactive_terminal(),
            impact,
            store: UpdateStateStore::for_config(config_path),
            flight: global_flight().clone(),
            closing,
            output,
            ask: default_ask(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateNotice {
    pub manifest: VersionManifest,
    pub channel: UpdateChannel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome {
    Skipped,
    UpToDate,
    FetchFailed,
    SkippedVersionNoticed,
    NonInteractiveNoticed,
    Cancelled,
    Later,
    SkipSaved,
    UpdateNow(UpdateNotice),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub exe_path: PathBuf,
    pub staged_path: PathBuf,
    pub version: String,
}

pub async fn check_and_prompt(config: StartupConfig) -> PromptOutcome {
    let outcome = check_and_prompt_from(config, GITHUB_API_BASE, RELEASES_DOWNLOAD_PREFIX).await;
    match outcome {
        PromptOutcome::SkippedVersionNoticed
        | PromptOutcome::NonInteractiveNoticed
        | PromptOutcome::Later
        | PromptOutcome::SkipSaved
        | PromptOutcome::UpdateNow(_) => mark_prompted_this_run(),
        PromptOutcome::Skipped
        | PromptOutcome::UpToDate
        | PromptOutcome::FetchFailed
        | PromptOutcome::Cancelled => {}
    }
    outcome
}

pub async fn check_and_prompt_from(
    config: StartupConfig,
    github_api_base: &str,
    download_prefix: &str,
) -> PromptOutcome {
    if should_skip_startup_check(&config.current, config.json, &util::env_var) {
        return PromptOutcome::Skipped;
    }
    let channel = UpdateChannel::from_include_prereleases(config.store.include_prereleases());
    let relay = config.relay.clone();
    let api_base = github_api_base.to_owned();
    let prefix = download_prefix.to_owned();
    check_and_prompt_with(config, || async move {
        fetch_channel_manifest_with(&relay, channel, &api_base, &prefix, QUICK_CHECK_TIMEOUT).await
    })
    .await
}

fn skipped_notice(version: &str) -> String {
    format!(
        "Handoff {version} is available, but you skipped it. \
         Run \"handoff update\" to install it."
    )
}

pub async fn check_and_prompt_with<Fetch, FetchFut>(
    config: StartupConfig,
    fetch: Fetch,
) -> PromptOutcome
where
    Fetch: FnOnce() -> FetchFut,
    FetchFut: Future<Output = Result<VersionManifest, String>>,
{
    let Some(ticket) = config.flight.try_enter() else {
        return PromptOutcome::Skipped;
    };
    if config.closing.is_cancelled() {
        return PromptOutcome::Cancelled;
    }

    let manifest = tokio::select! {
        () = config.closing.cancelled() => return PromptOutcome::Cancelled,
        result = fetch() => match result {
            Ok(manifest) => manifest,
            Err(err) => {
                tracing::debug!("startup update check failed: {err}");
                return PromptOutcome::FetchFailed;
            }
        }
    };

    if config.closing.is_cancelled() {
        return PromptOutcome::Cancelled;
    }
    if check_version(&config.current, &manifest.version, false) != VersionCheck::UpdateAvailable {
        return PromptOutcome::UpToDate;
    }
    if manifest.sha256.trim().is_empty() {
        tracing::debug!("startup update check ignored manifest without sha256");
        return PromptOutcome::FetchFailed;
    }

    let version = normalize_version(&manifest.version).to_owned();
    if config.store.is_skipped(&version) {
        say(config.output, &skipped_notice(&version));
        return PromptOutcome::SkippedVersionNoticed;
    }

    if !config.interactive {
        say(
            config.output,
            &format!("Handoff {version} is available. Run \"handoff update\" to install it."),
        );
        return PromptOutcome::NonInteractiveNoticed;
    }

    ticket.mark_prompting();
    let channel = UpdateChannel::from_include_prereleases(config.store.include_prereleases());
    let ask_fn = Arc::clone(&config.ask);
    let current = config.current.clone();
    let impact = config.impact;
    let closing = config.closing.clone();
    let manifest_for_dialog = manifest.clone();
    let dialog_result = tokio::task::spawn_blocking(move || {
        (ask_fn)(&manifest_for_dialog, &current, impact, &closing)
    })
    .await;
    drop(ticket);

    if config.closing.is_cancelled() {
        return PromptOutcome::Cancelled;
    }

    let decision = match dialog_result {
        Ok(choice) => choice,
        Err(err) => {
            tracing::debug!("update dialog task failed: {err}");
            return PromptOutcome::Cancelled;
        }
    };

    match decision {
        UpdateDecision::Later => PromptOutcome::Later,
        UpdateDecision::SkipVersion => {
            if let Err(err) = config.store.set_skipped_version(Some(&version)) {
                tracing::debug!("could not save skipped version {version}: {err}");
                warn(
                    config.output,
                    "Couldn't save your choice to skip this version.",
                );
            } else {
                say(
                    config.output,
                    &format!(
                        "Skipped Handoff {version}. \
                         Choose 3 in the menu or run \"handoff update\" to install it."
                    ),
                );
            }
            PromptOutcome::SkipSaved
        }
        UpdateDecision::UpdateNow => PromptOutcome::UpdateNow(UpdateNotice { manifest, channel }),
    }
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

fn is_stale_file(path: &Path, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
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
    let parent_directory = exe_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut part_prefix = exe_name.to_os_string();
    part_prefix.push(".part.");
    if let Ok(entries) = std::fs::read_dir(parent_directory) {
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

pub async fn stage_update(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
    closing: &CancellationToken,
    output: OutputMode,
    channel: UpdateChannel,
) -> Result<StagedUpdate, String> {
    stage_update_with_prefix(
        relay,
        manifest,
        exe_path,
        closing,
        output,
        channel,
        RELEASES_DOWNLOAD_PREFIX,
    )
    .await
}

pub async fn stage_update_with_prefix(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
    closing: &CancellationToken,
    output: OutputMode,
    channel: UpdateChannel,
    download_prefix: &str,
) -> Result<StagedUpdate, String> {
    stage_update_with(relay, manifest, exe_path, closing, output, || {
        stage_verified_download_with_prefix(relay, manifest, exe_path, channel, download_prefix)
    })
    .await
}

pub async fn stage_update_with<Stage, StageFut>(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
    closing: &CancellationToken,
    output: OutputMode,
    stage: Stage,
) -> Result<StagedUpdate, String>
where
    Stage: FnOnce() -> StageFut,
    StageFut: Future<Output = Result<PathBuf, String>>,
{
    let version = normalize_version(&manifest.version).to_owned();
    say(output, &format!("Downloading Handoff {version}..."));
    let staged_result = tokio::select! {
        () = closing.cancelled() => {
            let _ = std::fs::remove_file(part_exe_path(exe_path));
            let _ = std::fs::remove_file(staged_exe_path(exe_path));
            return Err("cancelled".to_owned());
        }
        result = stage() => result,
    };
    match staged_result {
        Ok(staged_path) => Ok(StagedUpdate {
            exe_path: exe_path.to_path_buf(),
            staged_path,
            version,
        }),
        Err(err) => {
            let _ = std::fs::remove_file(part_exe_path(exe_path));
            let _ = std::fs::remove_file(staged_exe_path(exe_path));
            let manual_url = manual_download_url(relay);
            warn(
                output,
                &format!("Update failed: {err}. Download manually from {manual_url}"),
            );
            Err(err)
        }
    }
}

pub fn install_and_relaunch(
    staged: &StagedUpdate,
    relay: &str,
    original_args: &[OsString],
    output: OutputMode,
) -> Result<(), String> {
    install_and_relaunch_with(staged, relay, original_args, output, spawn_relaunched)
}

pub fn install_and_relaunch_with<Spawn>(
    staged: &StagedUpdate,
    relay: &str,
    original_args: &[OsString],
    output: OutputMode,
    spawn: Spawn,
) -> Result<(), String>
where
    Spawn: FnOnce(&Path, &[OsString]) -> Result<(), String>,
{
    install_and_relaunch_inner(
        staged,
        relay,
        original_args,
        spawn,
        |msg| say(output, msg),
        |msg| warn(output, msg),
    )
}

fn install_and_relaunch_inner<Spawn, SayFn, WarnFn>(
    staged: &StagedUpdate,
    relay: &str,
    original_args: &[OsString],
    spawn: Spawn,
    mut emit_info: SayFn,
    mut emit_warn: WarnFn,
) -> Result<(), String>
where
    Spawn: FnOnce(&Path, &[OsString]) -> Result<(), String>,
    SayFn: FnMut(&str),
    WarnFn: FnMut(&str),
{
    emit_info(&format!("Relaunching Handoff {}...", staged.version));
    if let Err(err) = replace_executable(&staged.exe_path, &staged.staged_path) {
        let _ = std::fs::remove_file(&staged.staged_path);
        let manual_url = manual_download_url(relay);
        tracing::info!("couldn't install update: {err}");
        emit_warn(&format!(
            "Couldn't install update: {err}. Download manually from {manual_url}"
        ));
        return Err(err);
    }
    if let Err(err) = spawn(&staged.exe_path, original_args) {
        let version = &staged.version;
        tracing::info!("couldn't relaunch Handoff {version}: {err}");
        emit_warn(&format!(
            "Updated to {version}, but couldn't relaunch automatically. \
             Start Handoff again to use {version}."
        ));
        return Err(err);
    }
    crate::supportlog::close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> String + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |key| map.get(key).cloned().unwrap_or_default()
    }

    fn test_manifest(version: &str) -> VersionManifest {
        VersionManifest {
            version: version.to_owned(),
            sha256: "deadbeef".to_owned(),
            notes: "- Bug fixes".to_owned(),
            url: format!("https://github.com/RealWhyKnot/Handoff/releases/tag/v{version}"),
        }
    }

    fn test_config(
        dir: &tempfile::TempDir,
        interactive: bool,
        decision: UpdateDecision,
        ask_calls: Arc<AtomicUsize>,
    ) -> StartupConfig {
        StartupConfig {
            relay: "https://handoff.whyknot.dev".to_owned(),
            current: "2026.8.18.0".to_owned(),
            json: false,
            interactive,
            impact: RestartImpact::Idle,
            store: UpdateStateStore::at(dir.path().join("update-state.json")),
            flight: CheckFlight::default(),
            closing: CancellationToken::new(),
            output: OutputMode::Plain,
            ask: Arc::new(move |_manifest, _current, _impact, _closing| {
                ask_calls.fetch_add(1, Ordering::AcqRel);
                decision
            }),
        }
    }

    #[test]
    fn startup_check_skips_when_disabled_json_just_updated_or_dev() {
        let empty = env_of(&[]);
        assert!(should_skip_startup_check("dev", false, &empty));
        assert!(should_skip_startup_check("2026.8.18.0", true, &empty));
        assert!(!should_skip_startup_check("2026.8.18.0", false, &empty));

        let no_check_one = env_of(&[(NO_UPDATE_CHECK_ENV, "1")]);
        assert!(should_skip_startup_check(
            "2026.8.18.0",
            false,
            &no_check_one
        ));

        let no_check_true = env_of(&[(NO_UPDATE_CHECK_ENV, "true")]);
        assert!(should_skip_startup_check(
            "2026.8.18.0",
            false,
            &no_check_true
        ));

        let just_updated = env_of(&[(JUST_UPDATED_ENV, "1")]);
        assert!(should_skip_startup_check(
            "2026.8.18.0",
            false,
            &just_updated
        ));
    }

    #[test]
    fn check_flight_prevents_overlap_and_resets_on_drop() {
        let flight = CheckFlight::default();
        assert_eq!(flight.state(), FlightState::Idle);
        let ticket = flight.try_enter().unwrap();
        assert_eq!(flight.state(), FlightState::Checking);
        assert!(flight.try_enter().is_none());
        ticket.mark_prompting();
        assert_eq!(flight.state(), FlightState::Prompting);
        drop(ticket);
        assert_eq!(flight.state(), FlightState::Idle);
        assert!(flight.try_enter().is_some());
    }

    #[tokio::test]
    async fn skipped_version_does_not_open_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let config = test_config(
            &dir,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        config
            .store
            .set_skipped_version(Some("V2026.8.19.0"))
            .unwrap();

        let outcome =
            check_and_prompt_with(config, || async { Ok(test_manifest("2026.8.19.0")) }).await;
        assert_eq!(outcome, PromptOutcome::SkippedVersionNoticed);
        assert_eq!(ask_calls.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn non_interactive_terminal_does_not_open_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let config = test_config(
            &dir,
            false,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );

        let outcome =
            check_and_prompt_with(config, || async { Ok(test_manifest("2026.8.19.0")) }).await;
        assert_eq!(outcome, PromptOutcome::NonInteractiveNoticed);
        assert_eq!(ask_calls.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn skip_decision_persists_normalized_version() {
        let dir = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let config = test_config(
            &dir,
            true,
            UpdateDecision::SkipVersion,
            Arc::clone(&ask_calls),
        );
        let store = config.store.clone();

        let outcome =
            check_and_prompt_with(config, || async { Ok(test_manifest("v2026.8.19.0")) }).await;
        assert_eq!(outcome, PromptOutcome::SkipSaved);
        assert_eq!(ask_calls.load(Ordering::Acquire), 1);
        assert_eq!(store.skipped_version().as_deref(), Some("2026.8.19.0"));
    }

    #[tokio::test]
    async fn fetch_error_and_up_to_date_are_silent() {
        let dir = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));

        let cfg_err = test_config(
            &dir,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        let err_outcome =
            check_and_prompt_with(cfg_err, || async { Err("offline".to_owned()) }).await;
        assert_eq!(err_outcome, PromptOutcome::FetchFailed);

        let cfg_same = test_config(
            &dir,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        let same_outcome =
            check_and_prompt_with(cfg_same, || async { Ok(test_manifest("2026.8.18.0")) }).await;
        assert_eq!(same_outcome, PromptOutcome::UpToDate);
        assert_eq!(ask_calls.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn cancelling_token_aborts_pending_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let config = test_config(
            &dir,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        let closing = config.closing.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            closing.cancel();
        });
        let outcome = check_and_prompt_with(config, || async {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            Ok(test_manifest("2026.8.19.0"))
        })
        .await;
        assert_eq!(outcome, PromptOutcome::Cancelled);
        assert_eq!(ask_calls.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn stage_failure_cleans_up_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let part = part_exe_path(&exe);
        let staged = staged_exe_path(&exe);
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&part, b"part").unwrap();
        std::fs::write(&staged, b"partial").unwrap();

        let manifest = test_manifest("2026.8.19.0");
        let closing = CancellationToken::new();
        let result = stage_update_with(
            "https://handoff.whyknot.dev",
            &manifest,
            &exe,
            &closing,
            OutputMode::Plain,
            || async { Err("checksum mismatch".to_owned()) },
        )
        .await;
        assert!(result.is_err());
        assert!(!part.exists());
        assert!(!staged.exists());
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn install_and_relaunch_swaps_binary_and_passes_args() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let staged = staged_exe_path(&exe);
        std::fs::write(&exe, b"old-bin").unwrap();
        std::fs::write(&staged, b"new-bin").unwrap();

        let update = StagedUpdate {
            exe_path: exe.clone(),
            staged_path: staged.clone(),
            version: "2026.8.19.0".to_owned(),
        };
        let args = vec![OsString::from("new"), OsString::from("--consent=ask")];
        let mut launched = None;
        install_and_relaunch_with(
            &update,
            "https://handoff.whyknot.dev",
            &args,
            OutputMode::Plain,
            |path, passed_args| {
                launched = Some((path.to_path_buf(), passed_args.to_vec()));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"new-bin");
        assert!(!staged.exists());
        assert_eq!(launched, Some((exe, args)));
    }

    #[test]
    fn install_and_relaunch_distinguishes_replace_failure_from_spawn_failure() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let missing_staged = staged_exe_path(&exe);
        std::fs::write(&exe, b"old-bin").unwrap();

        let missing_update = StagedUpdate {
            exe_path: exe.clone(),
            staged_path: missing_staged.clone(),
            version: "2026.8.19.0".to_owned(),
        };
        let mut replace_warnings = Vec::new();
        let replace_err = install_and_relaunch_inner(
            &missing_update,
            "https://handoff.whyknot.dev",
            &[],
            |_, _| Ok(()),
            |_| {},
            |msg| replace_warnings.push(msg.to_owned()),
        )
        .unwrap_err();
        assert_ne!(replace_err, "");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old-bin");
        assert_eq!(replace_warnings.len(), 1);
        assert!(
            replace_warnings[0].starts_with("Couldn't install update:"),
            "{replace_warnings:?}"
        );
        assert!(
            replace_warnings[0].contains("https://handoff.whyknot.dev/dl/handoff.exe"),
            "{replace_warnings:?}"
        );

        std::fs::write(&missing_staged, b"new-bin").unwrap();
        let mut spawn_warnings = Vec::new();
        let spawn_err = install_and_relaunch_inner(
            &missing_update,
            "https://handoff.whyknot.dev",
            &[],
            |_, _| Err("access denied".to_owned()),
            |_| {},
            |msg| spawn_warnings.push(msg.to_owned()),
        )
        .unwrap_err();
        assert_eq!(spawn_err, "access denied");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-bin");
        assert_eq!(
            spawn_warnings,
            vec![concat!(
                "Updated to 2026.8.19.0, but couldn't relaunch automatically. ",
                "Start Handoff again to use 2026.8.19.0."
            )]
        );
    }

    #[tokio::test]
    async fn check_and_prompt_forwards_restart_impact() {
        let dir = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let seen_impact = Arc::new(std::sync::Mutex::new(None));
        let seen_clone = Arc::clone(&seen_impact);
        let mut config = test_config(&dir, true, UpdateDecision::Later, Arc::clone(&ask_calls));
        config.impact = RestartImpact::ActiveSession;
        config.ask = Arc::new(move |_manifest, _current, impact, _closing| {
            *seen_clone.lock().unwrap() = Some(impact);
            UpdateDecision::Later
        });

        let outcome =
            check_and_prompt_with(config, || async { Ok(test_manifest("2026.8.19.0")) }).await;
        assert_eq!(outcome, PromptOutcome::Later);
        assert_eq!(
            *seen_impact.lock().unwrap(),
            Some(RestartImpact::ActiveSession)
        );
        assert_eq!(
            skipped_notice("2026.8.19.0"),
            concat!(
                "Handoff 2026.8.19.0 is available, but you skipped it. ",
                "Run \"handoff update\" to install it."
            )
        );
    }

    #[tokio::test]
    async fn startup_check_reads_include_prereleases_from_store() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let download_prefix = format!("{base}/download/");
        let sha = "b".repeat(64);
        let stable_json = serde_json::json!({
            "version": "2026.9.1.0",
            "sha256": sha,
            "notes": "- Stable",
            "url": format!("{download_prefix}v2026.9.1.0/handoff.exe")
        })
        .to_string();
        let beta_executable = format!("{download_prefix}v2026.9.2.0-ABCD/handoff.exe");
        let beta_json = serde_json::json!([
            {
                "tag_name": "v2026.9.2.0-ABCD",
                "draft": false,
                "prerelease": true,
                "body": "- Beta",
                "assets": [
                    {
                        "name": "handoff.exe",
                        "browser_download_url": beta_executable,
                        "digest": format!("sha256:{sha}")
                    }
                ]
            }
        ])
        .to_string();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 1024];
                let bytes_read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..bytes_read]);
                let first = request.lines().next().unwrap_or("");
                let body = if first.starts_with("GET /dl/handoff-version.json ") {
                    stable_json.clone()
                } else if first.starts_with("GET /repos/RealWhyKnot/Handoff/releases?") {
                    beta_json.clone()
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
        });

        let temp_directory = tempfile::tempdir().unwrap();
        let ask_calls = Arc::new(AtomicUsize::new(0));
        let mut stable_config = test_config(
            &temp_directory,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        stable_config.relay = base.clone();
        assert_eq!(
            check_and_prompt_from(stable_config, &base, &download_prefix).await,
            PromptOutcome::UpdateNow(UpdateNotice {
                manifest: VersionManifest {
                    version: "2026.9.1.0".to_owned(),
                    sha256: sha.clone(),
                    notes: "- Stable".to_owned(),
                    url: format!("{download_prefix}v2026.9.1.0/handoff.exe"),
                },
                channel: UpdateChannel::Stable,
            })
        );

        let mut beta_config = test_config(
            &temp_directory,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        beta_config.relay = base.clone();
        beta_config.store.set_include_prereleases(true).unwrap();
        assert_eq!(
            check_and_prompt_from(beta_config, &base, &download_prefix).await,
            PromptOutcome::UpdateNow(UpdateNotice {
                manifest: VersionManifest {
                    version: "2026.9.2.0-ABCD".to_owned(),
                    sha256: sha,
                    notes: "- Beta".to_owned(),
                    url: format!("{download_prefix}v2026.9.2.0-ABCD/handoff.exe"),
                },
                channel: UpdateChannel::Beta,
            })
        );
        server.abort();
    }

    fn spawn_mock_beta_stable_server(
        listener: tokio::net::TcpListener,
        releases_json: String,
        expected_binary: Vec<u8>,
        relay_download_hits: Arc<AtomicUsize>,
        asset_download_hits: Arc<AtomicUsize>,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 2048];
                let bytes_read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..bytes_read]);
                let first = request.lines().next().unwrap_or("");
                let (status, content_type, body) =
                    if first.starts_with("GET /repos/RealWhyKnot/Handoff/releases?") {
                        (
                            "200 OK",
                            "application/json",
                            releases_json.clone().into_bytes(),
                        )
                    } else if first.starts_with("GET /download/v2026.9.5.0/handoff.exe ") {
                        asset_download_hits.fetch_add(1, Ordering::AcqRel);
                        (
                            "200 OK",
                            "application/octet-stream",
                            expected_binary.clone(),
                        )
                    } else {
                        if first.starts_with("GET /dl/") {
                            relay_download_hits.fetch_add(1, Ordering::AcqRel);
                        }
                        (
                            "404 Not Found",
                            "text/plain",
                            b"unexpected relay fetch".to_vec(),
                        )
                    };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            }
        })
    }

    #[tokio::test]
    async fn beta_channel_stages_stable_release_from_manifest_url_not_relay() {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;
        use tokio::net::TcpListener;

        let expected_binary = b"github-stable-release-binary".to_vec();
        let sha = Sha256::digest(&expected_binary)
            .iter()
            .fold(String::new(), |mut out, byte| {
                let _ = write!(out, "{byte:02x}");
                out
            });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let download_prefix = format!("{base}/download/");
        let asset_url = format!("{download_prefix}v2026.9.5.0/handoff.exe");
        let releases_json = serde_json::json!([
            {
                "tag_name": "v2026.9.5.0",
                "draft": false,
                "prerelease": false,
                "body": "- Stable release",
                "assets": [
                    {
                        "name": "handoff.exe",
                        "browser_download_url": asset_url,
                        "digest": format!("sha256:{sha}")
                    }
                ]
            }
        ])
        .to_string();

        let relay_download_hits = Arc::new(AtomicUsize::new(0));
        let asset_download_hits = Arc::new(AtomicUsize::new(0));
        let server = spawn_mock_beta_stable_server(
            listener,
            releases_json,
            expected_binary.clone(),
            Arc::clone(&relay_download_hits),
            Arc::clone(&asset_download_hits),
        );

        let temp_directory = tempfile::tempdir().unwrap();
        let exe_path = temp_directory.path().join("handoff.exe");
        std::fs::write(&exe_path, b"old-binary").unwrap();

        let ask_calls = Arc::new(AtomicUsize::new(0));
        let mut beta_config = test_config(
            &temp_directory,
            true,
            UpdateDecision::UpdateNow,
            Arc::clone(&ask_calls),
        );
        beta_config.relay = base.clone();
        beta_config.store.set_include_prereleases(true).unwrap();

        let PromptOutcome::UpdateNow(notice) =
            check_and_prompt_from(beta_config, &base, &download_prefix).await
        else {
            panic!("expected UpdateNow for stable release on beta channel");
        };
        assert_eq!(notice.channel, UpdateChannel::Beta);
        assert_eq!(notice.manifest.version, "2026.9.5.0");
        assert_eq!(notice.manifest.url, asset_url);

        let closing = CancellationToken::new();
        let staged = stage_update_with_prefix(
            &base,
            &notice.manifest,
            &exe_path,
            &closing,
            OutputMode::Plain,
            notice.channel,
            &download_prefix,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&staged.staged_path).unwrap(), expected_binary);
        assert_eq!(asset_download_hits.load(Ordering::Acquire), 1);
        assert_eq!(relay_download_hits.load(Ordering::Acquire), 0);
        server.abort();
    }
}
