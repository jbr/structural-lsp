# The transport: one language server, four threads

`src/lsp/handle.rs` (+ `src/lsp/handle/`) runs one language server as a child
process and exposes a blocking `ServerHandle`; `src/lsp/server_log.rs` is
where the server's stderr goes. Underneath it are three pure
modules with no I/O: `src/lsp/framing.rs` (the wire), `src/lsp/jsonrpc.rs`
(classification) and `src/lsp/handlers.rs` (replies to server-initiated
requests).

Nothing here waits for a tool call to make progress, and nothing blocks a
caller in order to keep the protocol moving.

## The threads

- **reader** — turns the child's stdout into frames and pushes them,
  blocking, into the owner's inbox. Backpressure lands on the child, never on
  a caller: callers' commands go to a queue of their own (below).
- **owner** — holds *every* piece of protocol state (pending requests, open
  progress tokens, the readiness policy, the diagnostic event log), answers
  server-initiated requests, and is the only thread that touches any of it.
- **writer** — owns the child's stdin, so wire order is enqueue order and a
  server that stops reading blocks only this thread.
- **stderr reader** — drains the child's stderr into the host's server log,
  line by line (below), so a server never blocks on a full stderr pipe.

Callers hold a `ServerHandle` (every method takes `&self`) and block on
`request`, `notify` and `wait_ready`. When idle the owner wakes at most
`CONTROL_TICK` (250 ms) apart to re-check the terminate flag and overdue
operations: a control-plane wake-up, not a settle delay. Nothing is processed
on a tick that carried no message, and a readiness wait completes on the
message that satisfies it, never on a tick.

## The one timer

Every blocking call is bounded by exactly one timer, the **inactivity
backstop**. It starts when the operation is admitted, is reset by every
message the server sends (progress reports included), and trips only when the
server has been silent that long. A **liveness probe** (`$/structural/ping`,
under the `$/` prefix so the spec's `MethodNotFound` obligation applies) is
sent after `probe_after` of silence with work pending; one probe is
outstanding at a time. The reply is activity like any other. So the backstop
means "silent *and* not answering probes for this long", and a server that
answers probes but never finishes is alive and stuck — see
[correctness.md](correctness.md) for why that is the deliberate boundary.

## The readiness generation

The owner counts every transition to not-ready it observes, comparing
readiness before and after each message it applies. `ServerHandle::query`
is the semantic request: held in the owner (`owner/query.rs`) until the
server is ready, written with the count current at the write, and its
response set aside — into the event log, the request held to be written
again — when the count has moved and the server is still not ready as
the response arrives; work that began and ended before it does not. Held requests count as
pending operations and are bounded by the backstop like a readiness
wait. `request` is the unguarded path, used for `initialize`, and the
`Snapshot` carries the count and how many answers were set aside
([correctness.md](correctness.md)).

`STRUCTURAL_WIRE=1` traces every frame to stderr, each incoming one with
its body truncated to 240 characters, and each set-aside answer.

## Bounds

Every queue is bounded and admission never blocks a caller. The caps in
`Settings` count messages, frames, operations and tokens — not bytes; a
single frame is bounded by `framing::MAX_FRAME_BYTES` inbound and by the
caller outbound.

| setting | default | bounds |
| --- | --- | --- |
| `inbound_cap` | 1024 | messages queued for the owner: server frames, the writer's reports, callers' doorbells |
| `command_cap` | 256 | commands queued by callers for the owner |
| `writer_cap` | 64 | frames queued for the writer |
| `pending_cap` | 256 | admitted operations not yet finished |
| `progress_token_cap` | 4096 | progress tokens open at once; a server past this is treated as broken |
| `event_cap` | 2000 | diagnostic event-log entries retained, oldest dropped |
| `backstop` | 90 s | the inactivity backstop |
| `probe_after` | 20 s | silence, with work pending, before a probe |
| `shutdown_grace` | 2 s | graceful `shutdown`/`exit` before the child is killed |

A caller whose operation cannot be queued gets an error naming the queue. The
queue a caller is admitted to is the command queue, which nothing the server
sends counts against: a server emitting notifications faster than the owner
drains them fills the inbox and blocks the reader, and a caller is still
admitted. When the two shared one inbox, a caller's `try_send` landing on
the inbox a flood held full was refused, so a notification burst decided
whether a query was admitted. A caller queues its command and then rings a
doorbell in the inbox to wake the owner; a doorbell that finds the inbox
full is dropped, because a full inbox wakes the owner anyway, and the owner
drains the command queue — at most `command_cap` per wake — after every
wake, message or tick. Each caller blocks on its own command, so the queue
holds at most one per calling thread.

The one place a full queue is fatal is a **required** frame — the reply to a
server-initiated request — which is never dropped silently; the connection is
terminated instead.

`Snapshot` is the routine readout (label, `ready`, open tokens, pending
operations, a one-line summary of the last message and how long ago, and the
failure reason once a connection has failed). It deliberately does not carry
the event log; `capture_events` is the diagnostic path.

## A server's stderr

A server's stderr is piped, not inherited. Inherited, a server's own log
lines — rust-analyzer's `WARN notify error: …` — went straight to the
terminal of whatever process embedded structural, outside that process's
logging and its levels, and a server orphaned by a host that died kept
writing to the dead host's terminal.

The stderr reader reads the pipe line by line and hands each line to the
`ServerLog` in `Settings::log`, as a `ServerLine`: the server's adapter
name, the workspace root it was started for, and the text. Each line is
delivered without its `\n` or `\r\n`, with invalid UTF-8 replaced rather
than the line dropped. A line longer than `LINE_CAP` (16 KiB) is cut there
and delivered with a marker naming the cap, and the rest of it is read up
to its newline and dropped, so a server printing without newlines costs a
bounded buffer. A last line with no newline is delivered when the pipe
ends.

Every byte is read whatever the sink does: the server blocks on a write
once the pipe is full, so a sink that stopped reading would stall the
server, and with it the handshake or query waiting on it. A sink is
called on the stderr thread, in the order the server wrote, and returns
promptly. One that panics is not called again for that server, and the
rest of the server's stderr is read and dropped.

The sink is the host's, set by `Host::with_server_log` before any agent
binds and cloned into each workspace like the operator, and
`LspServer::spawn` attributes it to its adapter and root. The default,
`server_log::Prefixed`, writes each line to the process's own stderr as
`<server> (<root>): <line>`; an MCP client reads `structural-lsp
serve`'s stderr into its log, so there a standalone server's lines are in
that log, attributed. A handle spawned outside a workspace attributes its lines to
its executable. This is not the operator channel
([operator.md](operator.md)): an operator event is a host transition,
reported once, and a server's log is whatever it prints, as often as it
prints it.

The stderr reader is the one worker never joined. It ends at the end of
the pipe, and a descendant that left the server's process group while
holding the write end can delay that indefinitely; a teardown that
waited for it would no longer be bounded by the grace window
([shutdown.md](shutdown.md)). It is detached at spawn and holds only the
pipe and the sink.

## Framing and classification

LSP stdio framing is `Content-Length` header blocks around JSON bodies.
mcplease has no LSP framer — its `stdio` is newline-delimited MCP — so this
pair is hand-written. Both directions bound allocation, and the header block
is read one byte at a time so the caps apply *before* any body is sized from
a hostile `Content-Length`.

`jsonrpc.rs` classifies a frame before serde collapses shapes. The
non-obvious case: an explicit `"result": null` is a valid empty answer, while
a response with no `result` member at all is malformed. serde maps both to
`None`, so the distinction is captured from the raw object first.

## Replies to the server

`handlers.rs` decides the reply to each server-initiated request as a pure
function with no I/O, so the policy is testable without a process; the
transport only serializes what it returns. `workspace/applyEdit` is **always**
declined with `{"applied": false}`, whatever edit it carries — structural
applies edits itself, from results it asked for ([tools.md](tools.md)).

## Teardown

`ServerHandle::shutdown` and `Drop` both set a terminate flag the owner
checks on every wake *and* try to queue a graceful shutdown command: the flag
is the reliable path when the inbox is full, the command the fast one. Both
converge on the sequence in [shutdown.md](shutdown.md). A worker thread that
cannot be joined within `JOIN_GUARD` (2 s) is detached — a reader can be
stranded by a grandchild that inherited the server's stdout, and the thread
holds nothing but a dead pipe. The stderr reader is not joined at all
(above).
