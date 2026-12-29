---
name: deskdive
description: OpenAI Skydive のネイティブ Rust オープンソース代替（Linux・macOS・Windows 対応）。25 MiB 未満の単一バイナリで <6 ms キャプチャ、コーディング Agent 向け stdio MCP、物理入力一時停止、ローカル Confirm に対応。
---

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="260">
</picture>

<p><strong>OpenAI Skydive のネイティブ Rust オープンソース代替。25 MiB 未満の単一バイナリで、あらゆる AI モデルやコーディング Agent にデスクトップ操作を与えます。</strong></p>

<p><a href="../../README.md">English</a> | <a href="../../README.zh-CN.md">简体中文</a> | <a href="../../docs/i18n/README.de.md">Deutsch</a> | <strong>日本語</strong> | <a href="../../docs/i18n/README.ko.md">한국어</a> | <a href="../../docs/i18n/README.es.md">Español</a> | <a href="../../docs/i18n/README.pt-BR.md">Português</a> | <a href="../../docs/i18n/README.ru.md">Русский</a></p>

<p>
  <a href="https://github.com/lymvista/DeskDive/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/lymvista/DeskDive?style=flat-square&amp;color=D94E28"></a>
  <a href="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/lymvista/DeskDive/actions/workflows/ci.yml/badge.svg"></a>
  <a href="../../LICENSE-MIT"><img alt="MIT / Apache-2.0" src="https://img.shields.io/badge/MIT%20%2F%20Apache--2.0-111214?style=flat-square"></a>
  <a href="https://deskdive.dev/"><img alt="Linux · macOS · Windows" src="https://img.shields.io/badge/Linux%20%C2%B7%20macOS%20%C2%B7%20Windows-262B36?style=flat-square"></a>
  <a href="https://deskdive.dev/ja/"><img alt="deskdive.dev" src="https://img.shields.io/badge/deskdive.dev-D94E28?style=flat-square"></a>
</p>

<p><a href="#クイックスタート">クイックスタート</a> · <a href="#4-つのデスクトップ環境での検証結果">実測データ</a> · <a href="#deskdive-vs-openai-skydive">Skydive との比較</a> · <a href="#よくある質問">FAQ</a></p>

<img alt="Google Chrome と Excalidraw を操作する DeskDive：HUD 除外、ローカル確認、即時停止" src="../../assets/deskdive-demo.gif" width="880">

<sub>実動デモ：HUD はスクリーンショットから自動で除外され、リスクの高い操作はローカル確認ダイアログで一時停止、Stop は約 11 ms で応答します。</sub>

</div>

- **Electron 不要のネイティブ Rust 速度。** `25 MiB` 未満の単一バイナリが Linux・macOS・Windows の OS API に直接接続（Linux X11 1080p キャプチャ `<6 ms`、Stop 応答約 `11 ms`、標準で GPU 不要）。
- **コーディング Agent にも任意モデルにも対応。** `Claude Code`、`Codex`、`OpenCode`、`Cursor`、`Antigravity`、`GitHub Copilot CLI` の 6 ホストに stdio MCP で接続し、導入済み CLI 起動や `Ollama`・`DeepSeek`・`Gemini Live` 実行にも対応します。
- **主導権は常にユーザーにあります。** マウスやキーボードに触れると即座に一時停止して押下中のキーを解放します。`Confirm` はローカル操作のみ有効で MCP からは承認できません。

---

## クイックスタート

### コーディング Agent でセットアップ（推奨）

以下を Claude Code、Codex、OpenCode、Cursor、Antigravity、または GitHub Copilot CLI に貼り付けます（`npx skills add lymvista/DeskDive` も可）：

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive self-check` and `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor|antigravity|github-copilot>` without changing existing providers or environment variables.
```

#### Agent にこう頼んでみてください

- 「開いているブラウザタブを見て、狭い画面でサイドバーが重なる原因を調べ、CSS を直して。」
- 「ローカルアプリの設定画面を開いてエクスポート手順を試し、反応しない操作があれば教えて。」
- 「Guide モードで、何もクリックせずにプロキシ設定の場所だけ画面上に示して。」
- 「ビルドが走っているターミナルを見守り、完了またはエラー時に知らせて。」

### 直接インストール（Linux / macOS / Windows）

```sh
# Linux または macOS（Linux 配布物には Wayland 対応を同梱）
curl -fsSL https://deskdive.dev/install.sh | sh
```

```powershell
# Windows（PowerShell）
irm https://deskdive.dev/install.ps1 | iex
```

API キー設定前に状態を確認します（`self-check` は完全オフライン、`doctor` は設定済みエンドポイントを検査）：

```sh
deskdive self-check
deskdive doctor --json
```

<details>
<summary>v0.5.2 直接アーカイブ、ソースビルド、SHA256SUMS 検証、OS 別初回手順</summary>

| プラットフォーム | アーカイブ（`SHA256SUMS` 同梱） | ターゲット |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**：正式署名の準備中は GitHub Actions ビルドをチェックサム付きで配布します。照合先： [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.5.2/SHA256SUMS)
- **macOS**：未署名・未公証です。照合後に `xattr -d com.apple.quarantine "$(command -v deskdive)"` を実行し、画面収録とアクセシビリティを許可してください。 [docs/macos.md](../../docs/macos.md)
- **Linux X11 / Wayland**：`--features wayland` 同梱、`GLIBC 2.39`（Ubuntu 24.04）基準。KDE Plasma は初回のみ `deskdive register` が必要です。 [docs/wayland.md](../../docs/wayland.md)
- 公式配布は GitHub Releases と `deskdive.dev` のみです。署名状況： [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status)

```sh
# ソースからビルド（v0.5.2、Rust 1.89+、Linux は --features wayland を付与）
cargo install --locked --git https://github.com/lymvista/DeskDive
```

</details>

<sub>v0.4 からの更新は <a href="https://deskdive.dev/notes/v0-5-architecture/ja/">v0.5.0 アーキテクチャ解説</a>を参照してください。</sub>

### 4 つの使い方

![コーディング Agent と DeskDive を接続する 2 つの方向：stdio MCP と前景 CLI 起動](../../assets/deskdive-agent-flow.png)

1. **既存コーディング Agent に MCP でデスクトップ操作を追加**：`deskdive connect claude-code`（ほか `codex`、`opencode`、`cursor`、`antigravity`、`github-copilot`；6 ツール、最大 12 ステップの `workflow_v1`）。
2. **DeskDive から導入済み前景 Agent を起動**：`agent_shell` で 14 種のプリセットと `custom` を利用可能（各 CLI の認証を保持。個別互換性は [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes) を参照）。
3. **ローカル Ollama でオフライン実行**：`brain` を `http://127.0.0.1:11434` に向け、`max_session_micro_usd = 0` で従量課金の外部呼び出しを遮断し、既定のローカル `motor`/`verify` を維持（[ローカル設定](https://deskdive.dev/local-first/) · [コスト上限](https://deskdive.dev/skydive-cost-math/)）。
4. **音声・注釈・Guide モード**：画面上で対象を強調表示するだけでクリックは行いません（モード切替前は入力を注入しません）。

| モード / ポリシー | 動作 | 境界 |
| --- | --- | --- |
| `Standard` | 高リスク操作でローカル HUD `Confirm` を表示 | 既定値；MCP から承認不可 |
| `Reduced` | 通常編集の確認を省略 | 明示ルール・拒否設定・保護入力は維持 |
| `Unattended` | 組み込みの高影響確認も省略 | ローカル起動時のみ；一時停止で `Standard` に復帰 |
| `Guide` | 観測と画面注釈のみ | モード切替まで入力注入なし |
| `Watch` | 受動的な条件監視（既定オフ） | 通常の一時停止で `Watch`/録画は継続し得る |

---

## 4 つのデスクトップ環境での検証結果

![DeskDive 公式リリースバイナリのサイズと各プラットフォーム計測値](../../assets/deskdive-benchmarks.png)

公式の精簡リリースバイナリは **`14.8-19.5 MiB`** で、すべて上限 `25 MiB` を下回ります。

| プラットフォーム | バイナリサイズ | 実測ハイライト | 対応範囲 |
| --- | --- | --- | --- |
| **Linux X11** | `18.51 MiB` | `5.74 ms` 1080p 取得、`10.74 ms` Stop 応答 | 取得・入力・HUD・Confirm 全対応 |
| **Linux Wayland** | `18.51 MiB` | KWin `ScreenShot2` `21.24 ms`、Sway `1.0-1.5x` 拡大縮小 | 取得のみ；入力は実機検証待ち |
| **macOS Apple Silicon** | `14.80 MiB` | `5.6-10.6 ms p50` 解放、`60.7 ms` Vision OCR | ネイティブ取得と拡大縮小；USB HID 未測 |
| **Windows x64** | `19.50 MiB` | `2.6 ms` Escape 解放、`69.1 ms` UIA フォーカス確認 | ネイティブ取得・入力；詳細はベンチマーク文書参照 |

全ビルド一覧・テスト詳細・実機制限：[docs/benchmarks.md](../../docs/benchmarks.md) · [inside-deskdive](https://deskdive.dev/inside-deskdive/)。

---

## アーキテクチャ

![DeskDive の 4 層アーキテクチャ](../../assets/deskdive-how-it-works.png)

DeskDive は安全機構をモデルの外側に置きます。UI・CLI・MCP ホスト・前景 Agent からの要求はすべて単一のローカル常駐プロセスを通過し、権限とローカル `Confirm` を検査してからモデルと OS バックエンドへ渡されます。[docs/architecture.md](../../docs/architecture.md) を参照してください。

---

## 安全性と外部送信境界

| コマンド / モード | 外部へ送信される内容 | 送信先 |
| --- | --- | --- |
| `deskdive self-check` | なし（完全オフライン検証） | ローカル |
| `doctor` / `doctor --auth` | プローブ / 認証付き HTTP カタログと WS 接続（メディアなし） | 設定済み先 |
| ローカル `Ollama`（`127.0.0.1`） | 端末外へ送信なし（LAN は外部送信） | ループバック |
| クラウド HTTP / Realtime API | HUD 除外フレーム、プロンプト、任意の音声 | 設定済み URL |

組み込みテレメトリやクラッシュ送信はありません。詳細：[SECURITY.md](../../SECURITY.md) · [what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/)。

---

## DeskDive vs OpenAI Skydive

| 項目 | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| ライセンス | `MIT OR Apache-2.0` | プロプライエタリ |
| モデル | 5 役割でローカル/クラウドモデルを自由選択 | OpenAI モデルのみ |
| 対応 OS | Linux（X11・Wayland）、macOS、Windows | macOS・Windows ChatGPT アプリ（Linux なし） |
| インターフェース | 8 言語 TUI、18/19 CLI（`--json`）、MCP、`agent_shell` | コンシューマー向け UI |
| 配布形態 | 単一バイナリ（`<= 25 MiB`）、自前キー/ローカル | サブスクリプション（日付付きページ参照） |

日付付き比較・費用・地域制限：[比較](https://deskdive.dev/openai-skydive-alternative/) · [コスト計算](https://deskdive.dev/skydive-cost-math/) · [EEA/UK/CH](https://deskdive.dev/openai-skydive-alternative-eu-uk/)。

---

## よくある質問

- **GPU や有料 API キーは必須ですか？** いいえ。`self-check`・`doctor`・既定の `motor`/`verify` は CUDA 不要で、`Ollama` はローカルで動作します。
- **既存のコーディング Agent を置き換えますか？** いいえ。既存設定を保ったまま `deskdive mcp` を接続でき、導入済み CLI も起動できます。各 CLI の互換性は [docs/host-protocol.md](../../docs/host-protocol.md#host-and-preset-compatibility-notes) を参照してください。
- **Wayland・macOS・Windows の対応状況は？** X11 は全機能、Wayland は取得のみ、macOS・Windows はネイティブ対応（制限は [docs/benchmarks.md](../../docs/benchmarks.md)）。
- **どのデータが外部へ出ますか？** 端末内に留まるのは `127.0.0.1`・`::1`・`localhost` のみです。詳細：[what-leaves-your-computer](https://deskdive.dev/what-leaves-your-computer/)。
- **MCP から Confirm を承認できますか？** できません。ローカル HUD クリックが必須です。`Unattended` はローカル起動時限定で、拒否ルールや保護入力は維持されます。
- **公式バイナリの検証方法は？** GitHub Releases または `deskdive.dev` から取得し `SHA256SUMS` を確認してください。[SECURITY.md](../../SECURITY.md#current-signing-and-audit-status)

---

## ドキュメントとコミュニティ

- **ガイド**：[Architecture](../../docs/architecture.md) · [Configuration](../../docs/configuration.md) · [CLI &amp; TUI](../../docs/cli-and-tui.md) · [Host Protocol](../../docs/host-protocol.md) · [Realtime](../../docs/realtime.md) · [Session Events](../../docs/session-events.md) · [Benchmarks](../../docs/benchmarks.md) · [macOS](../../docs/macos.md) · [Windows](../../docs/windows.md) · [Wayland &amp; X11](../../docs/wayland.md)
- **Web と AI**：[deskdive.dev](https://deskdive.dev/ja/) · [v0.5.0 Note](https://deskdive.dev/notes/v0-5-architecture/ja/) · [Privacy](https://deskdive.dev/what-leaves-your-computer/) · [`latest.json`](https://deskdive.dev/latest.json) · [`llms.txt`](https://deskdive.dev/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **コミュニティ**：[Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [ACCESSIBILITY.md](../../ACCESSIBILITY.md) · [SECURITY.md](../../SECURITY.md#current-signing-and-audit-status) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)

<sub><strong>公式サイト・公式ダウンロード：</strong><a href="https://deskdive.dev/">deskdive.dev</a> と <a href="https://github.com/lymvista/DeskDive/releases">GitHub Releases</a>。</sub>

---

## Star History

DeskDive が作業時間の短縮に役立ったら、リポジトリへの Star で応援していただけると嬉しいです。

<a href="https://www.star-history.com/#lymvista/DeskDive&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date&amp;theme=dark">
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=lymvista/DeskDive&amp;type=Date">
  </picture>
</a>
