//! The shared host: one process's workspaces, and the agents interested in
//! each of them.
//!
//! One host serves both front ends. The MCP process owns a host, a default
//! workspace, and its child servers; the embedded consumer owns one host
//! shared by its agents, each with its own effective cwd. Independently
//! spawned MCP processes do not share anything.
//!
//! A workspace is shared by every caller naming the same canonical root, so
//! those callers share one set of language-server processes. Unrelated
//! projects get their own, and operations on them do not serialize against
//! each other: the map lock below is taken only to find or create a
//! workspace, never to run a query.

use crate::clock::{Clock, SystemClock};
use crate::config::{self, Config};
use crate::discovery::skip::IgnorePatterns;
use crate::lsp::server::LspServer;
use crate::lsp::server_log::{Prefixed, ServerLog};
use crate::operator::{Operator, Stderr};
use crate::workspace::{ServerSlot, SlotState, Workspace, canonical_root};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::time::{Duration, Instant};

/// The root a workspace is shared under, for a caller working in `cwd`.
///
/// The project root above the working directory, bounded by the VCS root
/// and taking the outermost marker in that span
/// (`crate::discovery::roots`). Two agents in sibling members of one cargo
/// workspace therefore key the same and share servers, where keying on the
/// working directory verbatim gave each its own — and each of those
/// indexed the whole workspace anyway
/// (`reference/server-root-discovery.md`).
///
/// A wrong key costs **sharing, not correctness**: what a caller is told
/// is filtered against the session's view, which is the working directory
/// and does not consult the key (`docs/discovery.md`).
pub fn workspace_key(cwd: &Path) -> PathBuf {
    canonical_root(&crate::discovery::roots::Ancestry::gather(cwd).root().path)
}

/// Which agent — or front end — a workspace binding belongs to. Agent start
/// and end arrive as these identifiers, so releasing one agent's interest
/// never releases another's.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(String);

impl AgentId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The MCP front end's own caller identity. One MCP process is one
    /// caller with one default workspace, exactly as an embedded agent is,
    /// so it registers through the same door.
    pub fn mcp() -> Self {
        Self("mcp".to_string())
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The host's shared lifetime: the shutdown manager every launch takes a
/// guard from, and the flag that says no launch may start.
///
/// Cloned into every entry, so a workspace acquired after a shutdown has
/// begun still reaches the same manager and gets the same answer. The flag is
/// the *claim* the sweep rests on: it is set before anything is stopped, and
/// a launcher checks it again under the workspace lock before publishing, so
/// a launcher publishing after the sweep would have had to see a clear flag
/// that no longer existed.
mod lifetime;
pub(crate) use lifetime::{Lifetime, Registration};

pub(crate) mod observation;

/// Maximum publication lock wait; this is not a shutdown grace timer.
pub const DEFAULT_PUBLISH_BOUND: Duration = Duration::from_secs(30);

/// One workspace and the agents interested in it.
///
/// The workspace sits behind its own lock, so a query holds only this
/// workspace — never the host — and two workspaces proceed independently. An
/// interested set that empties releases the workspace; a live [`Session`]
/// holds an `Arc` to this entry, so an operation already under way is never
/// cut short by a release.
///
/// The root and the slots are held out here, unlocked, so a launch can read
/// them and move a server's lifecycle without the workspace lock — which is
/// exactly what publication needs that lock for.
pub(crate) struct Entry {
    root: PathBuf,
    /// The workspace's compiled `ignore` patterns, held out here with the
    /// root so a launch hands them to the server it starts without the
    /// workspace lock (`docs/discovery.md`).
    ignore: IgnorePatterns,
    workspace: Mutex<Workspace>,
    interested: Mutex<BTreeSet<AgentId>>,
    /// The workspace's slots, copied so the launch and demand paths read
    /// and move lifecycle state without the workspace lock. The
    /// workspace's own list grows when `refresh` lays out new slots, and
    /// [`Entry::sync_slots`] copies the growth here — in the same
    /// workspace-lock critical section that produced it, so an index into
    /// one is an index into the other and a new slot is reachable by
    /// demand, not by the workspace lock alone.
    slots: Mutex<Vec<Arc<ServerSlot>>>,
    /// Shared with the host and every other entry: the shutdown manager, and
    /// the flag that stops launches.
    lifetime: Lifetime,
    /// The same clock the workspace's slots start their idle clocks on, and
    /// what the sweep reads (`docs/observation.md`).
    clock: Arc<dyn Clock>,
    /// How long a slot may sit without a strong signal before the sweep
    /// stops it: the workspace's `idle-eviction-secs`, or the default.
    /// Held here so the sweep's park arithmetic never needs the workspace
    /// lock.
    idle_eviction: Duration,
    /// Closes the workspace's observation source. The observer thread ends
    /// when its source ends, so this is eager teardown at release: a
    /// released workspace stops watching its tree at once rather than at
    /// its next event (`docs/observation.md`). `None` when no observer was
    /// spawned — the `Session::new` construction path has none.
    observer_stop: Mutex<Option<Arc<dyn observation::Stop>>>,
    /// Where this workspace's transitions are reported: the host's
    /// operator (`docs/operator.md`).
    operator: Arc<dyn Operator>,
    /// Where the stderr of every server launched here goes: the host's
    /// server log, held out here so a launch reaches it without the
    /// workspace lock (`docs/transport.md`).
    server_log: Arc<dyn ServerLog>,
    /// The environment the workspace's servers run in: the map of the
    /// binding that created the workspace, held out here with the root so
    /// a launch — and a restart — hands it to the server it starts without
    /// the workspace lock. Later bindings to the same root share it
    /// (`docs/ownership.md`).
    env: HashMap<OsString, OsString>,
    /// The languages already reported as present with no server
    /// is reported once per workspace however often evidence refreshes.
    unserved_reported: Mutex<BTreeSet<String>>,
}

impl Entry {
    /// An entry for a freshly built workspace, reporting what the build
    /// found for the operator — a configuration that does not load, a
    /// language nothing serves — before anything can start.
    pub(crate) fn new(
        workspace: Workspace,
        lifetime: Lifetime,
        clock: Arc<dyn Clock>,
        operator: Arc<dyn Operator>,
        server_log: Arc<dyn ServerLog>,
        env: HashMap<OsString, OsString>,
    ) -> Self {
        let root = workspace.root().to_path_buf();
        let ignore = workspace.ignore_patterns().clone();
        let idle_eviction = workspace.idle_eviction();
        let slots = Mutex::new(workspace.slots().to_vec());
        let entry = Self {
            root,
            ignore,
            workspace: Mutex::new(workspace),
            interested: Mutex::new(BTreeSet::new()),
            slots,
            lifetime,
            clock,
            idle_eviction,
            observer_stop: Mutex::new(None),
            operator,
            server_log,
            env,
            unserved_reported: Mutex::new(BTreeSet::new()),
        };
        entry.report_built();
        entry
    }

    /// The workspace lock, or `None` if it is still held when `bound` passes.
    ///
    /// `std::sync::Mutex` offers no timed acquisition, so this polls. Polling
    /// is the honest shape here rather than an accident: the thing being
    /// bounded is another thread's critical section, which we cannot be
    /// notified about.
    pub(crate) fn lock_within(&self, bound: Duration) -> Option<MutexGuard<'_, Workspace>> {
        let deadline = Instant::now() + bound;
        loop {
            match self.workspace.try_lock() {
                Ok(workspace) => return Some(workspace),
                // The workspace's own invariants are re-established by the next
                // sync, so poisoned is a state we ignore rather than fail on.
                Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => {}
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The workspace key this entry is shared under (`docs/discovery.md`).
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn admit(&self) -> Result<swansong::Guard> {
        self.lifetime.admit()
    }

    /// Lock the workspace for one operation. A panic while holding the lock
    /// poisons it, but the workspace's own invariants are re-established by
    /// the next `sync_owned`, so the poison is ignored rather than failing
    /// every later call.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Workspace> {
        self.workspace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn interested(&self) -> MutexGuard<'_, BTreeSet<AgentId>> {
        self.interested
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Grow this entry's copy of the workspace's slots to match. Called by
    /// the observer in the same workspace-lock critical section as the
    /// `refresh` that appended, so every index `refresh` returned names
    /// the same slot here — the copy the demand path reads without the
    /// workspace lock, and that a later bind's warm walks in full.
    pub(crate) fn sync_slots(&self, slots: &[Arc<ServerSlot>]) {
        *self.slots.lock().unwrap_or_else(PoisonError::into_inner) = slots.to_vec();
    }

    /// The entry's slots, copied out: enough for a `serving` routing
    /// decision, which reads names and languages and holds nothing.
    pub(crate) fn slots_snapshot(&self) -> Vec<Arc<ServerSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The slot at `index`. `None` only for an index invented rather than
    /// obtained from `serving` or from a `refresh` this entry was synced
    /// with.
    pub(crate) fn slot(&self, index: usize) -> Option<Arc<ServerSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(index)
            .cloned()
    }

    /// How long the observer may park before the sweep runs again, or
    /// `None` when nothing can expire — the next wake is a batch, however
    /// far off. Computed without the workspace lock: the interval rides on
    /// this entry and a slot's state and clock sit behind their own locks,
    /// so a long query never delays the park arithmetic.
    pub(crate) fn sweep_park(&self) -> Option<Duration> {
        let snapshot = self.slots_snapshot();
        let now = self.clock.now();
        let earliest = snapshot
            .iter()
            .filter(|slot| !matches!(slot.state(), SlotState::Cold))
            .filter_map(|slot| slot.last_use().checked_add(self.idle_eviction))
            .min()?;
        Some(earliest.saturating_duration_since(now))
    }

    /// Stop what the idle sweep has expired, and hand the stopped servers
    /// back so the caller drops them outside the workspace lock. The expiry
    /// pre-check runs without the workspace lock — a long query never
    /// delays the decision to look — and the stop itself takes the lock
    /// once, as any workspace mutation does.
    pub(crate) fn sweep_due(&self) -> Vec<LspServer> {
        let snapshot = self.slots_snapshot();
        let now = self.clock.now();
        let due = snapshot.iter().any(|slot| {
            !matches!(slot.state(), SlotState::Cold)
                && now.saturating_duration_since(slot.last_use()) >= self.idle_eviction
        });
        if !due {
            return Vec::new();
        }
        let mut workspace = self.lock();
        workspace.evict_idle(now)
    }

    /// Close this workspace's observation source; the observer thread ends
    /// when its source ends. Idempotent — the handle is taken on first use.
    pub(crate) fn stop_observation(&self) {
        if let Some(stop) = self
            .observer_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            stop.stop();
        }
    }

    /// Start watching this workspace's tree: the observation thread
    /// that reduces every batch to an evidence refresh and runs the
    /// idle sweep (`docs/observation.md`). The thread holds only a
    /// [`Weak`] to this entry, so a released workspace is not kept
    /// alive by its watcher, and the stop handle ends the watching at
    /// once on release rather than at the tree's next event. Called
    /// once, when the workspace is created — by the host for an
    /// agent's binding, and by a standalone session alike, so a
    /// workspace is observed whichever way it was reached.
    pub(crate) fn observe(
        self: &Arc<Self>,
        evidence: Arc<observation::Pending>,
        watched: Arc<observation::Pending>,
        factory: &observation::SourceFactory,
    ) {
        let (source, stop) = factory(evidence, watched);
        *self
            .observer_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(stop);
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("structural-observation".to_string())
            .spawn(move || observation::observe(&weak, source));
    }
}

/// Electing a launcher, walking a plan's ladder, and publishing what
/// initializes — the rest of [`Entry`]'s behaviour.
mod launch;

/// The events an entry reports to the operator (`docs/operator.md`).
mod report;

/// Binding an agent to a workspace, releasing it, and binding it again
/// elsewhere for one call (`docs/ownership.md`).
mod binding;
pub(crate) use binding::Rebind;

impl Drop for Entry {
    /// A workspace that no registry and no session holds is gone: close its
    /// observation source, so its watcher and its thread end now rather
    /// than at the tree's next event (`docs/observation.md`). The servers
    /// die with the workspace itself — dropping them is what reaps their
    /// children.
    fn drop(&mut self) {
        self.stop_observation();
    }
}

/// The process's workspaces, keyed by canonical root.
///
/// A workspace's configuration is a function of its canonical root — the
/// `structural.toml` there, or what the embedder's [`config::Source`]
/// answers for it — so the canonical root also determines the effective
/// server configuration and is a sufficient key. It grows a configuration
/// component when a configuration can differ between callers on one root.
pub struct Host {
    workspaces: Mutex<BTreeMap<PathBuf, Arc<Entry>>>,
    /// Workspaces released from `workspaces` that a [`Session`] may still
    /// hold. Weak, so a release never extends a workspace's life; kept so
    /// [`Host::shutdown`] can stop servers that outlived their agents'
    /// interest — otherwise those children would live until the holding
    /// session happened to drop, which in a long-lived host may be never.
    released: Mutex<Vec<Weak<Entry>>>,
    completion: Mutex<()>,
    /// The host's own lifetime, cloned into every entry it hands out.
    lifetime: Lifetime,
    /// The clock residency runs on: cloned into every entry, so the whole
    /// host advances together in tests (`crate::clock`).
    clock: Arc<dyn Clock>,
    /// Where each workspace's events come from. A factory, not a source:
    /// every workspace gets its own. The default is the platform watcher;
    /// tests install a synthetic source and drive it
    /// (`docs/observation.md`).
    source_factory: Mutex<observation::SourceFactory>,
    /// Where every workspace's transitions are reported
    /// (`docs/operator.md`). Cloned into each entry; [`Stderr`] unless
    /// the host was built [`with_operator`](Host::with_operator).
    operator: Arc<dyn Operator>,
    /// Where the stderr of every server the host launches goes
    /// (`docs/transport.md`). Cloned into each entry; [`Prefixed`] unless
    /// the host was built [`with_server_log`](Host::with_server_log).
    server_log: Arc<dyn ServerLog>,
    /// Where each new workspace's configuration comes from: the
    /// `structural.toml` at its root, unless the host was built
    /// [`with_config_source`](Host::with_config_source).
    config_source: config::Source,
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

impl Host {
    pub fn new() -> Self {
        Self::with_publish_bound(DEFAULT_PUBLISH_BOUND)
    }

    /// A host whose launches give up on a busy workspace after `publish_bound`
    /// and stop what they started, rather than waiting for a lock a wedged
    /// query may hold indefinitely.
    pub fn with_publish_bound(publish_bound: Duration) -> Self {
        Self {
            workspaces: Mutex::new(BTreeMap::new()),
            released: Mutex::new(Vec::new()),
            completion: Mutex::new(()),
            lifetime: Lifetime::with_publish_bound(publish_bound),
            clock: Arc::new(SystemClock),
            source_factory: Mutex::new(observation::default_source_factory()),
            operator: Arc::new(Stderr),
            server_log: Arc::new(Prefixed),
            config_source: config::from_file(),
        }
    }

    /// Report this host's transitions — a server that would not start, a
    /// fallback, a language nothing serves, a server released, a watch
    /// lost — to `operator` instead of stderr (`docs/operator.md`). Set
    /// before any agent binds: every workspace takes the operator the host
    /// has when the workspace is created.
    pub fn with_operator(mut self, operator: Arc<dyn Operator>) -> Self {
        self.operator = operator;
        self
    }

    /// Send the lines every language server writes to its stderr to `log`,
    /// each with the server's name and its workspace root, instead of
    /// writing them to this process's stderr (`docs/transport.md`). Not
    /// the operator: these are the servers' own lines, as many as they
    /// print. Set before any agent binds: a workspace takes the log the
    /// host has when the workspace is created.
    pub fn with_server_log(mut self, log: Arc<dyn ServerLog>) -> Self {
        self.server_log = log;
        self
    }

    /// Take each workspace's configuration from `source`, called with the
    /// workspace's canonical root, instead of reading `structural.toml`
    /// there (`docs/servers.md`). For an embedder whose own configuration
    /// carries structural's: it returns a typed [`Config`], and a root it
    /// has nothing for answers [`Config::default`] — the built-ins — or
    /// [`Config::load`] to defer to the file. Set before any agent binds:
    /// a workspace reads its configuration once, when it is created.
    pub fn with_config_source(
        mut self,
        source: impl Fn(&Path) -> Result<Config> + Send + Sync + 'static,
    ) -> Self {
        self.config_source = Arc::new(source);
        self
    }

    /// A host whose workspaces are observed through `factory` instead of
    /// the platform watcher. For tests: a synthetic source the test drives
    /// exercises the same path a kernel watcher would, with no timing of
    /// its own (`src/host/tests/observation.rs`).
    #[cfg(test)]
    pub(crate) fn with_observation(
        factory: observation::SourceFactory,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let mut host = Self::with_publish_bound(DEFAULT_PUBLISH_BOUND);
        host.source_factory = Mutex::new(factory);
        host.clock = clock;
        host
    }

    /// Close admission and start every server's graceful exit without waiting:
    /// each is sent `shutdown` and killed when its grace window ends. An admitted
    /// call's server requests fail by the end of that window, and its local
    /// work — a rename's writes — finishes. Use `wait_shutdown` to reclaim servers, and
    /// `force_shutdown` from another thread to skip what is left of the grace.
    pub fn request_shutdown(&self) {
        self.lifetime.stop();
    }

    /// Interrupt server work without taking any workspace/query lock.
    /// Does not kill the caller or interrupt its local filesystem writes.
    pub fn force_shutdown(&self) {
        self.lifetime.force();
    }

    pub fn is_shutting_down(&self) -> bool {
        self.lifetime.stopped()
    }

    /// Wait for admitted work and cleanup. Concurrent waiters share the same
    /// completed cleanup; force remains independently callable throughout.
    /// A caller holding a raw workspace guard must release it before waiting.
    pub fn wait_shutdown(&self) {
        self.request_shutdown();
        let _completion = self
            .completion
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.lifetime.song.shut_down().block();
        let entries: Vec<Arc<Entry>> = {
            let mut workspaces = self.lock();
            let live = std::mem::take(&mut *workspaces).into_values();
            let detached: Vec<_> = self
                .detached()
                .drain(..)
                .filter_map(|weak| weak.upgrade())
                .collect();
            live.chain(detached).collect()
        };
        // Every child was asked to stop when admission closed, so their grace
        // windows already run side by side; taking every server out before
        // dropping any keeps one workspace's joins from delaying the next
        // workspace's lock.
        let stopped: Vec<_> = entries
            .iter()
            .flat_map(|entry| entry.lock().take_all())
            .collect();
        drop(stopped);
    }

    /// Convenience soft request plus completion wait.
    pub fn shutdown(&self) {
        self.wait_shutdown();
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<PathBuf, Arc<Entry>>> {
        self.workspaces
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn detached(&self) -> MutexGuard<'_, Vec<Weak<Entry>>> {
        self.released.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;
