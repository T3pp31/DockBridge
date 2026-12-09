# DockBridge State Charts

> このファイルは `python3 scripts/generate-state-charts.py` によってソースコードの enum 定義と突き合わせて自動生成されます。
> 直接編集せず、状態定義を変更した場合は `scripts/generate-state-charts.py` を更新して再生成してください。

## 1. SSH / SFTP 接続状態 (`ConnectionStatus`)

macOS アプリのアクティブな接続ライフサイクル。UI 操作・メニューコマンド・リモート編集セッションの前提条件として参照されます。

- **定義元**: `apps/macos/DockBridge/Models/ConnectionStatus.swift` (`enum ConnectionStatus`)
- **検証済み状態**: `disconnected`, `connecting`, `connected`

```mermaid
stateDiagram-v2
    [*] --> disconnected
    disconnected --> connecting : 接続開始 (connect)
    connecting --> connected : 認証・ホスト鍵検証成功
    connecting --> disconnected : タイムアウト / 認証失敗 / ホスト鍵拒否 / キャンセル
    connected --> disconnected : 明示的切断 (disconnect) / ヘルスチェック失敗
    connected --> connecting : 別プロファイルへの切替接続
```

## 2. ファイル転送タスク状態 (`TransferStatus`)

Rust コア (`TransferManager`) が管理する単一ファイル転送のライフサイクル。失敗・キャンセル後のリトライは新しいタスク ID で `Pending` から再実行されます。

- **定義元**: `crates/core/src/transfer/manager.rs` (`enum TransferStatus`)
- **検証済み状態**: `Pending`, `InProgress`, `Completed`, `Failed`, `Cancelled`

```mermaid
stateDiagram-v2
    [*] --> Pending : キュー登録 (prepare / make_task)
    Pending --> InProgress : 転送ワーカー開始 (run_upload/download_task)
    Pending --> Cancelled : 開始前キャンセル / セッション切断
    InProgress --> Completed : 全チャンク転送完了
    InProgress --> Failed : 非リトライエラー / リトライ上限到達 / 後処理失敗
    InProgress --> Cancelled : ユーザーキャンセル / セッション切断
    Failed --> [*] : キュー削除 (clear) または新タスクで再試行 (retry_transfer)
    Cancelled --> [*] : キュー削除 (clear) または新タスクで再試行 (retry_transfer)
    Completed --> [*] : キュー削除 (clear)
```

## 3. リモート外部編集セッション状態 (`RemoteEditSession.State`)

リモートファイルを一時ディレクトリへダウンロードして外部エディタで編集・自動再アップロードするセッションの状態遷移。未同期の変更は `.dockbridge-unsynced` マーカーで保護されます。

- **定義元**: `apps/macos/DockBridge/ViewModels/RemoteEditSessionStore.swift` (`enum State`)
- **検証済み状態**: `watching`, `uploading`, `uploadFailed`, `fileMissing`, `waitingForConnection`

```mermaid
stateDiagram-v2
    [*] --> watching : ダウンロード完了・監視開始
    watching --> uploading : ローカル保存検知 (スナップショット変化)
    watching --> fileMissing : 一時ファイル消失 (atomic save 中など)
    watching --> waitingForConnection : 切断または別ホストへ切替
    uploading --> watching : 再アップロード成功・メタデータ更新
    uploading --> fileMissing : アップロード直後にローカルファイル消失
    uploading --> uploadFailed : アップロードまたはメタデータ保存失敗
    uploading --> waitingForConnection : 送信前に接続喪失
    uploadFailed --> uploading : ユーザーによる明示的リトライ (retryRemoteEditSession)
    uploadFailed --> fileMissing : リトライ時にファイル不在
    fileMissing --> watching : ファイル再出現 (変更なし)
    fileMissing --> uploading : ファイル再出現 (変更あり)
    fileMissing --> waitingForConnection : 接続喪失
    waitingForConnection --> watching : 同一エンドポイントへ再接続 (変更なし)
    waitingForConnection --> uploading : 同一エンドポイントへ再接続 (変更あり)
    waitingForConnection --> fileMissing : 再接続時にファイル不在
    watching --> [*] : 監視終了 (stopRemoteEditSession)
    uploadFailed --> [*] : 監視終了 (未同期コピー保持)
```
