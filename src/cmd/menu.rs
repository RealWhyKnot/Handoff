use std::io::{BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread::JoinHandle;

use tokio_util::sync::CancellationToken;

use super::flags::{Options, SHARED, parse_options};
use super::new::new;
use super::pause::{pause_if_own_console, stdin_is_terminal};
use super::tunnel::tunnel;
use super::update::{manual_download_url, original_cli_args, update_with_status};
use super::version::print_version;
use crate::update_dialog::RestartImpact;
use crate::update_prompt::{
    OutputMode, PromptOutcome, StartupConfig, already_prompted_this_run, check_and_prompt,
    install_and_relaunch, should_skip_startup_check, stage_update,
};
use crate::util;

const MENU_ACTIVE: u8 = 0;
const MENU_LEAVING: u8 = 1;
const MENU_UPDATING: u8 = 2;

#[must_use]
pub fn menu(args: &[String]) -> i32 {
    if !stdin_is_terminal() {
        crate::errln!("handoff needs a terminal for the menu; run 'handoff new' to host a session");
        return 2;
    }

    let (shared_args, opts) = resolve_menu_options(args);
    let closing = CancellationToken::new();
    let menu_state = Arc::new(AtomicU8::new(MENU_ACTIVE));
    let mut update_thread = spawn_startup_check(&opts, &closing, &menu_state);

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    loop {
        print_menu();
        let choice = match read_choice(&mut reader) {
            Ok(Some(choice)) => choice,
            Ok(None) => {
                leave_menu(&menu_state, &closing, &mut update_thread);
                return 0;
            }
            Err(err) => {
                crate::errln!("could not read input: {err}");
                leave_menu(&menu_state, &closing, &mut update_thread);
                return 0;
            }
        };
        match choice.as_str() {
            "1" | "h" | "host" => {
                drop(reader);
                leave_menu(&menu_state, &closing, &mut update_thread);
                return new(args);
            }
            "2" | "t" | "tunnel" | "connect" => {
                leave_menu(&menu_state, &closing, &mut update_thread);
                return run_tunnel_prompt(&mut reader, args);
            }
            "3" | "u" | "update" => {
                drop(reader);
                leave_menu(&menu_state, &closing, &mut update_thread);
                let mut update_args = shared_args;
                update_args.push("--relaunch".to_string());
                let run = update_with_status(&update_args);
                if !run.relaunched {
                    pause_if_own_console();
                }
                return run.code;
            }
            "4" | "v" | "version" => {
                drop(reader);
                leave_menu(&menu_state, &closing, &mut update_thread);
                let code = print_version(&shared_args, crate::VERSION);
                pause_if_own_console();
                return code;
            }
            "5" | "q" | "quit" | "exit" => {
                leave_menu(&menu_state, &closing, &mut update_thread);
                return 0;
            }
            "" => {}
            _ => crate::outln!("not a valid choice; type a number from 1 to 5."),
        }
    }
}

fn extract_shared_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if !arg.starts_with('-') || arg == "-" || arg == "--" {
            index += 1;
            continue;
        }
        let trimmed = arg.trim_start_matches('-');
        let name = trimmed.split_once('=').map_or(trimmed, |(key, _)| key);
        if let Some(def) = SHARED.iter().find(|item| item.name == name) {
            out.push(arg.clone());
            if def.kind != super::flags::Kind::Bool
                && !trimmed.contains('=')
                && index + 1 < args.len()
            {
                index += 1;
                out.push(args[index].clone());
            }
        }
        index += 1;
    }
    out
}

fn resolve_menu_options(args: &[String]) -> (Vec<String>, Options) {
    let shared_args = extract_shared_args(args);
    if let Ok((opts, _)) = parse_options("menu", &shared_args, &[]) {
        return (shared_args, opts);
    }
    let mut fallback = Options::default();
    let _ = fallback.resolve(&util::env_var);
    (Vec::new(), fallback)
}

fn spawn_startup_check(
    opts: &Options,
    closing: &CancellationToken,
    menu_state: &Arc<AtomicU8>,
) -> Option<JoinHandle<()>> {
    if already_prompted_this_run()
        || should_skip_startup_check(crate::VERSION, opts.json, &util::env_var)
    {
        return None;
    }
    let relay = opts.relay.clone();
    let config_path = opts.config.clone();
    let json = opts.json;
    let closing = closing.clone();
    let menu_state = Arc::clone(menu_state);
    std::thread::Builder::new()
        .name("startup-update-check".to_string())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(run_menu_update_check(
                relay,
                config_path,
                json,
                closing,
                menu_state,
            ));
        })
        .ok()
}

async fn run_menu_update_check(
    relay: String,
    config_path: String,
    json: bool,
    closing: CancellationToken,
    menu_state: Arc<AtomicU8>,
) {
    let config = StartupConfig::for_session(
        relay.clone(),
        &config_path,
        json,
        RestartImpact::Idle,
        closing.clone(),
        OutputMode::Plain,
    );
    let PromptOutcome::UpdateNow(notice) = check_and_prompt(config).await else {
        return;
    };
    if menu_state
        .compare_exchange(
            MENU_ACTIVE,
            MENU_UPDATING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    let exe_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            let manual = manual_download_url(&relay);
            crate::errln!(
                "Update failed: couldn't resolve current executable: {err}. \
                 Download manually from {manual}"
            );
            menu_state.store(MENU_ACTIVE, Ordering::Release);
            return;
        }
    };
    let Ok(staged) = stage_update(
        &relay,
        &notice.manifest,
        &exe_path,
        &closing,
        OutputMode::Plain,
        notice.channel,
    )
    .await
    else {
        menu_state.store(MENU_ACTIVE, Ordering::Release);
        return;
    };
    let _ = std::io::stdout().flush();
    let args = original_cli_args();
    if install_and_relaunch(&staged, &relay, &args, OutputMode::Plain).is_err() {
        menu_state.store(MENU_ACTIVE, Ordering::Release);
        return;
    }
    std::process::exit(0);
}

fn leave_menu(
    menu_state: &AtomicU8,
    closing: &CancellationToken,
    update_thread: &mut Option<JoinHandle<()>>,
) {
    if menu_state
        .compare_exchange(
            MENU_ACTIVE,
            MENU_LEAVING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        closing.cancel();
        if let Some(handle) = update_thread.take() {
            let _ = handle.join();
        }
        return;
    }
    if menu_state.load(Ordering::Acquire) == MENU_UPDATING
        && let Some(handle) = update_thread.take()
    {
        crate::outln!("Finishing the update...");
        let _ = std::io::stdout().flush();
        let _ = handle.join();
    }
    closing.cancel();
    if let Some(handle) = update_thread.take() {
        let _ = handle.join();
    }
}

#[must_use]
pub fn menu_text() -> &'static str {
    concat!(
        "\nWhat would you like to do?\n",
        "  1) Host a session (let someone help me with this computer)\n",
        "  2) Connect to a tunnel (forward a port from someone else's computer)\n",
        "  3) Check for updates\n",
        "  4) Show version and file locations\n",
        "  5) Quit\n",
        "Choose [1-5]: "
    )
}

fn print_menu() {
    crate::out!("{}", menu_text());
    let _ = std::io::stdout().flush();
}

fn read_choice(reader: &mut dyn BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    let len = reader.read_line(&mut line)?;
    if len == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_lowercase()))
}

#[must_use]
pub fn parse_port_choice(input: &str) -> Option<u16> {
    match input.trim().parse::<i64>() {
        Ok(port) if port > 0 => u16::try_from(port).ok(),
        _ => None,
    }
}

fn run_tunnel_prompt(reader: &mut dyn BufRead, base_args: &[String]) -> i32 {
    crate::outln!();
    crate::outln!("Paste the connect token shown on the session page after the host");
    crate::outln!("approves the tunnel (looks like 'tk_AbCdEfGh').");
    crate::out!("Connect token: ");
    let _ = std::io::stdout().flush();
    let mut token_line = String::new();
    if let Err(err) = reader.read_line(&mut token_line) {
        crate::errln!("could not read token: {err}");
        return 0;
    }
    let token = token_line.trim().to_string();
    if token.is_empty() {
        crate::outln!("no token entered; aborting.");
        return 0;
    }

    let mut port: u16 = 47800;
    loop {
        crate::out!("Local port to bind on this computer [47800]: ");
        let _ = std::io::stdout().flush();
        let mut port_line = String::new();
        match reader.read_line(&mut port_line) {
            Ok(0) | Err(_) => {
                crate::errln!("could not read port: EOF");
                return 0;
            }
            Ok(_) => {}
        }
        let trimmed = port_line.trim();
        if trimmed.is_empty() {
            break;
        }
        match parse_port_choice(trimmed) {
            Some(chosen) => {
                port = chosen;
                break;
            }
            None => crate::outln!("port must be a whole number between 1 and 65535; try again."),
        }
    }

    let mut args = vec![token, "--local-port".to_string(), port.to_string()];
    args.extend_from_slice(base_args);
    tunnel(&args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn menu_lists_the_five_choices() {
        let text = menu_text();
        for needle in [
            "1) Host a session",
            "2) Connect to a tunnel",
            "3) Check for updates",
            "4) Show version",
            "5) Quit",
            "Choose [1-5]: ",
        ] {
            assert!(text.contains(needle), "{needle}");
        }
    }

    #[test]
    fn choices_are_trimmed_and_lowercased() {
        let mut input = Cursor::new(b"  HoSt \n".to_vec());
        assert_eq!(read_choice(&mut input).unwrap(), Some("host".to_string()));
        assert_eq!(read_choice(&mut input).unwrap(), None);
    }

    #[test]
    fn ports_must_be_whole_numbers_in_range() {
        assert_eq!(parse_port_choice("47800"), Some(47800));
        assert_eq!(parse_port_choice(" 80 "), Some(80));
        assert_eq!(parse_port_choice("0"), None);
        assert_eq!(parse_port_choice("65536"), None);
        assert_eq!(parse_port_choice("abc"), None);
    }

    #[test]
    fn blank_token_aborts_the_tunnel_prompt() {
        let mut input = Cursor::new(b"\n".to_vec());
        assert_eq!(run_tunnel_prompt(&mut input, &[]), 0);
    }

    #[test]
    fn menu_shared_args_preserve_relay_and_skip_new_only_flags() {
        let args: Vec<String> = [
            "--consent",
            "deny",
            "--relay",
            "https://relay.example",
            "--no-keep-awake",
            "--json",
        ]
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
        let (shared, opts) = resolve_menu_options(&args);
        assert_eq!(shared, vec!["--relay", "https://relay.example", "--json"]);
        assert_eq!(opts.relay, "https://relay.example");
        assert!(opts.json);
    }

    #[test]
    fn leave_menu_cancels_token_and_joins_background_thread() {
        let closing = CancellationToken::new();
        let menu_state = AtomicU8::new(MENU_ACTIVE);
        let child_token = closing.clone();
        let mut handle = Some(std::thread::spawn(move || {
            while !child_token.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }));
        leave_menu(&menu_state, &closing, &mut handle);
        assert!(closing.is_cancelled());
        assert_eq!(menu_state.load(Ordering::Acquire), MENU_LEAVING);
        assert!(handle.is_none());
    }
}
