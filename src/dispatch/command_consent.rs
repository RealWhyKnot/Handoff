use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::watch;

use crate::consent::Decision;

#[derive(Clone)]
pub struct CommandConsent {
    shared: Arc<Shared>,
}

struct Shared {
    waiting: watch::Sender<usize>,
    decision: Mutex<Decision>,
}

pub struct ConsentWait {
    shared: Arc<Shared>,
}

impl Default for CommandConsent {
    fn default() -> Self {
        CommandConsent {
            shared: Arc::new(Shared {
                waiting: watch::Sender::new(0),
                decision: Mutex::new(Decision::NotRequired),
            }),
        }
    }
}

impl CommandConsent {
    #[must_use]
    pub fn waiting(&self) -> ConsentWait {
        self.shared.waiting.send_modify(|count| *count += 1);
        ConsentWait {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn record(&self, decision: Decision) {
        *self
            .shared
            .decision
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = decision;
    }

    #[must_use]
    pub fn decision(&self) -> Decision {
        *self
            .shared
            .decision
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn subscribe_waiting(&self) -> watch::Receiver<usize> {
        self.shared.waiting.subscribe()
    }
}

impl Drop for ConsentWait {
    fn drop(&mut self) {
        self.shared
            .waiting
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_are_counted_while_held() {
        let record = CommandConsent::default();
        let watcher = record.subscribe_waiting();
        assert_eq!(*watcher.borrow(), 0);
        let first = record.waiting();
        let second = record.waiting();
        assert_eq!(*watcher.borrow(), 2);
        drop(first);
        assert_eq!(*watcher.borrow(), 1);
        drop(second);
        assert_eq!(*watcher.borrow(), 0);
    }

    #[test]
    fn the_decision_is_shared_between_clones() {
        let record = CommandConsent::default();
        assert_eq!(record.decision(), Decision::NotRequired);
        let copy = record.clone();
        copy.record(Decision::PromptAllowOnce);
        assert_eq!(record.decision(), Decision::PromptAllowOnce);
    }
}
