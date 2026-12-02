use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use crate::consent::{Ledger, Prompt, Request};
use crate::dispatch::{Ctx, HandlerError};

static SESSION_LEDGER: LazyLock<Mutex<Arc<Ledger>>> =
    LazyLock::new(|| Mutex::new(Arc::new(Ledger::new(host_prompt()))));
static DENY_ALL_RISKY: AtomicBool = AtomicBool::new(false);

#[cfg(not(test))]
fn host_prompt() -> Prompt {
    crate::consent::system_prompt()
}

#[cfg(test)]
pub(crate) const NO_DIALOG_IN_TESTS: &str = "tests never show the approval dialog";

#[cfg(test)]
fn host_prompt() -> Prompt {
    Arc::new(|_, _| {
        Box::pin(async {
            Err(crate::consent::ConsentError::Other(
                NO_DIALOG_IN_TESTS.to_string(),
            ))
        })
    })
}

fn session() -> std::sync::MutexGuard<'static, Arc<Ledger>> {
    SESSION_LEDGER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn set_session_ledger(ledger: Arc<Ledger>) -> Arc<Ledger> {
    std::mem::replace(&mut *session(), ledger)
}

pub fn reset_risk_consent() {
    let ledger = Arc::new(Ledger::new(host_prompt()));
    if DENY_ALL_RISKY.load(Ordering::SeqCst) {
        ledger.deny_everything();
    }
    *session() = ledger;
}

#[must_use]
pub fn ledger() -> Arc<Ledger> {
    session().clone()
}

pub fn deny_all_risky() {
    DENY_ALL_RISKY.store(true, Ordering::SeqCst);
    ledger().deny_everything();
}

pub async fn require_risk_consent(
    ctx: &Ctx,
    kind: &str,
    summary: &str,
) -> Result<(), HandlerError> {
    require_risk_consent_showing(ctx, kind, summary, None).await
}

pub async fn require_risk_consent_showing(
    ctx: &Ctx,
    kind: &str,
    summary: &str,
    detail: Option<&str>,
) -> Result<(), HandlerError> {
    let (decision, result) = ledger()
        .require_pausing(
            &ctx.cancel,
            Request::for_kind(kind, summary)
                .asking(ctx.consent)
                .showing(detail),
            || ctx.consent_record.waiting(),
        )
        .await;
    ctx.consent_record.record(decision);
    result.map_err(|err| HandlerError::plain(err.to_string()))
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::consent::Prompt;

    static SERIAL: Mutex<()> = Mutex::new(());

    pub(crate) struct SessionGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl SessionGuard {
        pub(crate) fn new() -> SessionGuard {
            let lock = SERIAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            DENY_ALL_RISKY.store(false, Ordering::SeqCst);
            reset_risk_consent();
            SessionGuard { _lock: lock }
        }

        pub(crate) fn with_prompt(prompt: Prompt) -> SessionGuard {
            let guard = SessionGuard::new();
            set_session_ledger(Arc::new(Ledger::new(prompt)));
            guard
        }
    }

    impl Drop for SessionGuard {
        fn drop(&mut self) {
            DENY_ALL_RISKY.store(false, Ordering::SeqCst);
            reset_risk_consent();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::SessionGuard;
    use super::*;
    use crate::consent::{Decision, Prompt};
    use std::sync::atomic::AtomicUsize;

    fn allow_all() -> (Prompt, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let prompt: Prompt = Arc::new(move |_, _| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(crate::consent::Answer::ForGrant)
            })
        });
        (prompt, calls)
    }

    #[tokio::test]
    async fn each_command_keeps_its_own_decision() {
        let (prompt, calls) = allow_all();
        let _guard = SessionGuard::with_prompt(prompt);
        let first = Ctx::default();
        require_risk_consent(&first, "fs.write", "Writes a file.")
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let second = Ctx::default();
        require_risk_consent(&second, "fs.write", "Writes a file.")
            .await
            .unwrap();
        let ungated = Ctx::default();
        require_risk_consent(&ungated, "sys.info", "Reads info.")
            .await
            .unwrap();

        assert_eq!(
            first.consent_record.decision(),
            Decision::PromptAllowFor(15)
        );
        assert_eq!(second.consent_record.decision(), Decision::GrantCached);
        assert_eq!(ungated.consent_record.decision(), Decision::NotRequired);
        assert_eq!(*first.consent_record.subscribe_waiting().borrow(), 0);
    }

    #[tokio::test]
    async fn the_wait_for_an_answer_is_visible_to_the_command() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let released = Arc::new(Mutex::new(Some(released)));
        let prompt: Prompt = Arc::new(move |_, _| {
            let released = released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            Box::pin(async move {
                if let Some(released) = released {
                    let _ = released.await;
                }
                Ok(crate::consent::Answer::Once)
            })
        });
        let _guard = SessionGuard::with_prompt(prompt);
        let ctx = Ctx::default();
        let mut waiting = ctx.consent_record.subscribe_waiting();
        let asking = {
            let ctx = ctx.clone();
            tokio::spawn(async move { require_risk_consent(&ctx, "ps.exec", "Runs it.").await })
        };
        waiting.wait_for(|count| *count == 1).await.unwrap();
        release.send(()).unwrap();
        waiting.wait_for(|count| *count == 0).await.unwrap();
        asking.await.unwrap().unwrap();
        assert_eq!(ctx.consent_record.decision(), Decision::PromptAllowOnce);
    }

    #[tokio::test]
    async fn tests_without_a_prompt_are_refused_without_a_window() {
        let _guard = SessionGuard::new();
        let ctx = Ctx::default();
        let err = require_risk_consent(&ctx, "ps.exec", "Runs it.")
            .await
            .unwrap_err();
        assert_eq!(err.message, NO_DIALOG_IN_TESTS);
        assert_eq!(ctx.consent_record.decision(), Decision::PromptDeny);
    }

    #[tokio::test]
    async fn read_only_session_survives_capability_registration() {
        let (prompt, calls) = allow_all();
        let _guard = SessionGuard::with_prompt(prompt);
        deny_all_risky();
        super::super::register_all(&mut crate::dispatch::Router::new(), None);

        let cancel = Ctx::default();
        let err = require_risk_consent(&cancel, "fs.write", "Writes a file.")
            .await
            .unwrap_err();
        assert_eq!(err.message, "the host declined this request");
        let err = require_risk_consent(&cancel, "sys.screenshot", "Takes a picture.")
            .await
            .unwrap_err();
        assert_eq!(err.message, "the host declined this request");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(cancel.consent_record.decision(), Decision::PromptDeny);
    }
}
