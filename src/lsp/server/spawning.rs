//! Starting a server: spawning its process, and the `initialize` handshake
//! that makes it an [`LspServer`] (`docs/servers.md`).

use super::census::Census;
use super::{LspServer, path_uri};
use crate::discovery::skip::IgnorePatterns;
use crate::lsp::adapter::{Adapter, merge_options};
use crate::lsp::handle::{ServerHandle, Settings, Stopper};
use crate::lsp::positions::Encoding;
use crate::lsp::server_log::{ServerLog, ServerLogging};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A server process that has been started but has not answered `initialize`.
///
/// The handshake is the slow part — minutes for rust-analyzer on a large
/// project — and a host has to be able to stop the process while it is inside
/// it, which it cannot do through a handle it does not hold yet. That is what
/// [`Spawning::stopper`] is for.
///
/// It owns the child's handle, so dropping it — or an `Err` from
/// [`Spawning::initialize`] — stops and reaps the child before returning.
/// A launch has no other cleanup on its failure paths (docs/shutdown.md).
pub struct Spawning {
    adapter: Arc<dyn Adapter>,
    root: PathBuf,
    ignore: IgnorePatterns,
    handle: ServerHandle,
    census: Census,
}

impl Spawning {
    /// Enough to stop this child without owning it.
    pub fn stopper(&self) -> Stopper {
        self.handle.stopper()
    }

    pub fn name(&self) -> &str {
        self.adapter.name()
    }

    /// Finish the handshake and take ownership of the connection.
    pub fn initialize(self) -> Result<LspServer> {
        let Self {
            adapter,
            root,
            ignore,
            handle,
            census,
        } = self;
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "structural", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": path_uri(&root)?,
            "rootPath": root.to_string_lossy(),
            "workspaceFolders": [{ "uri": path_uri(&root)?, "name": "workspace" }],
            "trace": "off",
            "initializationOptions": initialization_options(adapter.as_ref(), &root, &census),
            "capabilities": adapter.client_capabilities(),
        });
        let result = handle
            .request("initialize", params)
            .with_context(|| format!("initializing {}", adapter.name()))?;
        let server_info = result.get("serverInfo").cloned();
        let encoding = match result
            .pointer("/capabilities/positionEncoding")
            .and_then(Value::as_str)
        {
            None | Some("utf-16") => Encoding::Utf16,
            Some("utf-8") => Encoding::Utf8,
            Some(other) => bail!(
                "{} negotiated the `{other}` position encoding, which this client does not \
                 convert (offered: {})",
                adapter.name(),
                adapter.position_encodings().join(", ")
            ),
        };
        let capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
        handle.notify("initialized", json!({}))?;

        Ok(LspServer {
            adapter,
            root,
            ignore,
            handle: Some(handle),
            server_info,
            encoding,
            capabilities,
            opened: HashMap::new(),
            census,
            registration: None,
            answered: false,
        })
    }
}

/// What `initialize` carries as `initializationOptions`: the adapter's
/// own, with what it says about the directories the first census skipped
/// merged over them (`docs/servers.md`). The directories are relative to
/// `root`, the root the server is told.
fn initialization_options(adapter: &dyn Adapter, root: &Path, census: &Census) -> Value {
    let mut options = adapter.initialization_options();
    merge_options(
        &mut options,
        adapter.skip_options(&census.skipped_under(root)),
    );
    options
}

impl LspServer {
    /// Spawn the adapter's command, and stop there.
    ///
    /// The process is running and nothing has been sent yet: `initialize` is
    /// the next step, and keeping it separate is what lets a caller hold —
    /// and stop — a child that is still handshaking. Most callers want
    /// [`LspServer::start`], which does both. `ignore` is the workspace's
    /// patterns, which every census of this server's tree walks with
    /// (`docs/discovery.md`); `log` is where the server's stderr goes, each
    /// line attributed to the adapter's name and `root`
    /// (`docs/transport.md`); `env` is the environment the server runs in —
    /// the binding's map, cleared of the host's own, so a bare program name
    /// is looked up on the map's `PATH` (`docs/servers.md`).
    pub fn spawn(
        adapter: Arc<dyn Adapter>,
        root: &Path,
        ignore: &IgnorePatterns,
        log: &Arc<dyn ServerLog>,
        env: &HashMap<OsString, OsString>,
    ) -> Result<Spawning> {
        let argv = adapter.command();
        let (command, args) = argv
            .split_first()
            .context("an adapter's command must name an executable")?;
        let settings = Settings {
            // Answered to `workspace/configuration`, which a server may
            // send during startup and before any caller exists.
            configuration: adapter.workspace_configuration(),
            backstop: adapter.backstop(),
            progress_create_is_work: adapter.progress_create_is_work(),
            log: ServerLogging::new(Arc::clone(log), adapter.name(), root),
            ..Settings::default()
        };
        // Before the process exists: whatever is written after this is
        // pushed at the next query boundary, and whatever was written
        // before it is on disk for the server's own first read
        // (`docs/correctness.md`). The directories it skipped are sent in
        // `initialize` for the server to leave out.
        let census = Census::take(root, adapter.as_ref(), ignore);
        let handle =
            ServerHandle::spawn_with(command, args, env, settings, adapter.readiness_policy())
                .with_context(|| format!("starting {}", adapter.name()))?;
        Ok(Spawning {
            adapter,
            root: root.to_path_buf(),
            ignore: ignore.clone(),
            handle,
            census,
        })
    }

    /// Spawn the adapter's command and initialize it against `root`. Returns
    /// once `initialize` is answered; indexing continues in the background
    /// and the first query waits for it.
    ///
    /// Spawning and `initialize` are separable — see [`LspServer::spawn`] —
    /// because a host has to be able to stop a child that is still
    /// handshaking, and the handshake is the slow part.
    pub fn start(
        adapter: Arc<dyn Adapter>,
        root: &Path,
        ignore: &IgnorePatterns,
        log: &Arc<dyn ServerLog>,
        env: &HashMap<OsString, OsString>,
    ) -> Result<Self> {
        Self::spawn(adapter, root, ignore, log, env)?.initialize()
    }
}
