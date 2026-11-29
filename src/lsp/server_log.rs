//! Where the lines a language server writes to its stderr go
//! (`docs/transport.md`).
//!
//! A server's stderr is piped, never inherited: inherited, a server's own
//! log lines (rust-analyzer's `WARN notify error: …`) reached the embedding
//! process's terminal directly, outside the embedder's logging and its
//! levels, and an orphaned server kept writing to a dead host's terminal.
//! Each connection has a thread that reads the pipe line by line and hands
//! every line, with the server and workspace it came from, to the
//! [`ServerLog`] the host was built with
//! ([`crate::host::Host::with_server_log`]); [`Prefixed`] is the default.
//!
//! This is not the operator channel (`docs/operator.md`): an [`Operator`]
//! event is a host transition, reported once, and a server's log is
//! whatever the server prints, as often as it prints it.
//!
//! [`Operator`]: crate::operator::Operator

use std::fmt;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The longest line delivered whole, in bytes. A longer one is cut here
/// and delivered with [`CUT_MARKER`] appended, and the rest of it, up to
/// its newline, is read and dropped: a server printing without newlines
/// costs this much memory, not an unbounded buffer.
pub const LINE_CAP: usize = 16 * 1024;

/// Appended to a line cut at [`LINE_CAP`].
pub const CUT_MARKER: &str = " … [line cut at 16384 bytes]";

/// One line a language server wrote to its stderr, without its line
/// ending, and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerLine<'a> {
    /// The server, by its adapter's name, as results name it:
    /// `rust-analyzer`, `pyright`, or a `[servers.<name>]` entry.
    pub server: &'a str,
    /// The workspace root the server was started for; empty for a
    /// connection made outside a workspace.
    pub root: &'a Path,
    /// The line, decoded as UTF-8 with invalid bytes replaced.
    pub text: &'a str,
}

/// Where the lines language servers write to their stderr go. Set once,
/// when the host is built.
///
/// Called on the server's own stderr thread, once per line, in the order
/// the server wrote them. The server blocks on its next write once the
/// pipe is full, so an implementation returns promptly; one that panics
/// receives no more lines from that server, whose stderr is still read
/// and dropped.
pub trait ServerLog: Send + Sync + 'static {
    fn line(&self, line: &ServerLine<'_>);
}

/// The default: each line on the process's own stderr, after the server
/// and workspace it came from — `rust-analyzer (/work/project): <line>`.
/// A front end whose own client reads its stderr into a log, as an MCP
/// client does, gets the server's lines there, attributed.
#[derive(Debug, Default, Clone, Copy)]
pub struct Prefixed;

impl ServerLog for Prefixed {
    fn line(&self, line: &ServerLine<'_>) {
        // A failed write is dropped rather than a panic, which `eprintln!`
        // would be: a host whose own stderr has closed still drains its
        // servers' stderr, and has nowhere to report the failure.
        let mut stderr = std::io::stderr().lock();
        let _ = if line.root.as_os_str().is_empty() {
            writeln!(stderr, "{}: {}", line.server, line.text)
        } else {
            writeln!(
                stderr,
                "{} ({}): {}",
                line.server,
                line.root.display(),
                line.text
            )
        };
    }
}

/// One connection's stderr, attributed: the sink its lines go to, and the
/// server and workspace they are from. What [`crate::lsp::handle::Settings`]
/// carries to the connection's stderr thread.
#[derive(Clone)]
pub struct ServerLogging {
    pub sink: Arc<dyn ServerLog>,
    pub server: String,
    pub root: PathBuf,
}

impl ServerLogging {
    pub fn new(sink: Arc<dyn ServerLog>, server: &str, root: &Path) -> Self {
        Self {
            sink,
            server: server.to_string(),
            root: root.to_path_buf(),
        }
    }

    /// Hand one line to the sink, attributed.
    pub(crate) fn line(&self, text: &str) {
        self.sink.line(&ServerLine {
            server: &self.server,
            root: &self.root,
            text,
        });
    }
}

/// [`Prefixed`], attributed to no server in particular: a connection made
/// without one, which [`crate::lsp::handle::ServerHandle::spawn`] names
/// after its executable.
impl Default for ServerLogging {
    fn default() -> Self {
        Self::new(Arc::new(Prefixed), "", Path::new(""))
    }
}

impl fmt::Debug for ServerLogging {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerLogging")
            .field("server", &self.server)
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// Read `reader` to its end, handing each line to `deliver`: decoded
/// lossily, its `\n` or `\r\n` removed, cut at [`LINE_CAP`] bytes with
/// [`CUT_MARKER`] appended. A last line with no newline is delivered at
/// the end. A read error ends the reading as the end of the stream does.
pub(crate) fn read_lines(mut reader: impl BufRead, mut deliver: impl FnMut(&str)) {
    let mut line: Vec<u8> = Vec::new();
    let mut cut = false;
    loop {
        let available = match reader.fill_buf() {
            Ok([]) | Err(_) => break,
            Ok(available) => available,
        };
        let (taken, ended) = match available.iter().position(|&byte| byte == b'\n') {
            Some(newline) => (newline + 1, true),
            None => (available.len(), false),
        };
        let mut content = if ended {
            &available[..taken - 1]
        } else {
            available
        };
        // Before the cap is measured, so a line that fits but for its
        // `\r\n` is not called cut. A `\r` read in an earlier chunk than
        // its `\n` is removed when the line is delivered.
        if ended && let Some(stripped) = content.strip_suffix(b"\r") {
            content = stripped;
        }
        let room = LINE_CAP - line.len();
        if content.len() > room {
            cut = true;
        }
        line.extend_from_slice(&content[..content.len().min(room)]);
        reader.consume(taken);
        if ended {
            emit(&mut line, &mut cut, &mut deliver);
        }
    }
    if !line.is_empty() || cut {
        emit(&mut line, &mut cut, &mut deliver);
    }
}

fn emit(line: &mut Vec<u8>, cut: &mut bool, deliver: &mut impl FnMut(&str)) {
    if !*cut && line.last() == Some(&b'\r') {
        line.pop();
    }
    let mut text = String::from_utf8_lossy(line).into_owned();
    if *cut {
        text.push_str(CUT_MARKER);
    }
    deliver(&text);
    line.clear();
    *cut = false;
}

#[cfg(test)]
mod tests;
