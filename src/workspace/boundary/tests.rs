use super::*;

#[test]
fn a_drain_reduces_to_each_paths_state_now_outside_skipped_directories() {
    let root = std::env::temp_dir().join(format!("structural-boundary-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/kept.rs"), "").unwrap();
    let path = |relative: &str| root.join(relative);
    let events = vec![
        Event::Created {
            path: path("src/kept.rs"),
        },
        // A server's own build output, and tool state.
        Event::Changed {
            path: path("target/debug/build/output"),
        },
        Event::Created {
            path: path(".git/index"),
        },
        // Created and gone by the drain: the disk says deleted.
        Event::Created {
            path: path("src/gone.rs"),
        },
        Event::Changed {
            path: path("src/kept.rs"),
        },
        Event::Overflow,
    ];
    assert_eq!(
        reduce_watched(
            Skipping::new(&root, &crate::discovery::skip::IgnorePatterns::default()),
            &events
        ),
        vec![
            (path("src/kept.rs"), FileChangeKind::Changed),
            (path("src/gone.rs"), FileChangeKind::Deleted),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_a_repository_what_git_ignores_is_neither_told_nor_restated() {
    let tree = crate::test_support::ScratchTree::new("boundary-git");
    tree.dir(".git");
    tree.file(".gitignore", "/generated-out/\n");
    let kept = tree.file("src/kept.rs", "");
    tree.file("generated-out/gen.rs", "");
    let patterns = crate::discovery::skip::IgnorePatterns::default();
    let skipping = || Skipping::new(tree.path(), &patterns);

    let events = vec![
        Event::Changed { path: kept.clone() },
        Event::Changed {
            path: tree.join("generated-out/gen.rs"),
        },
    ];
    assert_eq!(
        reduce_watched(skipping(), &events),
        vec![(kept.clone(), FileChangeKind::Changed)]
    );

    let mut restated = restate_tree(tree.path(), skipping());
    restated.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        restated,
        vec![
            (tree.join(".gitignore"), FileChangeKind::Changed),
            (kept, FileChangeKind::Changed),
        ]
    );
}
