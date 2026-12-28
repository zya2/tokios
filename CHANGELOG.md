# Changelog

## v0.3.1 (2026-12-28)

定期依存更新チェックによるパッチリリース。機能変更なし。

- Linuxカーネル（Alpine v3.25 `linux-lts`）7.3.8-r0 → 7.3.11-r0。
  chrony 4.9 / gpsd 3.27.3 / pps-tools / tzdata / dosfstools /
  e2fsprogs / systemd-boot / linux-firmware / musl は基準版のまま
  （Alpine v3.26ブランチは未出）
- Rustクレート更新（Cargo.lock）: cc 1.14.0→1.16.0、
  libc 0.2.191→0.2.192、proc-macro2 1.0.107→1.0.113、
  syn 3.0.10→3.0.12、thiserror 2.0.21→2.0.26。
  全クレートにRustSec（OSV経由）の既知脆弱性なし
- Windowsスターター同梱OVMFを edk2 2024.02（Ubuntu noble）から
  edk2-stable202611（Debian 2026.11+ds-1）へ更新
  （CVE-2026-97631修正含む）
- `scripts/test-installer.py` のOVMF探索を test-tokios.py と同じ
  フォールバック付きにした
- 実機インストール・実GPSは引き続き未検証

## v0.3.0 (2026-12-16)

実機インストーラー＋A/Bアップデート、Web GUI HTTPS化＋リアルタイム時計、
GUIミリ秒表示＋フルスクリーン時計。

- **インストーラー**（アプリ10個目、キー0）：対象ディスク一覧（モデル/容量/
  リムーバブル表示、起動ディスク・1GiB未満・マウント中は選択不可）、
  消去確認チェック＋確認ダイアログの二重確認、設定・履歴・証明書の引き継ぎ
  （または新規）、GPT（ESP 256MiB＋data残り全部）、進捗表示。
  インストール先は単体起動可（`tokios.disk=<GUID>` で正しい TOKIDATA を選択）
- **A/Bアップデート**：ESPに slots/a・slots/b、更新パッケージ
  （`tokios-v0.3.0-update.zip`、manifest＋SHA-256検証）は非アクティブ側へ。
  再起動後の健康確認（Web GUI起動）で確定、init到達2回失敗で自動ロールバック、
  Web GUI更新ページから手動ロールバックも可。ダウングレードは明示force必須。
  設定・履歴・driftfile・証明書は保持（PINは毎起動再発行のまま）。
  A/Bは v0.3.0 以降（v0.2.2 はスターター/インストーラーで初回導入）
- **Web GUI HTTPS化**：自己署名証明書を自動生成し /data に永続化
  （rustls/ring、SAN: ホスト名/tokios/localhost/127.0.0.1/LAN IP、825日）。
  SHA-256指紋を本体GUI設定/バージョン情報とWeb GUI設定に表示、Secureクッキー、
  HTTP→HTTPSリダイレクト、証明書再生成ボタン（GUI/Web両方）。
  PIN/CSRF/レート制限は従来通り。スターターはHTTPS/HTTP両ポートを転送し
  `https://127.0.0.1:<port>/` を主URLとして表示
- **リアルタイムWeb時計**：状態ページの時計が `HH:MM:SS.mmm` で再読み込みなしに
  更新。`/api/time`（epoch/LOCK/Stratum/オフセット/スロット）を5秒ごとに再同期し、
  `performance.now()` 補間。同期経過・RTT・推定表示誤差を明示（精度を偽らない）。
  LOCK/Stratum/オフセットも定期更新
- **GUIミリ秒表示**：マスタークロックのデジタル表示が `HH:MM:SS.mmm`
  （50msフレーム境界で描画、システム時計の実値）
- **フルスクリーン時計**（アプリ9個目、キー9）：デスクトップ/タスクバーを覆う
  全画面表示。巨大な `HH:MM:SS.mmm`、アナログマスタークロック、日付、
  LOCK/Stratum/オフセット/周波数補正、秒プログレスバー。
  Esc/クリック/任意キーで元の窓配置のまま復帰。Dキー減光、1分ごとの
  微小シフトで焼き付き対策
- ESP 128→256MiB、data 256→512MiB。dosfstools/e2fsprogs同梱（インストーラー用）

## v0.2.2 (2026-12-16)

正確さ・正直さの小修正。NMEA単独でStratum 1を名乗らないようにした。

- chrony設定生成を修正：SHM（NMEA）refclockに `noselect` を付け、
  PPS refclockに `prefer` を付けた。NMEAは秒の番号付け専用で、
  時刻規律とStratum 1の根拠はPPSだけ。これまではPPS配線が無い／
  切れた状態でも粗いNMEAだけがchronyに選択され、LANへStratum 1
  として配信され得た（GUI表示の正直さと食い違う）。PPSが無ければ
  上流NTP同期かホールドオーバー（`local stratum 10`）に落ちる
- 表示側も同じ判定に統一：GPS LOCKはPPS refclock自体が選択されて
  いるときだけ（NMEA/SHMが選択されていてもGPS LOCKにしない）
- HARDWARE.mdに秋月2点セット（GT-502MGG-N + AE-UM232R）の具体的な
  配線表を追加（線色→ピン番号、VIO 3.3V設定とシルク確認、USB
  mini-Bケーブル、9600bps帯域とgpsdのMTK文間引きの注意。実GPS未検証）
- 単体テストに「PPSなし構成でもSHMにnoselectが付く」「PPSありで
  preferが付く」「GPS LOCKはPPS選択時のみ」を追加

## v0.2.1 (2026-12-16)

スタートボタンのアイコンを変更（「時ではなく、アイコンがいいです」）。

- 赤い「時」タイルを廃止し、マスタークロックのアイコンに差し替え：
  アイボリー文字盤＋深紺リム＋目盛り、黒い10:10の針、12時を指す赤い秒針、
  右上に赤いPPSパルス（ドット＋放射弧）。コード描画で外部画像なし、
  26px実寸でも読めるよう小サイズでは線を細くし弧を1本に間引く
- 同じアイコンをスタートメニューのバナーとバージョン情報窓にも適用。
  デスクトップの「時」透かしはそのまま
- 拡大プレビュー docs/start-icon.png（256px描画＋26px実寸の10倍拡大）を追加

## v0.2.0 (2026-12-16)

SabaOS風ウィンドウシステムを追加（「sabaOSのようにウィンドウシステムつけたいです」）。

- デスクトップ：深紺＋格子＋「時」透かし、アプリアイコン8個（ダブルクリック起動、選択表示）
- 窓：ドラッグ移動、右下/右辺/下辺リサイズ、最小化/最大化・復元/閉じる、
  フォーカスとz-order、タイトルバーダブルクリックで最大化、影付きアイボリー窓＋
  紺グラデーションのアクティブタイトルバー（顔はSabaOSのWin2003風とは別）
- タスクバー：スタートボタン（赤い「時」タイル）＋スタートメニュー（全アプリ＋
  再起動/シャットダウン、確認ダイアログ）、窓ごとのタスクボタン（最小化/復元/フォーカス）、
  トレイにLOCK LED＋Stratum＋秒時計
- アプリ窓8個、全コントロール実動作：マスタークロック／同期状態（同期源一覧）／
  履歴グラフ（統計付き）／GPS・衛星（スカイプロット、モック明示）／クライアント／
  設定（PIN再発行・Web ON/OFF・設定値表示、詳細編集はWeb GUI）／ログ／バージョン情報
- キー操作：1-8でアプリ起動、Tab/Alt+Tabで窓切替、F4閉じる、F9最小化、F11最大化。
  従来のP/W/R/Sも維持
- 窓配置（位置/サイズ/開閉/最小化/最大化/z-order）を /data/windows.conf に保存し再起動後に復元
- 正確さ不変：chronyが唯一の時刻権威、統計は1Hzスナップショット共有、
  秒針は50ms境界フレーム、カーソルは独立レイヤーでマウス移動時にシーン再描画なし。
  描画コスト実測を30秒ごとにシリアル出力（[gui] perf ...）
- gpsd SKYの衛星個別データ（PRN/方位/仰角/SNR/使用中）をパースしてスカイプロット表示。
  モックGPSも衛星配置を生成（常にMOCK明示、chronyには未接続）
- 単体テスト25件（WM状態遷移・配置永続化・衛星パース追加）、
  QEMU統合テストにキー/マウス注入による窓操作検証を追加

## v0.1.0 (2026-12-16)

初版。正確さ最優先のNTP特化OS。

- 最小Linux（Alpine linux-lts 7.3.8汎用カーネル＋115モジュール）＋自作Rust init（PID 1）
- chrony 4.9 で時刻規律＋NTP配信（UDP 123）。上流既定 ntp.nict.jp + pool.ntp.org
- gpsd 3.27 同梱。GPS接続時は SHM(NMEA) + PPS refclock で Stratum 1 対応
  （実GPS未検証）。FTDI latency_timer=1 自動設定、GPSホットプラグ対応
- Stratumは実測表示。未同期時は Stratum 10 配信＋UNLOCK明示、ホールドオーバー表示
- 本体GUI：マスタークロック風（アナログ時計・滑らかな秒針・デジタル・
  LOCK状態・オフセット・衛星状態・履歴グラフ・Web GUI URL/PIN）。
  フレームは50ms境界スケジュール、全ボタン実動作（PIN再発行/Web ON-OFF/再起動/シャットダウン＋確認）
- Web GUI（8080、PINログイン、セッション/CSRF/レート制限）：
  状態・履歴グラフ・NTPクライアント・設定・ログ。設定保存でchrony再生成・再起動
- NTP自己診断（127.0.0.1:123へ10秒ごとSNTP、Stratum/オフセット表示）
- 永続化：GPT（ESP 128MiB + TOKIDATA 256MiB ext4）、設定/driftfile/履歴が再起動後も残る
- モックGPS（設定 gps_device=mock）：NMEA生成→自前パーサ→GUI表示の試験経路。
  chronyには未接続で、常にモックと明示
- 試験用モック上流NTP（設定 mock_upstream、既定OFF）：127.0.0.1:10124で
  Stratum 1シミュレータを起動し、規律パイプライン全体をオフライン検証可能。
  GUI/Webに常時明示
- Windows QEMUスターター：Web/NTPポート自動選択（NTPはUDP 10123〜へ転送）、
  英語bat、OVMF同梱、-machine pc、fallback (noapic) / nogui ブートエントリ
