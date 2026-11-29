//! A launched server's stderr reaches the sink the host was built with,
//! attributed to the server and its workspace (docs/transport.md).

use super::bound;
use super::fixtures::fixture;
use crate::host::Host;
use crate::lsp::server_log::{ServerLine, ServerLog};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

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

#[test]
fn a_launched_servers_stderr_reaches_the_hosts_server_log() {
    let Some(fixture) = fixture("server-log") else {
        return;
    };
    fixture.write_config_with_modes(&fixture.root, Some("stderr"), None);
    let (sender, received) = mpsc::channel();
    let host = Host::new().with_server_log(Arc::new(Collect(Mutex::new(sender))));
    let _session = bound(&host, "a", &fixture.root);

    // A hang backstop, not a measurement: the line is written as the mock
    // starts, and binding warms it.
    let (server, root, text) = received
        .recv_timeout(Duration::from_secs(30))
        .expect("the mock's stderr line arrives");
    assert_eq!(server, "rust-analyzer");
    assert_eq!(root, std::fs::canonicalize(&fixture.root).unwrap());
    assert_eq!(text, "a line from rust-analyzer");
    host.shutdown();
}
