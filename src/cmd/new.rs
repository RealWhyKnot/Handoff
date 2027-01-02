use std::io::IsTerminal;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::flags::{Def, FlagError, Options, Verbosity, parse_options};
use super::host::{self, Board, tag};
use super::keys::{ENDING, start_keyboard_control};
pub use super::new_jobs::Jobs;
pub use super::new_reconnect::ReconnectBackoff;
use super::new_reconnect::reconnect_bridge;
pub use super::new_reconnect::sleep_cancel;
use super::update::{manual_download_url, original_cli_args};
use crate::audit::Logger;
use crate::consent::{self};
use crate::console::{self, Tone, paint, plain_error};
use crate::dispatch::Router;
use crate::relay::{self, Bridge, RecvError};
use crate::update_dialog::RestartImpact;
use crate::update_prompt::{
    OutputMode, PromptOutcome, StagedUpdate, StartupConfig, already_prompted_this_run,
    check_and_prompt, install_and_relaunch, should_skip_startup_check, stage_update,
};
use crate::update_state::normalize_version;
use crate::{VERSION, capabilities, stayawake, supportlog, util};

const NEW_FLAGS: [Def; 2] = [
    Def::string(
        "consent",
        "ask: check with you before any change. deny: allow no changes at all",
        "ask",
    ),
    Def::boolean(
        "no-keep-awake",
        "let this computer go to sleep while the session is open",
    ),
];

const MINT_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(2);
pub(super) const STILL_TRYING_AFTER: usize = 3;

pub const ENDED: &str = "Session ended. The helper can't reach this computer any more.";
pub const LOST: &str = concat!(
    "The connection to the Handoff server dropped. ",
    "Handoff is reconnecting, so you don't need to do anything yet."
);
pub const STILL_TRYING: &str = concat!(
    "Still trying to reconnect. Check that this computer is online. ",
    "The helper's link will work again once Handoff is back."
);
pub const RECONNECTED: &str = "Reconnected. The helper can carry on with the same link.";

#[must_use]
pub fn new(args: &[String]) -> i32 {
    let (opts, parsed) = match parse_options("new", args, &NEW_FLAGS) {
        Ok(parsed_args) => parsed_args,
        Err(FlagError::Help) => return 2,
        Err(err) => {
            crate::errln!("{err}");
            return 2;
        }
    };
    let consent_mode = parsed.string("consent");
    let no_keep_awake = parsed.boolean("no-keep-awake");
    match consent_mode.as_str() {
        "ask" => {}
        "deny" => capabilities::deny_all_risky(),
        _ => {
            crate::errln!("--consent can only be ask or deny");
            return 2;
        }
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            crate::errln!("{err}");
            return 1;
        }
    };
    let mode = SessionMode {
        read_only: consent_mode == "deny",
        no_keep_awake,
    };
    let code = runtime.block_on(session(opts, mode));
    runtime.shutdown_timeout(Duration::from_secs(2));
    code
}

#[must_use]
pub fn short_sid(token: &str) -> String {
    token.get(..11).unwrap_or(token).to_string()
}

#[derive(Clone, Copy)]
struct Welcome {
    read_only: bool,
    keep_awake: bool,
    copied: bool,
}

#[derive(Clone, Copy)]
pub(super) struct SessionMode {
    pub(super) read_only: bool,
    pub(super) no_keep_awake: bool,
}

fn print_welcome(board: &Board, welcome: Welcome) {
    let Welcome {
        read_only,
        keep_awake,
        copied,
    } = welcome;
    crate::outln!();
    crate::outln!(
        "{}",
        paint(Tone::Bold, "Send this link to the person helping you:")
    );
    crate::outln!("   {}", paint(Tone::Cyan, board.link()));
    if copied {
        crate::outln!("The link is copied, so you can paste it straight into a message.");
    }
    crate::outln!();
    if read_only {
        crate::outln!(
            "This session can only look. The helper can't change anything on this computer."
        );
    } else {
        crate::outln!("If the helper wants to change something, Handoff will ask you first.");
    }
    if keep_awake {
        crate::outln!("This computer will stay awake until the session ends.");
    }
    crate::outln!("Type q and press Enter to end the session, or ? for other options.");
    crate::outln!();
}

fn open_audit_log(dir: &str) -> Option<Arc<Logger>> {
    match Logger::new_in_dir(dir) {
        Ok(logger) => Some(Arc::new(logger)),
        Err(err) => {
            tracing::info!("audit log unavailable: {err}");
            console::eline(&format!(
                "Handoff can't keep a record of this session: {}",
                plain_error(&err.to_string())
            ));
            None
        }
    }
}

fn print_paths(relay_base: &str, log: Option<&Logger>) {
    let log_path = supportlog::path().map_or_default(|path| path.display().to_string());
    crate::outln!("Server:          {relay_base}");
    crate::outln!("Support log:     {log_path}");
    if let Some(log) = log {
        crate::outln!("Activity record: {}", log.dir().display());
    }
}

async fn stop_jobs(jobs: &Jobs) {
    jobs.cancel_all();
    let drain_until = tokio::time::Instant::now() + SHUTDOWN_DRAIN;
    while jobs.active_count() > 0 && tokio::time::Instant::now() < drain_until {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn stop_on_ctrl_c(root: CancellationToken) {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::info!("shutdown requested by signal");
            crate::outln!();
            console::line(ENDING);
            root.cancel();
        }
    });
}

pub(super) async fn session(opts: Options, mode: SessionMode) -> i32 {
    let SessionMode {
        read_only,
        no_keep_awake,
    } = mode;
    console::init();
    let relay_base = opts.relay.clone();
    tracing::info!("session start relay={} version={}", relay_base, VERSION);

    let root = CancellationToken::new();

    let log = open_audit_log(&opts.audit_dir);

    let mint = match tokio::time::timeout(MINT_TIMEOUT, relay::mint(&relay_base)).await {
        Ok(Ok(minted)) => minted,
        Ok(Err(err)) => return mint_failed(&relay_base, &err),
        Err(_) => return mint_failed(&relay_base, "it took too long to answer"),
    };
    let sid = short_sid(&mint.view_token);
    tracing::info!("mint ok sid={sid}");

    let board = Arc::new(Board::new(&mint.view_url, read_only));
    if opts.verbosity == Verbosity::Verbose {
        print_paths(&relay_base, log.as_deref());
    }
    let keep_awake = !no_keep_awake && opts.keep_awake;
    let copied = std::io::stdout().is_terminal() && host::copy_to_clipboard(board.link());
    tracing::info!("link copied={copied}");
    print_welcome(
        &board,
        Welcome {
            read_only,
            keep_awake,
            copied,
        },
    );

    stop_on_ctrl_c(root.clone());

    if keep_awake {
        stayawake::start(root.clone());
    }
    start_keyboard_control(root.clone(), log.clone(), Arc::clone(&board));

    let Some((bridge, router)) =
        connect_and_hello(&relay_base, &sid, &mint.write_token, &opts, &root, &board).await
    else {
        return 1;
    };

    let staged_update: Arc<Mutex<Option<StagedUpdate>>> = Arc::new(Mutex::new(None));
    let update_handle = spawn_session_update_check(&opts, &root, &staged_update);

    let jobs = Jobs::new(
        root.clone(),
        sid.clone(),
        router,
        bridge.clone(),
        log.clone(),
        Arc::clone(&board),
    );

    let mut backoff = ReconnectBackoff::new();
    while recv_iteration(&root, &sid, &bridge, &mut backoff, &jobs).await {}

    stop_jobs(&jobs).await;
    root.cancel();
    bridge.close().await;
    consent::set_observer(None);
    finish_session_shutdown(
        log.as_deref(),
        update_handle,
        &staged_update,
        &relay_base,
        &board,
    )
    .await
}

async fn finish_session_shutdown(
    log: Option<&Logger>,
    update_handle: Option<JoinHandle<()>>,
    staged_update: &Arc<Mutex<Option<StagedUpdate>>>,
    relay_base: &str,
    board: &Board,
) -> i32 {
    finish_session_shutdown_with(
        log,
        update_handle,
        staged_update,
        relay_base,
        board,
        |staged, relay, args| install_and_relaunch(staged, relay, args, OutputMode::Console),
    )
    .await
}

async fn finish_session_shutdown_with<Install>(
    log: Option<&Logger>,
    update_handle: Option<JoinHandle<()>>,
    staged_update: &Arc<Mutex<Option<StagedUpdate>>>,
    relay_base: &str,
    board: &Board,
    install: Install,
) -> i32
where
    Install: FnOnce(&StagedUpdate, &str, &[std::ffi::OsString]) -> Result<(), String>,
{
    if let Some(log) = log {
        log.close();
    }
    if let Some(handle) = update_handle {
        let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
    }
    let staged = staged_update.lock().ok().and_then(|mut guard| guard.take());
    let mut exit_code = 0;
    if let Some(staged) = staged {
        let args = original_cli_args();
        if install(&staged, relay_base, &args).is_ok() {
            return 0;
        }
        exit_code = 1;
    }
    console::line(&paint(Tone::Bold, ENDED));
    console::line(&host::exit_summary(board.stats(), board.elapsed()));
    exit_code
}

async fn connect_and_hello(
    relay_base: &str,
    sid: &str,
    write_token: &str,
    opts: &Options,
    root: &CancellationToken,
    board: &Arc<Board>,
) -> Option<(Bridge, Arc<Router>)> {
    let dial_cancel = root.child_token();
    let dialed = tokio::time::timeout(
        DIAL_TIMEOUT,
        Bridge::dial(relay_base, write_token, &dial_cancel),
    )
    .await;
    let bridge = match dialed {
        Ok(Ok(connected)) => connected,
        Ok(Err(err)) => {
            dial_failed(sid, &err);
            return None;
        }
        Err(_) => {
            dial_cancel.cancel();
            dial_failed(sid, "it took too long to answer");
            return None;
        }
    };
    tracing::info!("bridge connected sid={sid}");

    let mut router = Router::new();
    capabilities::register_all(&mut router, Some(bridge.clone()));
    let router = Arc::new(router);
    let kinds = router.kinds();
    let specs = router.specs();
    board.learn_labels(&specs);
    board.watch_consent();
    tracing::info!("capabilities registered count={}", kinds.len());

    let hostname = util::hostname();
    bridge.want_presence();
    if let Err(err) = bridge.send_hello(&hostname, VERSION, &kinds, &specs).await {
        tracing::info!("hello failed sid={sid}: {err}");
        console::eline(&format!(
            "Couldn't finish connecting to the Handoff server: {}. Try again in a moment.",
            plain_error(&err)
        ));
        consent::set_observer(None);
        bridge.close().await;
        return None;
    }
    tracing::info!("hello sent sid={sid} hostname={hostname}");
    bridge.start_heartbeat(root.clone());
    console::line("Connected. Waiting for the helper to open the link.");
    if opts.verbosity == Verbosity::Verbose {
        console::line(&format!("{} commands are available.", kinds.len()));
    }
    Some((bridge, router))
}

fn store_staged_update(
    root: &CancellationToken,
    slot: &Mutex<Option<StagedUpdate>>,
    staged: StagedUpdate,
) -> bool {
    if root.is_cancelled() {
        let _ = std::fs::remove_file(&staged.staged_path);
        return false;
    }
    let Ok(mut guard) = slot.lock() else {
        let _ = std::fs::remove_file(&staged.staged_path);
        return false;
    };
    if root.is_cancelled() {
        let _ = std::fs::remove_file(&staged.staged_path);
        return false;
    }
    *guard = Some(staged);
    true
}

fn spawn_session_update_check(
    opts: &Options,
    root: &CancellationToken,
    staged_update: &Arc<Mutex<Option<StagedUpdate>>>,
) -> Option<JoinHandle<()>> {
    if already_prompted_this_run() || should_skip_startup_check(VERSION, opts.json, &util::env_var)
    {
        return None;
    }
    let relay = opts.relay.clone();
    let config_path = opts.config.clone();
    let json = opts.json;
    let root = root.clone();
    let staged_update = Arc::clone(staged_update);
    Some(tokio::spawn(async move {
        let config = StartupConfig::for_session(
            relay.clone(),
            &config_path,
            json,
            RestartImpact::ActiveSession,
            root.clone(),
            OutputMode::Console,
        );
        let PromptOutcome::UpdateNow(notice) = check_and_prompt(config).await else {
            return;
        };
        let exe_path = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                let manual = manual_download_url(&relay);
                console::eline(&format!(
                    "Update failed: couldn't resolve current executable: {err}. \
                     Download manually from {manual}"
                ));
                return;
            }
        };
        let Ok(staged) = stage_update(
            &relay,
            &notice.manifest,
            &exe_path,
            &root,
            OutputMode::Console,
            notice.channel,
        )
        .await
        else {
            return;
        };
        if !store_staged_update(&root, &staged_update, staged) {
            return;
        }
        let version = normalize_version(&notice.manifest.version).to_owned();
        console::line(&format!(
            "Update {version} ready. Ending this session to install and restart..."
        ));
        root.cancel();
    }))
}

fn mint_failed(relay_base: &str, err: &str) -> i32 {
    tracing::info!("mint failed: {err}");
    console::eline(&format!(
        concat!(
            "Couldn't start a session. Handoff couldn't reach the server at {}: {}. ",
            "Check that this computer is online, then try again."
        ),
        relay_base,
        plain_error(err)
    ));
    1
}

fn dial_failed(sid: &str, err: &str) -> i32 {
    tracing::info!("bridge dial failed sid={sid}: {err}");
    console::eline(&format!(
        concat!(
            "Couldn't connect to the Handoff server: {}. ",
            "Check that this computer is online, then try again."
        ),
        plain_error(err)
    ));
    1
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    "unknown panic".to_string()
}

pub async fn recv_iteration(
    cancel: &CancellationToken,
    sid: &str,
    bridge: &Bridge,
    backoff: &mut ReconnectBackoff,
    jobs: &Jobs,
) -> bool {
    let step = AssertUnwindSafe(recv_step(cancel, sid, bridge, backoff, jobs)).catch_unwind();
    match step.await {
        Ok(keep_going) => keep_going,
        Err(payload) => {
            tracing::info!(
                "recv loop panic sid={sid}: {}",
                panic_text(payload.as_ref())
            );
            true
        }
    }
}

async fn recv_step(
    cancel: &CancellationToken,
    sid: &str,
    bridge: &Bridge,
    backoff: &mut ReconnectBackoff,
    jobs: &Jobs,
) -> bool {
    let cmd = match bridge.recv(cancel).await {
        Ok(cmd) => cmd,
        Err(err) => {
            if matches!(err, RecvError::Cancelled) || cancel.is_cancelled() {
                tracing::info!("recv ended sid={sid} err={err}");
                return false;
            }
            tracing::info!("recv ended sid={sid} err={err}; reconnecting");
            console::line(&paint(Tone::Yellow, LOST));
            jobs.stop_for_lost_connection();
            return reconnect_bridge(cancel, sid, bridge, backoff).await;
        }
    };
    backoff.reset();
    tracing::info!("command received sid={sid} id={} kind={}", cmd.id, cmd.kind);

    if cmd.kind == relay::PRESENCE_KIND {
        let viewers = cmd
            .extras
            .get("viewers")
            .and_then(serde_json::Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0);
        tracing::info!("presence sid={sid} viewers={viewers}");
        let generation = jobs.board.see_viewers(viewers);
        let board = Arc::clone(&jobs.board);
        tokio::spawn(async move {
            tokio::time::sleep(host::PRESENCE_SETTLE).await;
            if let Some(text) = board.settle_viewers(generation) {
                console::line(&text);
            }
        });
        return true;
    }
    if cmd.kind == "control.cancel" {
        let target = cmd
            .extras
            .get("target_id")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        if target.is_empty() {
            tracing::info!("cancel control missing target sid={sid} id={}", cmd.id);
            return true;
        }
        if jobs.cancel(&target) {
            match jobs.board.number_of(&target) {
                Some(num) => {
                    console::line(&format!("{}  The helper asked to stop this.", tag(num)));
                }
                None => console::line("The helper asked to stop a command."),
            }
            tracing::info!("command cancel requested sid={sid} id={target}");
        } else {
            tracing::info!("cancel target not active sid={sid} id={target}");
        }
        return true;
    }
    if capabilities::is_tunnel_frame_kind(&cmd.kind) {
        capabilities::enqueue_tunnel_frame(&cmd.kind, &cmd.extras);
        return true;
    }

    let _ = jobs.dispatch(cmd);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::host::Ending;
    use crate::cmd::new_jobs::audit_decision;
    use crate::cmd::new_progress::split_at_chars;
    use crate::cmd::new_progress::truncate_at_char;
    use crate::consent_policy::Decision;
    use crate::dispatch::handler;
    use serde_json::{Map, Value};

    #[test]
    fn audit_decision_follows_what_happened_to_this_command() {
        assert_eq!(
            audit_decision(Decision::GrantCached, Ending::Refused, true),
            Decision::PromptDeny
        );
        assert_eq!(
            audit_decision(Decision::PromptAllowOnce, Ending::Done, true),
            Decision::PromptAllowOnce
        );
        assert_eq!(
            audit_decision(Decision::PromptDeny, Ending::Stopped, true),
            Decision::PromptDeny
        );
        assert_eq!(
            audit_decision(Decision::GrantCached, Ending::Done, true),
            Decision::GrantCached
        );
        assert_eq!(
            audit_decision(Decision::PromptDeny, Ending::Done, false),
            Decision::NotRequired
        );
    }

    #[test]
    fn progress_pieces_split_on_char_boundaries() {
        assert_eq!(split_at_chars("ab\u{e9}cd", 3), vec!["ab", "\u{e9}c", "d"]);
        assert_eq!(split_at_chars("", 3), Vec::<&str>::new());
        let mut text = "ab\u{e9}".to_string();
        truncate_at_char(&mut text, 3);
        assert_eq!(text, "ab");
    }

    #[test]
    fn backoff_doubles_to_five_seconds_and_resets() {
        let mut backoff = ReconnectBackoff::new();
        let steps: Vec<u128> = (0..6).map(|_| backoff.next_delay().as_millis()).collect();
        assert_eq!(steps, vec![500, 1000, 2000, 4000, 5000, 5000]);
        backoff.reset();
        assert_eq!(backoff.next_delay().as_millis(), 500);
    }

    #[test]
    fn short_sid_keeps_the_first_eleven_characters() {
        assert_eq!(short_sid("n1_AbCdEfGhIjKl"), "n1_AbCdEfGh");
        assert_eq!(short_sid("short"), "short");
    }

    #[test]
    fn bad_consent_mode_is_a_usage_error() {
        let args: Vec<String> = ["--relay", "http://127.0.0.1:9", "--consent", "maybe"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(new(&args), 2);
    }

    #[test]
    fn unknown_flag_is_a_usage_error() {
        let args: Vec<String> = ["--bogus"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(new(&args), 2);
    }

    #[test]
    fn help_exits_with_two() {
        let args: Vec<String> = ["-h"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(new(&args), 2);
    }

    #[tokio::test]
    async fn sleep_cancel_returns_false_when_cancelled() {
        let token = CancellationToken::new();
        token.cancel();
        assert!(!sleep_cancel(&token, Duration::from_secs(30)).await);
        let fresh = CancellationToken::new();
        assert!(sleep_cancel(&fresh, Duration::from_millis(5)).await);
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_connection_stops_running_commands() {
        let mut router = Router::new();
        router.register(
            "test.wait",
            handler(|_, _| async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(Value::Null)
            }),
        );
        let bridge = Bridge::offline();
        let jobs = Jobs::new(
            CancellationToken::new(),
            "s_test".to_string(),
            Arc::new(router),
            bridge.clone(),
            None,
            Arc::new(Board::new("http://x/v/n1_a", false)),
        );
        let cmd = relay::Command {
            id: "c_waiting".to_string(),
            kind: "test.wait".to_string(),
            timeout_ms: 0,
            extras: Map::new(),
        };
        jobs.start(cmd, 1);
        assert_eq!(jobs.active_count(), 1);
        let session = CancellationToken::new();
        let stepping = tokio::spawn({
            let session = session.clone();
            let jobs = jobs.clone();
            async move {
                let mut backoff = ReconnectBackoff::new();
                recv_step(&session, "s_test", &bridge, &mut backoff, &jobs).await
            }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while jobs.active_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(jobs.active_count(), 0);
        session.cancel();
        assert!(!stepping.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_active_command_does_not_leak_board_running_or_stats() {
        let mut router = Router::new();
        router.register(
            "test.slow",
            handler(|ctx: crate::dispatch::Ctx, _| async move {
                ctx.cancel.cancelled().await;
                Err(crate::dispatch::HandlerError::plain("cancelled"))
            }),
        );
        let board = Arc::new(Board::new("http://x/v/n1_a", false));
        let jobs = Jobs::new(
            CancellationToken::new(),
            "s_test".to_string(),
            Arc::new(router),
            Bridge::offline(),
            None,
            Arc::clone(&board),
        );
        let first = relay::Command {
            id: "c_dup".to_string(),
            kind: "test.slow".to_string(),
            timeout_ms: 0,
            extras: Map::new(),
        };
        let duplicate = first.clone();

        assert!(jobs.dispatch(first));
        assert!(!jobs.dispatch(duplicate));

        assert_eq!(jobs.active_count(), 1);
        assert_eq!(board.running().len(), 1);
        assert_eq!(board.stats().run, 1);

        assert!(jobs.cancel("c_dup"));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while jobs.active_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(jobs.active_count(), 0);
        assert!(board.running().is_empty());
    }

    #[tokio::test]
    async fn finish_session_shutdown_returns_one_when_relaunch_fails() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let staged_path = dir.path().join("handoff.exe.new");
        let staged = Arc::new(Mutex::new(Some(StagedUpdate {
            exe_path: exe,
            staged_path,
            version: "2026.8.19.0".to_owned(),
        })));
        let board = Board::new("http://x/v/n1_a", false);
        let code = finish_session_shutdown_with(
            None,
            None,
            &staged,
            "https://handoff.whyknot.dev",
            &board,
            |_, _, _| Err("spawn failed".to_owned()),
        )
        .await;
        assert_eq!(code, 1);
    }

    #[test]
    fn store_staged_update_cleans_up_and_skips_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let staged_path = dir.path().join("handoff.exe.new");
        std::fs::write(&staged_path, b"new-bin").unwrap();

        let root = CancellationToken::new();
        root.cancel();
        let slot = Mutex::new(None);
        let stored = store_staged_update(
            &root,
            &slot,
            StagedUpdate {
                exe_path: exe,
                staged_path: staged_path.clone(),
                version: "2026.8.19.0".to_owned(),
            },
        );
        assert!(!stored);
        assert!(!staged_path.exists());
        assert!(slot.lock().unwrap().is_none());
    }
}
