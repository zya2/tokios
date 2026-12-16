# GitHub公開手順（zya2/tokios）

リポジトリ作成とアップロードはブラウザ（GitHub Web UI、zya2でログイン）で行う。
Muse GitHub Appはリポジトリ作成と `.github/workflows/` 作成ができないため、
ワークフローもWeb UIで作る。

## リポジトリ設定

- 名前: `tokios`（kebab-case、Public）
- About: `正確さ最優先のNTP特化OS。GPS+PPSでStratum 1、本体GUI＋HTTPS Web GUI、A/Bアップデート`
- Topics: `ntp`, `stratum-1`, `gps`, `pps`, `chrony`, `rust`, `os`, `raspberry-pi` は付けない（ARM64未対応のため）
- License: MIT（同梱の LICENSE、Copyright (c) 2026 zya2）

## アップロードするファイル（フォルダ単位）

Web UIの「Upload files」でフォルダごとドラッグする。`.github/workflows/build.yml`
だけは、Web UIで新規ファイル作成時にパス `.github/workflows/build.yml` を
入力して中身を貼る（フォルダアップロードで `.github` が落ちる場合の対策）。

### ルート

- `.gitignore`
- `CHANGELOG.md`
- `Cargo.lock`
- `Cargo.toml`
- `DESIGN.md`
- `HARDWARE.md`
- `LICENSE`
- `README.md`
- `build.py`

### src/

- `src/chrony.rs`
- `src/font.rs`
- `src/gui.rs`
- `src/history.rs`
- `src/installer.rs`
- `src/jpfont.bin`
- `src/jpfont.rs`
- `src/main.rs`
- `src/nmea.rs`
- `src/settings.rs`
- `src/state.rs`
- `src/sys.rs`
- `src/tls.rs`
- `src/update.rs`
- `src/web.rs`
- `src/zip.rs`

### docs/（スクリーンショット）

- `docs/gui-screen.png`
- `docs/gui-startmenu.png`
- `docs/gui-desktop.png`
- `docs/gui-fullscreen.png`
- `docs/gui-installer.png`
- `docs/start-icon.png`
- `docs/GITHUB.md`（このファイル）

### packaging/ / scripts/ / .github/

- `packaging/README-windows.txt`
- `packaging/run-qemu-windows.bat`
- `scripts/test-tokios.py`
- `scripts/test-installer.py`
- `.github/workflows/build.yml`（ubuntu-22.04固定）

アップロードしないもの: `build/`、`target/`、`*.img`、`*.img.gz`、`*.zip`、
OVMF_VARS、証明書/鍵、PIN（.gitignoreで除外済み。ツリー内に秘密情報なし確認済み）。

注意（既知のWeb UIの罠）: 新規ファイル作成でフルパスを入力すると
同名フォルダの中にファイルが入ることがある。フォルダへ移動してから
裸のファイル名だけを入力し、作成後にパスと内容を確認する。

## リリース v0.3.0 の資産

| ファイル | サイズ | SHA-256 |
|---|---:|---|
| `tokios-v0.3.0-qemu-windows.zip` | 54,031,646 | `90579cdc753ab9039a83a095b038ee43b118be37218e008b3d5b6487ada9faaf` |
| `tokios-v0.3.0.img.gz` | 26,739,874 | `c61ebaa6dfc42efe1890bf2ba7eff4c650cc366bbced42a8811b234658f68777` |
| `tokios-v0.3.0-update.zip` | 26,191,338 | `0e4219f9f15fe1a3351a5b059e7e11064f9f7b6f023e98097b59ef82422e434e` |

リリースノートは CHANGELOG.md の v0.3.0 節を使う。A/B更新は v0.3.0 以降
（v0.2.2 からの初回導入はスターター/インストーラー）であることを明記する。

## 公開後

- リポジトリを Muse GitHub App の選択に追加（以後のpush用）
- Actions の権限を read-and-write に設定（CIのartifactアップロード用）
- CI初回実行を確認（ubuntu-22.04、cargo test + build.py --zip）
