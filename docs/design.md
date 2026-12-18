# TermLink 設計（確定版への入口）

設計の正本はTaskHub project 9の共通資料「設計確定案 v1.1 と実装量見積もり」です。本書はリポジトリ側の入口として、確定事項の要旨だけを置きます。詳細と判断理由はTaskHub側を参照してください。

## 確定事項

- GUI: Rust + egui（glowレンダラ）、エンジン: alacritty_terminal、接続: portable-pty（ConPTY）
- Codex連携: 公式hooks（PreToolUse書き換え / PostToolUse観測）+ Rustプロキシ。Bridge観測型はMVP不採用
- 配布: 単一exeマルチコール（GUI / proxy / hook）。exe配置パスを安定させ、hook再信頼を避ける
- 初期構成: 常駐コアなし（GUI + 短命プロキシ + ファイル記録）
- ログ: 履歴・観測イベント・出力本文を分離。本文は既定で保存しない

## 工程

M0 リポジトリ基盤 → M1 データ基盤 / M2 GUI基盤 / M5 プロキシ製品化 → M3 選択・コピー・貼り付け・スクロール / M4 シェル統合・履歴UI / M6 Codex連携UX → M7 設定・ログ運用 / M8 配布 → M9 受入・試用修正

レビュー反映: 承認挙動（P0-09）はM5前に前倒し、TUI実表示はM2で早期確認、プロキシ透過性は非hook基準との比較で判定します。
