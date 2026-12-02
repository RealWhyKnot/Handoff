use std::ffi::OsString;
use std::future::Future;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use tokio_util::sync::CancellationToken;

use crate::cmd::pause::stdin_is_terminal;
use crate::cmd::update::{
    JUST_UPDATED_ENV, NO_UPDATE_CHECK_ENV, VersionCheck, VersionManifest, check_version,
    fetch_manifest_quick, manual_download_url, part_exe_path, replace_executable, spawn_relaunched,
    stage_verified_download, staged_exe_path,
};
use crate::console;
use crate::update_dialog::{RestartImpact, UpdateDecision, ask};
use crate::update_state::{UpdateStateStore, normalize_version};
use crate::util;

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
pub enum PromptOutcome {
    Skipped,
    UpToDate,
    FetchFailed,
    SkippedVersionNoticed,
    NonInteractiveNoticed,
    Cancelled,
    Later,
    SkipSaved,
    UpdateNow(VersionManifest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub exe_path: PathBuf,
    pub staged_path: PathBuf,
    pub version: String,
}

pub async fn check_and_prompt(config: StartupConfig) -> PromptOutcome {
    if should_skip_startup_check(&config.current, config.json, &util::env_var) {
        return PromptOutcome::Skipped;
    }
    let manifest_url = format!("{}/dl/handoff-version.json", config.relay);
    let outcome = check_and_prompt_with(config, || async move {
        fetch_manifest_quick(&manifest_url).await
    })
    .await;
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
        UpdateDecision::UpdateNow => PromptOutcome::UpdateNow(manifest),
    }
}

pub async fn stage_update(
    relay: &str,
    manifest: &VersionManifest,
    exe_path: &Path,
    closing: &CancellationToken,
    output: OutputMode,
) -> Result<StagedUpdate, String> {
    stage_update_with(relay, manifest, exe_path, closing, output, || {
        stage_verified_download(relay, manifest, exe_path)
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
        let res = stage_update_with(
            "https://handoff.whyknot.dev",
            &manifest,
            &exe,
            &closing,
            OutputMode::Plain,
            || async { Err("checksum mismatch".to_owned()) },
        )
        .await;
        assert!(res.is_err());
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
}
