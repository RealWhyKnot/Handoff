use std::fmt::Write as _;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::dispatch::{Args, CapResult, Ctx, HandlerError, Router, for_display, handler};

use super::consent::require_risk_consent_showing;
use super::proc::{load_specs, string_arg};
use super::pwsh::{Echo, run_pwsh_echo, truncation_note};

const SCRIPT_CAP: usize = 64 * 1024;
const LIMIT: usize = 10;
const WINDOW: Duration = Duration::from_secs(60);
const PROMPT_CHARS: usize = 1200;
const PROMPT_LINES: usize = 25;

static HISTORY: LazyLock<Mutex<Vec<Instant>>> = LazyLock::new(|| Mutex::new(Vec::new()));

pub fn register(router: &mut Router) {
    for spec in load_specs(include_str!("specs/ps.json")) {
        router.register_spec(spec, handler(ps_exec));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Check,
    Take,
}

fn claim_slot(now: Instant, slot: Slot) -> Result<(), HandlerError> {
    let mut history = HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    history.retain(|when| now.saturating_duration_since(*when) < WINDOW);
    if history.len() >= LIMIT {
        return Err(HandlerError::plain(format!(
            "ps.exec: rate limit reached ({LIMIT} in last 1m0s)"
        )));
    }
    if slot == Slot::Take {
        history.push(now);
    }
    drop(history);
    Ok(())
}

pub fn exec_script(args: &Args) -> Result<String, HandlerError> {
    let script = string_arg(args, "script", "").trim().to_string();
    if script.is_empty() {
        return Err(HandlerError::plain("ps.exec: 'script' is required"));
    }
    if script.len() > SCRIPT_CAP {
        return Err(HandlerError::plain(format!(
            "ps.exec: script is {} bytes; cap is {}",
            script.len(),
            SCRIPT_CAP
        )));
    }
    Ok(script)
}

#[must_use]
pub fn consent_summary(script: &str) -> String {
    let shown = for_display(script, PROMPT_CHARS, PROMPT_LINES);
    let mut text = format!(
        "Runs this PowerShell script on this computer. It can read, change, or delete files \
         and start programs as the current user.

{}",
        shown.text
    );
    if shown.cut {
        let _ = write!(
            text,
            "

(Only the start is shown. The whole script is {} characters long.)",
            script.chars().count()
        );
    }
    text
}

async fn ps_exec(ctx: Ctx, args: Args) -> CapResult {
    let script = exec_script(&args)?;
    claim_slot(Instant::now(), Slot::Check)?;
    require_risk_consent_showing(&ctx, "ps.exec", &consent_summary(&script), Some(&script)).await?;
    claim_slot(Instant::now(), Slot::Take)?;
    match run_pwsh_echo(&ctx.cancel, &script, ctx.progress.clone(), Echo::Both).await {
        Ok(res) => {
            let mut out = json!({
                "exit_code": res.exit_code,
                "native_exit_code": res.native_exit_code,
                "stdout": String::from_utf8_lossy(&res.stdout),
                "stderr": String::from_utf8_lossy(&res.stderr),
                "truncated": res.stdout_truncated || res.stderr_truncated,
            });
            if let Some(note) = truncation_note(&res) {
                out["note"] = json!(note);
            }
            Ok(out)
        }
        Err(failed) => {
            let (res, mut failure) = *failed;
            if let Some(note) = truncation_note(&res) {
                failure.message = format!("{} ({note})", failure.message);
            }
            Err(failure.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::consent::testing::SessionGuard;
    use super::*;
    use crate::consent::{Decision, Prompt};
    use serde_json::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn args(value: Value) -> Args {
        serde_json::from_value(value).unwrap_or_default()
    }

    fn reset_history() {
        HISTORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn counting_prompt(allow: bool) -> (Prompt, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let prompt: Prompt = Arc::new(move |_, _| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(if allow {
                    crate::consent::Answer::ForGrant
                } else {
                    crate::consent::Answer::No
                })
            })
        });
        (prompt, calls)
    }

    fn recording_prompt() -> (Prompt, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let prompt: Prompt = Arc::new(move |_, req| {
            recorded.lock().unwrap().push(req.summary);
            Box::pin(async move { Ok(crate::consent::Answer::No) })
        });
        (prompt, seen)
    }

    #[tokio::test]
    async fn the_consent_prompt_shows_the_script() {
        let (prompt, seen) = recording_prompt();
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let _ = ps_exec(
            Ctx::default(),
            args(json!({"script": "Remove-Item C:\\temp\\x\n\u{202E}gpj.exe\u{7}"})),
        )
        .await;
        let summary = seen.lock().unwrap()[0].clone();
        assert!(summary.starts_with("Runs this PowerShell script on this computer."));
        assert!(
            summary.ends_with("\n\nRemove-Item C:\\temp\\x\ngpj.exe"),
            "{summary}"
        );
    }

    #[tokio::test]
    async fn the_whole_script_reaches_the_prompt() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let recorded = Arc::clone(&seen);
        let prompt: Prompt = Arc::new(move |_, req| {
            *recorded.lock().unwrap() = Some(req);
            Box::pin(async move { Ok(crate::consent::Answer::No) })
        });
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let script = format!(
            "Write-Output start\n{}Write-Output end",
            "Get-Date\n".repeat(3000)
        );
        let _ = ps_exec(Ctx::default(), args(json!({ "script": script }))).await;
        let req = seen.lock().unwrap().take().unwrap();
        assert!(req.summary.contains("Only the start is shown"));
        assert_eq!(req.detail.as_deref(), Some(script.as_str()));
        let parts = crate::consent::prompt_parts(&req);
        assert!(
            parts
                .detail
                .unwrap()
                .ends_with("Get-Date\nWrite-Output end")
        );
    }

    #[test]
    fn a_long_script_is_shortened_in_the_prompt() {
        let script = format!("Write-Output start\n{}", "Get-Date\n".repeat(400));
        let summary = consent_summary(&script);
        assert!(summary.contains("Write-Output start"));
        assert!(summary.lines().count() < PROMPT_LINES + 6, "{summary}");
        assert!(summary.ends_with(&format!(
            "(Only the start is shown. The whole script is {} characters long.)",
            script.chars().count()
        )));
        let one_line = consent_summary(&"x".repeat(5000));
        assert!(one_line.contains(&"x".repeat(PROMPT_CHARS)));
        assert!(!one_line.contains(&"x".repeat(PROMPT_CHARS + 1)));
        assert!(one_line.ends_with("The whole script is 5000 characters long.)"));
        assert!(!consent_summary("Get-Date").contains("Only the start"));
    }

    #[tokio::test]
    async fn a_forty_kilobyte_script_runs() {
        if !cfg!(windows) {
            return;
        }
        let (prompt, _calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let script = format!(
            "$pad = @'\n{}\n'@\n\"len=$($pad.Length)\"",
            "y".repeat(40 * 1024)
        );
        let res = ps_exec(Ctx::default(), args(json!({ "script": script })))
            .await
            .unwrap();
        assert_eq!(res["exit_code"], json!(0));
        assert_eq!(res["stdout"].as_str().unwrap().trim(), "len=40960");
        assert_eq!(res["truncated"], json!(false));
        assert!(res.get("note").is_none());
    }

    #[test]
    fn registers_ps_exec_as_risky() {
        let mut router = Router::new();
        register(&mut router);
        assert_eq!(router.kinds(), vec!["ps.exec"]);
        let spec = router.spec_for("ps.exec").unwrap();
        assert!(spec.risky);
        assert_eq!(spec.params[0].max_bytes, SCRIPT_CAP);
    }

    #[test]
    fn script_is_required_and_capped() {
        let err = exec_script(&args(json!({"script": "   "}))).unwrap_err();
        assert!(
            err.message.contains("'script' is required"),
            "{}",
            err.message
        );
        let err = exec_script(&args(json!({"script": "x".repeat(SCRIPT_CAP + 1)}))).unwrap_err();
        assert!(err.message.contains("cap is 65536"), "{}", err.message);
        assert_eq!(
            exec_script(&args(json!({"script": "  hi  "}))).unwrap(),
            "hi"
        );
    }

    #[tokio::test]
    async fn oversized_script_is_rejected_before_consent() {
        let (prompt, calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let out = ps_exec(
            Ctx::default(),
            args(json!({"script": "x".repeat(SCRIPT_CAP + 1)})),
        )
        .await
        .unwrap_err();
        assert!(out.message.contains("cap is 65536"), "{}", out.message);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn declined_consent_stops_before_running_anything() {
        let (prompt, calls) = counting_prompt(false);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let err = ps_exec(Ctx::default(), args(json!({"script": "Write-Output ok"})))
            .await
            .unwrap_err();
        assert_eq!(err.message, "the host declined this request");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            HISTORY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn the_eleventh_run_in_a_minute_is_refused() {
        let _guard = SessionGuard::new();
        reset_history();
        let now = Instant::now();
        for _ in 0..LIMIT {
            claim_slot(now, Slot::Check).unwrap();
            claim_slot(now, Slot::Take).unwrap();
        }
        let err = claim_slot(now, Slot::Take).unwrap_err();
        assert_eq!(err.message, "ps.exec: rate limit reached (10 in last 1m0s)");
        reset_history();
    }

    fn history_len() -> usize {
        HISTORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[tokio::test]
    async fn a_full_minute_refuses_before_asking() {
        let (prompt, calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        for _ in 0..LIMIT {
            claim_slot(Instant::now(), Slot::Take).unwrap();
        }
        let err = ps_exec(Ctx::default(), args(json!({"script": "Write-Output ok"})))
            .await
            .unwrap_err();
        assert_eq!(err.message, "ps.exec: rate limit reached (10 in last 1m0s)");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(history_len(), LIMIT);
        reset_history();
    }

    #[tokio::test]
    async fn ps_exec_uses_session_consent_and_reports_streams() {
        if !cfg!(windows) {
            return;
        }
        let (prompt, _calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let res = ps_exec(Ctx::default(), args(json!({"script": "Write-Output ok"})))
            .await
            .unwrap();
        assert_eq!(res["exit_code"], json!(0));
        assert_eq!(res["native_exit_code"], Value::Null);
        assert!(res["stdout"].as_str().unwrap().contains("ok"));
        assert_eq!(res["stderr"], json!(""));
        assert_eq!(history_len(), 1);
    }

    #[tokio::test]
    async fn a_failing_last_native_command_is_reported_without_failing_the_run() {
        if !cfg!(windows) {
            return;
        }
        let (prompt, _calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let script = "Write-Output pushed\ncmd.exe /c exit 1";
        let res = ps_exec(Ctx::default(), args(json!({ "script": script })))
            .await
            .unwrap();
        assert_eq!(res["exit_code"], json!(0));
        assert_eq!(res["native_exit_code"], json!(1));
        reset_history();
    }

    #[tokio::test]
    async fn back_to_back_timed_runs_reuse_the_first_answer() {
        let (prompt, calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let mut router = Router::new();
        register(&mut router);
        let run = || json!({"script": "Write-Output ok", "consent_minutes": 15});
        let first = router
            .dispatch(Ctx::default(), "ps.exec", args(run()))
            .await;
        let second = router
            .dispatch(Ctx::default(), "ps.exec", args(run()))
            .await;
        assert_eq!(first.consent, Decision::PromptAllowFor(15));
        assert_eq!(second.consent, Decision::GrantCached);
        assert_eq!(Decision::GrantCached.as_str(), "grant_cached");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        reset_history();
    }

    #[tokio::test]
    async fn a_failing_script_is_an_error_with_its_exit_code() {
        if !cfg!(windows) {
            return;
        }
        let (prompt, _calls) = counting_prompt(true);
        let _guard = SessionGuard::with_prompt(prompt);
        reset_history();
        let mut router = Router::new();
        register(&mut router);
        let out = router
            .dispatch(Ctx::default(), "ps.exec", args(json!({"script": "exit 3"})))
            .await;
        assert!(!out.ok);
        assert!(
            out.error.starts_with("powershell exited 3"),
            "{}",
            out.error
        );
        assert_eq!(out.detail.unwrap()["exit_code"], json!(3));
    }
}
