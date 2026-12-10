use std::fs;

use tempfile::tempdir;

use super::*;

#[test]
fn validate_remote_entry_name_rejects_traversal_and_separators() {
    // Given: malicious or malformed SFTP entry names
    // When: validate_remote_entry_name is called
    // Then: InvalidRemotePath is returned
    for name in ["", ".", "..", "/", "foo/bar", "a\u{0}b"] {
        let err = validate_remote_entry_name(name).unwrap_err();
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "expected InvalidRemotePath for {name:?}"
        );
    }
}

#[test]
fn validate_remote_entry_name_accepts_normal_names() {
    // Given: normal file names, including names that contain ".." as a
    // substring (only the exact "." / ".." entries are rejected)
    // When: validate_remote_entry_name is called
    // Then: validation succeeds
    assert!(validate_remote_entry_name("file.txt").is_ok());
    assert!(validate_remote_entry_name(".hidden").is_ok());
    assert!(validate_remote_entry_name("a..b").is_ok());
    assert!(validate_remote_entry_name("v1..v2.diff").is_ok());
    assert!(validate_remote_entry_name("report..final.txt").is_ok());
    assert!(validate_remote_entry_name("..hidden").is_ok());
}

#[tokio::test]
async fn ensure_local_path_within_root_rejects_escape() {
    // Given: a download root and a path that escapes it
    // When: ensure_local_path_within_root is called
    // Then: InvalidRemotePath is returned
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir(&root).unwrap();
    let escaped = root.join("../secret.txt");
    let err = ensure_local_path_within_root(&root, &escaped)
        .await
        .unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[tokio::test]
async fn ensure_local_path_within_root_accepts_nested_paths() {
    // Given: a nested path under the root
    // When: ensure_local_path_within_root is called
    // Then: validation succeeds
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir_all(root.join("nested")).unwrap();
    let nested = root.join("nested/file.txt");
    assert!(ensure_local_path_within_root(&root, &nested).await.is_ok());
}

#[tokio::test]
async fn ensure_local_path_within_root_accepts_nonexistent_nested_paths() {
    // Given: a download destination that does not exist yet
    // When: ensure_local_path_within_root is called
    // Then: validation succeeds when the logical path stays under the root
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir(&root).unwrap();
    let nested = root.join("nested/new/file.txt");
    assert!(ensure_local_path_within_root(&root, &nested).await.is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn ensure_local_path_within_root_rejects_symlink_escape() {
    // Given: a symlink under the root that points outside it
    // When: ensure_local_path_within_root is called
    // Then: InvalidRemotePath is returned
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir(&root).unwrap();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("escape.txt")).unwrap();

    let escaped = root.join("escape.txt");
    let err = ensure_local_path_within_root(&root, &escaped)
        .await
        .unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[cfg(unix)]
#[tokio::test]
async fn ensure_local_path_within_root_rejects_symlink_directory_escape() {
    // Given: a directory symlink under the root that points outside it
    // When: ensure_local_path_within_root is called for a nested file path
    // Then: InvalidRemotePath is returned
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir(&root).unwrap();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("link_dir")).unwrap();

    let escaped = root.join("link_dir/secret.txt");
    let err = ensure_local_path_within_root(&root, &escaped)
        .await
        .unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[cfg(unix)]
#[tokio::test]
async fn ensure_local_path_within_root_rejects_dangling_symlink_escape() {
    // Given: a symlink under root whose target does not yet exist
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir(&root).unwrap();
    let outside = tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path().join("later.txt"), root.join("dangling.txt"))
        .unwrap();

    // When: the path is checked for the local root
    // Then: it is rejected instead of being treated as a new root-local path
    let escaped = root.join("dangling.txt");
    let err = ensure_local_path_within_root(&root, &escaped)
        .await
        .unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[cfg(unix)]
#[tokio::test]
async fn ensure_local_path_within_root_rejects_dangling_intermediate_symlink() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("download");
    fs::create_dir(&root).unwrap();
    let outside = tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path().join("missing"), root.join("link")).unwrap();

    let error = ensure_local_path_within_root(&root, &root.join("link/new/leaf.txt"))
        .await
        .unwrap_err();

    assert!(matches!(error, SftpError::InvalidRemotePath { .. }));
    assert!(!outside.path().join("missing").exists());
}

#[test]
fn validated_remote_entry_accepts_matching_paths() {
    // Given: a valid entry name and matching server path
    // When: validated_remote_entry is called
    // Then: the client-built path is returned
    assert_eq!(
        validated_remote_entry("/remote/dir", "file.txt", "/remote/dir/file.txt").unwrap(),
        "/remote/dir/file.txt"
    );
}

#[test]
fn validated_remote_entry_rejects_mismatched_server_path() {
    // Given: a valid entry name but a mismatched server path
    // When: validated_remote_entry is called
    // Then: InvalidRemotePath is returned
    let err = validated_remote_entry("/remote/dir", "file.txt", "/etc/passwd").unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[test]
fn validated_remote_entry_rejects_malicious_names() {
    // Given: a malicious entry name
    // When: validated_remote_entry is called
    // Then: InvalidRemotePath is returned before path comparison
    let err = validated_remote_entry("/remote/dir", "..", "/remote/dir/..").unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[test]
fn validated_remote_entry_rejects_dot_entry() {
    // Given: a directory entry named "."
    // When: validated_remote_entry is called
    // Then: InvalidRemotePath is returned before path comparison
    let err = validated_remote_entry("/remote/dir", ".", "/remote/dir").unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

#[test]
fn join_remote_path_appends_segments() {
    assert_eq!(
        join_remote_path("/remote/dir", Path::new("child/file.txt")).unwrap(),
        "/remote/dir/child/file.txt"
    );
}

#[test]
fn join_remote_path_handles_root() {
    assert_eq!(
        join_remote_path("/", Path::new("file.txt")).unwrap(),
        "/file.txt"
    );
}

#[test]
fn join_remote_path_rejects_parent_dir() {
    let err = join_remote_path("/remote/dir", Path::new("../secret")).unwrap_err();
    assert!(matches!(err, SftpError::InvalidRemotePath { .. }));
}

mod normalize_properties {
    use super::super::normalize_remote_path;
    use crate::sftp::ensure_remote_path_within_root;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn normalize_remote_path_is_idempotent_and_canonical(
            segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 0..8),
            duplicate_leading_slashes in 0..4usize,
            trailing_slashes in 0..4usize,
        ) {
            let input = format!(
                "{}{}{}",
                "/".repeat(duplicate_leading_slashes + 1),
                segments.join("/"),
                "/".repeat(trailing_slashes),
            );
            let normalized = normalize_remote_path(&input).expect("safe path should normalize");

            prop_assert_eq!(
                normalize_remote_path(&normalized).expect("normalized path should normalize"),
                normalized.clone(),
            );
            prop_assert!(normalized.starts_with('/'));
            prop_assert!(!normalized.contains("//"));
            prop_assert!(normalized == "/" || !normalized.ends_with('/'));
        }

        #[test]
        fn generated_children_remain_within_their_root(
            root_segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 1..5),
            child_segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 0..5),
        ) {
            let root = format!("/{}", root_segments.join("/"));
            let child = if child_segments.is_empty() {
                root.clone()
            } else {
                format!("{root}/{}", child_segments.join("/"))
            };

            prop_assert!(ensure_remote_path_within_root(&root, &child).is_ok());
        }

        #[test]
        fn sibling_paths_with_shared_prefix_are_rejected(
            root_segments in prop::collection::vec("[A-Za-z0-9_-]{1,16}", 1..5),
            sibling_suffix in "[A-Za-z0-9_-]{1,16}",
        ) {
            let root = format!("/{}", root_segments.join("/"));
            let sibling = format!("{root}{sibling_suffix}");

            prop_assert!(ensure_remote_path_within_root(&root, &sibling).is_err());
        }

        #[test]
        fn unrelated_absolute_paths_are_rejected(
            root_suffix in "[A-Za-z0-9_-]{1,16}",
            outside_suffix in "[A-Za-z0-9_-]{1,16}",
        ) {
            let root = format!("/root_{root_suffix}");
            let outside = format!("/outside_{outside_suffix}");

            prop_assert!(ensure_remote_path_within_root(&root, &outside).is_err());
        }
    }
}

#[test]
fn normalize_remote_path_adds_leading_slash() {
    assert_eq!(normalize_remote_path("remote/dir").unwrap(), "/remote/dir");
    assert_eq!(normalize_remote_path("").unwrap(), "/");
}

#[test]
fn normalize_remote_path_rejects_parent_dir_segments() {
    for path in ["/foo/../bar", "../secret", "foo/..", ".."] {
        let err = normalize_remote_path(path).unwrap_err();
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "expected InvalidRemotePath for {path:?}"
        );
    }
}

#[test]
fn normalize_remote_path_allows_non_traversal_dots() {
    assert_eq!(
        normalize_remote_path("/foo..bar/baz").unwrap(),
        "/foo..bar/baz"
    );
}

#[test]
fn normalize_remote_path_rejects_null_bytes() {
    for path in ["/safe\0/secret", "dir\0file", "/\0"] {
        let err = normalize_remote_path(path).unwrap_err();
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "expected InvalidRemotePath for path with null byte"
        );
    }
}

#[test]
fn ensure_remote_path_within_root_accepts_root_and_nested_paths() {
    let root = "/remote/download";
    assert!(ensure_remote_path_within_root(root, root).is_ok());
    assert!(ensure_remote_path_within_root(root, "/remote/download/nested/file.txt").is_ok());
}

#[test]
fn ensure_remote_path_within_root_rejects_prefix_escape() {
    for path in ["/remote/download2", "/remote/download-evil", "/etc/passwd"] {
        let err = ensure_remote_path_within_root("/remote/download", path).unwrap_err();
        assert!(
            matches!(err, SftpError::InvalidRemotePath { .. }),
            "expected InvalidRemotePath for {path:?}"
        );
    }
}

#[test]
fn ensure_remote_path_within_root_accepts_any_path_under_filesystem_root() {
    assert!(ensure_remote_path_within_root("/", "/etc/passwd").is_ok());
    assert!(ensure_remote_path_within_root("/", "/remote/nested/file.txt").is_ok());
}

#[test]
fn parent_remote_path_returns_parent_directory() {
    assert_eq!(
        parent_remote_path("/remote/dir/file.txt")
            .unwrap()
            .as_deref(),
        Some("/remote/dir")
    );
    assert_eq!(
        parent_remote_path("/file.txt").unwrap().as_deref(),
        Some("/")
    );
    assert_eq!(parent_remote_path("/").unwrap(), None);
    assert_eq!(parent_remote_path("").unwrap(), None);
}

#[test]
fn parent_remote_path_rejects_traversal() {
    assert!(parent_remote_path("/remote/../secret.txt").is_err());
}
