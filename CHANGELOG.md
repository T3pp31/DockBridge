# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Windows・Linux・macOSで利用できるRust/eguiデスクトップクライアント `dockbridge-gui` を追加。接続プロファイル、host key確認、複数SFTPセッション、sortable columns付き2ペイン転送、Ctrl/Shift複数選択、ドラッグ＆ドロップ、同一ペイン内移動、転送キュー、ブックマーク、外部編集、更新確認を備え、プロファイル秘密情報はWindows Credential Manager・Linux Secret Service・macOS Keychainを利用して保護する。
- GitHub ReleasesにWindows/Linux/macOS向けRust/eguiクライアントのchecksum付きarchiveを追加し、macOS向けegui archiveを`sftp://` URL scheme宣言付きのunsigned app bundleとして配布する。
- macOS 26で未署名DMGがGUIから開けない場合に備え、GitHub CLI不要でchecksum検証からApplicationsへのコピーまで行う日本語インストールガイドをGitHub Pagesへ追加。

### Fixed

- known_hostsで、同一公開鍵が別ホストで信頼済みでも未確認ホストを自動信頼しないよう修正。確認済みの完全一致ホストと別名のみを信頼し、旧来のstrict-mode設定は互換性のため受理するが信頼判定へ影響しないようにした (#1360)。
- OpenSSH known_hosts取り込みで `@revoked` のwildcard・negated patternを行単位で保持し、port条件を含めて失効判定するよう修正。別行の例外で広い失効行が無効化されないようにし、plain exportでも `@revoked` と `@cert-authority` markerを保持 (#1644, #1645)。
- Developer ID署名なしのrelease DMGでもapp bundleへad-hoc署名を付与し、`codesign --verify --deep --strict`でbundle integrityを検証できるよう修正 (#1642)。
- sandbox付きbuildでダウンロード先がユーザー選択済みフォルダのsecurity scope内にない場合、初回転送前にフォルダ選択を求めるよう修正。選択済みフォルダではmacOS sandboxのuser-selected権限でquarantineを付けずに書き込み、アプリコンテナへdamaged判定されるファイルを残さないようにした (#1637)。
- sandbox付きbuildでの外部編集用一時ファイルを、ユーザー選択済みフォルダ内の非表示 `.DockBridge-open` へ保存するよう修正。アプリコンテナでhard quarantineが付くことを避け、外部エディタがdamaged判定で開けない問題を防止。一時ルートがsymbolic linkの場合は利用せず、外部編集用security scopeもセッション終了時に解放するようにした (#1639)。

## [1.2.0] - 2026-12-13

### Changed

- SSHチャネルの初期windowを16 MiB、最大チャネルパケットを65535バイトへ調整し、TCP_NODELAYを有効化。高RTT環境のpipeline転送でwindow調整待ちとSSHパケット分割を削減 (#1583)。
- ダウンロード受信チャンクを所有権付きでローカル書き込みへ渡し、チャンクごとのヒープコピーを除去。位置指定書き込みを1回の blocking 実行へ集約し、seek/write/flush のブロッキング往復を削減 (#1585)。
- 中断再開時のプレフィックス検証をパイプライン化し、保存済みバイト数だけを上限付きで読み込むよう変更。大容量 partial の検証でも転送と同じ READ 並列度を利用 (#1581)。
- リモートの移動・リネーム前の宛先存在確認を単一パスの stat 優先へ変更し、大きなディレクトリでの待ち時間と転送量を削減 (#1561)。stat で判定できない場合のみ、従来の親ディレクトリ一覧による確認へフォールバックする。
- プロファイルの暗号化マスターキーと信頼署名キーをプロセス内でキャッシュし、保存・読込ごとの同期的なKeychain参照を削減。鍵の削除・更新ではプロセス内のキャッシュを無効化し、作成後は保存済みキーを再読込して競合時のずれを防止 (#1562, #1563)。
- ディレクトリ転送時のツリー走査を1回に統合し、空ディレクトリ再現用の一覧取得とファイル一覧取得の重複を削減 (#1582)。
- バッチ内のファイル転送を既定2件・最大4件の設定可能な並列数で実行し、小ファイル多数転送でファイルごとのSFTP往復を重ねられるようにした (#1584)。
- 接続時のリモートパス復元で確認済みの一覧を再利用し、ローカルブックマーク移動時の重複した再読み込みを削減 (#1590)。
- ローカル・リモートのファイルテーブルでフィルタとソート結果を再利用し、選択や無関係な状態変更時の再計算を削減 (#1589)。

### Fixed

- ローカルファイルのQuick LookをSwiftUIのプレビュー導線へ変更し、コンテキストメニューから開いた際にアプリが応答停止する問題を修正。
- macOSテストCIで、成功したattemptの `.xcresult` を明示的なstep outputで検証ステップへ渡すよう修正 (#1554)。
- ウォッチドック終了時のリトライを、読み取り可能な `.xcresult` が失敗0件を示す場合だけへ限定し、欠損・破損時にログ不足だけで実テスト失敗を隠さないよう修正 (#264)。
- UniFFIエラーを接続失敗・timeout・接続断・不正なリモートパス・walk上限などの型付き variant へ分類し、Swift側のエラー文字列解析による誤分類を防止 (#283)。
- 保存済みパスワード・パスフレーズを使う接続で、Keychain読込をメインアクター外へ移し、Keychain応答待ちのUI停止を防止 (#1577)。
- 複数のエンドポイント変更警告が残っている状態で接続対象の警告を解決しても、保留中の接続要求を破棄せず、残りの警告解決後に接続を再開するよう修正。接続対象自体で「Restore Previous」を選んだ場合は従来どおり接続をキャンセル (#1575)。
- 外部アプリから開かれた `sftp://` URL を、確認なしに保存・接続しないよう修正。確認ダイアログで選択した場合のみプロファイル保存や接続を行い、URL のリモートパスは正規化して親ディレクトリ traversal と制御文字を拒否 (#1576)。
- 接続エラーから関連プロファイルを推定する際、ホスト名やプロファイル名の部分文字列を誤一致しないよう境界付き一致へ修正 (#1557)。
- ローカル rename の新規名を単一パス成分に限定し、区切り・`.`/`..`・NULを拒否 (#1558)。
- `profiles.json` の権限修復がシンボリックリンクを辿らないよう修正し、リンク先の権限を変更しないようにした (#1559)。
- security-scoped bookmark のアクセス参照を所有単位で必ず解放し、同一URLでも参照カウント漏れでアクセスが残らないよう修正 (#1560)。
- バックグラウンドのアップロード・ダウンロード・転送再試行が接続断で失敗した場合、セッションを即座に破棄して切断通知を一度だけ送信するよう修正。接続断ではない転送失敗ではセッションを維持 (#1599)。
- known_hosts の UniFFI API を非同期化し、Tokio runtime 上からの呼び出しでパニックしないよう修正。ファイル変更操作は blocking スレッドで実行し、呼び出しスレッドと async worker の停滞を回避 (#1600)。
- 初回のアップロード・ダウンロードでも決定論的な partial 名を使用し、データ転送後の普通のエラーでは partial を保持して次回転送時に保存済みオフセットから再開するよう修正。ユーザーキャンセル時は従来どおり partial を削除 (#1598)。
- 外部編集の変更検知に SHA-256 を併用し、同一サイズ・同一更新時刻の1バイト置換も検知するよう修正。メタデータだけが変わった場合はアップロードせず、初回スナップショットとメタデータ差異時だけハッシュを計算 (#1601)。
- 再開できないランダム名 partial を通常エラー時に保持しないよう修正し、キャンセル競合時の削除とクリーンアップ失敗時の元エラー保持を強化。partial ファイルは owner のみ読み書きできる権限で作成 (#1598)。

## [1.1.3] - 2026-12-13

### Changed

- Publish unsigned, unnotarized macOS releases without requiring Apple Developer Program signing secrets; build/test/attestation/publish job separation and GitHub provenance attestations remain in place.
- Keep in-app update installation disabled for unsigned releases and direct update prompts to the release page for explicit checksum and provenance verification.
- Update download instructions for macOS unsigned-app approval, requiring SHA-256 and GitHub attestation verification before approving first launch.

## [1.1.2] - 2026-12-13

### Changed

- Upgrade `russh` to 0.66.1 and `ssh-key` to 0.7.0-rc.13 so the SSH dependency
  graph uses fixed `rsa 0.10.0` instead of vulnerable 0.10.0-rc.18; the upgrade
  also removes the obsolete transitive `chrono` dependency (#1477).
- Update `curve25519-dalek` to 5.1.0, resolving RUSTSEC-2026-0620 in the
  AVX-512 backend used through the SSH dependency graph (#1458).
- Run the localization, UI/UX tracking, and Settings scene guard script tests
  in CI so regressions in their verification logic fail the build (#1366).
- Replace `chrono` with `time` in the vendored `bssh-russh-sftp` fork, since
  `chrono` is unmaintained (RUSTSEC-2026-0543). Together with the `russh`
  upgrade above, this removes `chrono` from the workspace `Cargo.lock` rather
  than carrying the former wasm32-only audit exception (#1382).
- Stop enabling `uniffi/cli` from the workspace dependency so the bindgen
  toolchain is only compiled for the `uniffi-bindgen` binary instead of every
  library/staticlib build (#1368).
- Gate release publishing on a test job that runs the Rust workspace tests
  and the macOS app tests, so a tag push cannot publish artifacts from an
  untested commit (#1365).
- Normalize the release concurrency key to `v<version>` so a manual dispatch
  and a tag push for the same release serialize instead of running
  concurrently (#1364).
- Resolve the CLI artifact name once from `cli_name_template` in
  `config/release.toml` instead of duplicating the literal in two workflow
  steps, and use `app_name` for the release title (#1363).
- Check `.cargo/audit.toml` advisory exceptions with a TOML parser instead of
  line-based `awk`/`sed`, so one-line arrays and whitespace variations cannot
  bypass the expiry check (#1362).
- Upgrade `russh` to 0.65.1 and `ssh-key` to 0.7.0-rc.11, and patch `rustix`
  to 1.1.6, resolving RUSTSEC-2026-0486, RUSTSEC-2026-0492, and
  RUSTSEC-2026-0495.
- Resolve home directories with the platform-standard `dirs` API. On Windows,
  this intentionally uses the user profile known folder instead of honoring a
  custom `HOME` override.

### Fixed

- macOS アプリのリモート削除を非再帰のエントリ削除 API に切り替え、空フォルダが permission error で残る問題を修正 (#1564)。
- ローカルのファイル一覧がフィルタ入力済みの項目を使うよう修正し、一致しない項目が残る問題を修正 (#1565)。
- リモートのファイル一覧がフィルタ入力済みの項目を使うよう修正し、一致しない項目が残る問題を修正 (#1566)。
- 切断後も Transfer Queue の Clear Completed / Clear All が表示中の項目へ反映されるよう修正 (#1567)。
- メインウィンドウの最小幅を SwiftUI のコンテンツ制約として適用し、未接続メッセージが横に欠ける狭さへリサイズできないよう修正 (#1568)。
- 転送タスクに安定した接続先識別を保持し、失敗・キャンセル後の再試行を元の host/port/username に一致する接続だけへ限定。再接続後の再試行では実際に使用したセッション ID を記録し、転送キューに元の接続先を表示 (#568)。
- Enforce the configured inbound SFTP packet length limit in the vendored client so a malicious server cannot force an unbounded allocation with one length prefix (#1478).
- Enforce bounded remote directory listing entry counts and retained metadata bytes in the vendored SFTP client so a malicious server cannot stream unlimited or oversized `READDIR` responses and exhaust memory before recursive-walk limits run (#1482).
- Require SHA-256 checksum and GitHub provenance attestation verification before mounting release DMGs on the public install page, and remove Gatekeeper-bypass instructions for blocked launches (#1481).
- Stop creating plaintext connection-profile migration backups and remove timestamped app-created backup files left by older versions once the encrypted profile store is readable (#1480).
- Stop advertising OpenSSH host-certificate algorithms and reject any received
  host certificate fail-closed instead of trusting only its embedded raw key,
  because `@cert-authority` CA validation is not implemented (#1479).
- `sftp://` URL のユーザー名・リモートパスを二重にパーセントデコードしていたため、名前に字義通りの `%20` を含む場合に誤ったパスへ接続していた問題を修正 (#1153)。
- ホームディレクトリが未設定または相対パスの場合、既定の known_hosts パスを相対 `~` のまま返さず設定エラーとして拒否し、カレントディレクトリ配下への書き込みを防ぐよう修正 (#745)。
- SSH config インポートでワイルドカード／否定パターンの Host ブロック（`Host prod-*`、`Host * !bastion` など）の User/Port/IdentityFile を、一致するエイリアスの既定値としてファイル順に適用するよう修正 (#688)。
- 同一 Host 行の否定パターンが肯定エイリアスにも適用され、`Host foo !f*` のようなブロックが `foo` に適用されないことを回帰テストで保証 (#1370)。
- SSH config インポートで引数なし・引用符未閉じの `HostName` などを Host ブロック開始と誤認せず、後続の User/Port/IdentityFile を同じブロックに適用するよう修正 (#1371)。
- アプリ内更新で署名済みバンドルの `CFBundleShortVersionString` が提示されたリリースバージョンと一致することを検証し、署名済み旧版へのダウングレードを防ぐよう修正 (#1372)。
- 接続フォームの資格情報解決を純粋関数に切り出し、Keychain 保存設定に関わらず非空入力がセッションへ渡り、空入力が nil のまま、選択外の認証方式の値が無視されることを単体テストで保証 (#1381)。
- キーボードインタラクティブ認証でプロンプトが空の場合、接続タイムアウトまで待機せず即座に空応答を返すよう修正 (#1379)。
- 署名済み信頼ファイルが形式不正・切り詰めの場合に読み取りエラーではなく検証失敗として報告するよう修正 (#1378)。
- 信頼ストアの検証失敗を初回信頼フローへ降格せず、整合性検証エラーとして明示するよう修正し、改ざん・破損・旧形式への置換でエンドポイント変更検出を回避できないようにした (#1375)。
- `trusted_endpoints.json` のパーミッション変更がシンボリックリンクを辿らないよう修正し、リンク先のファイルやディレクトリの権限を意図せず変更しないようにした (#1377)。
- プロファイル削除時に信頼ストアを二重に読み書きしていた処理を1回の更新にまとめ、信頼ストアの更新回数と Keychain 参照回数をプロファイル数に依存しない一定回数に削減 (#1374)。あわせて、削除と無関係なプロファイルの未確認のエンドポイント変更が削除時に自動承認されなくなった。
- パスブックマークの参照・追加・削除で毎回全件の JSON デコードを行っていた処理に、保存データの変化を検出するメモリ内キャッシュを追加し、デコード回数を削減 (#1373)。
- ローカルディレクトリ一覧のソートで、比較のたびに locale 依存比較を呼ぶ代わりに事前計算した正規化キーを使い、大量エントリ時のソートコストを削減 (#1369)。並び順はフォルダ優先・ロケール非依存の大小／分音符号畳み込みキー・生の名前によるタイブレークの順。
- 資格情報プロンプトで Keychain 保存を選んだ場合、セッション限定の古い資格情報を破棄し、以降の接続で保存済みの新しい値を使うよう修正 (#1154)。
- 定期セキュリティ監査ジョブに `checks: write` を付与し、`rustsec/audit-check` がチェック実行を作成できるよう修正 (#1361)。
- CLI のテキスト出力で Unicode 双方向制御文字（U+202A〜U+202E、U+2066〜U+2069 など）を可視エスケープし、ファイル名の表示偽装を防ぐよう修正 (#1356)。
- CLI のエラー表示とホスト鍵プロンプトでサーバー由来の文字列を端末向けにサニタイズし、ANSI エスケープによる表示偽装を防ぐよう修正 (#1355)。
- 更新 DMG とチェックサム取得の非 2xx HTTP 応答を検証する異常系テストを追加し、エラーページをダウンロード結果として扱う回帰を検出できるようにした (#1354)。
- レガシー平文プロファイルの暗号化移行を読み取りロック内で行い、並行する upsert/delete の変更が移行書き込みで失われないようにした。同一秒に移行が重複してもバックアップ名の衝突で失敗しないよう修正 (#1149)。
- E2E テストの Docker 可用性プローブにタイムアウトを設け、Docker デーモンが応答しない場合にメインスレッドが無期限にブロックされないようにした (#1156)。
- `SensitiveString` の保存バッファを `@ObservationIgnored` で真の stored property に戻し、`clear()` と再代入が平文バッファを実際にゼロ化するよう修正。解放時のゼロ化も追加 (#1145)。
- リモートの移動・リネームで存在確認と rename の間の競合により、別の書き込み主体が作成した宛先を無確認で上書きし得た問題を修正。no-overwrite の rename（素の SSH_FXP_RENAME）を使い、SFTP v3 準拠サーバーでは競合時に失敗させる。非準拠サーバーでの挙動はサーバー実装依存 (#1155)。
- FFI 境界を越えた資格情報が `Zeroizing` で保持され、`SecretPassword` のバッファがドロップ時にゼロ化されるよう修正 (#1144)。
- ステイルした秘密鍵ブックマークを解決時に再作成・永続化し、キーファイル移動後にブックマークが解決不能になるのを防ぐよう修正 (#1146)。
- `QuickLookPresenter` のパネル取得・ファイルオープン・存在確認を注入可能にし、フォールバックとプレビュー状態の回帰をテストで検出できるようにした (#1380)。
- CI で vendored SFTP フォークのバージョン固定と解決元を検証し、不一致時にレジストリ版へ黙ってフォールバックして posix-rename が失われるのを防ぐようにした (#1367)。
- プロファイル保存・一括信頼更新で信頼ストアをまとめて更新し、件数分の全件読み書きとKeychain参照を削減 (#1347)
- ドロップ検証で表示一覧の正規化済みパスと種別を索引化し、複数項目ドロップ時の全件走査とパス正規化の繰り返しを削減 (#1341)。
- Keychain の暗号化キー読み取り拒否をプロファイル破損と区別し、復旧可能な profiles.json の削除を促さないよう修正 (#1345)。
- 接続確立中・接続済みプロフィールの削除抑止を ViewModel に集約し、削除確認後に接続が始まった場合もプロフィールと認証情報を保持するよう修正 (#1350)
- SSH config インポートで正規化済みエイリアスの索引を使い、重複判定の線形探索とエイリアスごとの全 Host ブロック走査を削減 (#1339)。
- Clarify release signing prerequisites and unsigned-build Hardened Runtime limitations, and add copyable SHA-256 / attestation verification instructions to the README (#463; duplicate of #393).
- Verify required macOS update notarization with Apple's `notarized` code requirement instead of a nonexistent signing-information key (#1150).
- Pin the signer team for notarization-only update policies and reject missing expected team IDs (#1151)
- Update code signature validation now explicitly checks certificate expiration and enforces revocation checks when signature or notarization verification is required (#1183)
- Bound update bundle Info.plist reads to 5 MiB, reject links and non-regular files,
  and check required signatures before parsing bundle identifiers (#1219)
- Disable Disconnect consistently in the connection toolbar and context menu while a connection is being established (#1224)
- Preserve entered credentials for the session when saving them to Keychain fails, and clarify that only the connection profile was saved (#1222)
- Preserve the existing private-key selection when bookmark creation fails during reselection (#1223)
- 新規セッションの接続失敗時に、最後に開いたセッションではなく直前のアクティブセッションへ戻るよう修正 (#1220)
- Keep Quick Look's presenter in a non-preview window's responder chain when updating an already focused preview panel (#1221)
- Local file and directory drag exports allow access to the original URL instead of staging a full copy (#1215)
- Avoid classifying unrelated `mismatch` errors as host key changes in macOS error messages (#1216)
- Report update presentation failures in Finder instead of returning success, with guidance to retry or download manually (#1217)
- Remote deletion in the macOS app now always requires confirmation; remove the
  opt-out setting and ignore previously saved disabled values (#1211).
- Accept local items dropped back onto the same local pane as a no-op instead of showing an invalid-move error (#1190)
- Local pane double-click fallback no longer navigates to `..` when it is part of a multiple selection; selecting only `..` still opens the parent directory (#1191)
- Keep prompted credentials in a clearable buffer until connection handoff, and clear it on rejected input or failed attempts (#1188)
- SFTP URL imports now use the saved profile list directly, avoiding stale UI state and duplicate profiles when a post-save reload would fail (#1186).
- リモートのリネームを名前の変更なしで確定した際、衝突エラーを出さずにシートを閉じるよう修正 (#1187)
- Wait for cancelled synchronous bridge operations to finish before reporting timeout, and dismiss cancelled authentication prompts (#1184)
- Prevent update disk image attach/detach from hanging when hdiutil emits more output than a pipe can buffer (#1180)
- 保存済みの接続プロファイル削除を、後続の信頼エントリ削除エラーで失敗と誤報告しないよう修正 (#1181)
- Reject local moves into self, the current parent, or descendants through symlinked ancestors while still allowing moves of symlinks themselves (#1178)
- Preserve local directory types via a separate file-system lookup when resource metadata is unreadable (#1179)
- Reject symlink and non-regular remote upload partials before resuming, and
  recheck the opened handle's type and size before writing (#1230).
- Preserve saved upload partials when resume metadata fails or omits the file size (#1231).
- Restart downloads from zero when a verified local partial disappears before it can be reopened (#1233).
- Correct uncommitted upload errors to identify the remote destination rather
  than the source file (#1234).
- Allow cancelling upload resume verification without waiting for stalled remote reads (#1229)
- Preserve completed partial files from resumed downloads when committing the destination fails, allowing manual recovery (#1196).
- Preserve the original upload destination preparation error when partial-file cleanup fails (#1162).
- Preserve cancellation after the final upload progress callback even when remote partial cleanup fails (#1160)
- Prevent duplicate session-disconnected notifications when health checks race with session removal (#1204)
- Transfer results no longer fall back to stale Pending tasks when the queue is
  cleared concurrently (#1200).
- Zeroize private key file buffers on read/UTF-8 errors and buffer growth during
  algorithm inspection and authentication (#1199)
- Detect connection loss in doubly Debug-formatted SSH/SFTP errors without matching quoted filenames (#1167)
- Exclude keyboard-interactive user input time from the shared SSH/SFTP startup timeout (#1168).
- Preserve committed in-memory host trust when accepting a host key fails to save (#1228).
- Keep imported plain host trust separate from existing `@cert-authority` records
  for the same host and key, without changing CA scope (#1195)
- Preserve expanded aliases and exclusions when reimporting matching `@revoked` or
  `@cert-authority` known_hosts entries (#1159).
- Preserve `@revoked` and `@cert-authority` markers on hashed known_hosts entries during OpenSSH export (#1158)
- CLI `list --output json` now reports non-BrokenPipe write and flush failures instead of silently succeeding with truncated output (#1193).
- Avoid retaining stdin passwords and passphrases in an unzeroized read-ahead buffer (#1194)
- Omit unrepresentable transfer ETAs to prevent crashes at very low transfer speeds or large remaining byte counts (#1152).
- Clamp oversized UInt64 settings when saving on macOS to prevent integer conversion crashes (#1148)
- Use an operation-neutral message for remote read and unspecified permission-denied errors instead of incorrectly reporting missing write permissions (#1147).
- Distinguish download-site GitHub API rate limits and HTTP errors from network
  failures, and cache successful DMG links for up to one hour (#1239).
- Clear update-check ETags when the release-body cache is missing, unreadable, or corrupt (#1143)
- E2E verification now reports the saved debug log path only after a successful copy, rather than a deleted temporary path (#1171).
- Publish SBOM and checksum files with readable `0644` permissions instead of staging-only `0600` (#1172)
- Report keychain signing identity query failures separately from missing certificates and preserve `security` diagnostics (#1173)
- Clarify that the security baseline trusts stored hostname/IP aliases in default strict mode; fingerprint-only alias trust requires `known_hosts_strict_mode = false` (#1205).
- Stop AppIcon.icns generation when copying PNGs into staging fails (#1207)
- Development installer preflight checks only the parent directory and reports actual move failures (#1206)
- Download site now explains the Privacy & Security "Open Anyway" flow for blocked first launches on macOS 15+ instead of the obsolete right-click override (#1210)
- README, CHANGELOG, docs, and download site now accurately describe unsigned GitHub Release DMGs (#136)
- 外部ドロップで一部ファイルのセキュリティスコープを取得できなかった場合に、転送後も対象ファイル名を通知するよう修正 (#1189)
- Allow ExpandingFrame content to grow and shrink after measurement in scroll containers (#1185)
- Register prepared directory transfers atomically so Clear All cannot leave part of a batch queued (#1202)
- Avoid mirroring unreadable local directories, repeated local symlink targets,
  and duplicate remote directory listing entries (#1166).

## [v1.1.1] - 2026-07-24

### Added

- CycloneDX SBOM generation to CI and release

### Fixed

- Connection list ViewModel unit tests failing in CI (#197)

## [v1.1.0] - 2026-07-24

### Added

- Connect to host on double-click in sidebar
- Disconnect action in connection list context menu

### Fixed

- Sidebar green checkmark persisting after disconnect
- Zeroize SensitiveString internal buffer in place (#187)
- Re-validate local move before file operation to narrow TOCTOU (#191)
- Harden host-key timeout continuation handling (#190)
- Reject null bytes in remote path normalization (#182)
- Stop deleting keychain items on transient auth failure (#188)
- Normalize remote paths before passing to Rust bridge (#189)
- Reject malformed version tags in update checks (#186)
- Close TOCTOU window in FailIfExists download finalize (#185)
- Use constant-time comparison for host key fingerprints and hashes (#184)
- Validate HOME is absolute and reject `..` in `expand_tilde` (#183)
- Avoid deadlock and clarify result unwrap in DropOperationSync (#192)

## [v1.0.7] - 2026-06-27

### Added

- Upgrade DMG code signature verification (#144)
- Sheet UI unified with DialogCard (#154)
- Directory walk resource limits (#142)
- Path bar visual polish, rounded corners and depth (#148)
- Connection and transfer status distinguishable beyond color (#146)
- Drag-and-drop target visual feedback (#153)
- Breadcrumb navigation visibility and accessibility (#149)
- Transfer queue header button hierarchy (#152)
- Empty state ContentUnavailableView in connection list (#150)
- Allow Clear All transfers without an active session (#140)

### Changed

- Remote file table Path column cleanup (#151)
- Toolbar and path bar duplicated actions consolidated (#145)
- Release CI disables CLI `--password` by default (#143)

### Fixed

- Remote directory walk rejects out-of-subtree and symlink entries (#141)
- Local directory walk symlink cycle detection and limits (#120)
- Clear transfer queue error message on disconnect (#137)
- `--password-stdin` read buffer zeroized (#134)
- known_hosts secure read: owner/permission validation, TOCTOU mitigation,
  negated host patterns, parent dir mode 0700, list error propagation, and
  stale bookmark notification (#113, #114, #115, #116, #117, #118, #122)
- OpenSSH 0644 accept test and relaxed known_hosts validation

## [0.1.6] - 2026-06-22

### Added

- AGENTS.md with Cursor Cloud dev environment instructions

### Changed

- Removed quarantine-removal install script from public release DMGs and the download site (release DMGs remain unsigned; see #136)

### Removed

- `DockBridgeをインストール.command` from release DMGs (dev-only helper moved to `scripts/dev-install-unsigned.command`)

### Fixed

- GitHub release asset download URL allowlist validation (#67)
- Connection profile metadata encryption at rest (#73)
- HMAC tamper detection for trusted_endpoints.json (#72)
- Shortened security-scoped bookmark access for private keys and known_hosts
- Drag-and-drop payload validation against displayed items and security scope
- Symlink-safe atomic known_hosts writes
- SFTP tree walk DoS prevention for `.` entries and cycles
- SFTP transfer overwrite policy and partial file safety (#70)
- Partial file cleanup on transfer failure (#69)

## [0.1.2] - 2026-06-18

### Added

- DMG helper script `DockBridgeをインストール.command` for one-click install, quarantine removal, and launch

## [0.1.1] - 2026-06-18

### Changed

- Distribution format switched from ZIP to DMG with Applications drag-and-drop shortcut

## [0.1.0] - 2026-06-18

### Added

- macOS SFTP client with two-pane local/remote file browser
- Connection profiles with Keychain-backed passwords and passphrases
- Private key authentication with security-scoped bookmarks
- Upload, download, delete, rename, and mkdir over SFTP
- Sequential transfer queue
- Host key fingerprint verification (SHA-256) on first connect
- GitHub Pages download site and automated GitHub Release packaging

### Notes

- Requires macOS 15 Sequoia or later
- Early releases are unsigned; see the download site for Gatekeeper instructions
- Developer ID signing and Apple Notarization are planned for v1.0

[1.2.0]: https://github.com/T3pp31/DockBridge/releases/tag/v1.2.0
[1.1.3]: https://github.com/T3pp31/DockBridge/releases/tag/v1.1.3
[1.1.2]: https://github.com/T3pp31/DockBridge/releases/tag/v1.1.2
[v1.1.1]: https://github.com/T3pp31/DockBridge/releases/tag/v1.1.1
[v1.1.0]: https://github.com/T3pp31/DockBridge/releases/tag/v1.1.0
[v1.0.7]: https://github.com/T3pp31/DockBridge/releases/tag/v1.0.7
[0.1.6]: https://github.com/T3pp31/DockBridge/releases/tag/v0.1.6
[0.1.2]: https://github.com/T3pp31/DockBridge/releases/tag/v0.1.2
[0.1.1]: https://github.com/T3pp31/DockBridge/releases/tag/v0.1.1
[0.1.0]: https://github.com/T3pp31/DockBridge/releases/tag/v0.1.0
