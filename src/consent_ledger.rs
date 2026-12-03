use super::consent::Answer;
use super::consent::ConsentError;
use super::consent::DENY_BACKOFF;
use super::consent::PROMPT_CLOSE_WAIT;
use super::consent::PROMPT_TIMEOUT;
use super::consent::Prompt;
use super::consent::Request;
use super::consent::Step;
use super::consent::tell;
use super::consent_policy::Ask;
use super::consent_policy::Category;
use super::consent_policy::Decision;
use super::consent_policy::Term;
use super::consent_policy::category_for;
use super::consent_policy::term_for;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy)]
pub struct Grant {
    pub category: Category,
    pub granted_at: Instant,
    pub expires_at: Option<Instant>,
}

impl Grant {
    #[must_use]
    pub fn expires(&self) -> bool {
        self.expires_at.is_some()
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) grants: BTreeMap<Category, Grant>,
    pub(super) denied: BTreeMap<Category, Instant>,
    pub(super) asking: BTreeSet<Category>,
    pub(super) deny_all: bool,
    pub(super) offset: Duration,
}

impl State {
    fn now(&self) -> Instant {
        Instant::now() + self.offset
    }
}

pub struct Ledger {
    prompt: Prompt,
    timeout: Duration,
    state: Mutex<State>,
    notify: Notify,
}

struct AskGuard<'ledger> {
    ledger: &'ledger Ledger,
    category: Category,
    armed: bool,
}

impl Drop for AskGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut st) = self.ledger.state.lock() {
                st.asking.remove(&self.category);
            }
            self.ledger.notify.notify_waiters();
        }
    }
}

type Gate = (Decision, Result<(), ConsentError>);

fn step_for(picked: &Result<Option<Term>, ConsentError>) -> Step {
    match picked {
        Ok(Some(term)) => Step::Allowed(*term),
        Ok(None) | Err(ConsentError::Denied | ConsentError::AutoDeclined { .. }) => Step::Denied,
        Err(ConsentError::TimedOut) => Step::TimedOut,
        Err(ConsentError::Cancelled) => Step::Withdrawn,
        Err(ConsentError::Other(msg)) => Step::Failed(msg.clone()),
    }
}

fn gate_for(picked: Result<Option<Term>, ConsentError>) -> Gate {
    match picked {
        Err(err) => (Decision::PromptDeny, Err(err)),
        Ok(None) => (Decision::PromptDeny, Err(ConsentError::Denied)),
        Ok(Some(Term::Once)) => (Decision::PromptAllowOnce, Ok(())),
        Ok(Some(Term::Minutes(minutes))) => (Decision::PromptAllowFor(minutes), Ok(())),
        Ok(Some(Term::Session)) => (Decision::PromptAllow, Ok(())),
    }
}

impl Ledger {
    pub fn new(prompt: Prompt) -> Ledger {
        Ledger::with_timeout(prompt, PROMPT_TIMEOUT)
    }

    pub fn with_timeout(prompt: Prompt, timeout: Duration) -> Ledger {
        Ledger {
            prompt,
            timeout,
            state: Mutex::new(State::default()),
            notify: Notify::new(),
        }
    }

    pub fn prompt_timeout(&self) -> Duration {
        self.timeout
    }

    async fn ask(&self, cancel: &CancellationToken, req: &Request) -> Result<Answer, ConsentError> {
        let ask_cancel = cancel.child_token();
        let prompt = (self.prompt)(ask_cancel.clone(), req.clone());
        tokio::pin!(prompt);
        tokio::select! {
            answer = &mut prompt => answer,
            () = tokio::time::sleep(self.timeout) => {
                ask_cancel.cancel();
                let _ = tokio::time::timeout(PROMPT_CLOSE_WAIT, &mut prompt).await;
                Err(ConsentError::TimedOut)
            }
            () = cancel.cancelled() => {
                ask_cancel.cancel();
                let _ = tokio::time::timeout(PROMPT_CLOSE_WAIT, &mut prompt).await;
                Err(ConsentError::Cancelled)
            }
        }
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn deny_everything(&self) {
        self.lock().deny_all = true;
    }

    pub fn is_deny_everything(&self) -> bool {
        self.lock().deny_all
    }

    #[cfg(test)]
    pub fn advance(&self, by: Duration) {
        self.lock().offset += by;
    }

    fn record(&self, category: Category, picked: &Result<Option<Term>, ConsentError>) {
        let mut st = self.lock();
        st.asking.remove(&category);
        match picked {
            Ok(Some(Term::Once)) | Err(_) => {}
            Ok(Some(term)) => {
                let grant = new_grant(category, *term, st.now());
                st.grants.insert(category, grant);
            }
            Ok(None) => {
                let refused_at = st.now();
                st.denied.insert(category, refused_at);
            }
        }
    }

    pub async fn require(&self, cancel: &CancellationToken, req: Request) -> Gate {
        self.require_pausing(cancel, req, || ()).await
    }

    pub async fn require_pausing<Pause>(
        &self,
        cancel: &CancellationToken,
        mut req: Request,
        own_dialog: impl FnOnce() -> Pause,
    ) -> Gate {
        let category = match req.category {
            Some(known) => known,
            None => match category_for(&req.kind) {
                Some(found) => {
                    req.category = Some(found);
                    found
                }
                None => return (Decision::NotRequired, Ok(())),
            },
        };
        let term = term_for(category, req.ask);
        let needs = match req.ask {
            Ask::Minutes(_) => term.length(),
            _ => None,
        };

        loop {
            if cancel.is_cancelled() {
                return (Decision::PromptDeny, Err(ConsentError::Cancelled));
            }

            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let ask = {
                let mut st = self.lock();
                if st.deny_all {
                    return (Decision::PromptDeny, Err(ConsentError::Denied));
                }
                let now = st.now();
                if let Some(grant) = st.grants.get(&category).copied() {
                    match grant.expires_at {
                        Some(exp) if now >= exp => {
                            st.grants.remove(&category);
                        }
                        Some(exp) if needs.is_some_and(|asked| exp - grant.granted_at < asked) => {}
                        _ => return (Decision::GrantCached, Ok(())),
                    }
                }
                if let Some(refused_at) = st.denied.get(&category).copied() {
                    let until = refused_at + DENY_BACKOFF;
                    if now < until {
                        let declined = ConsentError::AutoDeclined {
                            ago: now - refused_at,
                            asks_again_in: until - now,
                        };
                        return (Decision::PromptDeny, Err(declined));
                    }
                    st.denied.remove(&category);
                }
                if st.asking.contains(&category) {
                    false
                } else {
                    st.asking.insert(category);
                    true
                }
            };

            if !ask {
                tokio::select! {
                    () = &mut notified => {}
                    () = cancel.cancelled() => {
                        return (Decision::PromptDeny, Err(ConsentError::Cancelled));
                    }
                }
                continue;
            }

            let mut guard = AskGuard {
                ledger: self,
                category,
                armed: true,
            };
            let paused = own_dialog();
            tell(&req, Step::Asking);
            let picked = self.ask(cancel, &req).await.map(|answer| match answer {
                Answer::No => None,
                Answer::Once => Some(Term::Once),
                Answer::ForGrant => Some(term),
            });
            drop(paused);
            tell(&req, step_for(&picked));
            self.record(category, &picked);
            guard.armed = false;
            self.notify.notify_waiters();

            return gate_for(picked);
        }
    }

    pub fn grants(&self) -> Vec<Grant> {
        let st = self.lock();
        let now = st.now();
        let mut out: Vec<Grant> = st
            .grants
            .values()
            .filter(|grant| match grant.expires_at {
                Some(exp) => now < exp,
                None => true,
            })
            .copied()
            .collect();
        drop(st);
        out.sort_by_key(|grant| grant.category.as_str());
        out
    }

    pub fn revoke_all(&self) -> usize {
        let mut st = self.lock();
        let count = st.grants.len();
        st.grants.clear();
        st.denied.clear();
        count
    }
}

#[must_use]
pub fn scope_text(category: Option<Category>) -> String {
    match category {
        Some(category) => term_for(category, Ask::Default).text(),
        None => Term::Session.text(),
    }
}

fn new_grant(category: Category, term: Term, now: Instant) -> Grant {
    Grant {
        category,
        granted_at: now,
        expires_at: term.length().map(|len| now + len),
    }
}
