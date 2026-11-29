//! The skip rule on constructed trees, one step of it per case.
//!
//! Directory names are ones no global excludes file would plausibly list,
//! so a developer's own `core.excludesFile` cannot change an answer here;
//! nothing asserts what the global file matches.

use super::*;
use crate::test_support::ScratchTree;

fn patterns(lines: &[&str]) -> IgnorePatterns {
    IgnorePatterns::new(
        &lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

/// Which of `relative` the walk under `root` skips, judged in the order
/// given, so a parent is judged before its child as a walk would.
fn skipped_of(root: &Path, patterns: &IgnorePatterns, relative: &[&str]) -> Vec<String> {
    let mut skipping = Skipping::new(root, patterns);
    relative
        .iter()
        .filter(|relative| skipping.skipped(&root.join(relative)))
        .map(|relative| relative.to_string())
        .collect()
}

#[test]
fn outside_a_repository_the_name_list_applies_and_no_gitignore_is_read() {
    let tree = ScratchTree::new("skip-outside");
    // A `.gitignore` with no repository around it is a file, not a rule.
    tree.file(".gitignore", "generated-out/\n");
    let skipped = skipped_of(
        tree.path(),
        &IgnorePatterns::default(),
        &[
            "src",
            "node_modules",
            "target",
            "generated-out",
            ".cache-dir",
        ],
    );
    assert_eq!(skipped, ["node_modules", "target", ".cache-dir"]);
}

#[test]
fn inside_a_repository_git_ignores_and_the_name_list_does_not_apply() {
    let tree = ScratchTree::new("skip-inside");
    tree.dir(".git");
    tree.file(".gitignore", "/generated-out/\n");
    let skipped = skipped_of(
        tree.path(),
        &IgnorePatterns::default(),
        &["src", "generated-out", "zig-out", ".git"],
    );
    assert_eq!(
        skipped,
        ["generated-out", ".git"],
        "a listed name git does not ignore is the project's"
    );
}

#[test]
fn a_hidden_directory_is_skipped_whatever_a_pattern_says() {
    let tree = ScratchTree::new("skip-hidden");
    tree.dir(".git");
    let skipped = skipped_of(
        tree.path(),
        &patterns(&["!/.kept-hidden/"]),
        &[".kept-hidden"],
    );
    assert_eq!(skipped, [".kept-hidden"]);
}

#[test]
fn a_nested_gitignore_overrides_its_parent() {
    let tree = ScratchTree::new("skip-nested");
    tree.dir(".git");
    tree.file(".gitignore", "generated-*/\n");
    tree.file("sub/.gitignore", "!generated-kept/\nlocal-out/\n");
    let skipped = skipped_of(
        tree.path(),
        &IgnorePatterns::default(),
        &[
            "generated-kept",
            "sub",
            "sub/generated-kept",
            "sub/generated-dropped",
            "sub/local-out",
            "local-out",
        ],
    );
    assert_eq!(
        skipped,
        ["generated-kept", "sub/generated-dropped", "sub/local-out"],
        "the deeper file wins under it, and says nothing above it"
    );
}

#[test]
fn a_gitignore_above_the_workspace_root_applies() {
    // A workspace keyed below its repository's top: a member, or a project
    // in a monorepo. The top's `.gitignore` anchors at the top.
    let tree = ScratchTree::new("skip-above");
    tree.dir(".git");
    tree.file(".gitignore", "/project/generated-out/\nscratch-area/\n");
    tree.file("project/Cargo.toml", "");
    let root = tree.join("project");
    let skipped = skipped_of(
        &root,
        &IgnorePatterns::default(),
        &["src", "generated-out", "scratch-area", "src/scratch-area"],
    );
    assert_eq!(
        skipped,
        ["generated-out", "scratch-area", "src/scratch-area"]
    );
}

#[test]
fn info_exclude_is_read_from_the_repository() {
    let tree = ScratchTree::new("skip-info");
    tree.file(".git/info/exclude", "excluded-by-info/\n");
    let skipped = skipped_of(
        tree.path(),
        &IgnorePatterns::default(),
        &["src", "excluded-by-info"],
    );
    assert_eq!(skipped, ["excluded-by-info"]);
}

#[test]
fn a_linked_worktree_reads_info_exclude_from_the_common_dir() {
    // What `git worktree add` lays out: the worktree's `.git` is a file
    // naming its own git directory, which names the shared one in
    // `commondir`. Git writes the `gitdir` line absolute by default and
    // relative under `worktree.useRelativePaths`; both are read.
    let tree = ScratchTree::new("skip-worktree");
    tree.file(".git-main/info/exclude", "excluded-by-info/\n");
    tree.file(".git-main/worktrees/absolute/commondir", "../..\n");
    tree.file(".git-main/worktrees/relative/commondir", "../..\n");
    let gitdir = tree.join(".git-main/worktrees/absolute");
    tree.file("absolute/.git", &format!("gitdir: {}\n", gitdir.display()));
    tree.file("relative/.git", "gitdir: ../.git-main/worktrees/relative\n");
    for worktree in ["absolute", "relative"] {
        let root = tree.join(worktree);
        let skipped = skipped_of(
            &root,
            &IgnorePatterns::default(),
            &["src", "excluded-by-info"],
        );
        assert_eq!(skipped, ["excluded-by-info"], "{worktree}");
    }
}

#[test]
fn the_ignore_patterns_come_before_git_and_a_negation_keeps_what_git_ignores() {
    let tree = ScratchTree::new("skip-patterns");
    tree.dir(".git");
    tree.file(".gitignore", "/generated-out/\n/kept-generated/\n");
    let skipped = skipped_of(
        tree.path(),
        &patterns(&["/extra-skip/", "!/kept-generated/", "fixtures-large/"]),
        &[
            "src",
            "generated-out",
            "kept-generated",
            "extra-skip",
            "src/extra-skip",
            "src/fixtures-large",
        ],
    );
    assert_eq!(
        skipped,
        ["generated-out", "extra-skip", "src/fixtures-large"],
        "anchored patterns are rooted at the workspace root, unanchored ones match at any depth"
    );
}

#[test]
fn the_ignore_patterns_apply_outside_a_repository_too() {
    let tree = ScratchTree::new("skip-patterns-outside");
    let skipped = skipped_of(
        tree.path(),
        &patterns(&["/generated-out/", "!/target/"]),
        &["generated-out", "target", "node_modules"],
    );
    assert_eq!(skipped, ["generated-out", "node_modules"]);
}

#[test]
fn a_pattern_that_does_not_parse_is_an_error_naming_it() {
    let error = IgnorePatterns::new(&["{unclosed".to_string()]).unwrap_err();
    assert!(error.to_string().contains("`{unclosed`"), "{error:#}");
}

#[test]
fn a_path_is_under_a_skipped_directory_when_any_directory_from_the_root_down_is_skipped() {
    let tree = ScratchTree::new("skip-under");
    tree.dir(".git");
    tree.file(".gitignore", "/generated-out/\n");
    let root = tree.path();
    let mut skipping = Skipping::new(root, &patterns(&["deep-skip/"]));
    for (relative, under) in [
        ("src/lib.rs", false),
        ("generated-out/a/b.rs", true),
        ("src/deep-skip/x.rs", true),
        (".git/index", true),
        ("Cargo.toml", false),
    ] {
        assert_eq!(
            skipping.under_skipped(&root.join(relative)),
            under,
            "{relative}"
        );
    }
    assert!(
        !skipping.under_skipped(Path::new("/elsewhere/generated-out/x.rs")),
        "a path outside the root is not judged"
    );
}

#[test]
fn a_gitignore_edited_between_walks_takes_effect_at_the_next() {
    let tree = ScratchTree::new("skip-edited");
    tree.dir(".git");
    tree.file(".gitignore", "");
    let none = IgnorePatterns::default();
    assert!(skipped_of(tree.path(), &none, &["generated-out"]).is_empty());
    tree.file(".gitignore", "generated-out/\n");
    assert_eq!(
        skipped_of(tree.path(), &none, &["generated-out"]),
        ["generated-out"]
    );
}
