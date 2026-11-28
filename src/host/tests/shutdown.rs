//! Shutdown admission is tested separately from frontend signal delivery.
use super::*;
use std::sync::mpsc;
use std::time::Duration;

/// Soft shutdown stops the servers at once, as an editor closing does: the
/// held operation's next server request fails rather than holding the
/// shutdown open, while completion still waits for the operation itself to
/// return, so its local work finishes (`docs/shutdown.md`).
#[test]
fn soft_shutdown_stops_servers_at_once_and_waits_for_the_admitted_operation() {
    let fixture = fixture!("soft-operation");
    let host = std::sync::Arc::new(Host::new());
    let session = bound(&host, "a", &fixture.root);
    let pids = fixture.launches();
    let operation = session.acquire(None, None).unwrap();
    host.request_shutdown();
    assert!(session.acquire(None, None).is_err());
    assert!(host.lifetime.song.guard_count() > 0);
    // Stopping sets the server's terminate flag before queueing anything,
    // so the owner begins its exit before it takes this request off its
    // queue, and refuses it.
    for server in operation.running() {
        assert!(
            server
                .request("test/after-soft-stop", serde_json::json!({}))
                .is_err()
        );
    }
    let (done, completed) = mpsc::channel();
    let waiter = {
        let host = std::sync::Arc::clone(&host);
        std::thread::spawn(move || {
            host.wait_shutdown();
            done.send(()).unwrap();
        })
    };
    // The held operation is a structural barrier, not a timing assumption.
    assert!(completed.try_recv().is_err());
    drop(operation);
    completed.recv_timeout(Duration::from_secs(10)).unwrap();
    waiter.join().unwrap();
    assert!(pids.iter().copied().all(|pid| !alive(pid)));
}

#[test]
fn completion_covers_admission_before_any_launch_election() {
    let host = std::sync::Arc::new(Host::new());
    // Exactly the token `start` acquires before touching the slot's election.
    let admission = host.lifetime.admit().unwrap();
    host.request_shutdown();
    assert!(host.lifetime.admit().is_err());
    assert_eq!(host.lifetime.song.guard_count(), 1);
    let (done, completed) = mpsc::channel();
    let waiter = {
        let host = std::sync::Arc::clone(&host);
        std::thread::spawn(move || {
            host.wait_shutdown();
            done.send(()).unwrap();
        })
    };
    assert!(completed.try_recv().is_err());
    drop(admission);
    completed.recv_timeout(Duration::from_secs(5)).unwrap();
    waiter.join().unwrap();
}

#[test]
fn force_reaches_running_processes_while_workspace_is_held() {
    let fixture = fixture!("force-held-operation");
    let host = std::sync::Arc::new(Host::new());
    let session = bound(&host, "a", &fixture.root);
    let pids = fixture.launches();
    let operation = session.acquire(None, None).unwrap();
    host.request_shutdown();
    let (done, completed) = mpsc::channel();
    let waiter = {
        let host = std::sync::Arc::clone(&host);
        std::thread::spawn(move || {
            host.wait_shutdown();
            done.send(()).unwrap();
        })
    };
    host.force_shutdown();
    host.force_shutdown();
    // A request made through the still-held workspace fails without requiring
    // that workspace lock to be released for force to reach the owner.
    for server in operation.running() {
        assert!(
            server
                .request("test/after-force", serde_json::json!({}))
                .is_err()
        );
    }
    drop(operation);
    completed.recv_timeout(Duration::from_secs(10)).unwrap();
    waiter.join().unwrap();
    host.wait_shutdown();
    assert!(pids.iter().copied().all(|pid| !alive(pid)));
}

/// How long a test waits on another thread before calling it a deadlock.
/// Generous, because the machine is shared: nothing here measures it.
const DEADLOCK: Duration = Duration::from_secs(30);

/// A launcher waiting on the workspace lock when shutdown is claimed stops
/// its own child instead of publishing it, and the sweep does not start
/// until it has — so the sweep's `Cold` is the last write to the slot
/// (`docs/shutdown.md`).
///
/// The interleaving is picked by locks and the mock's log, not by time.
/// The test holds the workspace without admission, as a raw guard does,
/// and demands a server that is not running; the launch elected for it
/// handshakes and warms its index, and the mock records `SYMBOLS` under
/// the new pid when the warm's last request arrives. From there the
/// launcher has only local work and the lock between it and publication,
/// and the test is holding the lock. A second admission, the test's own,
/// keeps the sweep back after the launcher returns, so the slot can be
/// read as the launcher left it before the sweep overwrites it.
#[test]
fn a_launcher_parked_on_the_workspace_lock_stops_its_child_before_the_sweep() {
    let fixture = fixture!("parked-launcher");
    fixture.write_config_with_modes(&fixture.root, None, Some("indexes"));
    let host = std::sync::Arc::new(Host::new());
    let session = bound(&host, "a", &fixture.root);
    let before = fixture.launches();
    assert_eq!(before.len(), 2, "both servers started: {before:?}");

    let mut held = session.workspace();
    let index = held.index_of("pyright").expect("pyright is up");
    let slot = std::sync::Arc::clone(&held.slots()[index]);
    drop(held.stop(index));
    let admission = host.lifetime.admit().unwrap();

    let (activated, activation) = mpsc::channel();
    let demand = {
        let session = session.clone();
        let scope = fixture.root.join("src/helper.py");
        std::thread::spawn(move || {
            session.activate(Some(&scope));
            activated.send(()).unwrap();
        })
    };
    let mut pid = None;
    assert!(
        fixtures::wait_until(|| {
            pid = fixture
                .events()
                .into_iter()
                .find(|event| event.kind == "SYMBOLS" && !before.contains(&event.pid))
                .map(|event| event.pid);
            pid.is_some()
        }),
        "the new launch warmed its index: {:?}",
        fixture.events()
    );
    let pid = pid.unwrap();
    assert_eq!(
        host.lifetime.song.guard_count(),
        2,
        "the test's admission and the parked launcher's are both outstanding"
    );

    host.request_shutdown();
    let (done, completed) = mpsc::channel();
    let waiter = {
        let host = std::sync::Arc::clone(&host);
        std::thread::spawn(move || {
            host.wait_shutdown();
            done.send(()).unwrap();
        })
    };
    assert!(
        activation.try_recv().is_err(),
        "the launch cannot leave Starting while the lock is held"
    );
    assert!(completed.try_recv().is_err());

    drop(held);
    activation
        .recv_timeout(DEADLOCK)
        .expect("the parked launch ends once the lock is free");
    demand.join().unwrap();
    let state = slot.state();
    assert_eq!(state.label(), "failed", "{state:?}");
    assert!(
        state
            .reason()
            .unwrap_or_default()
            .contains("shut down while this server was starting"),
        "the launcher saw the claim under the lock: {state:?}"
    );
    assert!(
        !alive(pid),
        "the launcher reaped its own child before leaving Starting"
    );
    assert!(
        session.workspace().index_of("pyright").is_none(),
        "nothing was published"
    );
    assert!(
        completed.try_recv().is_err(),
        "the sweep is still waiting on the test's admission"
    );

    drop(admission);
    completed
        .recv_timeout(DEADLOCK)
        .expect("the shutdown completes once every admission is back");
    waiter.join().unwrap();
    assert!(
        session
            .workspace()
            .slots()
            .iter()
            .all(|slot| slot.state().label() == "not started"),
        "the sweep's cold is the last word on every slot"
    );
    assert!(
        before.iter().copied().all(|pid| !alive(pid)),
        "the sweep reaped what was running: {before:?}"
    );
}

/// Two `shutdown` calls at once share one shutdown, and neither returns
/// until its sweep has reaped every child (`docs/shutdown.md`). The MCP
/// front end never makes two; an embedded host with several threads can.
///
/// The first caller is held **inside** the sweep, not before it: the test
/// holds the workspace lock without admission, so the first caller passes
/// the completion wait, takes every entry out of the map, and then waits
/// for that lock. An empty map is the sign it got there. A second caller
/// arriving then finds nothing left to sweep; without the shared
/// completion it would return before the first caller's sweep has run.
///
/// The children's exits began when admission closed, so they may be gone
/// before the sweep runs; what the sweep alone does is mark the slots
/// cold, and it cannot while the test holds the lock. Each caller reads
/// the slots, without that lock, and the children the moment it returns.
#[test]
fn concurrent_shutdowns_each_return_after_the_one_sweep() {
    let fixture = fixture!("concurrent-shutdown");
    let host = std::sync::Arc::new(Host::new());
    let session = bound(&host, "a", &fixture.root);
    let pids = fixture.launches();
    assert!(!pids.is_empty(), "the workspace started its servers");
    let entry = std::sync::Arc::clone(
        host.lock()
            .values()
            .next()
            .expect("the binding created a workspace"),
    );

    let held = session.workspace();
    let (returned, returns) = mpsc::channel();
    let caller = |name: &'static str, entering: Option<mpsc::Sender<()>>| {
        let host = std::sync::Arc::clone(&host);
        let entry = std::sync::Arc::clone(&entry);
        let pids = pids.clone();
        let returned = returned.clone();
        std::thread::spawn(move || {
            if let Some(entering) = entering {
                entering.send(()).unwrap();
            }
            host.shutdown();
            let swept = entry
                .slots_snapshot()
                .iter()
                .all(|slot| matches!(slot.state(), SlotState::Cold));
            let reaped = pids.iter().copied().all(|pid| !alive(pid));
            returned.send((name, swept && reaped)).unwrap();
        })
    };

    let first = caller("first", None);
    assert!(
        fixtures::wait_until(|| host.lock().is_empty()),
        "the first caller reached the sweep"
    );
    let (entering, entered) = mpsc::channel();
    let second = caller("second", Some(entering));
    entered.recv_timeout(DEADLOCK).unwrap();
    assert!(
        returns.try_recv().is_err(),
        "neither caller returns while the sweep is held"
    );

    drop(held);
    for _ in 0..2 {
        let (name, reaped) = returns
            .recv_timeout(DEADLOCK)
            .expect("both callers return once the lock is free");
        assert!(
            reaped,
            "the {name} caller returned before the sweep had run and every child was reaped"
        );
    }
    first.join().unwrap();
    second.join().unwrap();

    // One state, and it only moves forward: a later call finds the
    // shutdown complete and returns, and nothing is admitted again.
    let (done, completed) = mpsc::channel();
    let third = {
        let host = std::sync::Arc::clone(&host);
        std::thread::spawn(move || {
            host.shutdown();
            done.send(()).unwrap();
        })
    };
    completed
        .recv_timeout(DEADLOCK)
        .expect("a shutdown after the shutdown returns");
    third.join().unwrap();
    assert!(host.is_shutting_down());
    assert!(session.acquire(None, None).is_err());
    assert!(
        session
            .workspace()
            .slots()
            .iter()
            .all(|slot| slot.state().label() == "not started"),
        "every slot is cold"
    );
}

/// A call blocked on a server that is alive and never answers is failed by
/// a plain soft shutdown, with no force: the server's exit begins when
/// admission closes, the server never acknowledges it, and the kill at the
/// end of the grace window fails the request still pending. The shutdown
/// returns after about one grace, with every child reaped
/// (`docs/shutdown.md`).
///
/// The mock's log is the barrier: `NEVER` says the request is on the
/// server, `SHUTDOWN` that the polite request reached it too. The window
/// ran to its end because nothing acknowledged it, so the lower bound is
/// structural; the upper bound is generous, since the machine is shared.
#[test]
fn soft_shutdown_fails_a_call_wedged_on_its_server_within_one_grace() {
    let fixture = fixture!("wedged-call");
    // pyright, whose readiness is standard idleness: rust-analyzer's waits
    // for a quiescence report this mock never sends, so a request to it
    // would be held here rather than reach the server.
    fixture.write_config_with_modes(&fixture.root, None, Some("wedged"));
    let host = std::sync::Arc::new(Host::new());
    let session = bound(&host, "a", &fixture.root);
    let pids = fixture.launches();
    let wedged = fixture
        .events()
        .into_iter()
        .find(|event| event.kind == "START" && event.server == "pyright")
        .expect("the wedged server started")
        .pid;

    let (answered, answer) = mpsc::channel();
    let call = {
        let session = session.clone();
        std::thread::spawn(move || {
            let result = session.call(None, None, |operation| {
                let index = operation.index_of("pyright").expect("pyright is up");
                operation
                    .server(index)?
                    .request("test/never", serde_json::json!({}))
            });
            answered.send(result).unwrap();
        })
    };
    let logged = |kind: &str| {
        fixture
            .events()
            .iter()
            .any(|event| event.kind == kind && event.pid == wedged)
    };
    assert!(
        fixtures::wait_until(|| logged("NEVER")),
        "the request reached the server"
    );

    let grace = crate::lsp::handle::Settings::default().shutdown_grace;
    let started = Instant::now();
    let (done, completed) = mpsc::channel();
    let shutdown = {
        let host = std::sync::Arc::clone(&host);
        std::thread::spawn(move || {
            host.shutdown();
            done.send(started.elapsed()).unwrap();
        })
    };
    let elapsed = completed
        .recv_timeout(grace + DEADLOCK)
        .expect("a soft shutdown returns without force");
    shutdown.join().unwrap();
    // The call's admission is what the shutdown waited on, so its answer
    // is already sent.
    let error = answer
        .try_recv()
        .expect("the call returned before the shutdown did")
        .expect_err("a request the server never answered cannot succeed")
        .to_string();
    call.join().unwrap();
    assert!(
        error.contains("shut down") && !error.contains("forced"),
        "failed by the soft teardown: {error}"
    );
    assert!(logged("SHUTDOWN"), "the server was asked to exit first");
    assert!(
        elapsed >= grace,
        "the window ran to its end, since nothing acknowledged it: {elapsed:?}"
    );
    assert!(
        elapsed < grace * 4,
        "the shutdown took about one grace ({grace:?}), not more: {elapsed:?}"
    );
    assert!(
        pids.iter().copied().all(|pid| !alive(pid)),
        "every child is reaped: {pids:?}"
    );
}

/// An answer finished after the shutdown was requested is discarded, not
/// returned: a step that reads a refused follow-up as the server declining
/// — a declaration hop that stands, an outline gap — would otherwise hand a
/// degraded answer back as a success (`docs/shutdown.md`).
#[test]
fn an_answer_finished_across_a_shutdown_is_discarded() {
    let fixture = fixture!("discarded-answer");
    let host = Host::new();
    let session = bound(&host, "a", &fixture.root);
    let pids = fixture.launches();
    let mut declined = 0;
    let answer = session.call(None, None, |operation| {
        host.request_shutdown();
        // Each server's exit has begun, so each refuses; the body absorbs
        // the refusals as the declining steps do, and answers.
        declined = operation
            .running()
            .filter(|server| {
                server
                    .request("test/after-soft-stop", serde_json::json!({}))
                    .is_err()
            })
            .count();
        Ok("an answer missing what the servers would have said")
    });
    assert_eq!(declined, 2, "both servers refused the follow-up");
    assert_eq!(
        answer.unwrap_err().to_string(),
        crate::session::DISCARDED,
        "the call fails in place of its answer"
    );
    host.wait_shutdown();
    assert!(pids.iter().copied().all(|pid| !alive(pid)));
}

/// A call that has committed to writing files returns what it wrote
/// whatever the shutdown does afterwards; a commit once the shutdown is
/// requested is refused, so nothing is written (`docs/shutdown.md`). No
/// server takes part, so the scratch root has none.
#[test]
fn a_committed_call_answers_across_a_shutdown_and_a_late_commit_is_refused() {
    let (root, _) = fixtures::scratch("commit");

    let host = Host::new();
    let session = bound(&host, "a", &root);
    let applied = session.call(None, None, |operation| {
        operation.commit()?;
        host.request_shutdown();
        Ok("applied")
    });
    assert_eq!(applied.unwrap(), "applied");
    host.wait_shutdown();

    let host = Host::new();
    let session = bound(&host, "a", &root);
    let refused = session.call(None, None, |operation| {
        host.request_shutdown();
        operation.commit()?;
        Ok("applied")
    });
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("nothing was written"), "{error}");
    host.wait_shutdown();
}
