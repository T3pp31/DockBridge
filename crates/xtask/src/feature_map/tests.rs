use std::collections::BTreeMap;
use std::fs;

use super::model::{Feature, FeatureMap, VerificationProfile};
use super::render::markdown;
use super::validate::run;
use super::{normalized_generated_markdown, read_generated_markdown, write_generated_markdown};

fn feature(id: &str, test_id: &str) -> Feature {
    Feature {
        id: id.to_string(),
        name: "Feature".to_string(),
        user_goal: "Goal".to_string(),
        entry_points: vec!["crates/core/src/lib.rs".to_string()],
        implementation: vec!["crates/core/src/lib.rs".to_string()],
        verification: vec!["rust".to_string()],
        test_ids: vec![test_id.to_string()],
    }
}

fn feature_map(features: Vec<Feature>) -> FeatureMap {
    FeatureMap {
        verification: BTreeMap::from([(
            "rust".to_string(),
            VerificationProfile {
                description: "Rust checks".to_string(),
                command: "cargo test".to_string(),
            },
        )]),
        features,
    }
}

fn fixture_root(test_source: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temp root");
    let source_dir = root.path().join("crates/core/src");
    fs::create_dir_all(&source_dir).expect("source dir");
    fs::write(source_dir.join("lib.rs"), test_source).expect("source file");
    root
}

#[test]
fn validate_feature_map_reports_invalid_duplicate_and_empty_fields() {
    let root = fixture_root("fn testExample() {}\n");
    let mut invalid = feature("Invalid_ID", "testExample");
    invalid.name.clear();
    invalid.user_goal.clear();
    invalid.verification = vec![" ".to_string()];
    let duplicate = feature("invalid-id", "testExample");
    let mut lowercase_invalid = feature("invalid-id", "testExample");
    lowercase_invalid.id = "Invalid_ID".to_string();
    let map = feature_map(vec![invalid, duplicate, lowercase_invalid]);

    let errors = run(root.path(), &map).join("\n");
    assert!(errors.contains("id must use lowercase"), "{errors}");
    assert!(errors.contains("duplicate feature id"), "{errors}");
    assert!(errors.contains("name is empty"), "{errors}");
    assert!(errors.contains("user_goal is empty"), "{errors}");
    assert!(
        errors.contains("verification profile ` ` is not defined"),
        "{errors}"
    );
}

#[test]
fn validate_feature_map_requires_exact_declared_test_function() {
    let root = fixture_root("fn testExampleV2() {}\n");
    let map = feature_map(vec![feature("example", "testExample")]);

    let errors = run(root.path(), &map).join("\n");
    assert!(
        errors.contains("test id `testExample` was not found"),
        "{errors}"
    );

    let root = fixture_root(
            "// fn testExample() in a comment\nasync fn testExample() {}\n@MainActor private func testExample() {}\n",
        );
    let map = feature_map(vec![feature("example", "testExample")]);
    assert!(run(root.path(), &map).is_empty());
}

#[test]
fn validate_feature_map_reports_invalid_verification_profiles() {
    let root = fixture_root("fn testExample() {}\n");
    let mut item = feature("example", "testExample");
    item.verification.push("missing-profile".to_string());
    let mut map = feature_map(vec![item]);
    map.verification.insert(
        "Invalid_ID".to_string(),
        VerificationProfile {
            description: String::new(),
            command: " ".to_string(),
        },
    );

    let errors = run(root.path(), &map).join("\n");
    assert!(
        errors.contains("Invalid_ID: verification profile id must use lowercase"),
        "{errors}"
    );
    assert!(
        errors.contains("Invalid_ID: verification profile description is empty"),
        "{errors}"
    );
    assert!(
        errors.contains("Invalid_ID: verification profile command is empty"),
        "{errors}"
    );
    assert!(
        errors.contains("verification profile `missing-profile` is not defined"),
        "{errors}"
    );
}

#[test]
fn validate_feature_map_reports_missing_paths_and_test_id() {
    let root = fixture_root("fn testExample() {}\n");
    let mut item = feature("example", "testMissing");
    item.entry_points = vec!["missing/view.swift".to_string()];
    let map = feature_map(vec![item]);

    let errors = run(root.path(), &map).join("\n");
    assert!(
        errors.contains("entry_points path `missing/view.swift` does not exist"),
        "{errors}"
    );
    assert!(
        errors.contains("test id `testMissing` was not found"),
        "{errors}"
    );
}

#[test]
fn render_feature_map_markdown_escapes_table_control_characters() {
    let mut item = feature("example", "testExample");
    item.name = "A|B\n<C&>".to_string();
    let rendered = markdown(&feature_map(vec![item]));

    assert!(rendered.contains("A\\|B<br>&lt;C&amp;&gt;"), "{rendered}");
}

#[test]
fn generated_markdown_comparison_ignores_crlf_and_trailing_newline() {
    assert_eq!(
        normalized_generated_markdown("a\r\nb\r\n\n"),
        normalized_generated_markdown("a\nb")
    );
}

#[cfg(unix)]
#[test]
fn write_generated_markdown_rejects_symlink() {
    let root = tempfile::tempdir().expect("temp root");
    let target = root.path().join("target.md");
    let link = root.path().join("feature-map.md");
    fs::write(&target, "original").expect("target");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    let error = read_generated_markdown(&link).unwrap_err();
    assert!(error.contains("symlink"), "{error}");
    let error = write_generated_markdown(root.path(), &link, "replacement").unwrap_err();
    assert!(error.contains("symlink"), "{error}");
    assert_eq!(
        fs::read_to_string(&target).expect("target contents"),
        "original"
    );
}

#[test]
fn write_generated_markdown_rejects_output_outside_repository() {
    let root = tempfile::tempdir().expect("repo root");
    let outside = tempfile::tempdir().expect("outside root");
    let output = outside.path().join("feature-map.md");

    let error = write_generated_markdown(root.path(), &output, "content").unwrap_err();
    assert!(error.contains("escapes the repository root"), "{error}");
    assert!(!output.exists());
}
