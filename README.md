# TokiOS（時OS）

正確さ最優先の **NTP特化OS**。GPS+PPSで Stratum 1 を名乗る時刻サーバー専用機です。
表示特化の rust-os、Webサーバー特化の SabaOS に続く3台目。

![GUI](docs/gui-screen.png)

## 何をするOSか

- LAN全体の時刻マスターになる NTPサーバー（UDP 123、chrony）
- GPS受信機の PPS（1秒パルス）で **Stratum 1**。インターネットが切れても正確な時刻を配れる
- 本体GUIは SabaOS風ウィンドウシステム（デスクトップアイコン、タスクバー、スタートメニュー、
  ドラッグ/リサイズ/最小化/最大化/閉じる、フォーカスと重なり順、配置は再起動後も保持）。
  顔は放送局マスタークロック風（深紺デスクトップ＋アイボリー窓＋赤い秒針）。
  スタートボタンはマスタークロック＋PPSパルスのアイコン（[拡大図](docs/start-icon.png)）。
  アプリ窓10個：マスタークロック（アナログ時計・滑らかな秒針・
  `HH:MM:SS.mmm` デジタル表示・LOCK状態）、同期状態（同期源一覧）、履歴グラフ、
  GPS・衛星（スカイプロット）、クライアント、設定（PIN再発行/Web ON-OFF/証明書再生成）、
  ログ、バージョン情報、フルスクリーン時計（画面全体に巨大な時刻＋ミリ秒、
  Esc/クリックで戻る、減光・焼き付き対策の微小シフト付き）、
  インストーラー（内蔵ディスクへ全消去インストール、設定引き継ぎ可）。
  全ボタン実動作。キー 1-9,0 で起動
- Web GUI（LAN専用、**HTTPS**・自己署名証明書、PINログイン）：状態（リアルタイム時計
  `HH:MM:SS.mmm`、サーバー時刻を補間し同期誤差・RTTを正直に表示）、履歴グラフ、
  NTPクライアント一覧、設定（上流サーバー、許可LAN、GPSデバイス、PPS校正、
  証明書SHA-256指紋）、**更新（A/Bスロットへのアップロード・ロールバック）**、ログ。
  HTTPポートはHTTPSへリダイレクト。証明書は data に永続化され、指紋は本体GUIにも表示
- **A/Bアップデート**：更新パッケージは非アクティブ側スロットに書かれ、再起動後に
  健康確認（Web GUI起動）で確定。失敗時は自動ロールバック、手動ロールバックも可能。
  設定・driftfile・履歴・証明書は更新/ロールバックでも保持
  （PINはセキュリティのため毎起動再発行）。A/B更新は v0.3.0 以降
  （v0.2.2 にスロットは無いため、最初の v0.3.0 はスターター/インストーラーから）
- 設定・driftfile・履歴は data パーティションに永続化

**Stratumは常に実測値です。** GPS+PPSが実際にロックしたときだけ Stratum 1 と表示します。
NMEA（SHM）は秒の番号付け専用（chrony設定で `noselect`）なので、PPS配線が無い／
切れている状態で粗いNMEAだけでStratum 1を名乗ることはありません。
上流NTP同期中は Stratum 2、未同期・ホールドオーバー中は Stratum 10 で配信し、
GUI/Webに UNLOCK / HOLDOVER と明示します。

## 構成

借りているのは Linuxカーネル（ドライバ）、chrony（時刻規律＋NTP配信）、
gpsd（GPS受信機）、systemd-boot（EFIバイナリのみ）。
それ以外（PID 1 init、DHCP、モジュール自動ロード、マスタークロックGUI、Web GUI）は自作Rustです。
シェル・systemd・DBはありません。

なぜ自作カーネルでないか：時刻サーバーの正確さは「誰がカーネルを書いたか」ではなく
規律ループ（PPSエッジのカーネル内タイムスタンプ、chronyの周波数ステアリング、
NICハードウェアタイムスタンプ）で決まります。自作カーネルの時計も、規律しなければ
普通の発振器と同じようにずれます。詳細は [DESIGN.md](DESIGN.md)。

## 使い方（QEMU / Windows）

Windowsスターターzipを展開して `run-qemu-windows.bat` をダブルクリック。
Web GUI HTTPSポート（8443〜）、HTTPリダイレクトポート（8080〜）、NTP用UDPポート
（10123〜）は空きを自動選択して表示します（ホストUDP 123は管理者権限と
Windows Time との競合を避けるため使いません）。表示URLは
`https://127.0.0.1:<port>/`（自己署名証明書のためブラウザ警告が出ます。
本体GUI設定の指紋と一致するか確認して進んでください）。

QEMUにはGPSが無いので、上流NTP（既定 ntp.nict.jp + pool.ntp.org）に同期して
Stratum 2 で配信します。

## 使い方（実機）

`tokios-v0.3.0.img` をUSBメモリに書き、Secure Bootをオフにして起動。
内蔵ディスクへ入れる場合はインストーラーアプリ（キー0）で対象ディスクを選び、
消去確認チェック＋確認ダイアログの二重確認でインストールします
（起動ディスクは選択不可、設定・履歴・証明書の引き継ぎ可）。
GPSモジュールの配線（PPSピン必須、FTDIのDCD、アンテナ設置、校正手順）は
[HARDWARE.md](HARDWARE.md) を参照。

![フルスクリーン時計](docs/gui-fullscreen.png)
![インストーラー](docs/gui-installer.png)

## ビルド

```
python3 build.py          # カーネル + initramfs + build/tokios-v0.3.0.img
python3 build.py --zip    # Windowsスターターzip + img/img.gz も生成
cargo test               # 単体テスト（NMEA、chrony設定生成、履歴、設定検証、WM状態遷移）
python3 scripts/test-tokios.py   # QEMU統合テスト（HTTPS/リアルタイム/フルスクリーン/A/B）
python3 scripts/test-installer.py  # インストーラー（virtio/SATA、単体起動・移行）
```

要件：python3、cargo（x86_64-unknown-linux-musl）、clang（ringビルド用）、mkfs.vfat + mtools、mkfs.ext4、
Alpine CDNへのネットワーク。ダウンロードは build/cache/ にキャッシュされます。

## 制限（v0.3.0）

- 実GPS・実機インストールは未検証（モジュール未購入）。GPS経路は gpsd + chrony
  SHM/PPS refclock の標準構成で、モックGPS（設定 `gps_device=mock`、GUI試験用、
  chronyには未接続）と試験用モック上流NTP（設定 `mock_upstream`、既定OFF、
  明示表示）で同期経路を検証済み。インストーラー/A/BはQEMU（virtio/SATA）で検証済み
- Web GUIはHTTPS（自己署名、LAN専用）。Let's Encrypt等の公的証明書は未対応
  （LAN専用機のため）。ミリ秒表示はフレームバッファ更新（50msフレーム）と
  ブラウザ描画の限界内での表示で、表示誤差を画面に明示します
- A/B自動ロールバックは init 到達後の失敗を数えます。カーネルパニック等で
  init に届かない場合はブートメニューから旧スロット/fallback を選んでください
- Wi-Fi未対応（有線NICのみ）。ARM64未対応
- PTP（IEEE 1588）未対応。将来候補
- Windowsスターターbatは開発環境（QEMU 8.2）で未実行。Windows QEMU 11系での確認待ち

## ライセンス

MIT (Copyright (c) 2026 zya2)。同梱するLinuxカーネル・chrony・gpsd等は各ライセンスに従います。
