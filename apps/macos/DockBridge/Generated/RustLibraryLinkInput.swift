/// Incremental-build input touched when the Rust static library changes.
///
/// Recompiling this single Swift file makes Xcode relink the application even
/// though the static library is passed through `OTHER_LDFLAGS`.
enum RustLibraryLinkInput {}
