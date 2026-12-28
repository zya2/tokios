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

## リリース v0.3.1 の資産

| ファイル | サイズ | SHA-256 |
|---|---:|---|
| `tokios-v0.3.1-qemu-windows.zip` | 54,444,507 | `c9196334b791b54d5e9e0ac90795a3d4ba882773ba30beb2295688bedd71b942` |
| `tokios-v0.3.1.img.gz` | 26,786,431 | `022f6e1140a8484d43375ee2bd9420483f9551bd0b688db77c3c1383079ec823` |
| `tokios-v0.3.1-update.zip` | 26,241,663 | `0e36a8c5ece8bf490f0e4e6db5e6d568afcc667e30befe9e01c6273cd4096c86` |

リリースノートは CHANGELOG.md の v0.3.1 節を使う。A/B更新は v0.3.0 以降
（v0.2.2 からの初回導入はスターター/インストーラー）であることを明記する。
スターター同梱OVMFは edk2-stable202611（Debian 2026.11+ds-1）で、
CI（ubuntu-22.04）ビルドのスターターとはOVMFが異なる。

## 公開後

- リポジトリを Muse GitHub App の選択に追加（以後のpush用）
- Actions の権限を read-and-write に設定（CIのartifactアップロード用）
- CI初回実行を確認（ubuntu-22.04、cargo test + build.py --zip）
