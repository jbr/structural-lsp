//! The adapter seam's generic defaults and helpers.

use super::*;

#[test]
fn standard_capabilities_never_advertise_workspace_folders() {
    let capabilities = standard_capabilities(&["utf-16"], Value::Null);
    assert!(
        capabilities
            .pointer("/workspace/workspaceFolders")
            .is_none()
    );
    assert!(capabilities.get("experimental").is_none());
    assert_eq!(
        capabilities.pointer("/general/positionEncodings"),
        Some(&json!(["utf-16"]))
    );
    let with = standard_capabilities(&["utf-8", "utf-16"], json!({ "x": true }));
    assert_eq!(with.pointer("/experimental/x"), Some(&json!(true)));
}

#[test]
fn an_outline_container_may_be_selected_with_more_than_its_name() {
    struct Generic;
    impl Adapter for Generic {
        fn name(&self) -> &str {
            "generic"
        }
        fn command(&self) -> Vec<String> {
            vec!["generic".to_string()]
        }
        fn languages(&self) -> Vec<Language> {
            vec![Language::new("r", &["R"])]
        }
    }
    let container = |name: &str, selected: &str| Generic.outline_container(name, selected);

    // The name alone, and the name inside a wider selection: R's
    // `languageserver` selects the assignment that defines the class.
    assert_eq!(container("Config", "Config"), Some("Config".to_string()));
    assert_eq!(
        container("Config", "Config <- setRefClass("),
        Some("Config".to_string())
    );

    // A selection that does not name the node is a disagreement, and a
    // longer identifier that merely contains the name is not an
    // occurrence of it.
    assert_eq!(container("Config", "Other"), None);
    assert_eq!(container("Item", "Item2"), None);
    assert_eq!(container("Item", "an_Item"), None);

    // Twice is undecidable rather than the first one.
    assert_eq!(container("Config", "Config <- f(Config)"), None);
}

#[test]
fn language_lookup_is_by_extension() {
    let languages = vec![Language::new("python", &["py", "pyi"])];
    assert_eq!(
        language_for(&languages, std::path::Path::new("/x/a.pyi")).map(|l| l.id.as_str()),
        Some("python")
    );
    assert!(language_for(&languages, std::path::Path::new("/x/a.rs")).is_none());
    assert!(language_for(&languages, std::path::Path::new("/x/Makefile")).is_none());
}

#[test]
fn a_language_answers_to_its_id_and_its_extensions() {
    let python = Language::new("python", &["py", "pyi"]);
    for asked in [
        "python", "Python", "PYTHON", "py", ".py", "pyi", ".PYI", " py ",
    ] {
        assert!(python.answers_to(asked), "{asked}");
    }
    // Not a prefix, not another language, and the dot belongs only to
    // an extension.
    for asked in ["pyth", "rust", "rs", ".python", "", "."] {
        assert!(!python.answers_to(asked), "{asked}");
    }
    let typescript = Language::new("typescript", &["ts", "mts", "cts"]);
    assert!(typescript.answers_to("ts"));
    assert!(typescript.answers_to("TypeScript"));
    assert!(!typescript.answers_to("tsx"));
}
