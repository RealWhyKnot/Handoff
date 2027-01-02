use super::host::{self, Board, Ending, tag};
use super::new_progress::PROGRESS_DRAIN;
use super::new_progress::progress_forwarder;
use super::summary::{describe_args, summarize_result};
use crate::audit::{self, Logger};
use crate::consent::{Decision, category_for};
use crate::console::{self, human_duration, plain_error};
use crate::dispatch::{CommandConsent, Ctx, Outcome, Router};
use crate::relay::{Bridge, Command, Delivery};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

static NEXT_JOB_INSTANCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct Jobs {
    root: CancellationToken,
    sid: String,
    router: Arc<Router>,
    bridge: Bridge,
    audit: Option<Arc<Logger>>,
    active: Arc<Mutex<HashMap<String, Running>>>,
    audit_fail_once: Arc<Once>,
    pub(super) board: Arc<Board>,
}

#[derive(Clone)]
struct Running {
    instance: u64,
    token: CancellationToken,
    connection_lost: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
enum StopCause {
    TimedOut,
    ConnectionLost,
    SessionEnding,
    Helper,
}

const CONNECTION_LOST: &str =
    "The connection to the Handoff server dropped, so Handoff stopped it.";

struct ActiveGuard {
    active: Arc<Mutex<HashMap<String, Running>>>,
    id: String,
    instance: u64,
    token: CancellationToken,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active
            .get(&self.id)
            .is_some_and(|entry| entry.instance == self.instance)
        {
            active.remove(&self.id);
        }
        drop(active);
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

    fn active(&self) -> std::sync::MutexGuard<'_, HashMap<String, Running>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn dispatch(&self, cmd: Command) -> bool {
        self.try_start(cmd, |claimed| {
            let view = describe_args(&claimed.extras);
            let num = self.board.begin(&claimed.id, &claimed.kind);
            tracing::info!(
                "command number sid={} id={} num={num}",
                self.sid,
                claimed.id
            );
            let label = self.board.label(&claimed.kind);
            console::lines(&host::command_lines(
                num,
                label.as_deref(),
                &claimed.kind,
                &view,
                console::body_width(),
            ));
            num
        })
    }

    pub fn try_start(&self, cmd: Command, on_claim: impl FnOnce(&Command) -> usize) -> bool {
        let Some(running) = self.try_register(&cmd.id) else {
            tracing::warn!(
                "ignoring duplicate active command sid={} id={}",
                self.sid,
                cmd.id
            );
            return false;
        };
        let num = on_claim(&cmd);
        let jobs = self.clone();
        tokio::spawn(async move {
            jobs.run(&cmd, num, running).await;
        });
        true
    }

    #[cfg(test)]
    pub fn start(&self, cmd: Command, num: usize) {
        let _ = self.try_start(cmd, |_| num);
    }

    fn try_register(&self, id: &str) -> Option<Running> {
        let mut active = self.active();
        if active.contains_key(id) {
            return None;
        }
        let running = Running {
            instance: NEXT_JOB_INSTANCE.fetch_add(1, Ordering::Relaxed),
            token: self.root.child_token(),
            connection_lost: Arc::new(AtomicBool::new(false)),
        };
        active.insert(id.to_string(), running.clone());
        drop(active);
        Some(running)
    }

    #[cfg(test)]
    fn register(&self, id: &str) -> Running {
        self.try_register(id)
            .expect("test command id should not already be active")
    }

    async fn run(&self, cmd: &Command, num: usize, running: Running) -> (Outcome, Ending, String) {
        let token = running.token.clone();
        let _guard = ActiveGuard {
            active: Arc::clone(&self.active),
            id: cmd.id.clone(),
            instance: running.instance,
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
        let connection_lost = running.connection_lost.load(Ordering::SeqCst);
        let why_stopped = if stopped {
            let cause = self.stop_cause(&timed_out, connection_lost);
            why_stopped(&mut out, cmd.timeout_ms, cause)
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
        if connection_lost {
            tracing::info!(
                "result not sent sid={} id={}: the server dropped the command with the connection",
                self.sid,
                cmd.id
            );
        } else {
            self.deliver(cmd, &out, num).await;
        }
        (out, ending, detail)
    }

    fn stop_cause(&self, timed_out: &AtomicBool, connection_lost: bool) -> StopCause {
        if timed_out.load(Ordering::SeqCst) {
            StopCause::TimedOut
        } else if connection_lost {
            StopCause::ConnectionLost
        } else if self.root.is_cancelled() {
            StopCause::SessionEnding
        } else {
            StopCause::Helper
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
                    concat!(
                        "{}  The connection dropped before this result was sent. ",
                        "Handoff will send it when it reconnects, ",
                        "but the helper may need to run the command again."
                    ),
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
        let token = self.active().get(id).map(|running| running.token.clone());
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cancel_all(&self) {
        let tokens: Vec<CancellationToken> = self
            .active()
            .values()
            .map(|running| running.token.clone())
            .collect();
        for token in tokens {
            token.cancel();
        }
    }

    pub fn stop_for_lost_connection(&self) {
        let running: Vec<Running> = self.active().values().cloned().collect();
        if running.is_empty() {
            return;
        }
        tracing::info!(
            "stopping {} command(s) after the connection dropped sid={}",
            running.len(),
            self.sid
        );
        for job in running {
            job.connection_lost.store(true, Ordering::SeqCst);
            job.token.cancel();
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
            consent_scope: category_for(&cmd.kind)
                .map_or_default(|category| category.as_str().to_string()),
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

fn why_stopped(out: &mut Outcome, timeout_ms: i64, cause: StopCause) -> String {
    if let StopCause::TimedOut = cause {
        out.error = "command timed out".to_string();
        return format!(
            "It ran longer than the {} it was given.",
            human_duration(Duration::from_millis(
                u64::try_from(timeout_ms).unwrap_or(0)
            ))
        );
    }
    out.error = "command cancelled".to_string();
    match cause {
        StopCause::ConnectionLost => CONNECTION_LOST.to_string(),
        StopCause::SessionEnding => "The session was ending.".to_string(),
        StopCause::TimedOut | StopCause::Helper => "The helper stopped it.".to_string(),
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
    use crate::consent::{Answer, ConsentError, Prompt};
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

    fn held_open() -> (Prompt, watch::Receiver<Option<CancellationToken>>) {
        let (asked, seen) = watch::channel(None);
        let prompt: Prompt = Arc::new(move |cancel: CancellationToken, _| {
            asked.send_replace(Some(cancel.clone()));
            Box::pin(async move {
                cancel.cancelled().await;
                Err(ConsentError::Cancelled)
            })
        });
        (prompt, seen)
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
        let running = jobs.register(&cmd.id);
        let (out, ending, _) = jobs.run(&cmd, 1, running).await;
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
        let running = jobs.register(&cmd.id);
        let started = tokio::time::Instant::now();
        let (out, ending, detail) = jobs.run(&cmd, 1, running).await;
        assert_eq!(out.error, "command timed out");
        assert_eq!(ending, Ending::Stopped);
        assert_eq!(detail, "It ran longer than the 30 s it was given.");
        assert!(started.elapsed() >= Duration::from_secs(120));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_behind_another_dialog_counts_against_the_timeout() {
        let _guard = SessionGuard::with_prompt(answer_after(Duration::from_secs(90)));
        let jobs = jobs_with(approved_then_runs_for(Duration::from_secs(40)));
        let first = command("c_first", 100_000);
        let second = command("c_second", 100_000);
        let first_running = jobs.register(&first.id);
        let second_running = jobs.register(&second.id);
        let started = tokio::time::Instant::now();
        let first_job = tokio::spawn({
            let jobs = jobs.clone();
            async move { jobs.run(&first, 1, first_running).await }
        });
        let second_job = tokio::spawn({
            let jobs = jobs.clone();
            async move {
                let (out, ending, detail) = jobs.run(&second, 2, second_running).await;
                (out, ending, detail, started.elapsed())
            }
        });
        let (first_out, first_ending, _) = first_job.await.unwrap();
        assert!(first_out.ok, "{}", first_out.error);
        assert_eq!(first_ending, Ending::Done);
        let (out, ending, detail, stopped_after) = second_job.await.unwrap();
        assert_eq!(out.error, "command timed out");
        assert_eq!(ending, Ending::Stopped);
        assert_eq!(detail, "It ran longer than the 1 min 40 s it was given.");
        assert_eq!(stopped_after, Duration::from_secs(190));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_connection_withdraws_the_question_and_stops_the_command() {
        let (prompt, mut asked) = held_open();
        let _guard = SessionGuard::with_prompt(prompt);
        let jobs = jobs_with(approved_then_runs_for(Duration::from_secs(1)));
        let cmd = command("c_lost", 60_000);
        let running = jobs.register(&cmd.id);
        let job = tokio::spawn({
            let jobs = jobs.clone();
            async move { jobs.run(&cmd, 1, running).await }
        });
        let question = asked.wait_for(Option::is_some).await.unwrap().clone();
        jobs.stop_for_lost_connection();
        let (out, ending, detail) = job.await.unwrap();
        assert_eq!(out.error, "command cancelled");
        assert_eq!(ending, Ending::Stopped);
        assert_eq!(detail, CONNECTION_LOST);
        assert!(question.unwrap().is_cancelled());
        assert_eq!(jobs.active_count(), 0);
        assert_eq!(jobs.bridge.pending_results().await, 0);
    }

    #[test]
    fn each_stop_explains_why() {
        let mut out = Outcome::default();
        assert_eq!(
            why_stopped(&mut out, 30_000, StopCause::TimedOut),
            "It ran longer than the 30 s it was given."
        );
        assert_eq!(out.error, "command timed out");
        assert_eq!(
            why_stopped(&mut out, 30_000, StopCause::ConnectionLost),
            CONNECTION_LOST
        );
        assert_eq!(out.error, "command cancelled");
        assert_eq!(
            why_stopped(&mut out, 30_000, StopCause::SessionEnding),
            "The session was ending."
        );
        assert_eq!(
            why_stopped(&mut out, 30_000, StopCause::Helper),
            "The helper stopped it."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_active_command_id_does_not_orphan_running_job() {
        let mut router = Router::new();
        router.register(
            "test.slow",
            handler(|ctx: Ctx, _| async move {
                ctx.cancel.cancelled().await;
                Err(crate::dispatch::HandlerError::plain("cancelled"))
            }),
        );
        router.register(
            "test.fast",
            handler(|_, _| async move { Ok(Value::String("fast".to_string())) }),
        );
        let jobs = jobs_with(router);
        let slow = Command {
            id: "c_dup".to_string(),
            kind: "test.slow".to_string(),
            timeout_ms: 0,
            extras: Map::new(),
        };
        let fast = Command {
            id: "c_dup".to_string(),
            kind: "test.fast".to_string(),
            timeout_ms: 0,
            extras: Map::new(),
        };
        jobs.start(slow, 1);
        assert_eq!(jobs.active_count(), 1);
        jobs.start(fast, 2);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(jobs.active_count(), 1);
        assert!(jobs.cancel("c_dup"));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while jobs.active_count() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(jobs.active_count(), 0);
    }
}
