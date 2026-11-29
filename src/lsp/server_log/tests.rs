//! Splitting a server's stderr into lines, on in-memory streams.

use super::*;
use std::io::{BufReader, Cursor};

fn lines_of(bytes: &[u8], buffer: usize) -> Vec<String> {
    let mut lines = Vec::new();
    read_lines(
        BufReader::with_capacity(buffer, Cursor::new(bytes)),
        |line| lines.push(line.to_string()),
    );
    lines
}

#[test]
fn lines_lose_their_endings_and_a_last_line_without_one_is_kept() {
    let bytes = b"first\nsecond\r\n\nlast";
    for buffer in [1, 3, 8192] {
        assert_eq!(
            lines_of(bytes, buffer),
            ["first", "second", "", "last"],
            "read {buffer} bytes at a time"
        );
    }
}

#[test]
fn invalid_utf8_is_replaced_rather_than_dropping_the_line() {
    assert_eq!(lines_of(b"bad \xff byte\n", 8192), ["bad \u{fffd} byte"]);
}

#[test]
fn a_line_past_the_cap_is_cut_with_the_marker_and_the_next_line_is_whole() {
    let mut bytes = vec![b'x'; LINE_CAP * 3];
    bytes.extend_from_slice(b"\nnext\n");
    for buffer in [7, 8192] {
        let lines = lines_of(&bytes, buffer);
        assert_eq!(lines.len(), 2, "read {buffer} bytes at a time");
        assert_eq!(lines[0], format!("{}{CUT_MARKER}", "x".repeat(LINE_CAP)));
        assert_eq!(lines[1], "next");
    }
    // A line that fits but for its `\r\n` is whole.
    let mut exact = vec![b'y'; LINE_CAP];
    exact.extend_from_slice(b"\r\n");
    assert_eq!(lines_of(&exact, 8192), ["y".repeat(LINE_CAP)]);
}

#[test]
fn the_marker_states_the_cap() {
    assert!(CUT_MARKER.contains(&LINE_CAP.to_string()));
}

#[test]
fn the_default_attributes_a_line_to_its_server_and_root() {
    // What `Prefixed` writes, without capturing the process's stderr: the
    // sink sees the same fields it formats.
    struct Keep(std::sync::Mutex<Vec<(String, PathBuf, String)>>);
    impl ServerLog for Keep {
        fn line(&self, line: &ServerLine<'_>) {
            self.0.lock().unwrap().push((
                line.server.to_string(),
                line.root.to_path_buf(),
                line.text.to_string(),
            ));
        }
    }
    let kept = Arc::new(Keep(Default::default()));
    let logging = ServerLogging::new(kept.clone(), "rust-analyzer", Path::new("/work"));
    logging.line("WARN something");
    assert_eq!(
        kept.0.lock().unwrap().as_slice(),
        [(
            "rust-analyzer".to_string(),
            PathBuf::from("/work"),
            "WARN something".to_string()
        )]
    );
}
