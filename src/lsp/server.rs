//! One running language server of any kind: spawn, initialize, own
//! documents, query, shut down. Everything server-specific comes from its
//! [`Adapter`].
//!
//! Readiness is "no outstanding work": no open progress token, and the
//! adapter's readiness policy agreeing. A query that arrives before that
//! blocks until it holds, and an answer produced after work began is set
//! aside and asked again (`server/queries.rs`); the only way out is the
//! inactivity backstop, which means the server is broken, not busy.
//!
//! Freshness comes from message ordering, not timing: the server *owns*
//! every file it has touched, pushes the on-disk text with `didOpen` /
//! `didChange` before querying, and the language server must apply those
//! before it handles any request that follows them on the wire. No settle
//! waits, no re-queries.

use anyhow::{Context, Result, bail};
use lsp_types::{Position, SymbolInformation};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::discovery::skip::{IgnorePatterns, Skipping};
use crate::lsp::adapter::{Adapter, language_for};
use crate::lsp::handle::{ServerHandle, Snapshot};
use crate::lsp::positions::Encoding;

/// A document the server has been given, with the snapshot it was last sent.
struct OpenedDoc {
    version: i32,
    text: String,
}

/// What [`LspServer::sync`] pushed: the document's URI, the on-disk text the
/// server now holds, and whether anything had to be sent.
#[derive(Debug)]
pub struct Synced {
    pub uri: String,
    pub text: String,
    /// `true` when a `didOpen` or `didChange` went out; `false` when the
    /// server's copy already matched disk.
    pub fed: bool,
}

pub struct LspServer {
    adapter: Arc<dyn Adapter>,
    root: PathBuf,
    /// The workspace's `ignore` patterns, which every census and the
    /// warm-up's search walk this server's tree with (`docs/discovery.md`).
    ignore: IgnorePatterns,
    /// `None` only after [`LspServer::shutdown`].
    handle: Option<ServerHandle>,
    /// `serverInfo` from `initialize`, when the server reports one.
    server_info: Option<Value>,
    /// The position encoding the server picked from the adapter's offer.
    encoding: Encoding,
    /// The server's capabilities as returned by `initialize`.
    capabilities: Value,
    /// Documents opened with the server, keyed by URI, with the snapshot the
    /// server was last given.
    opened: HashMap<String, OpenedDoc>,
    /// The served files as of the last reconciliation, or as of the
    /// moment before the process was spawned (`server/census.rs`).
    census: Census,
    registration: Option<crate::host::Registration>,
    /// Whether the server has answered anything non-empty this session
    /// ([`LspServer::has_answered`]).
    answered: bool,
}

impl LspServer {
    pub(crate) fn set_registration(&mut self, registration: crate::host::Registration) {
        self.registration = Some(registration);
    }

    fn handle(&self) -> &ServerHandle {
        self.handle
            .as_ref()
            .expect("the handle is present until shutdown")
    }

    pub fn adapter(&self) -> &dyn Adapter {
        self.adapter.as_ref()
    }

    pub fn name(&self) -> &str {
        self.adapter.name()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    pub fn server_info(&self) -> Option<&Value> {
        self.server_info.as_ref()
    }

    /// `name version` as the server reported it at `initialize`, or the
    /// adapter's name when it reported nothing (pyright does not).
    pub fn description(&self) -> String {
        let reported = self.server_info.as_ref().and_then(|info| {
            let name = info.get("name").and_then(Value::as_str)?;
            let version = info.get("version").and_then(Value::as_str).unwrap_or("?");
            Some(format!("{name} {version}"))
        });
        reported.unwrap_or_else(|| format!("{} (serverInfo not reported)", self.name()))
    }

    /// Block until the server has no outstanding work. Errors only when the
    /// server has been silent for the adapter's backstop or the connection
    /// failed.
    pub fn wait_ready(&self) -> Result<()> {
        let _waiting =
            crate::progress::waiting_on(format!("waiting for {} to finish indexing", self.name()));
        self.handle().wait_ready(self.adapter.backstop())
    }

    /// Routine connection metadata (ready flag, open tokens, last message).
    pub fn snapshot(&self) -> Result<Snapshot> {
        self.handle().snapshot()
    }

    /// The diagnostic event log: notifications, server requests, outgoing
    /// frames. For tests and debugging; never consulted for readiness.
    pub fn events(&self) -> Result<Vec<Value>> {
        self.handle().capture_events()
    }

    /// Open one file this server serves, so its symbol index is populated.
    ///
    /// Seven of nineteen servers measured answer `workspace/symbol` with
    /// nothing until some document is open, and answer the identical query
    /// once one is (`reference/lsp-server-conventions.md`). Without this a
    /// bare name — the most common query shape — is answered `no symbol
    /// named 'x'` on a fresh session about a symbol plainly in the tree.
    ///
    /// **Any** file warms it: opening one file makes symbols defined in
    /// files never opened resolve. So this is one file read per server and
    /// not a guess about where the answer is (`server/warm.rs`).
    ///
    /// Done once, as part of becoming ready, and never as a retry after an
    /// empty answer — re-asking a query that missed is the retry loop the
    /// contract forbids (`docs/correctness.md`). A server with no file of
    /// its language in the tree warms nothing, which is not an error, and a
    /// file that cannot be read is left to the query that names it.
    pub fn warm_index(&mut self) -> Option<PathBuf> {
        if !self.supports("workspaceSymbolProvider") {
            return None;
        }
        let skipping = Skipping::new(&self.root, &self.ignore);
        let file = warm::first_served_file(&self.root.clone(), self.adapter.as_ref(), skipping)?;
        self.sync(&file).ok()?;
        // Opening it is not enough for every server. pyright schedules the
        // analysis an open implies and populates its workspace index from
        // it, so a bare `didOpen` followed immediately by a query still
        // races: the index is empty until something makes the server look
        // at the document. One request against it does, and it is the
        // request an editor sends on open anyway.
        if let Ok(uri) = path_uri(&file) {
            let _ = self.document_symbol(&uri);
        }
        // Then the same wait every query does — for the server to have no
        // outstanding work, bounded only by the inactivity backstop
        // (docs/correctness.md). Not a settle sleep.
        self.wait_ready().ok()?;
        Some(file)
    }

    /// Push the on-disk text of every document this server owns, so the
    /// next query runs against its current view of them. Returns how many
    /// documents had to be (re)fed.
    pub fn sync_owned(&mut self) -> Result<usize> {
        let paths: Vec<PathBuf> = self
            .opened
            .keys()
            .filter_map(|uri| uri_file_path(uri))
            .collect();
        let mut fed = 0usize;
        for path in paths {
            fed += self
                .sync(&path)
                .map(|synced| usize::from(synced.fed))
                .map_err(|error| error.context("syncing an owned document before the query"))?;
        }
        Ok(fed)
    }

    /// Make the server's copy of `path` match disk: `didOpen` on first
    /// touch, a full-text `didChange` when the file changed since the last
    /// snapshot, nothing when equal. Returns the on-disk text just read —
    /// the same bytes the server now holds, so callers convert positions
    /// against them.
    ///
    /// A previously opened file that is now missing or unreadable is an
    /// actionable error; its snapshot is discarded and the server is told the
    /// document closed, so no later call keeps querying a ghost.
    pub fn sync(&mut self, path: &Path) -> Result<Synced> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                // Without the didClose the server would keep its snapshot (a
                // ghost symbol a later query could still resolve) and a
                // recreated file would hit its duplicate-didOpen guard.
                let was_opened = match path_uri(path) {
                    Ok(uri) => {
                        if self.opened.remove(&uri).is_some() {
                            let _ = self.handle().notify(
                                "textDocument/didClose",
                                json!({ "textDocument": { "uri": uri } }),
                            );
                            true
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                };
                let context = if was_opened {
                    format!(
                        "{} was opened earlier but is now missing or unreadable on disk; its \
                         stale snapshot was discarded — re-check the file and retry",
                        path.display()
                    )
                } else {
                    format!("reading {} to sync the server's copy", path.display())
                };
                return Err(error).context(context);
            }
        };
        let uri = path_uri(path)?;
        let fed = match self.opened.get(&uri) {
            Some(doc) if doc.text == text => false,
            Some(doc) => {
                let version = doc.version + 1;
                self.handle().notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [ { "text": text } ],
                    }),
                )?;
                // `textDocument/didSave` belongs here once a diagnostics view
                // exists, with rust-analyzer's `checkOnSave` turned back on
                // (docs/servers.md); nothing in this slice consumes diagnostics.
                self.opened.insert(
                    uri.clone(),
                    OpenedDoc {
                        version,
                        text: text.clone(),
                    },
                );
                true
            }
            None => {
                let language_id = self.language_id(path);
                self.handle().notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": language_id,
                            "version": 1,
                            "text": text,
                        }
                    }),
                )?;
                self.opened.insert(
                    uri.clone(),
                    OpenedDoc {
                        version: 1,
                        text: text.clone(),
                    },
                );
                true
            }
        };
        Ok(Synced { uri, text, fed })
    }

    /// The LSP language id for `path` per the adapter, falling back to the
    /// adapter's first language: a file the server itself pointed at is one
    /// it serves.
    pub fn language_id(&self, path: &Path) -> String {
        let languages = self.adapter.languages();
        language_for(&languages, path)
            .map(|language| language.id.clone())
            .or_else(|| languages.first().map(|language| language.id.clone()))
            .unwrap_or_else(|| "plaintext".to_string())
    }

    /// The server's capabilities as returned by `initialize`.
    pub fn capabilities(&self) -> &Value {
        &self.capabilities
    }

    /// Whether the server advertised a capability: `provider` is the
    /// `ServerCapabilities` key (`documentSymbolProvider`,
    /// `callHierarchyProvider`, …); absent, `null` and `false` are no.
    pub fn supports(&self, provider: &str) -> bool {
        !matches!(
            self.capabilities.get(provider),
            None | Some(Value::Null) | Some(Value::Bool(false))
        )
    }

    /// A file this server owns was moved on disk: the server is told the
    /// old document closed, and forgets it; the next `sync` of the new
    /// path opens it. A file that was not owned needs nothing.
    pub fn moved(&mut self, from: &Path) -> Result<()> {
        let uri = path_uri(from)?;
        if self.opened.remove(&uri).is_some() {
            self.handle().notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            )?;
        }
        Ok(())
    }

    /// Whether the server has answered anything non-empty this session: a
    /// candidate from its symbol index, or a symbol from a file outline
    /// (docs/resolution.md). A server that initializes and answers every
    /// query empty is a project not set up for it rather than an absent
    /// symbol, and only asking answers that.
    pub fn has_answered(&self) -> bool {
        self.answered
    }

    /// Record a non-empty answer; see [`LspServer::has_answered`].
    pub fn mark_answered(&mut self) {
        self.answered = true;
    }

    /// Shut the server down (graceful, then kill). Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.shutdown();
        }
    }
}

impl Drop for LspServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The filesystem path behind a `file:` URI string, for iterating the
/// server's opened documents.
fn uri_file_path(uri: &str) -> Option<PathBuf> {
    url::Url::parse(uri).ok()?.to_file_path().ok()
}

/// The `file:` URI of a canonical path.
pub fn path_uri(path: &Path) -> Result<String> {
    url::Url::from_file_path(path)
        .map(|url| url.to_string())
        .map_err(|_| anyhow::anyhow!("path {} is not absolute", path.display()))
}

mod census;
mod queries;
mod reconcile;
mod spawning;
mod watched;

use census::Census;
pub use spawning::Spawning;
pub use watched::FileChangeKind;

mod warm;

#[cfg(test)]
mod tests;
