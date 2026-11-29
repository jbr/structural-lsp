# Discovery: what a tree is, and which servers it calls for

Four layers, in `src/discovery/`, all of them pure functions over their
inputs. Nothing here starts a process, watches a filesystem, or takes a
lock — the whole subsystem returns values, and those values are what the
tests assert.

| layer | module | what it produces |
| --- | --- | --- |
| roots | `src/discovery/roots.rs` | where a project begins, and why |
| evidence | `src/discovery/evidence.rs` | the markers above a directory and the sources within it |
| catalogue | `src/discovery/catalogue.rs` | what a server is, what it serves, how it ranks |
| selection | `src/discovery/selection.rs` | plans, each naming a server and its reasons |

Beside them, `src/discovery/skip.rs` holds the rule every walk of a
workspace's tree skips directories by ([below](#what-a-walk-skips)).

Acquisition is connected. `Workspace::new` lays out one `ServerSlot` per
plan rather than one per configured adapter (`ownership.md`), so a server
no evidence calls for is never warmed and never appears in a message;
`Host::agent_started` keys a workspace on the project root the walk found
rather than on the working directory it was handed, so two agents in
sibling members of one cargo workspace share one server; and a slot holds
its plan's whole ladder, so a candidate that will not start is stepped
over rather than ending the matter. The catalogue itself is generated:
`src/bin/catalogue.rs` emits every measured server from the checked-in
evidence into the shipped entries ([`catalogue.md`](catalogue.md)), so a
score in the catalogue cannot exist without the run that produced it.

Warming is eager. Binding a workspace starts every server its evidence
calls for, each launch on its own thread and independent of the others
([`ownership.md`](ownership.md)), rather than waiting for the first query
or the first edit: rust-analyzer can take minutes to become useful, and an
agent that only reads code never edits a file. Two things are decided
rather than missing. Launches are not staggered or scheduled against CPU;
a limit can be added if experience calls for one. And a server that is not
installed is reported with its install hint and never installed.

The layout is not final. The workspace's own watcher re-runs this walk
when the tree changes ([`observation.md`](observation.md)): a tree that
grows a language gets its slot without a restart, and what warms is the
signal policy — a query starts the server it needs, and an interested
workspace warms a language the tree newly calls for, while an
observed-only workspace lays out the slot and starts nothing. This is
evidence maintenance, not freshness: a watcher reporting is not a claim
that any server's index is current.

## The root is the key, and only the key

`Workspace::root` is one path doing three unrelated jobs, and discovery
separates them because the right answer differs for each:

1. **What a server is told at startup.** Largely the server's own problem:
   rust-analyzer and gopls both locate the enclosing project from a
   directory well inside it, and answer about files outside the directory
   they were given (`reference/server-root-discovery.md`). A server that
   does not walk up is a fact about that server, and belongs in its
   catalogue entry.
2. **What answers are filtered against.** The caller's working directory,
   deliberately: an agent working in `crates/alpha` is asking about
   `crates/alpha`. `out_of_root` and `out_of_scope` already do this and
   already say what they removed (`resolution.md`).
3. **What the host keys a workspace by.** The sharing point, and what
   `roots` decides.

Because a key is only ever compared against another key, a key that comes
out wrong **costs sharing and never costs correctness** — what a caller is
told is filtered by job 2, which does not consult the key. That asymmetry
is why the rule can be simple.

### The rule

`Ancestry::gather` walks up from the working directory, bounded by the
nearest version-control root, collecting `PROJECT_MARKERS`. `root()` takes
the **outermost** marker in that span. No marker, or no repository: the
working directory is its own root.

- **Outermost, not nearest.** The nearest `Cargo.toml` above a workspace
  member is the member's, which keys sibling members apart and gives each
  its own server indexing the same tree. The outermost is the workspace —
  the boundary rust-analyzer chose for itself when started inside a
  member. This is Helix's convention rather than nvim-lspconfig's.
- **The VCS root bounds the search and is not the answer.** A repository
  holding `backend/Cargo.toml` and `tools/Cargo.toml` and no manifest of
  its own has two project roots. Answering with the repository would fuse
  unrelated projects into one server told to index everything.
- **The nearest repository wins,** so a submodule or nested checkout is
  its own span. A repository is a `.git` (or `.hg`, `.svn`, `.jj`) entry of
  either kind: a git worktree and a submodule hold a `.git` *file*, and a
  worktree nested inside its own repository — Claude Code's isolated
  worktrees live under `.claude/worktrees/` — read only directories as
  repositories would be keyed to the outer checkout's root, where its
  servers index the outer tree and never its own files.

`Root::reason` carries which of these applied, and `explain()` renders it
as a line. `host::workspace_key` is what calls it.

### The key and the view

Separating them is what lets sharing widen without answers widening. A
`Session` carries the working directory it was bound with as its **view**,
and that is what every user-facing path is relative to: `path` joins onto
it, references outside it are filtered and counted, and locations are
rendered relative to it. The workspace key is only what servers are shared
under and what they are told at startup.

So two agents in `crates/alpha` and `crates/beta` hold one workspace and
one server, and each is still answered about its own member. `Target`
carries the view, which is how it reaches resolution and the views without
any tool reaching for the key.

One consequence, decided rather than discovered: `structural.toml` is read
from the **project root**, since that is the workspace root. Configuration
comes from the project rather than from whichever directory an agent
happened to start in.

## Evidence is evidence, not proof

`Evidence::gather` pairs the ancestry with a downward scan of the root it
implies. The scan starts at the **root**, not the working directory: a
sibling member's sources belong to the same project.

`Sources` counts extensions, not descending into the directories every
walk of the tree skips (below) — build output and dependency trees
describe a toolchain's bookkeeping rather than what a project is written
in, and `node_modules` alone would make almost any tree look like
JavaScript. The scan stops at `FILE_BUDGET` files and records that it
did, because an extension absent from a partial scan is not evidence of
absence.

A marker says a project boundary is here. It does not say that any
particular server applies, or that its command exists. Evidence yields
candidates and reasons; the catalogue decides what to do with them.

## What a walk skips

Six walks read a workspace's tree: the evidence scan, each server's
census ([correctness.md](correctness.md)), the query boundary's filter on
watcher events and its restatement after an overflow, the directory
outline ([tools.md](tools.md)), and the search for a file to warm a
server's index with ([servers.md](servers.md)). All six skip by one rule,
`Skipping` in `src/discovery/skip.rs`, so "skipped" names the same
directories in each. A directory under the workspace root is skipped
when, in this order:

1. its name starts with `.` — version-control internals and tool state,
   unconditionally;
2. else the workspace's **`ignore` patterns** match it: gitignore lines
   rooted at the workspace root, from the `ignore` key of
   `structural.toml` or an embedder's `Config` ([servers.md](servers.md)).
   It is skipped on a plain match, and kept on a `!` match whatever git
   ignores;
3. else, inside a **git repository**, git ignores it: the `.gitignore`
   files from the repository's top — which may be above the workspace
   root — down to the directory's parent, the deeper taking precedence,
   then the repository's `info/exclude`, then the global
   `core.excludesFile`;
4. else, **outside a git repository** only, its name is in
   `SKIPPED_DIRECTORIES`.

**Git's rules, because the project has already stated them.** A
`.gitignore` is where a pnpm `node_modules`, a state directory holding
nested worktrees, or a `tmp/` is listed, under names no fixed list
anticipates; and a walk by a fixed list skips directories a project does
mean, such as a checked-in `vendor/` or `build/`. The repository is the
nearest `.git` entry, directory or file, at or above the root, found as
the upward walk finds its VCS root (`Vcs::nearest`). In a linked worktree `.git` is a file
naming the worktree's own git directory, and `info/exclude` is read from
the common directory that one names in `commondir`. Only directories are
judged: a git-ignored file in a directory that is not skipped is still
walked.

**The patterns come first** because they are the project's statement to
this tool, and they override git in both directions: a directory git
tracks but that only bloats an index can be skipped, and generated sources
in a directory git ignores — files included by `#[path]` or `include!` —
can be kept with a `!` pattern. What a `!` pattern keeps is the directory
it matches, not a child under a skipped parent: as in git, a walk that
skipped the parent never reaches the child, so keeping `target/generated/`
under an ignored `target/` takes
`["!/target/", "/target/*/", "!/target/generated/"]`.

**The name list is the fallback.** Outside a repository there is no such
statement to read, and the list is a fixed guess in its place.
**Hidden is unconditional:** hidden directories are tool state — `.git`,
`.venv`, an embedder's state directory, nested worktrees under `.claude/`
— and no answer a caller wants comes from inside one.

A `Skipping` is one walk's state. It reads `info/exclude` and the global
file when it is made, and each `.gitignore` the first time a judgment
under it needs it, and is dropped with the walk — so a `.gitignore` edited
mid-session is in effect from the next walk, with nothing to invalidate.
The `ignore` patterns are compiled once, when the workspace's
configuration loads (`IgnorePatterns`, from `Config::ignore_patterns`);
one that does not parse is the workspace's configuration error, as a
`structural.toml` that does not parse is, rather than a walk that
silently skips less. A walk judges a directory only after descending into
its parent, so each directory it skips is the topmost of what it leaves
out. The query boundary's filter is handed arbitrary paths, and judges
each directory between the root and the path from the root down, with one
`Skipping` for the whole drain. The directory outline judges only what is
under the directory it was named, so a directory named outright is listed
even when a walk from the root would skip it.

The `ignore` crate's walker drops ignored entries silently and has no call
that judges a single path; its per-file `Gitignore` matchers are used
instead, composed in the order above.

The census taken before a server is spawned holds the directories its walk
skipped, and they are sent in `initialize` for an adapter whose server
walks the tree itself: rust-analyzer reads no `.gitignore`
([servers.md](servers.md)).

## The catalogue ranks by what a server answered

A catalogue `Entry` is data — name, command, the languages and extensions
it serves, its rank, and its provenance. Adding a server is an entry, not
a build; `Adapter` (`servers.md`) remains only for protocol behaviour that
differs, and most entries need none.

Rank is a **measured score**: what the server answered when asked the
questions `definition`, `references` and `rename` ask, through structural's own tool
layer (`tests/conformance/`). Breadth of advertised capability is not the
metric and neither is how many editors ship a server — pylsp advertises
more than pyright and is worse on this path.

The order is total and stated, because determinism is asserted against a
stated order rather than against a second run:

1. score answered, descending;
2. editor consensus, descending — the one job consensus has, standing in
   for maintained-and-preferred among servers that answered equally well;
3. name, ascending.

An unmeasured entry ranks as zero answered. That is not a claim it is bad:
the premise is preferring what was verified, and the way to promote a
server is to measure it. It still wins when it is the only candidate.

There is **no admission threshold.** A bar would fire on a server that
initializes and serves nothing, whose causes are a bug of ours or a
project the operator never set up, and removing the only candidate for a
language improves neither.

`Score` cannot be constructed without a `Measurement` — server version,
structural revision, fixture revision, date. A score measures the pair:
four of the defects the first conformance run surfaced were structural's,
and one server went from two of seven to five of seven when this client
stopped misreading a legal range.

The shipped catalogue is generated: `src/bin/catalogue.rs` reads the
checked-in evidence (`tests/conformance/scores/`) and the dataset, and
emits every measured server as an entry carrying its score's provenance —
the measured set, its order, and the cuts behind it are
[`catalogue.md`](catalogue.md). A drift test fails when the shipped order
and the stated one part ways. Selection itself is unchanged by where the
entries come from: precedence is still explicit and ordered, an **override**
beats the **catalogue**, which beats a guess from evidence — a server named
in `structural.toml` is configured, keeping whatever measurement it carries,
while a name the catalogue does not know is added unscored.

## Selection is a function, not a side effect

`select(evidence, catalogue, overrides) -> Selection`. It returns plans,
declines, and unserved languages, and does nothing else.

A `Plan` carries the language it was chosen for, the root it would start
against, its `candidates` — every catalogue entry serving that language, in
rank order, the preferred one first — and `why`: a
list of `Reason` values, not prose, so a test can assert a plan is right
for the *right* reason. A `Declined` records a catalogue entry no plan
names and why: no evidence for its languages, disabled, or outranked. An
`Unserved` records a language the tree gives evidence for — a marker
implies it — that no catalogue entry or configured server serves, or whose
every server is disabled. It is not a decline, since there is no server to
decline; the workspace reports it to the operator once
([operator.md](operator.md)).

Precedence is explicit and ordered: an **override** beats the
**catalogue**, which beats a **guess from evidence**. `structural.toml` is
that layer (`servers.md`): naming a server configures it, `disabled = true`
takes it out of consideration — built-in or not, which configuration could
not express before — and a name the catalogue does not know is added
generically. A disabled entry is never validated, because `disabled = true`
on a server with no `command` is a statement about the project rather than
an incomplete definition.

Two reasons are kept apart on purpose. `HighestScore` means it outranked
named alternatives; `OnlyCandidate` means there was no one else. On a
machine with one server per language, which is the common case, only the
second is defensible. Selection knows nothing of what will actually start:
that is the ladder's, below, and it is reported as an `Attempt` on the slot
rather than folded back into a plan's reasons.

A plan is a **proposal**. Whether a server can start is acquisition's to
discover, and a failure there is reported rather than dropped.

Plans come out sorted by language, then by server, and that is also the
order the workspace's slots are in. Every collection the module builds is
ordered before it is read, because purity means the nondeterminism that
can reach selection arrives with its inputs — directory iteration order,
and any map whose iteration order is not fixed.

## Availability is initialization, and the ladder is bounded

A plan carries every candidate for its language in rank order, not just
the winner, and `Workspace::new` turns each plan into **one** slot holding
that whole list. A candidate is resolved to an adapter from the
`structural.toml` layout when the file or a built-in describes it
(`config::Layout::adapter`) and from the catalogue entry otherwise
(`config::adapter_for`) — which is the only way an alternative this
project never configured can be started at all.

`host::launch` walks that list. Each rung is spawned and handshaken with
no lock held; the first that initializes is published and the walk stops.
Three properties are deliberate:

- **Availability is successful initialization**, not an executable on
  `PATH`. A server that spawns and then fails its handshake is
  unavailable, and that is the case the ladder exists for. It is not
    "answers the questions the tools ask" — a server that initializes and
  serves nothing is a real state, but every observed case is a bug of ours
  or a project that was never set up, so stepping over it would route
  around the thing worth fixing; it stays a candidate and scores what it
  answers ([`catalogue.md`](catalogue.md)).
- **The walk is bounded by the list.** Every candidate is tried at most
  once, and the list ends. Nothing retries and no timer decides anything.
- **Failures are retained, never swallowed.** Each rejected candidate is
  an `Attempt` on the slot — server, reason, install hint — kept whether
  the walk went on to succeed or ran out. A ladder that runs out fails
  naming every candidate rather than only the last, and a ladder that
  succeeded on its second rung says so in the result footer
  (`Workspace::descriptions`). A fallback that hides the reason it fell
  back is worse than no fallback.

A failure that is *not* the candidate's — the host shutting down, or a
workspace still busy past the publication bound — ends the launch instead
of advancing it, because the next candidate would meet the same wall.

`mark_cold` resets the ladder along with the state, so a later demand
walks it from the top: a candidate that failed once is not excluded
forever — clearing a failure on the clock is the idle sweep's
([`observation.md`](observation.md)).

Two plans naming the same server become one slot — one server is one
process however many languages it was planned for — and that slot's ladder
is the **intersection** of the two, in the first plan's order. Falling
back to a candidate that serves only one of the languages would quietly
drop the other, and a slot that answers for less than it was laid out for
is worse than one with a shorter ladder.
