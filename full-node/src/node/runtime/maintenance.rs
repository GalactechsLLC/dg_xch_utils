use dg_xch_stores::StoreError;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const RETRY: Duration = Duration::from_secs(30);
const DISK_FULL_RETRY: Duration = Duration::from_secs(30 * 60);
const BETWEEN_INDEXES: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::node) enum IndexAction {
    Build,
    Shed,
}

#[derive(Default)]
struct State {
    active: bool,
    completed: Option<IndexAction>,
    // A build that ran out of space must still allow an opted-in drop during catch-up.
    build_retry_at: Option<Instant>,
    shed_retry_at: Option<Instant>,
}

#[derive(Default)]
pub(in crate::node) struct IndexMaintenance {
    state: Mutex<State>,
}

pub(in crate::node) struct IndexJob {
    pub action: IndexAction,
    controller: Arc<IndexMaintenance>,
    finished: bool,
}

impl IndexMaintenance {
    pub fn schedule(self: &Arc<Self>, at_tip: bool, deep_behind: bool) -> Option<IndexJob> {
        self.schedule_at(at_tip, deep_behind, Instant::now())
    }

    fn schedule_at(
        self: &Arc<Self>,
        at_tip: bool,
        deep_behind: bool,
        now: Instant,
    ) -> Option<IndexJob> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (action, retry_at) = if at_tip {
            (IndexAction::Build, state.build_retry_at)
        } else if deep_behind {
            (IndexAction::Shed, state.shed_retry_at)
        } else {
            return None;
        };
        if state.active
            || state.completed == Some(action)
            || retry_at.is_some_and(|retry| now < retry)
        {
            return None;
        }
        state.active = true;
        Some(IndexJob {
            action,
            controller: self.clone(),
            finished: false,
        })
    }
}

impl IndexJob {
    pub fn finish(mut self, result: &Result<bool, StoreError>) -> Duration {
        let delay = match result {
            Ok(true) => Duration::ZERO,
            Ok(false) => BETWEEN_INDEXES,
            Err(error) if error.is_storage_full() => DISK_FULL_RETRY,
            Err(_) => RETRY,
        };
        self.release(delay);
        delay
    }

    fn release(&mut self, delay: Duration) {
        let mut state = self
            .controller
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = false;
        // A partial or cancelled job may have changed the catalog. Only a completed
        // action suppresses another pass in the same sync phase.
        state.completed = delay.is_zero().then_some(self.action);
        let retry_at = (!delay.is_zero()).then(|| Instant::now() + delay);
        match self.action {
            IndexAction::Build => state.build_retry_at = retry_at,
            IndexAction::Shed => state.shed_retry_at = retry_at,
        }
        self.finished = true;
    }
}

impl Drop for IndexJob {
    fn drop(&mut self) {
        if !self.finished {
            self.release(RETRY);
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/node/maintenance.rs"]
mod tests;
