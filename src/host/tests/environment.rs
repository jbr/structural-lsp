//! A workspace's servers run in the environment its binder gives, not the
//! host's: a server found on the binding's `PATH` starts, one missing from
//! it does not, and a restart uses the stored map (`docs/ownership.md`,
//! `docs/servers.md`).

#![cfg(unix)]

use super::fixtures::{Fixture, scratch};
use super::*;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;

/// A Rust-only root whose rust-analyzer is a bare name, reached through a
/// wrapper script in a directory only the test's map names. The wrapper
/// names the real interpreter absolutely, so the lookup under test is the
/// wrapper's own. Before delegating, the wrapper dumps its environment to
/// `server-env.log` in the root, so a test can read what the map delivered.
fn path_fixture(name: &str, command: &str) -> Option<(Fixture, std::path::PathBuf)> {
    let python = crate::test_support::python()?;
    let (root, script) = scratch(name);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "").unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    let base = root.parent().unwrap().to_path_buf();
    let bin = base.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("launches.log");
    let wrapper = bin.join(command);
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nenv > \"{}\"\nexec \"{python}\" \"{}\" \"{}\" \"rust-analyzer\" \"$@\"\n",
            root.join("server-env.log").display(),
            script.display(),
            log.display(),
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&wrapper).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wrapper, permissions).unwrap();
    std::fs::write(
        root.join(crate::config::FILE_NAME),
        format!("[servers.rust-analyzer]\ncommand = [\"{command}\"]\n"),
    )
    .unwrap();
    Some((
        Fixture {
            root,
            log,
            script,
            python,
        },
        bin,
    ))
}

/// The test process's environment with `dir` first on `PATH`.
fn env_with_path(dir: &std::path::Path) -> std::collections::HashMap<OsString, OsString> {
    let mut env = crate::test_support::process_env();
    let mut paths = vec![dir.as_os_str().to_owned()];
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path).map(|each| each.into_os_string()));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        env.insert(OsString::from("PATH"), joined);
    }
    env
}

#[test]
fn a_server_found_on_the_binding_path_starts_and_restarts_in_it() {
    let Some((fixture, bin)) = path_fixture("env-path", "structural-env-mock") else {
        return;
    };
    let env = env_with_path(&bin);
    let host = Arc::new(Host::new());
    let session = host.agent_started(AgentId::new("a"), &fixture.root, &env);
    session.activate(None);
    assert!(
        !fixture.launches().is_empty(),
        "the server the binding's PATH names starts"
    );

    // Stopping the server, as the idle sweep would, and asking again
    // restarts it in the stored map: the test process's own PATH never
    // names the wrapper's directory.
    let stopped = {
        let mut workspace = session.workspace();
        let index = workspace
            .index_of("rust-analyzer")
            .expect("rust-analyzer is up");
        workspace.stop(index)
    };
    drop(stopped);
    let launched = fixture.launches().len();
    session.activate(Some(&fixture.root.join("src/lib.rs")));
    let workspace = session.workspace();
    let slot = workspace
        .slots()
        .iter()
        .find(|slot| slot.name() == "rust-analyzer")
        .expect("the fixture names rust-analyzer");
    assert_eq!(
        slot.state().label(),
        "running",
        "a restart uses the stored map"
    );
    assert!(
        fixture.launches().len() > launched,
        "the restart launched the server again"
    );
    drop(workspace);
    drop(session);
    host.shutdown();
}

#[test]
fn a_server_missing_from_the_binding_path_does_not_start() {
    let Some((fixture, _bin)) = path_fixture("env-nopath", "structural-env-mock") else {
        return;
    };
    // The process environment, whose PATH never names the wrapper's
    // directory: the lookup fails and the slot records it instead of
    // starting anything.
    let env = crate::test_support::process_env();
    let host = Arc::new(Host::new());
    let session = host.agent_started(AgentId::new("a"), &fixture.root, &env);
    session.activate(None);
    assert!(
        fixture.launches().is_empty(),
        "no server starts when the binding's PATH cannot name it"
    );
    drop(session);
    host.shutdown();
}

#[test]
fn the_first_binding_map_wins_for_a_shared_root() {
    let Some((fixture, bin)) = path_fixture("env-firstwins", "structural-env-mock") else {
        return;
    };
    let mut first = env_with_path(&bin);
    first.insert(
        OsString::from("STRUCTURAL_TEST_MAP"),
        OsString::from("first"),
    );
    let mut second = crate::test_support::process_env();
    second.insert(
        OsString::from("STRUCTURAL_TEST_MAP"),
        OsString::from("second"),
    );
    let host = Arc::new(Host::new());
    let first_session = host.agent_started(AgentId::new("a"), &fixture.root, &first);
    first_session.activate(None);
    assert!(
        !fixture.launches().is_empty(),
        "the first binder's server starts"
    );
    // A second binder with a different map shares the root's entry: the
    // stored map stays the first, so a restart through the second
    // session still resolves the wrapper the second map cannot name.
    let second_session = host.agent_started(AgentId::new("b"), &fixture.root, &second);
    second_session.activate(None);
    let dump = std::fs::read_to_string(fixture.root.join("server-env.log")).unwrap();
    assert!(
        dump.contains("STRUCTURAL_TEST_MAP=first"),
        "the shared entry keeps the first map"
    );
    let stopped = {
        let mut workspace = second_session.workspace();
        let index = workspace
            .index_of("rust-analyzer")
            .expect("rust-analyzer is up");
        workspace.stop(index)
    };
    drop(stopped);
    let launched = fixture.launches().len();
    second_session.activate(Some(&fixture.root.join("src/lib.rs")));
    let workspace = second_session.workspace();
    let slot = workspace
        .slots()
        .iter()
        .find(|slot| slot.name() == "rust-analyzer")
        .expect("the fixture names rust-analyzer");
    assert_eq!(
        slot.state().label(),
        "running",
        "a restart through the second session keeps the first map"
    );
    assert!(
        fixture.launches().len() > launched,
        "the restart launched the server again"
    );
    drop(workspace);
    drop(second_session);
    drop(first_session);
    host.shutdown();
}

#[test]
fn a_rebind_to_a_new_root_uses_the_calling_map() {
    let Some((here, _here_bin)) = path_fixture("env-rebind-here", "structural-env-here") else {
        return;
    };
    let Some((there, there_bin)) = path_fixture("env-rebind-there", "structural-env-there") else {
        return;
    };
    // The binder's map names only the other root's wrapper. `bind`, not
    // `agent_started`, so the session carries the rebind the
    // `workspace` call travels on.
    let env = env_with_path(&there_bin);
    let host = Arc::new(Host::new());
    let session = host.bind(AgentId::new("a"), &here.root, &env);
    session.activate(None);
    assert!(
        here.launches().is_empty(),
        "nothing on the binding map resolves the first root's wrapper"
    );
    let rebound = session
        .elsewhere(Some(there.root.to_str().expect("fixture path is UTF-8")))
        .expect("a rebind binds the other root");
    rebound.activate(None);
    assert!(
        !there.launches().is_empty(),
        "the rebound workspace starts its server on the calling map"
    );
    drop(rebound);
    drop(session);
    host.shutdown();
}

#[test]
fn a_host_variable_absent_from_the_map_stays_absent() {
    let Some((fixture, bin)) = path_fixture("env-noleak", "structural-env-mock") else {
        return;
    };
    assert!(
        std::env::var_os("HOME").is_some(),
        "the test host has a HOME to withhold"
    );
    let mut env = env_with_path(&bin);
    env.remove(std::ffi::OsStr::new("HOME"));
    let host = Arc::new(Host::new());
    let session = host.agent_started(AgentId::new("a"), &fixture.root, &env);
    session.activate(None);
    assert!(
        !fixture.launches().is_empty(),
        "the server starts without HOME in its map"
    );
    let dump = std::fs::read_to_string(fixture.root.join("server-env.log")).unwrap();
    assert!(
        !dump.lines().any(|line| line.starts_with("HOME=")),
        "a host variable absent from the map stays absent from the server"
    );
    drop(session);
    host.shutdown();
}

#[test]
fn a_non_unicode_variable_survives_the_map() {
    use std::os::unix::ffi::OsStrExt;
    let Some((fixture, bin)) = path_fixture("env-nonunicode", "structural-env-mock") else {
        return;
    };
    let mut env = env_with_path(&bin);
    env.insert(
        OsString::from("STRUCTURAL_TEST_NONUNICODE"),
        std::ffi::OsStr::from_bytes(b"\xff\xfe not UTF-8 \x80").to_owned(),
    );
    let host = Arc::new(Host::new());
    let session = host.agent_started(AgentId::new("a"), &fixture.root, &env);
    session.activate(None);
    assert!(
        !fixture.launches().is_empty(),
        "the server starts with a non-Unicode variable in its map"
    );
    let dump = std::fs::read(fixture.root.join("server-env.log")).unwrap();
    assert!(
        String::from_utf8_lossy(&dump).contains("STRUCTURAL_TEST_NONUNICODE="),
        "the non-Unicode variable reaches the server"
    );
    drop(session);
    host.shutdown();
}
