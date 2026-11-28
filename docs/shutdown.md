# Shutdown

Best-effort graceful shutdown, escalated by the caller. Implemented in
`src/host.rs`, `src/host/lifetime.rs`, `src/session.rs`, `src/lsp/handle.rs` (+
`handle/owner/lifecycle.rs`, `handle/child.rs`) and `src/main.rs`.

Priorities, in order: do not leave owned server processes running after a
controlled shutdown; avoid forcibly interrupting filesystem operations when
practical; do not hold the owner's exit for a server's work; keep the
implementation proportionate. A language server's state is a cache it
rebuilds on the next start, so a shutdown stops it as an editor closing
does: each server is asked to exit politely, given a short grace to
acknowledge, and killed. The grace bounds the acknowledgement, not the
server's work: a server that acknowledges `shutdown` is torn down then, with
whatever it had not answered.

## Three operations, not one

| call | does | blocks |
| --- | --- | --- |
| `request_shutdown()` | closes admission, starts every child's graceful exit | no |
| `force_shutdown()` | skips what is left of every child's grace: kill and reap now | no |
| `wait_shutdown()` | waits for admitted calls to return, then sweeps every workspace's servers | yes |

`shutdown()` is the convenience soft-request-plus-wait. Requesting must never
block on a workspace lock, protocol I/O, or completion — otherwise escalation
could not be issued while a soft shutdown is waiting, which is the whole
point of splitting them. Force is idempotent and monotonic: repeated requests
share one shutdown state, and a force during a wait escalates that same
shutdown rather than starting a second. Concurrent waits share it too:
`wait_shutdown` holds one completion lock from the admission wait through
the sweep, so a second caller — which finds the map already emptied —
returns only after the first caller's sweep has reaped every child.

Force means *force the servers*, not kill structural's own thread. The
process stays alive to unwind calls, reap children, and report results. A
call that a shutdown crosses, soft or forced, returns an explicit failure; it
never returns a successful partial answer.

## `Lifetime`: admission and reachability

`Lifetime` is cloned into every entry — shared state, not a copy, which is
what makes "one claim" true across workspaces, including a workspace acquired
*after* shutdown began. It holds a `Swansong` (completion tracking), a
`stopped` flag, and a registry of stop capabilities.

- **`admit()`** returns a `swansong::Guard` or refuses. It takes the same
  lock that closing admission takes, so completion cannot miss a participant
  that was about to start. Tool calls and launch elections both go through
  it, so an admitted call and a registered launch are covered by the same
  contract.
- **`stop()`** sets the claim **and** initiates the shutdown in one
  operation, and asks every registered child — starting or published — to
  begin its exit. Separating the claim from the initiation once cost an
  afternoon of hanging: a wait for a completion that was never initiated is
  indistinguishable from a slow shutdown.
- **`register(stopper)`** records a child's `Stopper` — the ability to say
  stop, and nothing else — as soon as it is spawned, so a shutdown can reach a
  child no workspace holds yet. It **refuses once stopping, and that check is
  inside the children lock on purpose**: reading the flag first and taking
  the lock second reopens the window it closes. A refused registration stops
  (or forces) the child on the spot.
- The `Registration` lives with the launch and then with the published
  server, through teardown. A stopped old instance dropping its registration
  cannot remove a replacement's capability, because the registration is keyed
  per launch.

## The disjunction that makes it safe

> **Every spawned child is either published and stopped by the sweep, or
> stopped by the launcher that spawned it.**

It holds because the claim is set before the sweep, and re-read by the
launcher inside the same workspace-lock hold that publishes: a launcher
publishing after the sweep would have had to see a clear flag that no longer
existed. The completion guards carry the *return* condition, not this
invariant.

"Stopped by the launcher" is a drop, not a call. From spawn until
`initialize` answers, the child's handle is owned by a `Spawning`
(`src/lsp/server.rs`), and the handle's `Drop` stops and reaps the child
before it returns. A launch that is refused registration drops the
`Spawning`; a rung whose handshake fails — before anything is sent, after
the server has answered, or after it died — gets an `Err` that has
already dropped it; a launch that may not publish drops the server. Each
path reaps on the spot, and a new error path inherits that without a
cleanup step to remember.

Two consequences that look like details and are not. The shutdown wait is
what makes the sweep's `Cold` final — a launch returns its guard only after
it has written to its slot, so no slot write lands after a `mark_cold`; and
the sweep takes each workspace's servers out **under** its lock but reaps
them **outside** it, because dropping a server joins threads and that lock is
the one a launcher needs to publish.

## Reaching a stuck call

A tool holds the workspace lock while it makes blocking LSP calls, and a
server can answer liveness probes indefinitely without ever answering the
request ([correctness.md](correctness.md)). Shutdown reaches such a call
through its server, not through the call: once a server's exit has begun it
refuses new requests, and its teardown — when it acknowledges `shutdown`, or
at the end of the grace window if it does not — fails every request still
pending. The call returns that error and its admission guard drops. Soft and forced shutdown
both reach servers through their `Stopper`s, which are held by the
`Lifetime`, **not** through the workspace, so neither takes a workspace or
host-map lock that the waiter may hold. Force only shortens the window.

An answer finished across a shutdown is not returned either. Some steps of a
call read a server's error as that server declining — a declaration hop that
stands, an outline gap — which fits a server that refuses and not one being
stopped. `Session::call`, the one path every tool takes on every front end,
reads the stopped flag after the tool body returns and replaces a successful
answer with an error saying it was discarded; errors pass through unchanged.
The flag is set before any server is told to stop, so a server error the
call saw because of the shutdown is always seen with the flag set. The cost
is an answer a server completed before it stopped: it is discarded too.

A rename in apply mode commits before it writes (`Operation::commit`): a
shutdown already requested fails it with nothing written; once committed, it
returns its applied summary whatever the shutdown does next. A preview, and
an apply that previews because its digest no longer matches, are answers
like any other and are discarded.

## Process ownership

`Stopper::stop` requests graceful LSP teardown; `Stopper::force` skips the
remaining grace window and abandons pending work. Teardown converges on one
path: a bounded graceful `shutdown`/`exit` attempt (`Settings::shutdown_grace`,
two seconds by default), then kill and reap the child **before** joining the
writer (a write blocked on a wedged server unblocks only when the pipe
closes), then bounded joins. Every waiter still registered is failed with the
reason; none is left hanging. Every child's window starts when admission
closes, and the sweep takes every workspace's servers out before dropping
any, so the windows run side by side: a host's shutdown takes about one
grace, however many servers it ran.

On Unix each server starts in its own **process group**; cleanup signals the
group before reaping its leader, and keeps the group identifier pinned until
signalling is finished so a stale id can never be signalled. Grandchildren
are terminated, not reaped by structural — it only reaps its own children.
Descendants that deliberately detach are outside the guarantee. Other
platforms retain direct-child cleanup only. Stop capabilities carry flags,
never PIDs, so they stay safe to hold and call after teardown.

## The front end: signals and EOF

Signal handlers are registered **before** root resolution and eager
startup, so a signal during startup is not missed. On Unix the first
SIGINT/SIGTERM/SIGHUP requests a soft shutdown and any subsequent signal
forces; no signal path performs blocking teardown and none calls
`process::exit`.

`serve` reads stdin through a poller that waits on stdin and a cancellation
descriptor together, which separates two things that look alike:

- **Real input EOF** (the harness went away) forces cleanup **in the
  reader**, not after dispatch returns — dispatch may still be blocked on a
  server that will never answer.
- **Synthetic cancellation** after a soft cleanup completes is not
  escalation: a cleanup thread ends input once admitted work has finished, and
  the serve loop drains its responses and returns naturally.

One-shot CLI dispatch (`structural-lsp definition choose`) keeps its behaviour: the
same `host.shutdown()` runs on the way out, and a failed run forces first.

## Limits, stated rather than fixed

- No crash-proof multi-file edit transaction. A rename writes and moves
  every file before it talks to a server again, so neither soft nor forced
  shutdown interrupts the edit itself; a filesystem error part-way can still
  leave it partly applied, and the failure names the step rather than
  claiming a rollback. A server that stops after the writes costs the
  re-sync, which the applied summary says.
- A caller that retains a raw `Session::workspace()` guard forever cannot be
  made to release it. `Session::call` is the supported path and releases
  the workspace before returning admission; the raw guard is a low-level
  escape hatch whose caller must release it before waiting.
- Signal support is Unix-specific. Uncatchable death of structural itself
  (SIGKILL) needs an external supervisor or an OS-specific parent-death
  mechanism; no in-process destructor can make that reliable.
- An embedding application that reaps structural's children independently is
  outside the contract.

Regressions are tested through a **real subprocess**, not inferred from host
tests: the first frontend implementation passed every host test and still
hung forever in `read` at EOF ([../journal/2026-09-16-shutdown-escalation.md](../journal/2026-09-16-shutdown-escalation.md)).
