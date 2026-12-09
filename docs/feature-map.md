# DockBridge Feature Map & Shared Vocabulary

AI エージェントおよび開発者が「ユーザー視点でどの機能がどこに実装され、どのテストで検証されるか」を即座に把握するための機能マップと共通語彙集です。

---

## 1. macOS アプリ機能一覧

| 機能領域 | ユーザー操作 / 画面 | 主な実装 (Swift) | 主な実装 (Rust) | 検証手段 |
|---|---|---|---|---|
| **接続プロファイル管理** | サイドバー一覧・新規作成・編集・削除・接続/切断 (`⇧⌘C`) | `Views/Connection/ConnectionListView.swift`, `ConnectionFormView.swift`, `ViewModels/ConnectionListViewModel.swift` | `crates/core/src/ssh/profile.rs` | `apps/macos/DockBridgeTests/` |
| **認証・資格情報** | パスワード / 秘密鍵 (Ed25519/ECDSA/RSA) / Keyboard-Interactive (2FA) / Keychain 保存 | `Views/Connection/CredentialPromptSheet.swift`, `Views/Security/KeyboardInteractivePromptView.swift`, `Services/KeychainService.swift` | `crates/core/src/ssh/session.rs`, `crates/core/src/ssh/auth.rs` | `cargo test -p dockbridge-core` |
| **ホスト鍵検証** | 初回接続確認・鍵変更警告 (MITM 防止)・OpenSSH `known_hosts` マージ | `Views/Security/HostKeyConfirmView.swift`, `Services/SecurityScopedBookmarkService.swift` | `crates/core/src/security/known_hosts/` | `cargo test -p dockbridge-core`, `scripts/test-demo-host-key.py` |
| **デュアルペイン閲覧** | ローカル / リモート一覧、パンくず、ブックマーク、戻る/進む (`⌘[`/`⌘]`)、親フォルダ (`⌘↑`)、パス移動 (`⇧⌘G`)、隠しファイル表示 (`⇧⌘.`)、更新 (`⌘R`) | `Views/Main/MainView.swift`, `LocalPaneView.swift`, `RemotePaneView.swift`, `GoToPathSheet.swift`, `Views/Shared/PanePathBars.swift`, `PathBreadcrumbView.swift`, `PathBookmarkMenu.swift` | `crates/core/src/sftp/client.rs`, `crates/core/src/sftp/path.rs` | `apps/macos/DockBridgeTests/` |
| **ファイル操作・情報表示** | 新規フォルダ (`⇧⌘N`)、リネーム、削除 (`⌘⌫`)、情報を見る (`⌘I`)、Quick Look、Finder で表示 | `Views/Main/RemotePaneSheets.swift`, `GetInfoSheet.swift`, `UI/QuickLookPresenter.swift`, `Services/SystemWorkspaceService.swift` | `crates/core/src/sftp/client.rs` | `apps/macos/DockBridgeTests/` |
| **ファイル転送・D&D** | アップロード (`⌘U`)、ダウンロード (`⇧⌘D`)、ペイン間 D&D、上書き確認 (`OverwriteAskSheet`)、転送キュー表示・キャンセル・リトライ・クリア | `Views/Main/FileDropModifiers.swift`, `OverwriteAskSheet.swift`, `Views/Transfer/TransferQueueView.swift`, `ViewModels/TransferQueueViewModel.swift` | `crates/core/src/transfer/manager.rs`, `crates/core/src/sftp/tree.rs` | `scripts/verify-transfer-cancel.sh`, `scripts/e2e-verify.sh` |
| **リモート外部編集** | リモートファイルをローカル一時領域へ展開し外部アプリで開く、保存検知による自動再アップロード、未同期保護 (`.dockbridge-unsynced`) | `ViewModels/RemoteEditSessionStore.swift`, `Services/AppClock.swift`, `Services/SystemWorkspaceService.swift` | `crates/core/src/transfer/manager.rs` | `apps/macos/DockBridgeTests/` |
| **設定 (`⌘,`)** | 接続タイムアウト・リトライ回数・既定ローカルフォルダ・OpenSSH `known_hosts`・上書きポリシー・通知・チャンクサイズ・パイプライン深度・走査上限 | `Views/Settings/SettingsView.swift`, `Models/AppConfig.swift` | `crates/core/src/config.rs` | `scripts/test-settings-scene.py`, `cargo test -p dockbridge-core` |
| **アプリ更新** | 手動/自動アップデート確認、リリース設定検証、ダウンロード・検証 | `Views/Update/UpdateAvailableView.swift`, `ViewModels/UpdateCheckViewModel.swift`, `Services/AppUpdateDownloadService.swift` | — | `scripts/verify-update-popup.sh`, `scripts/test-generate-app-update-config.py` |
| **ローカライゼーション** | 英語 (`en`) / 日本語 (`ja`) カタログ整合性 | `apps/macos/DockBridge/Resources/Localizable.xcstrings` | — | `scripts/verify-localization.sh` |

---

## 2. CLI 機能一覧 (`crates/cli`)

バイナリ名: `dockbridge` (`crates/cli/src/main.rs`)

| サブコマンド | 概要 | 主なオプション |
|---|---|---|
| `list` | リモートディレクトリ一覧出力 | `--path`, `--output text\|json` |
| `upload` | ファイルまたはディレクトリツリーのアップロード | `--local`, `--remote`, `--recursive` |
| `download` | ファイルまたはディレクトリツリーのダウンロード | `--remote`, `--local`, `--recursive` |
| `delete` | リモートファイル削除 | `--remote` |
| `rename` | リモートファイル/ディレクトリのリネーム | `--from`, `--to` |
| `mkdir` | リモートディレクトリ作成 | `--remote` |
| `pwd` | 初期（ホーム）リモートディレクトリ表示 | — |

- **共通接続オプション**: `--host`, `--port` (既定 22), `--user`, `--password-stdin`, `-i/--identity`, `--passphrase-stdin`, `--host-key-policy ask|accept-new|strict`, `--config`
- **終了コード**: `0` 成功 / `1` その他エラー / `2` 引数・設定エラー / `3` ホスト鍵検証失敗 / `4` 認証失敗 / `5` 転送失敗 / `6` 転送キャンセル
- **検証手段**: `cargo test -p dockbridge-cli`, `cargo test -p dockbridge-cli --features disable-cli-password`, `scripts/e2e-verify.sh`

---

## 3. 共通語彙（Ubiquitous Language）

コード・ドキュメント・テスト・Issue で一貫して使用する用語定義です。

| 用語 | 意味・責務 | 定義箇所 |
|---|---|---|
| `ConnectionProfile` | 接続先ホスト・ポート・ユーザー名・認証方式の組 | `crates/core/src/ssh/profile.rs`, `apps/macos/DockBridge/Models/ConnectionProfile.swift` |
| `ConnectionStatus` | macOS アプリの接続ライフサイクル状態 (`disconnected` / `connecting` / `connected`) | `apps/macos/DockBridge/Models/ConnectionStatus.swift` |
| `KnownHostsManager` | DockBridge 独自 JSON ストアと OpenSSH `known_hosts` マージを司るホスト鍵検証層 | `crates/core/src/security/known_hosts/` |
| `TransferManager` | アップロード・ダウンロードのキュー管理、キャンセル、指数バックオフ付きリトライ | `crates/core/src/transfer/manager.rs` |
| `TransferTask` / `TransferStatus` | 単一ファイル転送ジョブとその状態 (`Pending` / `InProgress` / `Completed` / `Failed` / `Cancelled`) | `crates/core/src/transfer/manager.rs` |
| `TransferOverwritePolicy` | 既存ファイル衝突時の挙動 (`Replace` / `FailIfExists` / macOS 側 `ask`) | `crates/core/src/transfer_overwrite.rs` |
| `RemoteEditSession` | リモートファイルのローカル一時展開・保存監視・自動再アップロードのセッション | `apps/macos/DockBridge/ViewModels/RemoteEditSessionStore.swift` |
| `RustBridgeActor` | UniFFI 生成クライアントを隔離し、同期/非同期ブリッジを直列化する Swift actor | `apps/macos/DockBridge/Services/RustBridgeActor.swift` |
| `BlockingWork` | ブロッキング I/O を Swift Concurrency の協調スレッドプールから隔離するラッパー | `apps/macos/DockBridge/Services/BlockingWork.swift` |
| `AppClock` | `Task.sleep` を抽象化し、テストで決定論的に時間制御できるようにするプロトコル | `apps/macos/DockBridge/Services/AppClock.swift` |
| `SystemWorkspaceService` | `NSWorkspace.shared` 呼び出しを集約するサービス層 | `apps/macos/DockBridge/Services/SystemWorkspaceService.swift` |
| `DockBridgeError` | Rust コアから UniFFI 経由で Swift へ伝播する型付きエラー階層 | `crates/uniffi/src/lib.rs` |

---

## 4. 状態遷移図との対応

主要な 3 つのステートマシン (`ConnectionStatus`, `TransferStatus`, `RemoteEditSession.State`) の遷移図は [docs/state-charts.md](state-charts.md) にソースコードと同期された形で管理されています。
