use super::host::{self, Board, Ending, tag};
use super::new_progress::PROGRESS_DRAIN;
use super::new_progress::progress_forwarder;
use super::summary::summarize_result;
use crate::audit::{self, Logger};
use crate::consent::{Decision, category_for};
use crate::console::{self, human_duration, plain_error};
use crate::dispatch::{CommandConsent, Ctx, Outcome, Router};
use crate::relay::{Bridge, Command, Delivery};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Jobs {
    root: CancellationToken,
    sid: String,
    router: Arc<Router>,
    bridge: Bridge,
    audit: Option<Arc<Logger>>,
    active: Arc<Mutex<HashMap<String, CancellationToken>>>,
    audit_fail_once: Arc<Once>,
    pub(super) board: Arc<Board>,
}

struct ActiveGuard {
    active: Arc<Mutex<HashMap<String, CancellationToken>>>,
    id: String,
    token: CancellationToken,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
        self.token.cancel();
    }
}

fn start_timer(
    timeout_ms: i64,
    token: &CancellationToken,
    timed_out: &Arc<AtomicBool>,
    waiting: watch::Receiver<usize>,
) -> Option<tokio::task::JoinHandle<()>> {
    (timeout_ms > 0).then(|| {
        let token = token.clone();
        let timed_out = Arc::clone(timed_out);
        let budget = Duration::from_millis(u64::try_from(timeout_ms).unwrap_or(u64::MAX));
        tokio::spawn(async move {
            run_execution_clock(budget, waiting).await;
            timed_out.store(true, Ordering::SeqCst);
            token.cancel();
        })
    })
}

async fn run_execution_clock(budget: Duration, mut waiting: watch::Receiver<usize>) {
    let mut left = budget;
    loop {
        if waiting.wait_for(|count| *count == 0).await.is_err() {
            tokio::time::sleep(left).await;
            return;
        }
        let started = tokio::time::Instant::now();
        tokio::select! {
            () = tokio::time::sleep(left) => return,
            Ok(_) = waiting.wait_for(|count| *count > 0) => {
                left = left.saturating_sub(started.elapsed());
            }
        }
    }
}

impl Jobs {
    pub fn new(
        root: CancellationToken,
        sid: String,
        router: Arc<Router>,
        bridge: Bridge,
        audit: Option<Arc<Logger>>,
        board: Arc<Board>,
    ) -> Jobs {
        Jobs {
            root,
            sid,
            router,
            bridge,
            audit,
            active: Arc::new(Mutex::new(HashMap::new())),
            audit_fail_once: Arc::new(Once::new()),
            board,
        }
    }

    fn active(&self) -> std::sync::MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn start(&self, cmd: Command, num: usize) {
        let token = self.register(&cmd.id);
        let jobs = self.clone();
        tokio::spawn(async move {
            jobs.run(&cmd, num, token).await;
        });
    }

    fn register(&self, id: &str) -> CancellationToken {
        let token = self.root.child_token();
        self.active().insert(id.to_string(), token.clone());
        token
    }

    async fn run(
        &self,
        cmd: &Command,
        num: usize,
        token: CancellationToken,
    ) -> (Outcome, Ending, String) {
        let _guard = ActiveGuard {
            active: Arc::clone(&self.active),
            id: cmd.id.clone(),
            token: token.clone(),
        };

        let timed_out = Arc::new(AtomicBool::new(false));
        let consent = CommandConsent::default();
        let timer = start_timer(
            cmd.timeout_ms,
            &token,
            &timed_out,
            consent.subscribe_waiting(),
        );

        let (progress, mut forwarder) = progress_forwarder(self.bridge.clone(), cmd.id.clone());
        let mut out = self
            .router
            .dispatch(
                Ctx::new(token.clone())
                    .with_progress(progress)
                    .with_consent_record(consent),
                &cmd.kind,
                cmd.extras.clone(),
            )
            .await;
        if let Some(timer) = timer {
            timer.abort();
        }
        if tokio::time::timeout(PROGRESS_DRAIN, &mut forwarder)
            .await
            .is_err()
        {
            forwarder.abort();
        }
        let stopped = token.is_cancelled() && !out.ok;
        let why_stopped = if stopped {
            self.why_stopped(&mut out, cmd.timeout_ms, timed_out.load(Ordering::SeqCst))
        } else {
            String::new()
        };

        let ending = host::ending_for(&out, stopped);
        self.board.finish(&cmd.id, ending);
        let detail = match ending {
            Ending::Stopped => why_stopped,
            Ending::Refused => String::new(),
            _ => summarize_result(&out),
        };
        console::lines(&host::result_lines(
            num,
            &out,
            ending,
            self.board.read_only(),
            &detail,
            console::body_width(),
        ));

        self.write_audit(cmd, &out, ending);
        self.deliver(cmd, &out, num).await;
        (out, ending, detail)
    }

    #[must_use]
    fn why_stopped(&self, out: &mut Outcome, timeout_ms: i64, timed_out: bool) -> String {
        if timed_out {
            out.error = "command timed out".to_string();
            format!(
                "It ran longer than the {} it was given.",
                human_duration(Duration::from_millis(
                    u64::try_from(timeout_ms).unwrap_or(0)
                ))
            )
        } else {
            out.error = "command cancelled".to_string();
            if self.root.is_cancelled() {
                "The session was ending.".to_string()
            } else {
                "The helper stopped it.".to_string()
            }
        }
    }

    async fn deliver(&self, cmd: &Command, out: &Outcome, num: usize) {
        match self.bridge.send_command_result_or_queue(&cmd.id, out).await {
            Ok(Delivery::Sent) => tracing::info!(
                "command result sent sid={} id={} ok={} elapsed_ms={}",
                self.sid,
                cmd.id,
                out.ok,
                out.elapsed_ms
            ),
            Ok(Delivery::Queued) => {
                tracing::info!("command result queued sid={} id={}", self.sid, cmd.id);
                console::line(&format!(
                    "{}  The connection dropped before this result was sent. Handoff will send it when it reconnects, but the helper may need to run the command again.",
                    tag(num)
                ));
            }
            Err(err) => {
                tracing::info!("send result failed sid={} id={}: {err}", self.sid, cmd.id);
                console::line(&format!(
                    "{}  Handoff couldn't send this result to the helper: {}",
                    tag(num),
                    plain_error(&err)
                ));
            }
        }
    }

    #[must_use]
    pub fn cancel(&self, id: &str) -> bool {
        let token = self.active().get(id).cloned();
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cancel_all(&self) {
        let tokens: Vec<CancellationToken> = self.active().values().cloned().collect();
        for token in tokens {
            token.cancel();
        }
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active().len()
    }

    fn write_audit(&self, cmd: &Command, out: &Outcome, ending: Ending) {
        let Some(log) = &self.audit else {
            return;
        };
        let decision = audit_decision(out.consent, ending, category_for(&cmd.kind).is_some());
        let result = match ending {
            Ending::Refused => "denied",
            Ending::Done => "ok",
            _ => "err",
        };
        let entry = audit::Entry {
            sid: self.sid.clone(),
            cap: cmd.kind.clone(),
            args: audit::trim_args(&cmd.extras),
            consent: decision.as_str().to_string(),
            consent_scope: category_for(&cmd.kind).map_or_default(|c| c.as_str().to_string()),
            result: result.to_string(),
            elapsed_ms: out.elapsed_ms,
            detail: out.error.clone(),
            ..audit::Entry::default()
        };
        if let Err(err) = log.write(entry) {
            self.audit_fail_once.call_once(|| {
                tracing::info!("audit write failed sid={}: {err}", self.sid);
                console::eline(&format!(
                    "Handoff stopped keeping a record of this session: {}",
                    plain_error(&err.to_string())
                ));
            });
        }
    }
}

pub(super) fn audit_decision(decision: Decision, ending: Ending, gated: bool) -> Decision {
    match ending {
        _ if !gated => Decision::NotRequired,
        Ending::Refused => Decision::PromptDeny,
        _ => decision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::consent::require_risk_consent;
    use crate::capabilities::consent::testing::SessionGuard;
    use crate::consent::{Answer, Prompt};
    use crate::dispatch::handler;
    use serde_json::{Map, Value};

    fn jobs_with(router: Router) -> Jobs {
        Jobs::new(
            CancellationToken::new(),
            "s_test".to_string(),
            Arc::new(router),
            Bridge::offline(),
            None,
            Arc::new(Board::new("http://x/v/n1_a", false)),
        )
    }

    fn command(id: &str, timeout_ms: i64) -> Command {
        Command {
            id: id.to_string(),
            kind: "ps.exec".to_string(),
            timeout_ms,
            extras: Map::new(),
        }
    }

    fn answer_after(wait: Duration) -> Prompt {
        Arc::new(move |_, _| {
            Box::pin(async move {
                tokio::time::sleep(wait).await;
                Ok(Answer::Once)
            })
        })
    }

    fn approved_then_runs_for(run_for: Duration) -> Router {
        let mut router = Router::new();
        router.register(
            "ps.exec",
            handler(move |ctx: Ctx, _| async move {
                require_risk_consent(&ctx, "ps.exec", "Runs a script.").await?;
                tokio::time::sleep(run_for).await;
                Ok(Value::String("done".to_string()))
            }),
        );
        router
    }

    #[tokio::test(start_paused = true)]
    async fn the_clock_stops_while_waiting_for_an_answer() {
        let record = CommandConsent::default();
        let started = tokio::time::Instant::now();
        let clock = tokio::spawn(run_execution_clock(
            Duration::from_secs(10),
            record.subscribe_waiting(),
        ));
        tokio::time::sleep(Duration::from_secs(4)).await;
        let asking = record.waiting();
        tokio::time::sleep(Duration::from_secs(100)).await;
        drop(asking);
        clock.await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(110));
    }

    #[tokio::test(start_paused = true)]
    async fn time_spent_on_the_approval_does_not_count_against_the_timeout() {
        let _guard = SessionGuard::with_prompt(answer_after(Duration::from_secs(90)));
        let jobs = jobs_with(approved_then_runs_for(Duration::from_secs(20)));
        let cmd = command("c_slow_answer", 30_000);
        let token = jobs.register(&cmd.id);
        let (out, ending, _) = jobs.run(&cmd, 1, token).await;
        assert!(out.ok, "{}", out.error);
        assert_eq!(ending, Ending::Done);
        assert_eq!(out.consent, Decision::PromptAllowOnce);
        assert_eq!(jobs.active_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn running_past_the_timeout_still_stops_the_command() {
        let _guard = SessionGuard::with_prompt(answer_after(Duration::from_secs(90)));
        let jobs = jobs_with(approved_then_runs_for(Duration::from_secs(40)));
        let cmd = command("c_slow_run", 30_000);
        let token = jobs.register(&cmd.id);
        let started = tokio::time::Instant::now();
        let (out, ending, detail) = jobs.run(&cmd, 1, token).await;
        assert_eq!(out.error, "command timed out");
        assert_eq!(ending, Ending::Stopped);
        assert_eq!(detail, "It ran longer than the 30 s it was given.");
        assert!(started.elapsed() >= Duration::from_secs(120));
    }
}
