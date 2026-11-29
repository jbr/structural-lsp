//! Which directories a walk of a workspace's tree does not descend into
//! (`docs/discovery.md`).
//!
//! Every walk of a workspace's tree skips by this one rule: the evidence
//! scan, a server's census, the query boundary's event filter and its
//! overflow restatement, the directory outline, and the warm-up's search.
//! So "skipped" names one set of directories everywhere. A directory under
//! the workspace root is skipped when:
//!
//! 1. its name starts with `.` — tool state and version-control internals,
//!    unconditionally;
//! 2. else, the workspace's `ignore` patterns match it ([`IgnorePatterns`]):
//!    it is skipped on a plain match, and kept on a `!` match whatever git
//!    ignores;
//! 3. else, inside a git repository, git ignores it: the `.gitignore` files
//!    from the repository's top down to its parent, the deeper taking
//!    precedence, then the repository's `info/exclude`, then the global
//!    `core.excludesFile`;
//! 4. else, outside a git repository only, its name is in
//!    [`SKIPPED_DIRECTORIES`].
//!
//! A [`Skipping`] is one walk's state. It reads the repository's exclude
//! files when it is made and each `.gitignore` the first time a judgment
//! needs it, and is dropped with the walk, so a `.gitignore` edited
//! mid-session takes effect at the next walk with nothing to invalidate.
//!
//! The `ignore` crate's own walker drops ignored entries silently and has
//! no call that judges one path; its matchers are used here one file at a
//! time instead, with the precedence above composed by hand.

use super::roots::Vcs;
use anyhow::{Result, anyhow};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Directories skipped by name outside a git repository: build output,
/// dependency trees, and version-control internals. Their contents
/// describe a toolchain's bookkeeping rather than what the project is
/// written in — `node_modules` alone would make almost any tree look like
/// a JavaScript project. Inside a repository, git's ignore rules answer
/// the same question for the project at hand, and this list is not
/// consulted.
pub const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".jj",
    "node_modules",
    "target",
    "build",
    "dist",
    "vendor",
    "venv",
    ".venv",
    ".tox",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "zig-cache",
    "zig-out",
    ".stack-work",
    "_build",
    "Pods",
    ".gradle",
];

/// The workspace's `ignore` patterns, compiled: gitignore lines matched
/// against a directory's path relative to the workspace root, and judged
/// before git's rules.
///
/// Compiled once per workspace, when its configuration loads, so a pattern
/// that does not parse is a configuration error rather than a walk that
/// silently skips less. The default holds no patterns.
#[derive(Clone, Debug, Default)]
pub struct IgnorePatterns(Option<Gitignore>);

impl IgnorePatterns {
    /// Compile `lines`, each a gitignore pattern rooted at the workspace
    /// root.
    pub fn new(lines: &[String]) -> Result<Self> {
        if lines.is_empty() {
            return Ok(Self::default());
        }
        // Rooted at the empty path: a candidate is handed over already
        // relative to the workspace root, so there is nothing to strip.
        let mut builder = GitignoreBuilder::new("");
        for line in lines {
            builder.add_line(None, line).map_err(|error| {
                anyhow!("`ignore`: `{line}` is not a gitignore pattern: {error}")
            })?;
        }
        let matcher = builder
            .build()
            .map_err(|error| anyhow!("`ignore`: {error}"))?;
        Ok(Self(Some(matcher)))
    }

    /// What the patterns say about the directory at `relative`: skipped,
    /// kept, or `None` when no pattern matches it.
    fn verdict(&self, relative: &Path) -> Option<bool> {
        verdict(self.0.as_ref()?.matched(relative, true))
    }
}

/// One walk's judgment of which directories under a workspace root it
/// skips: the rule on the module, with the ignore files it has read so far.
pub struct Skipping {
    root: PathBuf,
    patterns: IgnorePatterns,
    /// `None` outside a git repository, where the name list applies.
    git: Option<GitRules>,
}

impl Skipping {
    /// Begin a walk of the tree under `root`, the workspace root its
    /// patterns are relative to.
    pub fn new(root: &Path, patterns: &IgnorePatterns) -> Self {
        Self {
            root: root.to_path_buf(),
            patterns: patterns.clone(),
            git: GitRules::for_root(root),
        }
    }

    /// Whether a walk skips `directory`, a directory below the root.
    ///
    /// Judged on the directory alone: its ancestors are the walk's to have
    /// judged first, and a walk that skips a directory never reaches what
    /// is under it.
    pub fn skipped(&mut self, directory: &Path) -> bool {
        let Some(name) = directory.file_name() else {
            return false;
        };
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            return true;
        }
        if let Ok(relative) = directory.strip_prefix(&self.root)
            && let Some(skipped) = self.patterns.verdict(relative)
        {
            return skipped;
        }
        match &mut self.git {
            Some(git) => git.ignores(directory),
            None => SKIPPED_DIRECTORIES.contains(&name.as_ref()),
        }
    }

    /// Whether `path` lies under a directory a walk from the root skips:
    /// each directory between the root and `path` is judged, from the root
    /// down. A path outside the root is not judged here.
    pub fn under_skipped(&mut self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        let Some(parent) = relative.parent() else {
            return false;
        };
        let mut directory = self.root.clone();
        for component in parent.components() {
            directory.push(component);
            if self.skipped(&directory) {
                return true;
            }
        }
        false
    }
}

/// What git ignores in the repository a workspace root is in.
struct GitRules {
    /// The working tree's top: the directory holding `.git`, which the
    /// repository-wide files are rooted at.
    top: PathBuf,
    /// The repository's `info/exclude`.
    exclude: Gitignore,
    /// The global `core.excludesFile`.
    global: Gitignore,
    /// Each directory's `.gitignore`, read the first time a judgment needs
    /// it; `None` for a directory without one.
    files: HashMap<PathBuf, Option<Gitignore>>,
}

impl GitRules {
    /// The rules for the nearest repository at or above `root`, when that
    /// repository is git's.
    fn for_root(root: &Path) -> Option<Self> {
        let vcs = Vcs::nearest(root).filter(|vcs| vcs.kind == "git")?;
        let top = vcs.path;
        let exclude = common_dir(&top)
            .map(|common| {
                let mut builder = GitignoreBuilder::new(&top);
                // A missing or unreadable file is read as no patterns, as
                // in git; a bad line is dropped and the rest kept.
                let _ = builder.add(common.join("info").join("exclude"));
                builder.build().unwrap_or_else(|_| Gitignore::empty())
            })
            .unwrap_or_else(Gitignore::empty);
        // Rooted at the working tree's top, which is what git anchors a
        // global pattern's leading `/` to.
        let (global, _) = GitignoreBuilder::new(&top).build_global();
        Some(Self {
            top,
            exclude,
            global,
            files: HashMap::new(),
        })
    }

    /// Whether git ignores `directory`. The `.gitignore` files from its
    /// parent up to the top are consulted nearest first, then
    /// `info/exclude`, then the global file, and the first with a pattern
    /// matching it has the verdict.
    fn ignores(&mut self, directory: &Path) -> bool {
        if let Some(parent) = directory.parent()
            && parent.starts_with(&self.top)
        {
            for holder in parent.ancestors() {
                if let Some(gitignore) = self.file_in(holder)
                    && let Some(ignored) = verdict(gitignore.matched(directory, true))
                {
                    return ignored;
                }
                if holder == self.top {
                    break;
                }
            }
        }
        [&self.exclude, &self.global]
            .into_iter()
            .find_map(|file| verdict(file.matched(directory, true)))
            .unwrap_or(false)
    }

    /// The `.gitignore` in `directory`, read on first use.
    fn file_in(&mut self, directory: &Path) -> Option<&Gitignore> {
        if !self.files.contains_key(directory) {
            // Rooted at the file's own directory; a missing file is an
            // empty matcher, kept as `None`.
            let (gitignore, _) = Gitignore::new(directory.join(".gitignore"));
            let present = (!gitignore.is_empty()).then_some(gitignore);
            self.files.insert(directory.to_path_buf(), present);
        }
        self.files.get(directory).and_then(Option::as_ref)
    }
}

/// The repository's common git directory, where `info/exclude` lives.
///
/// `.git` is a directory in an ordinary checkout. In a linked worktree or
/// a submodule it is a file, `gitdir: <path>`, naming the worktree's own
/// git directory (relative to the working tree, when relative); a linked
/// worktree's git directory names the shared one in `commondir`, relative
/// to itself, and a submodule's has none and is its own.
fn common_dir(top: &Path) -> Option<PathBuf> {
    let dot_git = top.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let named = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))?
            .trim();
        top.join(named)
    };
    Some(match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => git_dir.join(text.trim()),
        Err(_) => git_dir,
    })
}

/// A match read as a verdict: `Some(true)` when the last pattern matching
/// ignores the path, `Some(false)` when it is a `!` pattern, `None` when
/// none matches and a later file is consulted.
fn verdict<T>(matched: Match<T>) -> Option<bool> {
    match matched {
        Match::Ignore(_) => Some(true),
        Match::Whitelist(_) => Some(false),
        Match::None => None,
    }
}

#[cfg(test)]
mod tests;
