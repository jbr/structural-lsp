//! One server connection's settings: its caps and timers, and what it
//! needs before any caller exists.

use super::*;
use crate::lsp::server_log::ServerLogging;

/// Capacities and timers for one server connection — each cap bounds a
/// count, not a size; see the module docs — and the two things the
/// connection needs before any caller exists: what to answer
/// `workspace/configuration` with, and where the server's stderr goes.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Messages queued for the owner: server frames, the writer's reports
    /// and callers' doorbells. The reader blocks when it is full.
    pub inbound_cap: usize,
    /// Commands queued by callers for the owner. Callers are refused when it
    /// is full; nothing the server sends counts against it.
    pub command_cap: usize,
    /// Frames queued for the writer thread.
    pub writer_cap: usize,
    /// Admitted operations (requests and readiness waits) not yet finished.
    pub pending_cap: usize,
    /// Progress tokens open at once. A server past this is treated as broken.
    pub progress_token_cap: usize,
    /// Whether `window/workDoneProgress/create` alone counts as outstanding
    /// work, as it does for every server that begins the work it reserved a
    /// token for. `false` for a server that reserves a token and never
    /// reports through it, which would otherwise never be idle
    /// (docs/servers.md).
    pub progress_create_is_work: bool,
    /// Diagnostic event log entries retained; oldest are dropped first.
    pub event_cap: usize,
    /// The inactivity backstop for requests and notifications.
    pub backstop: Duration,
    /// Silence, with work pending, before a liveness probe is sent. One
    /// probe is outstanding at a time; the next follows another silence.
    pub probe_after: Duration,
    /// How long a graceful `shutdown`/`exit` may take before the child is
    /// killed regardless. A few seconds: the owner's own exit waits on it,
    /// and a killed server loses only what it had not written down
    /// (`docs/shutdown.md`).
    pub shutdown_grace: Duration,
    /// What to answer a server's `workspace/configuration` request with,
    /// one copy per requested item. `Null` is "no opinion", which hands the
    /// server its own defaults.
    ///
    /// Not a bound. It belongs to the connection because the answer must be ready when the request
    /// arrives, which is before any caller is involved: deno 2.9.6 asks
    /// during startup and serves **nothing at all** for the rest of the
    /// session when the answer is `null` (docs/servers.md).
    pub configuration: Value,
    /// Where the lines the server writes to its stderr go, and the server
    /// and workspace they are attributed to. Not a bound either: the pipe
    /// is read whatever the sink does, so a server never blocks on a full
    /// stderr (docs/transport.md).
    pub log: ServerLogging,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            inbound_cap: 1024,
            command_cap: 256,
            writer_cap: 64,
            pending_cap: 256,
            progress_token_cap: 4096,
            progress_create_is_work: true,
            event_cap: 2000,
            backstop: Duration::from_secs(90),
            probe_after: Duration::from_secs(20),
            shutdown_grace: Duration::from_secs(2),
            configuration: Value::Null,
            log: ServerLogging::default(),
        }
    }
}
