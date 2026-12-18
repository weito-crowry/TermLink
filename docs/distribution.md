# TermLink 配布・導入・更新手順

配布形態は、単一exe（GUI / Core / Proxy / Hook のマルチコール）の
ポータブルzipです。インストーラ、コード署名、自動更新はMVPの
範囲外で、将来課題として残します。

## リリースビルドとパッケージ作成

前提: Windows、PowerShell 7、Rust stable（MSVC）。

```powershell
cargo test --workspace
.\scripts\package.ps1
```

`scripts/package.ps1` はリリースビルドを行い、
`dist\termlink-<version>-windows-x64.zip` と同名の `.sha256` を
作成します。zipの中身は次のとおりです。

- `termlink.exe`（単一exe）
- `README.md`
- `docs\distribution.md`、`docs\log-policy.md`
- `scripts\install.ps1`

バージョンは `termlink --version` の表示を使います。現行は
`0.1.0` で、受入（M9）前のためプレリリース扱いです。

GUIが実行中で `target\release\termlink.exe` がロックされている
場合は、別target-dirでビルドしてください。

```powershell
.\scripts\package.ps1 -TargetDir target-release
```

## 導入（安定配置）

hook定義はexeの絶対パスを含むため、配置先を固定することが
重要です。既定の安定配置は次です。

```text
%LOCALAPPDATA%\TermLink\bin\termlink.exe
```

zipを展開し、同梱スクリプトで導入します。

```powershell
.\scripts\install.ps1
```

スクリプトは配置先のexeが実行中なら何もせず終了します。
既存exeは `termlink.exe.bak-<日時>` へ控えてから上書きし、
導入後に `--version` で確認します。配置先を変える場合は
`-InstallDir` を指定し、設定画面のexe配置先も合わせてください。

導入後は安定配置のexeからGUIを起動し、プロジェクトごとに
メニュー「Codex連携 > hook登録・状態」からhookを登録します。
登録後はCodex CLIでプロジェクトフォルダを開き、`/hooks` で
PreToolUse / PostToolUse の定義をレビューして信頼してください
（プロジェクト自体の信頼とは別に、定義単位の信頼が必要です）。

## 更新手順

1. 新しいzipを展開します。
2. GUIを閉じます。Coreが動いている場合は、無セッション＋
   GUI接続なしで自動終了するのを待つか、次の `-StopCore` を
   使います。
3. `.\scripts\install.ps1 -StopCore` で上書き更新します。

Core稼働中の更新について:

- Coreを止めると、Core所有の人間用セッションは終了します。
  作業中のシェルがある場合は先に片付けてください。
- 実行中のCodexコマンドはProxy経由で継続し、Core不達時は
  ファイル観測へ縮退します（fail-open）。ただし自動タブ表示、
  操作権リース、中断はCore再起動まで効きません。
- 更新後にGUIを起動するとCoreが必要時に自動起動します。
  台帳に残ったセッションは復元表示され、終了通知が記録
  されなかったものは「終了通知なし」と表示されます。
- IPCプロトコルバージョンが合わない組み合わせでは、明示
  エラーで接続を拒否します。GUI・Core・Proxyは同じexeを
  使うため、通常は同じ版で揃います。

再信頼の要否:

- 同じ配置先への上書きで、hook定義（exeパス、プロジェクト、
  データ保存先など）が変わらなければ再信頼は不要です。
- 配置先を変えた場合や定義内容が変わった場合は、登録を
  更新したうえで `/hooks` での再信頼が必要です。
- hook登録の解除は、既に開いているCodexスレッドへ即時
  反映されません。新しいスレッドから通常実行に戻ります。

## リリース前チェック

- `cargo test --workspace` 全件合格
- `cargo build --release` 成功、警告なし
- `termlink gui --selftest <out.json>` 全項目true
  （`alt_screen_mode_observable=false` は既知のConPTY制約）
- `termlink --version` と `--help` の表示確認
- exeサイズ、起動時間、メモリ使用量の目安を記録
- 差分とzip内容に秘密情報・個人環境の絶対パスが
  含まれていないことの確認
- READMEと本書の手順が現行実装と一致していること

## GitHub Release公開（未実施）

GitHub Releaseへの公開は外部公開のため、実施前にやすさんの
承認が必要です。承認後の手順は次のとおりです。

1. リリース前チェックを完了し、zipと `.sha256` を作成する。
2. バージョンタグ（例: `v0.1.0`）を作成する。
3. Releaseを作成し、zipと `.sha256` を添付する。
4. リリースノートに、変更点、導入手順、既知の制約、
   再信頼の要否を書く。

署名がないため、ダウンロード時にWindowsの警告が出る場合が
あります。コード署名とインストーラ、自動更新は将来課題です。
