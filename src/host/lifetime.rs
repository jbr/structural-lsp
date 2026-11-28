//! Admission and process reachability, independent of workspace/query locks.
use crate::lsp::handle::Stopper;
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use swansong::{Guard, Swansong};

#[derive(Clone)]
pub(crate) struct Lifetime {
    pub(super) song: Swansong,
    stopped: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    pub(super) publish_bound: Duration,
}

#[derive(Default)]
struct State {
    forced: bool,
    next: u64,
    children: BTreeMap<u64, Stopper>,
}

impl Lifetime {
    pub(crate) fn new() -> Self {
        Self::with_publish_bound(super::DEFAULT_PUBLISH_BOUND)
    }
    pub(crate) fn with_publish_bound(publish_bound: Duration) -> Self {
        Self {
            song: Swansong::new(),
            stopped: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(State::default())),
            publish_bound,
        }
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(crate) fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stopped)
    }
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Register before election or tool work. Closing admission takes this
    /// same lock, so completion cannot miss a participant about to start.
    pub(crate) fn admit(&self) -> Result<Guard> {
        let _state = self.lock();
        if self.stopped() {
            bail!("the host is shutting down");
        }
        Ok(self.song.guard())
    }

    /// Close admission and ask every registered child, starting or
    /// published, to begin its graceful exit at once. A server refuses new
    /// requests once its exit begins and fails those still pending at its
    /// teardown, so an admitted call waiting on a server returns an error
    /// within the grace instead of holding the shutdown open; the call's own
    /// local work still finishes under its guard (`docs/shutdown.md`).
    pub(crate) fn stop(&self) {
        let state = self.lock();
        self.stopped.store(true, Ordering::SeqCst);
        drop(self.song.shut_down());
        for stopper in state.children.values() {
            stopper.stop();
        }
    }

    pub(crate) fn force(&self) {
        let mut state = self.lock();
        self.stopped.store(true, Ordering::SeqCst);
        state.forced = true;
        drop(self.song.shut_down());
        for stopper in state.children.values() {
            stopper.force();
        }
    }

    pub(crate) fn register(&self, stopper: Stopper) -> Option<Registration> {
        let mut state = self.lock();
        if self.stopped() {
            if state.forced {
                stopper.force();
            } else {
                stopper.stop();
            }
            return None;
        }
        let id = state.next;
        state.next += 1;
        state.children.insert(id, stopper);
        Some(Registration {
            lifetime: self.clone(),
            id,
        })
    }
}

/// Kept by the launch, then the published server, through process teardown.
/// A stopped old instance cannot remove a replacement instance's capability.
pub(crate) struct Registration {
    lifetime: Lifetime,
    id: u64,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.lifetime.lock().children.remove(&self.id);
    }
}
