## Summary
<!-- 変更内容を箇条書きで記載 -->
-

## Test plan
- [ ] `cargo test --workspace`
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `xcodebuild -scheme DockBridge -destination 'platform=macOS' build-for-testing` と `xcodebuild -scheme DockBridge -destination 'platform=macOS' test-without-building`（macOS / Swift 変更時。CI の run-macos-tests action と同じ分割手順）
- [ ] `./scripts/generate-uniffi.sh`（UniFFI 境界を変更した場合。生成物の差分もコミット）
- [ ] `./scripts/e2e-verify.sh`（Docker + Xcode が必要な Swift E2E 変更時。CLI 側は Linux CI の SFTP E2E で自動検証）
- [ ] CHANGELOG.md の `[Unreleased]` を更新（ユーザーに見える変更）
- [ ] 手動確認（該当する場合）

<!-- 関連 Issue がある場合: Closes #123 -->
