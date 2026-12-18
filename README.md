# TermLink

Windows向けの軽量ターミナルです。再起動をまたいでコマンド履歴を保持してすぐ再実行でき、タブを製品（プロジェクト）単位で整理できます。あわせて、Codexがシェル経由で実行するコマンドを公式hooksとプロキシで中継・観測できるようにします。

## 技術選定

- GUI: Rust + egui（glowレンダラ）
- ターミナルエンジン: alacritty_terminal
- セッション接続: portable-pty（ConPTY）
- Codex連携: 公式hooks（PreToolUse書き換え / PostToolUse観測）+ Rustプロキシ
- 配布: 単一exeマルチコール（GUI / proxy / hook）
- 初期構成は常駐コアなし（GUI + 短命プロキシ + ファイル記録）

Phase 0実験で、hooks経由の実経路（発火→プロキシ経由実行→観測）と、候補A（egui glow版）の起動・メモリ・日本語IME入力を確認済みです。

## 開発状況

MVP実装中です。作業単位はM0（リポジトリ基盤）からM9（受入・試用修正）までで、進捗と計画はTaskHub project 9で管理します。

MVPに入れるもの: 履歴・再実行、プロジェクト別タブ、軽量性、Codex中継と実行中表示、選択・コピー・貼り付け、スクロールバック、設定、単一exe配布。

MVPに入れないもの: 起動セット管理、分割ペイン、cmd/WSL対応、プロセス再接続・復元、自動更新・インストーラ・署名。

## 開発フロー

- 設計・実装はポン子（Muse）が担当し、節目でChatGPT（第三者）レビューを受けます。
- 作業管理はTaskHub project 9。進捗・計画はすべてTaskHubに記録します。
- 対応環境はWindows、PowerShell 7です。

## 注意

- hookの信頼は二重です。プロジェクト自体の信頼に加え、hook定義単位の信頼（Codex CLIの `/hooks`）が必要です。定義が変わると再信頼が必要になります。
- ログは履歴・観測イベント・出力本文を分離し、出力本文は既定で保存しません。コマンドやメタデータ自体に秘密値が含まれ得るため、記録の除外・停止も可能にします。
- この公開リポジトリには、秘密情報や個人環境の絶対パスを含めません。

## Clone

```powershell
git clone https://github.com/weito-crowry/TermLink.git
```
