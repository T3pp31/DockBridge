use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use super::model::{Feature, FeatureMap};

pub(super) fn run(root: &Path, map: &FeatureMap) -> Vec<String> {
    let mut errors = Vec::new();
    if map.features.is_empty() {
        errors.push("feature map must contain at least one feature".to_string());
    }
    if map.verification.is_empty() {
        errors.push("feature map must define at least one verification profile".to_string());
    }
    for (profile_id, profile) in &map.verification {
        if profile_id.is_empty()
            || !profile_id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            errors.push(format!(
                "{profile_id}: verification profile id must use lowercase ascii letters, digits, and hyphens"
            ));
        }
        if profile.description.trim().is_empty() {
            errors.push(format!(
                "{profile_id}: verification profile description is empty"
            ));
        }
        if profile.command.trim().is_empty() {
            errors.push(format!(
                "{profile_id}: verification profile command is empty"
            ));
        }
    }

    let test_ids = map
        .features
        .iter()
        .flat_map(|feature| feature.test_ids.iter().map(String::as_str))
        .collect::<BTreeSet<_>>();
    let found_test_ids = find_declared_test_ids(root, &test_ids);

    let mut ids = Vec::new();
    for feature in &map.features {
        if feature.id.is_empty()
            || !feature
                .id
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        {
            errors.push(format!(
                "{}: id must use lowercase ascii letters, digits, and hyphens",
                feature.id
            ));
        }
        if ids.contains(&feature.id) {
            errors.push(format!("{}: duplicate feature id", feature.id));
        }
        ids.push(feature.id.clone());
        if feature.name.trim().is_empty() {
            errors.push(format!("{}: name is empty", feature.id));
        }
        if feature.user_goal.trim().is_empty() {
            errors.push(format!("{}: user_goal is empty", feature.id));
        }
        validate_paths(
            root,
            feature,
            "entry_points",
            &feature.entry_points,
            &mut errors,
        );
        validate_paths(
            root,
            feature,
            "implementation",
            &feature.implementation,
            &mut errors,
        );
        if feature.verification.is_empty() {
            errors.push(format!(
                "{}: at least one verification profile is required",
                feature.id
            ));
        }
        for profile in &feature.verification {
            if !map.verification.contains_key(profile) {
                errors.push(format!(
                    "{}: verification profile `{profile}` is not defined",
                    feature.id
                ));
            }
        }
        if feature.test_ids.is_empty() {
            errors.push(format!("{}: at least one test id is required", feature.id));
        }
        for test_id in &feature.test_ids {
            if !found_test_ids.contains(test_id) {
                errors.push(format!(
                    "{}: test id `{test_id}` was not found as a Rust or Swift test function",
                    feature.id
                ));
            }
        }
    }
    errors
}

fn validate_paths(
    root: &Path,
    feature: &Feature,
    field: &str,
    paths: &[String],
    errors: &mut Vec<String>,
) {
    if paths.is_empty() {
        errors.push(format!("{}: {field} must not be empty", feature.id));
    }
    for path in paths {
        if !root.join(path).exists() {
            errors.push(format!(
                "{}: {field} path `{path}` does not exist",
                feature.id
            ));
        }
    }
}

fn find_declared_test_ids(root: &Path, test_ids: &BTreeSet<&str>) -> HashSet<String> {
    let mut remaining = test_ids.iter().copied().collect::<HashSet<_>>();
    let mut found = HashSet::new();
    for base in ["crates", "apps"] {
        collect_declared_test_ids_at(&root.join(base), &mut remaining, &mut found);
        if remaining.is_empty() {
            break;
        }
    }
    found
}

fn collect_declared_test_ids_at(
    path: &Path,
    remaining: &mut HashSet<&str>,
    found: &mut HashSet<String>,
) {
    if remaining.is_empty() {
        return;
    }
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if matches!(file_name, ".git" | "target" | "build" | "DerivedData") {
        return;
    }
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            collect_declared_test_ids_at(&entry.path(), remaining, found);
            if remaining.is_empty() {
                return;
            }
        }
    } else if matches!(
        path.extension().and_then(OsStr::to_str),
        Some("rs" | "swift")
    ) {
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        for line in text.lines() {
            if remaining.is_empty() {
                break;
            }
            if let Some(name) = declared_function_name(line) {
                if remaining.remove(name) {
                    found.insert(name.to_string());
                }
            }
        }
    }
}

fn declared_function_name(line: &str) -> Option<&str> {
    let mut rest = line.trim_start();
    loop {
        let before = rest;
        if rest.starts_with('@') {
            if let Some((_, after_attribute)) = rest.split_once(char::is_whitespace) {
                rest = after_attribute.trim_start();
            }
        }
        for modifier in [
            "async ",
            "pub ",
            "pub(crate) ",
            "pub(super) ",
            "private ",
            "fileprivate ",
            "internal ",
            "final ",
            "static ",
            "class ",
        ] {
            if let Some(stripped) = rest.strip_prefix(modifier) {
                rest = stripped.trim_start();
            }
        }
        if rest == before {
            break;
        }
    }

    let after_keyword = rest
        .strip_prefix("fn ")
        .or_else(|| rest.strip_prefix("func "))?;
    let name = after_keyword.split('(').next()?.trim();
    if !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        Some(name)
    } else {
        None
    }
}
