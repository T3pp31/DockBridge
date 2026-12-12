use std::fs;

use tempfile::tempdir;

use super::*;

#[tokio::test]
async fn walk_local_directory_collects_nested_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("top.txt"), b"a").unwrap();
    fs::write(root.join("nested/inner.txt"), b"b").unwrap();

    let result = walk_local_directory(root).await.unwrap();
    let relatives: Vec<_> = result
        .files
        .iter()
        .map(|entry| entry.relative_path.to_string_lossy().into_owned())
        .collect();

    assert_eq!(result.files.len(), 2);
    assert_eq!(result.directories, vec![PathBuf::from("nested")]);
    assert!(relatives.contains(&"top.txt".to_string()));
    assert!(relatives.contains(&"nested/inner.txt".to_string()));
}

#[tokio::test]
async fn local_directories_returns_parent_first_and_includes_empty_dir() {
    // Given: a tree with a nested directory and an EMPTY directory
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::create_dir_all(root.join("empty")).unwrap();
    fs::write(root.join("a/b/file.txt"), b"x").unwrap();

    // When: local_directories collects the directory set
    let directories = local_directories(root, WalkLocalDirectoryOptions::default())
        .await
        .unwrap();

    // Then: parents come before their children, and empty dirs are included
    let strings: Vec<_> = directories
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(strings.len(), 3);
    assert!(strings.contains(&"empty".to_string()), "{strings:?}");
    let pos_a = strings.iter().position(|p| p == "a").unwrap();
    let pos_ab = strings.iter().position(|p| p == "a/b").unwrap();
    assert!(
        pos_a < pos_ab,
        "parent 'a' must be created before child 'a/b': {strings:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn local_directories_deduplicates_followed_symlinks_and_cycles() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let outside = tempdir().unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    fs::create_dir(outside.path().join("nested")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("alias-a")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("alias-b")).unwrap();
    std::os::unix::fs::symlink(root, root.join("cycle")).unwrap();

    // Default traversal must still ignore directory symlinks.
    assert_eq!(
        local_directories(root, WalkLocalDirectoryOptions::default())
            .await
            .unwrap(),
        vec![PathBuf::from("empty")]
    );

    let directories = local_directories(
        root,
        WalkLocalDirectoryOptions {
            follow_symlinks: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Filesystem listing order determines which alias is visited first.
    // Only that alias and its child should be mirrored, never the cycle.
    assert!(
        directories
            == vec![
                PathBuf::from("alias-a"),
                PathBuf::from("empty"),
                PathBuf::from("alias-a/nested"),
            ]
            || directories
                == vec![
                    PathBuf::from("alias-b"),
                    PathBuf::from("empty"),
                    PathBuf::from("alias-b/nested"),
                ],
        "{directories:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn local_directories_omits_unreadable_subdirectory_but_keeps_empty_siblings() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses DAC permissions, as in the file-walk permission test.
    // SAFETY: geteuid has no pointer inputs or memory-safety failure modes.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let dir = tempdir().unwrap();
    let root = dir.path();
    let locked = root.join("locked");
    fs::create_dir_all(locked.join("hidden")).unwrap();
    fs::create_dir_all(root.join("readable/empty")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let result = local_directories(root, WalkLocalDirectoryOptions::default()).await;

    // Restore permissions before asserting so the fixture can be removed.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        result.unwrap(),
        vec![PathBuf::from("readable"), PathBuf::from("readable/empty")]
    );
}

#[tokio::test]
async fn remote_directories_deduplicates_listing_entries_and_preserves_structure() {
    use crate::sftp::test_server::TestSftpServer;
    use std::sync::atomic::Ordering;

    let server = TestSftpServer::start().await;
    fs::create_dir_all(server.root.join("tree/a/b")).unwrap();
    fs::create_dir(server.root.join("tree/empty")).unwrap();
    fs::write(server.root.join("tree/file.txt"), b"x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(server.root.join("tree/a"), server.root.join("tree/link")).unwrap();
    let session = server.connect_session().await;
    let client = SftpClient::new(&session);

    for duplicate in [false, true] {
        server
            .failures
            .duplicate_readdir_entries
            .store(duplicate, Ordering::Relaxed);
        let listing = client.list_directory("/tree").await.unwrap();
        assert_eq!(
            listing.iter().filter(|entry| entry.name == "a").count(),
            if duplicate { 2 } else { 1 }
        );
        let before = server.failures.opendir_count.load(Ordering::Relaxed);

        let directories = remote_directories(&client, "/tree///", DirectoryWalkLimits::default())
            .await
            .unwrap();

        // Empty directories and parent-first ordering are preserved. Files
        // and symlinks stay excluded even when READDIR repeats entries.
        assert_eq!(
            directories,
            vec![
                PathBuf::from("a"),
                PathBuf::from("empty"),
                PathBuf::from("a/b"),
            ],
            "duplicate={duplicate}"
        );
        assert_eq!(
            server.failures.opendir_count.load(Ordering::Relaxed) - before,
            4,
            "each directory, including the root, must be listed once"
        );
    }

    let err = remote_directories(
        &client,
        "/tree",
        DirectoryWalkLimits {
            max_depth: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_depth"
    ));
}

#[tokio::test]
async fn walk_local_directory_single_file() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("only.txt");
    fs::write(&file, b"x").unwrap();

    let entries = walk_local_directory(&file).await.unwrap().files;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].relative_path, PathBuf::from("only.txt"));
}

#[tokio::test]
async fn walk_local_directory_empty_directory() {
    let dir = tempdir().unwrap();
    let entries = walk_local_directory(dir.path()).await.unwrap().files;
    assert!(entries.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn walk_local_directory_skips_symlinks_by_default() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
    fs::write(root.join("normal.txt"), b"ok").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("link_dir")).unwrap();

    let entries = walk_local_directory(root).await.unwrap().files;
    let relatives: Vec<_> = entries
        .iter()
        .map(|entry| entry.relative_path.to_string_lossy().into_owned())
        .collect();

    assert_eq!(entries.len(), 1);
    assert!(relatives.contains(&"normal.txt".to_string()));
    assert!(!relatives.iter().any(|path| path.contains("secret")));
}

#[cfg(unix)]
#[tokio::test]
async fn walk_local_directory_skips_unreadable_subdirectory_but_keeps_rest() {
    use std::os::unix::fs::PermissionsExt;

    // Effective UID 0 bypasses DAC permissions, so this test cannot create
    // an unreadable directory on root-run environments.
    // SAFETY: geteuid has no pointer inputs or memory-safety failure modes.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    // Given: a tree with an unreadable subdirectory and readable siblings
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("locked")).unwrap();
    fs::write(root.join("locked/secret.txt"), b"hidden").unwrap();
    fs::write(root.join("ok.txt"), b"fine").unwrap();
    fs::create_dir(root.join("okdir")).unwrap();
    fs::write(root.join("okdir/inner.txt"), b"inner").unwrap();
    // Make the subdirectory unreadable/uneXecutable so read_dir fails.
    fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();

    // When: the tree is walked
    let result = walk_local_directory(root).await.unwrap();

    // Then: the readable entries are still collected, and the unreadable
    // subdirectory is reported as skipped (not a hard failure).
    let relatives: Vec<_> = result
        .files
        .iter()
        .map(|entry| entry.relative_path.to_string_lossy().into_owned())
        .collect();
    assert!(
        relatives.contains(&"ok.txt".to_string()),
        "readable file must still be collected: {relatives:?}"
    );
    assert!(
        relatives.contains(&"okdir/inner.txt".to_string()),
        "readable nested file must still be collected: {relatives:?}"
    );
    assert!(
        !relatives.iter().any(|path| path.contains("locked")),
        "locked subtree must not appear in files: {relatives:?}"
    );
    assert_eq!(
        result.skipped.len(),
        1,
        "the locked subdirectory must be reported as skipped: {:?}",
        result.skipped
    );

    // Cleanup: restore permissions so the tempdir can be removed.
    fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn walk_local_directory_follows_symlinks_when_enabled() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("linked.txt"), b"linked").unwrap();
    std::os::unix::fs::symlink(outside.path().join("linked.txt"), root.join("link.txt")).unwrap();

    let entries = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            follow_symlinks: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .files;
    let relatives: Vec<_> = entries
        .iter()
        .map(|entry| entry.relative_path.to_string_lossy().into_owned())
        .collect();

    assert_eq!(entries.len(), 1);
    assert!(relatives.contains(&"link.txt".to_string()));
}

#[cfg(unix)]
#[tokio::test]
async fn walk_local_directory_follows_directory_symlinks_when_enabled() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("nested.txt"), b"nested").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("link_dir")).unwrap();

    let entries = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            follow_symlinks: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .files;
    let relatives: Vec<_> = entries
        .iter()
        .map(|entry| entry.relative_path.to_string_lossy().into_owned())
        .collect();

    assert_eq!(entries.len(), 1);
    assert!(relatives.contains(&"link_dir/nested.txt".to_string()));
}

#[cfg(unix)]
#[tokio::test]
async fn walk_local_directory_with_options_avoids_symlink_cycle_to_parent() {
    // Given: a directory containing a symlink that points back to itself
    // When: follow_symlinks is enabled
    // Then: the cycle is detected and the walk terminates without duplicates
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("top.txt"), b"top").unwrap();
    std::os::unix::fs::symlink(root, root.join("link_dir")).unwrap();

    let entries = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            follow_symlinks: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .files;
    let relatives: Vec<_> = entries
        .iter()
        .map(|entry| entry.relative_path.to_string_lossy().into_owned())
        .collect();

    assert_eq!(entries.len(), 1);
    assert!(relatives.contains(&"top.txt".to_string()));
    assert!(!relatives.iter().any(|path| path.contains("link_dir")));
}

fn tight_walk_limits() -> DirectoryWalkLimits {
    DirectoryWalkLimits {
        max_files: 2,
        max_depth: 2,
        max_total_bytes: 10,
    }
}

#[tokio::test]
async fn walk_local_directory_respects_max_files_limit() {
    // Given: a directory with more files than the configured limit
    // When: walk_local_directory_with_options is called
    // Then: DirectoryWalkLimitExceeded for max_files is returned
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.txt"), b"a").unwrap();
    fs::write(root.join("b.txt"), b"b").unwrap();
    fs::write(root.join("c.txt"), b"c").unwrap();

    let err = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            limits: DirectoryWalkLimits {
                max_files: 2,
                ..DirectoryWalkLimits::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_files"
    ));
}

#[tokio::test]
async fn walk_local_directory_respects_max_depth_limit() {
    // Given: a directory tree deeper than the configured limit
    // When: walk_local_directory_with_options is called
    // Then: DirectoryWalkLimitExceeded for max_depth is returned
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a/b/c")).unwrap();
    fs::write(root.join("a/b/c/deep.txt"), b"x").unwrap();

    let err = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            limits: DirectoryWalkLimits {
                max_depth: 2,
                ..DirectoryWalkLimits::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_depth"
    ));
}

#[tokio::test]
async fn walk_local_directory_respects_max_total_bytes_limit() {
    // Given: files whose combined size exceeds the configured byte limit
    // When: walk_local_directory_with_options is called
    // Then: DirectoryWalkLimitExceeded for max_total_bytes is returned
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("one.txt"), b"12345").unwrap();
    fs::write(root.join("two.txt"), b"67890").unwrap();

    let err = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            limits: DirectoryWalkLimits {
                max_total_bytes: 8,
                ..DirectoryWalkLimits::default()
            },
            ..Default::default()
        },
    )
    .await
    .unwrap_err();

    assert!(matches!(
        err,
        SftpError::DirectoryWalkLimitExceeded { limit, .. } if limit == "max_total_bytes"
    ));
}

#[tokio::test]
async fn walk_local_directory_within_limits_succeeds() {
    // Given: a small tree within tight limits
    // When: walk_local_directory_with_options is called
    // Then: all files are collected
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.txt"), b"ab").unwrap();
    fs::write(root.join("b.txt"), b"cd").unwrap();

    let entries = walk_local_directory_with_options(
        root,
        WalkLocalDirectoryOptions {
            limits: tight_walk_limits(),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .files;

    assert_eq!(entries.len(), 2);
}
