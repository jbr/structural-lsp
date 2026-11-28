//! Lifecycle integration tests use mock request and signal-handler events to
//! choose interleavings. All reads and child cleanup are bounded by the fixture.
#![cfg(unix)]

use crate::stdio_server::Server;
use serde_json::{Value, json};

const MOCK: &str = r#"
import json, os, sys, threading

def event(text):
    print('mock: ' + text, file=sys.stderr, flush=True)

def send(obj):
    data = json.dumps(obj).encode()
    sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(data) + data)
    sys.stdout.buffer.flush()

def reply(msg, result):
    send({'jsonrpc': '2.0', 'id': msg['id'], 'result': result})

def read_msg():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        if line in (b'\r\n', b'\n'): break
        if line.lower().startswith(b'content-length:'):
            length = int(line.split(b':', 1)[1])
    return json.loads(sys.stdin.buffer.read(length))

event('started ' + str(os.getpid()))
held = None
while True:
    msg = read_msg()
    if msg is None: break
    method = msg.get('method')
    if method == 'initialize':
        if os.environ.get('HOLD_INIT'):
            event('initialization pending')
        else:
            # The stuck query below is a workspace/symbol this mock never
            # answers, so it has to advertise the capability: structural
            # does not send a request a server did not offer.
            reply(msg, {'capabilities': {'workspaceSymbolProvider': True}})
    elif method == 'initialized':
        send({'jsonrpc': '2.0', 'method': 'experimental/serverStatus', 'params': {'quiescent': True}})
    elif method == 'workspace/symbol':
        # Left unanswered, and the mock reads on: alive, and stuck on it.
        event('query pending')
        held = msg
    elif method == 'textDocument/documentSymbol':
        reply(msg, [])
    elif method == 'shutdown':
        event('shutdown')
        if os.environ.get('ANSWER_ON_SHUTDOWN') and held:
            # The query's answer, sent only once the exit has begun.
            reply(held, [])
            event('query answered')
        if not os.environ.get('IGNORE_SHUTDOWN'):
            reply(msg, None)
    elif method == 'exit':
        sys.exit(0)
    elif 'id' in msg:
        send({'jsonrpc': '2.0', 'id': msg['id'], 'error': {'code': -32601, 'message': 'MethodNotFound'}})
"#;

struct Shim {
    dir: std::path::PathBuf,
}

impl Shim {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("structural-shutdown-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let python = [
            "/opt/homebrew/bin/python3",
            "/usr/bin/python3",
            "/usr/local/bin/python3",
        ]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .expect("Python 3 for mock");
        let script = dir.join("rust-analyzer");
        std::fs::write(&script, format!("#!{python}\n{MOCK}")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        vec![("PATH", self.dir.display().to_string())]
    }

    fn spawn(&self) -> Server {
        Server::start_with_env(crate::rust_fixture_root().to_str().unwrap(), &self.env())
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn initialize(server: &mut Server) {
    let result = server.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "shutdown-smoke", "version": "0"}
        }),
    );
    assert!(result.get("result").is_some(), "{result}");
}

fn started(server: &Server) -> i32 {
    server
        .event("mock: started ")
        .split_whitespace()
        .last()
        .unwrap()
        .parse()
        .unwrap()
}

fn query(server: &mut Server) -> u64 {
    let id = server.send(
        "tools/call",
        json!({"name": "definition", "arguments": {"symbol": "warmup"}}),
    );
    server.event("mock: query pending");
    id
}

fn signal(server: &Server) {
    // The test still owns an unreaped child; no cached PID survives reap.
    assert_eq!(
        unsafe { libc::kill(server.child.id() as i32, libc::SIGTERM) },
        0
    );
}

fn dead(pid: i32) {
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "mock {pid} survived frontend cleanup"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

fn failed(value: &Value) {
    assert!(
        value.get("error").is_some() || value.pointer("/result/isError") == Some(&json!(true)),
        "stuck request must fail, not return a successful partial answer: {value}"
    );
}

#[test]
fn closing_stdin_reaps_a_stuck_server() {
    let shim = Shim::new("eof");
    let mut server = shim.spawn();
    let pid = started(&server);
    initialize(&mut server);
    let blocked = query(&mut server);
    server.close_stdin();
    // Keep stdout drained: orderly input EOF is not output pipe loss.
    failed(&server.wait_for(blocked));
    assert!(server.wait_exit().success());
    dead(pid);
}

/// One signal is enough for a stuck query: the server is asked to exit at
/// once, and its teardown fails the request still pending. The failure is
/// the soft one — nothing forced — and it reaches the client before the
/// process exits (`docs/shutdown.md`).
#[test]
fn first_signal_fails_a_stuck_query() {
    let shim = Shim::new("soft-stuck");
    let mut server = shim.spawn();
    let pid = started(&server);
    initialize(&mut server);
    let blocked = query(&mut server);
    signal(&server);
    server.unordered_events(&["structural: graceful shutdown requested", "mock: shutdown"]);
    let response = server.wait_for(blocked);
    failed(&response);
    let text = response.to_string();
    assert!(
        text.contains("shut down") && !text.contains("forced"),
        "{response}"
    );
    assert!(server.wait_exit().success());
    dead(pid);
}

/// A second signal skips what is left of the grace. This server neither
/// answers the query nor acknowledges `shutdown`, so after the first signal
/// only the end of its grace window would fail the query; the second
/// signal fails it now, with the forced reason.
///
/// No configuration lengthens the window (`Settings::shutdown_grace`, two
/// seconds), so the second signal has to be handled inside it. It is sent
/// as soon as the first is acknowledged and the server has seen
/// `shutdown`, a signal round trip into a two-second window.
#[test]
fn second_signal_interrupts_stuck_query() {
    let shim = Shim::new("force");
    let mut env = shim.env();
    env.push(("IGNORE_SHUTDOWN", "1".into()));
    let mut server = Server::start_with_env(crate::rust_fixture_root().to_str().unwrap(), &env);
    let pid = started(&server);
    initialize(&mut server);
    let blocked = query(&mut server);
    signal(&server);
    server.unordered_events(&["structural: graceful shutdown requested", "mock: shutdown"]);
    signal(&server);
    server.event("structural: forced shutdown requested");
    let response = server.wait_for(blocked);
    failed(&response);
    assert!(
        response.to_string().contains("forced shutdown"),
        "{response}"
    );
    assert!(server.wait_exit().success());
    dead(pid);
}

#[test]
fn first_signal_finishes_idle_serve_with_stdin_open() {
    let shim = Shim::new("idle");
    let mut server = shim.spawn();
    let pid = started(&server);
    initialize(&mut server);
    // A completed call is what says the server is published. The MCP
    // handshake does not wait for the launch, and a launch the signal
    // reaches before it publishes is dropped rather than sent `shutdown`
    // (docs/shutdown.md), so signalling straight after `initialize` raced it.
    let outline = server.request(
        "tools/call",
        json!({"name": "definition", "arguments": {"path": "src/lib.rs", "view": "outline"}}),
    );
    assert!(outline.get("result").is_some(), "{outline}");
    signal(&server);
    // In either order: the signal starts the server's exit at once.
    server.unordered_events(&["structural: graceful shutdown requested", "mock: shutdown"]);
    assert!(server.wait_exit().success());
    dead(pid);
}

#[test]
fn signals_are_installed_before_initialization() {
    let shim = Shim::new("init");
    let mut env = shim.env();
    env.push(("HOLD_INIT", "1".into()));
    // The first signal starts the starting server's exit; one that
    // acknowledged it could let the process finish before the second
    // signal arrives. Unacknowledged, the process lives out the grace.
    env.push(("IGNORE_SHUTDOWN", "1".into()));
    let mut server = Server::start_with_env(crate::rust_fixture_root().to_str().unwrap(), &env);
    let pid = started(&server);
    server.event("mock: initialization pending");
    signal(&server);
    server.event("structural: graceful shutdown requested");
    signal(&server);
    server.event("structural: forced shutdown requested");
    assert!(server.wait_exit().success());
    dead(pid);
}

#[test]
fn cli_help_exits_without_stdin_eof() {
    let shim = Shim::new("cli");
    let mut server = Server::start_args(
        crate::rust_fixture_root().to_str().unwrap(),
        &shim.env(),
        &["--help"],
    );
    assert!(server.wait_exit().success());
    // `--help` exits while the eager launch may still be starting, so
    // whether the mock got as far as printing its pid is timing. What holds
    // either way: every mock that started is gone.
    for line in server.remaining_events() {
        if line.contains("mock: started ") {
            dead(line.split_whitespace().last().unwrap().parse().unwrap());
        }
    }
}

/// An answer a server gives once the shutdown has begun is not returned as
/// one: the call it completes fails in its place, and that failure is still
/// drained to the client before the process exits (`docs/shutdown.md`).
///
/// No race with the grace window: this server answers the query only when
/// `shutdown` reaches it, which is after the signal began the exit, and it
/// acknowledges `shutdown` straight after, so the window ends at once.
#[test]
fn first_signal_discards_an_answer_given_during_shutdown() {
    let shim = Shim::new("soft-call");
    let mut env = shim.env();
    env.push(("ANSWER_ON_SHUTDOWN", "1".into()));
    let mut server = Server::start_with_env(crate::rust_fixture_root().to_str().unwrap(), &env);
    let pid = started(&server);
    initialize(&mut server);
    let blocked = query(&mut server);
    signal(&server);
    server.unordered_events(&[
        "structural: graceful shutdown requested",
        "mock: shutdown",
        "mock: query answered",
    ]);
    let response = server.wait_for(blocked);
    failed(&response);
    assert!(response.to_string().contains("discarded"), "{response}");
    assert!(server.wait_exit().success());
    dead(pid);
}
