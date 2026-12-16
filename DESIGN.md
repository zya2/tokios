# TokiOS 設計メモ

## 方針：正確さ最優先

1. **時刻を決めるのは chronyd だけ。** GUI/Web GUIは統計を読むだけの低優先度
   （nice +10）プロセスで、chronyd（nice -10 + sched_priority）は邪魔されない。
   統計は1Hzキャッシュ、履歴のディスク書き込みは60秒バッチ。
2. **Stratumを偽らない。** 表示するStratumは chrony の実測値。PPS
   refclock自体が選択されているときだけ「GPS LOCK / Stratum 1」。
   NMEA（SHM）は `noselect` で秒の番号付け専用とし、PPS配線が無い／
   切れた状態で粗いNMEAだけが選択されてStratum 1を名乗ることはない
   （v0.2.2）。未同期時は `local stratum 10` で配信しつつ UNLOCK と明示する。
3. **表示も正確に。** GUIフレームは規律済みシステムクロックの50ms境界に
   スケジュールし、バックバッファを一括blitするので、デジタルの秒切り替えは
   真の境界から1フレーム以内。ミリ秒数字は描画時点のシステム時計の実値
   （v0.3.0、50msフレームが表示限界）で、マイクロ秒の見せかけはしない。
   精度は実測統計
   （offset/RMS）として数字で出す。本当に正確な1秒の合図はGPSのPPSピン直結LED。

## なぜ自作カーネルでないか（「自作だとずれるんですか」への答え）

ずれるかどうかはカーネルの作者ではなく、**規律ループがあるかどうか**で決まります。
PCの時計は水晶発振器で、放っておけば1日数秒ずれます。これは自作カーネルでも
Linuxでも同じです。正確な時刻サーバーに必要なのは：

- PPSエッジを割り込みで即座にタイムスタンプする（カーネル内PPSサブシステム）
- オフセットと周波数ずれを推定して時計の進み方自体を補正する（chronyの規律）
- NTP応答の時刻印をNICで打つ（ハードウェアタイムスタンプ）

Linux+chronyはこの全部を実績ある形で持っています。自作カーネルで同じ精度を
出すにはPPS割り込み・クロック規律・NICタイムスタンプを全部自作することになり、
「正確さ最優先」とは逆方向です。SabaOSが「本物のPHP互換を優先」してLinux土台を
選んだのと同じ判断で、TokiOSは「本物の時刻規律を優先」します。
自作部分はinit・GUI・Web GUI・監督・校正まわり全部です。

## 構成

```
GPSモジュール ──UART(NMEA)──┐
               └─PPS──DCD──┤ gpsd ──SHM──┐
                           └─/dev/pps0───┤ chronyd ──UDP123── LAN
上流NTP (NICT/pool) ─────────────────────┘   │
                                    chronyc (1Hzキャッシュ)
                                         │
                              ┌──────────┴──────────┐
                          本体GUI (fb0)          Web GUI (HTTPS 8443)
```

- 最小Linux（Alpine linux-lts汎用カーネル＋115モジュール：ストレージ/有線NIC/
  USBシリアル（FTDI/CP210x/CH341/PL2303/CDC-ACM）/pps-ldisc/evdev）
- 自作Rust init（PID 1）：マウント、モジュール自動ロード（modalias）、DHCP、
  永続化（TOKIDATAラベル検出、RAMフォールバック）、chronyd/gpsd監督、
  GPSホットプラグ・PPS出現で設定再生成＋chrony再起動
- chrony設定は設定ファイルから生成：上流（host:port可）、allow LAN、
  GPS時は `refclock SHM 0 refid GPS ... noselect`（秒の番号付け専用）+
  `refclock PPS /dev/pps0 lock GPS ... prefer`（規律はPPSだけ）、
  PPS校正オフセット＋アンテナ遅延、driftfile永続化、`makestep 1.0 3`（初期のみ）、
  `hwtimestamp *`（対応NICのみ有効、非対応は警告のみ）、`local stratum 10`
- FTDIは latency_timer=1 に設定してPPS-over-DCDのジッターを抑える
- NTP自己診断：10秒ごとに 127.0.0.1:123 へSNTPクエリし、Stratum/オフセットを
  Web GUIに表示（配信が生きている証明）

## 顔とウィンドウシステム（v0.2.0）

rust-os（管制室グリーン）とも SabaOS（Windows Server風）とも違う、
放送局マスタークロック／実験室計測器の顔で、SabaOS方式のウィンドウシステムを
実装した：深紺デスクトップ（格子＋「時」透かし）＋デスクトップアイコン
（ダブルクリック起動）、アイボリーの窓（紺グラデーションのアクティブタイトルバー、
ドラッグ移動、右下/右辺/下辺ドラッグでリサイズ、最小化/最大化/閉じる、
フォーカスとz-order）、タスクバー（マスタークロック＋PPSパルスのアイコンのスタートボタン
（v0.2.1で赤い「時」タイルから変更、docs/start-icon.png）、
窓ごとのタスクボタン、トレイにLOCK LED＋Stratum＋秒時計）、スタートメニュー
（全アプリ＋再起動/シャットダウン、確認ダイアログ付き）。
アプリ窓はマスタークロック／同期状態／履歴グラフ／GPS・衛星（スカイプロット）／
クライアント／設定／ログ／バージョン情報／フルスクリーン時計／インストーラー
（v0.3.0で10個）。装飾だけのボタンは置かない
（全ボタン実動作）。キー操作：1-9,0でアプリ起動、Tabで窓切替、F4閉じる、
F9最小化、F11最大化、P/W/R/Sは従来通り。窓配置は /data/windows.conf に
保存され再起動後も復元される。

正確さを守る描画設計：

- 統計は1Hzスナップショットを1回だけ取得して全窓で共有（窓ごとに別々に
  ロックを読まない）。履歴/ログは表示中のみ取得
- マスタークロック窓が見えている間だけ50ms境界フレームで滑らかな秒針を描く。
  閉じている/最小化中は最大250ms間隔＋秒境界合わせで、トレイ時計の秒は保つ
- カーソルは独立レイヤー（SabaOS v0.3.3方式）：純粋なマウス移動では
  シーンを再描画せず、旧カーソル矩形の復元＋新位置描画だけ。ホバー表示が
  変わるときだけ再描画する（hover signature）
- 描画コストは30秒ごとにシリアルへ `[gui] perf scene_avg_us=... cursor_avg_us=...`
  として実測を出す
- 窓内容はクリップ矩形で隔離され、隣の窓やデスクトップを上書きしない

## インストーラー / A/Bアップデート / HTTPS（v0.3.0）

SabaOS方式を時刻OS向けに適応した：

- ESP 256MiBに slots/a・slots/b（kernel+initramfs+version.txt）、
  `loader/entries/tokios-{a,b}.conf`（`tokios.slot=` トークン）、
  `tokios/update-state.conf`（current/previous/pending/tries）。
  更新パッケージは stored zip（manifest＋SHA-256）で、Web GUI
  （PIN+CSRF）から非アクティブ側へ書き、再読み込み検証してから
  pending にする。再起動後、Web GUIが listen したら健康確定。
  init到達2回で確定しなければ自動ロールバック＋再起動。
  カーネルパニック等 init 前の失敗は数えられないため、ブートメニューに
  旧スロット/fallback/nogui を残す（正直な限界）。
- インストーラーは GPT（ESP 256MiB＋data残り）を自前で書き、
  同梱 mkfs.fat/mkfs.ext4 で整形、起動ESPからスロット/エントリを複写し
  `tokios.disk=<GPT GUID>` を付ける（USB起動ディスクが刺さったままでも
  正しい TOKIDATA を選ぶ）。起動ディスク・1GiB未満・マウント中は選択不可、
  消去確認チェック＋確認ダイアログの二重確認。移行時は /data を複写
  （設定・履歴・driftfile・証明書）。
- HTTPSは rustls（ring）＋rcgen 自己署名。TLSの正しさを自作しない判断は
  SabaOSと同じ。証明書/鍵は /data/tls/（鍵0600）に永続化し、指紋を
  本体GUIとWeb GUIの両方に表示。HTTPはHTTPSへ301、クッキーは Secure。
  リアルタイム時計は `/api/time`（5秒再同期）＋ `performance.now()` 補間で、
  同期経過・RTT・推定誤差を表示する（精度を偽らない）。
- フルスクリーン時計は窓システムの上に被せるオーバーレイで、終了時は
  窓配置を一切変えずに戻る。50msフレームで再描画し、減光（D）と
  1分ごとの微小シフトで焼き付きを抑える。

## 将来候補

- PTP（IEEE 1588）配信
- タイミング専用モジュール（NEO-M8T/F9T）対応、固定位置モード
- ARM64（Raspberry Pi GPIO PPSが一番素直）
