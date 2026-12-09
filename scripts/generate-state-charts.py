#!/usr/bin/env python3
"""Generate and verify Mermaid state charts from DockBridge source enums.

Extracts enum variants directly from Rust and Swift source files so that
`docs/state-charts.md` cannot silently drift when a state is added, renamed,
or removed.

Usage:
  python3 scripts/generate-state-charts.py          # write docs/state-charts.md
  python3 scripts/generate-state-charts.py --check  # fail if out of date or drifted
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from pathlib import Path
import re
import sys

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUTPUT = REPO_ROOT / "docs" / "state-charts.md"


@dataclass(frozen=True)
class StateMachineSpec:
    id: str
    title: str
    source_path: str
    enum_name: str
    language: str  # "swift" or "rust"
    expected_variants: tuple[str, ...]
    description: str
    mermaid_lines: tuple[str, ...]


SPECS: tuple[StateMachineSpec, ...] = (
    StateMachineSpec(
        id="connection_status",
        title="1. SSH / SFTP 接続状態 (`ConnectionStatus`)",
        source_path="apps/macos/DockBridge/Models/ConnectionStatus.swift",
        enum_name="ConnectionStatus",
        language="swift",
        expected_variants=("disconnected", "connecting", "connected"),
        description=(
            "macOS アプリのアクティブな接続ライフサイクル。UI 操作・メニューコマンド・"
            "リモート編集セッションの前提条件として参照されます。"
        ),
        mermaid_lines=(
            "stateDiagram-v2",
            "    [*] --> disconnected",
            "    disconnected --> connecting : 接続開始 (connect)",
            "    connecting --> connected : 認証・ホスト鍵検証成功",
            "    connecting --> disconnected : タイムアウト / 認証失敗 / ホスト鍵拒否 / キャンセル",
            "    connected --> disconnected : 明示的切断 (disconnect) / ヘルスチェック失敗",
            "    connected --> connecting : 別プロファイルへの切替接続",
        ),
    ),
    StateMachineSpec(
        id="transfer_status",
        title="2. ファイル転送タスク状態 (`TransferStatus`)",
        source_path="crates/core/src/transfer/manager.rs",
        enum_name="TransferStatus",
        language="rust",
        expected_variants=("Pending", "InProgress", "Completed", "Failed", "Cancelled"),
        description=(
            "Rust コア (`TransferManager`) が管理する単一ファイル転送のライフサイクル。"
            "失敗・キャンセル後のリトライは新しいタスク ID で `Pending` から再実行されます。"
        ),
        mermaid_lines=(
            "stateDiagram-v2",
            "    [*] --> Pending : キュー登録 (prepare / make_task)",
            "    Pending --> InProgress : 転送ワーカー開始 (run_upload/download_task)",
            "    Pending --> Cancelled : 開始前キャンセル / セッション切断",
            "    InProgress --> Completed : 全チャンク転送完了",
            "    InProgress --> Failed : 非リトライエラー / リトライ上限到達 / 後処理失敗",
            "    InProgress --> Cancelled : ユーザーキャンセル / セッション切断",
            "    Failed --> [*] : キュー削除 (clear) または新タスクで再試行 (retry_transfer)",
            "    Cancelled --> [*] : キュー削除 (clear) または新タスクで再試行 (retry_transfer)",
            "    Completed --> [*] : キュー削除 (clear)",
        ),
    ),
    StateMachineSpec(
        id="remote_edit_session",
        title="3. リモート外部編集セッション状態 (`RemoteEditSession.State`)",
        source_path="apps/macos/DockBridge/ViewModels/RemoteEditSessionStore.swift",
        enum_name="State",
        language="swift",
        expected_variants=(
            "watching",
            "uploading",
            "uploadFailed",
            "fileMissing",
            "waitingForConnection",
        ),
        description=(
            "リモートファイルを一時ディレクトリへダウンロードして外部エディタで編集・自動再アップロード"
            "するセッションの状態遷移。未同期の変更は `.dockbridge-unsynced` マーカーで保護されます。"
        ),
        mermaid_lines=(
            "stateDiagram-v2",
            "    [*] --> watching : ダウンロード完了・監視開始",
            "    watching --> uploading : ローカル保存検知 (スナップショット変化)",
            "    watching --> fileMissing : 一時ファイル消失 (atomic save 中など)",
            "    watching --> waitingForConnection : 切断または別ホストへ切替",
            "    uploading --> watching : 再アップロード成功・メタデータ更新",
            "    uploading --> fileMissing : アップロード直後にローカルファイル消失",
            "    uploading --> uploadFailed : アップロードまたはメタデータ保存失敗",
            "    uploading --> waitingForConnection : 送信前に接続喪失",
            "    uploadFailed --> uploading : ユーザーによる明示的リトライ (retryRemoteEditSession)",
            "    uploadFailed --> fileMissing : リトライ時にファイル不在",
            "    fileMissing --> watching : ファイル再出現 (変更なし)",
            "    fileMissing --> uploading : ファイル再出現 (変更あり)",
            "    fileMissing --> waitingForConnection : 接続喪失",
            "    waitingForConnection --> watching : 同一エンドポイントへ再接続 (変更なし)",
            "    waitingForConnection --> uploading : 同一エンドポイントへ再接続 (変更あり)",
            "    waitingForConnection --> fileMissing : 再接続時にファイル不在",
            "    watching --> [*] : 監視終了 (stopRemoteEditSession)",
            "    uploadFailed --> [*] : 監視終了 (未同期コピー保持)",
        ),
    ),
)


def extract_swift_enum_cases(source: str, enum_name: str) -> list[str]:
    pattern = re.compile(rf"\benum\s+{re.escape(enum_name)}\b[^{{]*\{{")
    match = pattern.search(source)
    if not match:
        raise ValueError(f"Swift enum `{enum_name}` not found")

    body = _extract_brace_block(source, match.end() - 1)
    cases: list[str] = []
    depth = 0
    for line in body.splitlines():
        stripped = line.strip()
        if depth == 0:
            case_match = re.match(r"^case\s+(.+)$", stripped)
            if case_match:
                raw = case_match.group(1).split("//", 1)[0].strip()
                # Handle `case foo(Bar)` or `case a, b`
                for part in _split_top_level_commas(raw):
                    name_match = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)", part.strip())
                    if name_match:
                        cases.append(name_match.group(1))
        depth += line.count("{") - line.count("}")
    return cases


def extract_rust_enum_variants(source: str, enum_name: str) -> list[str]:
    pattern = re.compile(rf"\b(?:pub\s+)?enum\s+{re.escape(enum_name)}\b[^{{]*\{{")
    match = pattern.search(source)
    if not match:
        raise ValueError(f"Rust enum `{enum_name}` not found")

    body = _extract_brace_block(source, match.end() - 1)
    variants: list[str] = []
    depth = 0
    for line in body.splitlines():
        stripped = line.strip()
        if depth == 0 and stripped and not stripped.startswith(("//", "#[", "/*", "*")):
            var_match = re.match(r"^([A-Z][A-Za-z0-9_]*)\b", stripped)
            if var_match:
                variants.append(var_match.group(1))
        depth += line.count("{") - line.count("}")
    return variants


def _extract_brace_block(source: str, open_brace_index: int) -> str:
    depth = 0
    start = open_brace_index + 1
    for idx in range(open_brace_index, len(source)):
        ch = source[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return source[start:idx]
    raise ValueError("Unclosed brace block while parsing enum")


def _split_top_level_commas(text: str) -> list[str]:
    parts: list[str] = []
    current: list[str] = []
    paren_depth = 0
    for ch in text:
        if ch == "(":
            paren_depth += 1
        elif ch == ")":
            paren_depth = max(0, paren_depth - 1)
        if ch == "," and paren_depth == 0:
            parts.append("".join(current))
            current = []
        else:
            current.append(ch)
    if current:
        parts.append("".join(current))
    return parts


def extract_variants(repo_root: Path, spec: StateMachineSpec) -> list[str]:
    file_path = repo_root / spec.source_path
    source = file_path.read_text(encoding="utf-8")
    if spec.language == "swift":
        return extract_swift_enum_cases(source, spec.enum_name)
    if spec.language == "rust":
        return extract_rust_enum_variants(source, spec.enum_name)
    raise ValueError(f"Unsupported language: {spec.language}")


def validate_spec_against_source(repo_root: Path, spec: StateMachineSpec) -> list[str]:
    actual = extract_variants(repo_root, spec)
    expected = list(spec.expected_variants)
    errors: list[str] = []
    if actual != expected:
        errors.append(
            f"[{spec.id}] enum `{spec.enum_name}` in `{spec.source_path}` drifted: "
            f"expected {expected}, found {actual}. "
            f"Update SPECS in scripts/generate-state-charts.py and re-run it."
        )
    diagram_text = "\n".join(spec.mermaid_lines)
    for variant in actual:
        if not re.search(rf"\b{re.escape(variant)}\b", diagram_text):
            errors.append(
                f"[{spec.id}] variant `{variant}` is missing from Mermaid diagram."
            )
    return errors


def render_markdown(repo_root: Path, specs: tuple[StateMachineSpec, ...] = SPECS) -> tuple[str, list[str]]:
    errors: list[str] = []
    sections: list[str] = [
        "# DockBridge State Charts",
        "",
        "> このファイルは `python3 scripts/generate-state-charts.py` によってソースコードの enum 定義と突き合わせて自動生成されます。",
        "> 直接編集せず、状態定義を変更した場合は `scripts/generate-state-charts.py` を更新して再生成してください。",
        "",
    ]

    for spec in specs:
        errors.extend(validate_spec_against_source(repo_root, spec))
        variant_list = ", ".join(f"`{v}`" for v in spec.expected_variants)
        sections.extend(
            [
                f"## {spec.title}",
                "",
                spec.description,
                "",
                f"- **定義元**: `{spec.source_path}` (`enum {spec.enum_name}`)",
                f"- **検証済み状態**: {variant_list}",
                "",
                "```mermaid",
                *spec.mermaid_lines,
                "```",
                "",
            ]
        )

    return "\n".join(sections), errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate or verify docs/state-charts.md from source enums."
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify that docs/state-charts.md matches source enums without modifying files.",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=DEFAULT_OUTPUT,
        help="Output markdown file path (default: docs/state-charts.md).",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=REPO_ROOT,
        help="Repository root directory.",
    )
    args = parser.parse_args(argv)

    rendered, errors = render_markdown(args.repo_root)
    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1

    if args.check:
        if not args.output.is_file():
            print(
                f"error: {args.output} does not exist. Run `python3 scripts/generate-state-charts.py`.",
                file=sys.stderr,
            )
            return 1
        current = args.output.read_text(encoding="utf-8")
        if current != rendered:
            print(
                f"error: {args.output} is out of date. Run `python3 scripts/generate-state-charts.py` and commit the result.",
                file=sys.stderr,
            )
            return 1
        print(f"state-charts: OK ({len(SPECS)} state machines verified)")
        return 0

    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(rendered, encoding="utf-8")
    print(f"state-charts: wrote {args.output} ({len(SPECS)} state machines)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
