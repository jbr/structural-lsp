//! A rename whose server stops after the edit was computed: the files are
//! still written and moved, because the write touches no server, and the
//! answer says the servers were not brought back in step
//! (`docs/shutdown.md`). A mock server, so the stop lands at the same point
//! on every run.

use crate::doc_links::{DOC_RS, PREAMBLE, digest_of, python, quoted};
use std::path::PathBuf;

/// A generic server serving rust. It answers the first `textDocument/rename`
/// (the preview) and stays up; on the second (the apply) it replies with a
/// text edit to `src/doc.rs` plus a move of `src/util.rs`, then closes its
/// stdin and exits, so every later write to it fails.
const DYING_MOCK_BODY: &str = r#"
import os

renames = 0

while True:
    msg = read_msg()
    if msg is None:
        break
    if "method" in msg and "id" in msg:
        method = msg["method"]
        if method == "initialize":
            reply(msg, {"capabilities": {
                "documentSymbolProvider": True, "renameProvider": True}})
        elif method == "textDocument/documentSymbol":
            reply(msg, [{"name": "greet", "kind": 12, "range": rng(5, 0, 6, 1),
                         "selectionRange": rng(5, 7, 5, 12),
                         "detail": None, "children": []}])
        elif method == "textDocument/definition":
            reply(msg, {"uri": msg["params"]["textDocument"]["uri"],
                        "range": rng(5, 7, 5, 12)})
        elif method == "textDocument/rename":
            renames += 1
            uri = msg["params"]["textDocument"]["uri"]
            base = uri.rsplit("/", 2)[0]
            # Closed before the reply is sent: the resync's notification
            # then has no reader, whenever the exit below happens.
            if renames == 2:
                os.close(0)
            reply(msg, {"documentChanges": [
                {"textDocument": {"uri": uri, "version": None}, "edits": [
                    {"range": rng(2, 4, 2, 9), "newText": "salute"},
                    {"range": rng(5, 7, 5, 12), "newText": "salute"}]},
                {"kind": "rename", "oldUri": base + "/src/util.rs",
                 "newUri": base + "/src/helper.rs"}]})
            if renames == 2:
                os._exit(0)
        else:
            reply(msg, None)
    elif msg.get("method") == "exit":
        sys.exit(0)
"#;

fn scratch_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "structural-rename-resync-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/doc.rs"), DOC_RS).unwrap();
    std::fs::write(root.join("src/util.rs"), "pub fn helper() {}\n").unwrap();
    let mock = root.join("mock.py");
    std::fs::write(&mock, format!("{PREAMBLE}{DYING_MOCK_BODY}")).unwrap();
    std::fs::write(
        root.join("structural.toml"),
        format!(
            "[servers.generic]\ncommand = [{}, {}]\nlanguages = [\"rust\"]\n\n\
             [servers.rust-analyzer]\ncommand = [\"/nonexistent/rust-analyzer\"]\n\n\
             [servers.pyright]\ncommand = [\"/nonexistent/pyright\"]\n",
            quoted(&python()),
            quoted(&mock.display().to_string())
        ),
    )
    .unwrap();
    std::fs::canonicalize(root).unwrap()
}

fn action(
    state: &structural_lsp::session::Session,
    mode: Option<&str>,
    digest: Option<&str>,
) -> String {
    structural_lsp::tools::Rename {
        symbol: Some("greet".to_string()),
        path: Some("src/doc.rs".to_string()),
        anchor: None,
        focus: None,
        new_name: Some("salute".to_string()),
        mode: mode.map(str::to_string),
        digest: digest.map(str::to_string),
        workspace: None,
        language: None,
    }
    .run(state)
    .unwrap_or_else(|error| panic!("rename greet → salute ({mode:?}): {error:#}"))
}

#[test]
fn a_server_that_stops_after_the_edit_costs_the_resync_and_not_the_files() {
    let root = scratch_root("stops");
    let state = structural_lsp::session::Session::new(root.clone());

    let preview = action(&state, None, None);
    assert!(
        preview.contains("move src/util.rs → src/helper.rs\n"),
        "{preview}"
    );
    let applied = action(&state, Some("apply"), Some(&digest_of(&preview)));

    // The applied summary comes first and whole, then the one added line.
    assert!(
        applied.starts_with(
            "applied: rename greet → salute · function greet · src/doc.rs:6 · 2 edits · 1 file\n\
             src/doc.rs · 2 edits\n\
             moved src/util.rs → src/helper.rs\n\
             the files are written; the servers were not brought back in step: "
        ),
        "{applied}"
    );
    assert!(applied.ends_with('\n'), "{applied}");
    assert!(
        applied.contains("generic: "),
        "the failure names the server: {applied}"
    );
    assert_eq!(
        applied.matches("the files are written").count(),
        1,
        "{applied}"
    );

    let text = std::fs::read_to_string(root.join("src/doc.rs")).unwrap();
    assert!(text.contains("pub fn salute() -> usize {"), "{text}");
    assert!(text.contains("    salute()"), "{text}");
    assert!(
        !root.join("src/util.rs").exists() && root.join("src/helper.rs").exists(),
        "the file was moved"
    );

    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}
