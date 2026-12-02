//! A server's stderr: piped, drained whatever the sink does, and handed
//! over line by line with the server it came from (docs/transport.md).

use super::*;
use crate::lsp::server_log::{CUT_MARKER, LINE_CAP, ServerLine, ServerLog, ServerLogging};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A server that writes to stderr in one of three ways, chosen by its
/// first argument, and otherwise answers `initialize` and exits on `exit`.
const STDERR_MOCK_PY: &str = r#"
import json, sys

mode = sys.argv[1]
err = sys.stderr.buffer

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(length))

def reply(msg, result):
    data = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(data) + data)
    sys.stdout.buffer.flush()

if mode == "lines":
    err.write(b"first line\nsecond line\r\nbad \xff byte\n")
    err.flush()
elif mode == "long":
    err.write(b"x" * (int(sys.argv[2]) * 3) + b"\nafter\n")
    err.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    if msg.get("method") == "initialize":
        if mode == "flood":
            # Far past any pipe buffer, before the answer: a reader that
            # did not drain stderr would leave this write, and the
            # handshake behind it, blocked.
            for i in range(1024):
                err.write(b"%04d " % i + b"y" * 1018 + b"\n")
            err.flush()
        reply(msg, {"capabilities": {}})
    elif msg.get("method") == "shutdown":
        # Before the answer: the connection is torn down once `shutdown`
        # is answered, and may not wait for `exit` to be read.
        if mode == "lines":
            err.write(b"unterminated at the end")
            err.flush()
        reply(msg, None)
    elif msg.get("method") == "exit":
        sys.exit(0)
"#;

/// A sink that hands every line to the test, with its attribution.
struct Collect(Mutex<mpsc::Sender<(String, PathBuf, String)>>);

impl ServerLog for Collect {
    fn line(&self, line: &ServerLine<'_>) {
        let _ = self.0.lock().unwrap().send((
            line.server.to_string(),
            line.root.to_path_buf(),
            line.text.to_string(),
        ));
    }
}

/// A sink that panics on every line.
struct Panics;

impl ServerLog for Panics {
    fn line(&self, _: &ServerLine<'_>) {
        panic!("a sink that fails");
    }
}

struct StderrMock {
    python: String,
    script: PathBuf,
}

impl StderrMock {
    fn new(tag: &str) -> Self {
        let script = std::env::temp_dir().join(format!(
            "structural-stderr-mock-{tag}-{}.py",
            std::process::id()
        ));
        std::fs::write(&script, STDERR_MOCK_PY).unwrap();
        Self {
            python: python().expect("checked by needs_python!"),
            script,
        }
    }

    fn spawn(&self, mode: &str, log: ServerLogging) -> ServerHandle {
        let args = vec![
            self.script.to_string_lossy().into_owned(),
            mode.to_string(),
            LINE_CAP.to_string(),
        ];
        let settings = Settings {
            log,
            ..test_settings()
        };
        let env = crate::test_support::process_env();
        ServerHandle::spawn_with(&self.python, &args, &env, settings, Box::new(StandardIdle))
            .unwrap()
    }
}

impl Drop for StderrMock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.script);
    }
}

/// A sink and the receiving end of what it collects.
fn collecting(
    server: &str,
    root: &Path,
) -> (ServerLogging, mpsc::Receiver<(String, PathBuf, String)>) {
    let (sender, received) = mpsc::channel();
    let sink = Arc::new(Collect(Mutex::new(sender)));
    (ServerLogging::new(sink, server, root), received)
}

/// The next `count` lines' text. The bound is a hang backstop, not a
/// measurement: the lines are already written when this is called.
fn next_lines(received: &mpsc::Receiver<(String, PathBuf, String)>, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| {
            received
                .recv_timeout(Duration::from_secs(30))
                .expect("the line arrives")
                .2
        })
        .collect()
}

#[test]
fn each_stderr_line_reaches_the_sink_with_its_server_and_root() {
    needs_python!();
    let mock = StderrMock::new("lines");
    let (log, received) = collecting("mock-server", Path::new("/work/project"));
    let handle = mock.spawn("lines", log);
    initialize(&handle);

    let (server, root, first) = received.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(server, "mock-server");
    assert_eq!(root, PathBuf::from("/work/project"));
    assert_eq!(first, "first line");
    assert_eq!(
        next_lines(&received, 2),
        ["second line", "bad \u{fffd} byte"]
    );

    // A last line with no newline arrives once the pipe ends.
    handle.shutdown().unwrap();
    assert_eq!(next_lines(&received, 1), ["unterminated at the end"]);
}

#[test]
fn a_connection_named_by_no_one_attributes_its_lines_to_the_executable() {
    needs_python!();
    let mock = StderrMock::new("unnamed");
    let (log, received) = collecting("", Path::new(""));
    let handle = mock.spawn("lines", log);
    let (server, root, _) = received.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(server, mock.python);
    assert_eq!(root, PathBuf::new());
    handle.shutdown().unwrap();
}

#[test]
fn a_megabyte_of_stderr_before_the_answer_does_not_block_the_handshake() {
    needs_python!();
    let mock = StderrMock::new("flood");
    let (log, received) = collecting("mock-server", Path::new("/work"));
    let handle = mock.spawn("flood", log);
    initialize(&handle);
    let lines = next_lines(&received, 1024);
    assert!(lines[0].starts_with("0000 "), "{}", &lines[0][..10]);
    assert!(lines[1023].starts_with("1023 "));
    handle.shutdown().unwrap();
}

#[test]
fn a_sink_that_panics_does_not_stop_the_draining() {
    needs_python!();
    let mock = StderrMock::new("panics");
    let log = ServerLogging::new(Arc::new(Panics), "mock-server", Path::new("/work"));
    let handle = mock.spawn("flood", log);
    initialize(&handle);
    handle.shutdown().unwrap();
}

#[test]
fn a_line_past_the_cap_arrives_cut_with_the_marker() {
    needs_python!();
    let mock = StderrMock::new("long");
    let (log, received) = collecting("mock-server", Path::new("/work"));
    let handle = mock.spawn("long", log);
    initialize(&handle);
    let lines = next_lines(&received, 2);
    assert_eq!(lines[0], format!("{}{CUT_MARKER}", "x".repeat(LINE_CAP)));
    assert_eq!(lines[1], "after");
    handle.shutdown().unwrap();
}
