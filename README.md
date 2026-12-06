# ulanzi-d100h-soft

Ulanzi D100H ダイヤルコントローラーを BLE で読み取り、フォアグラウンドアプリに応じた
キー / ホイール操作に変換する常駐トレイアプリです。
DaVinci Resolve 向けに、usbip-win2 経由で Blackmagic Speed Editor をエミュレートする
機能も持っています。

## 機能

- D100H の 7 ボタン + ノブ(クリック / 回転 / 押しながら回転)を読み取り
- フォアグラウンドのプロセスに応じてルールを切り替えてキーボード / ホイール入力を注入
- ブラウザの Web UI でルール編集・イベント確認(ポート `17771`、トークン付き URL)
- Speed Editor エミュレーション: usbip-win2 で仮想デバイスをアタッチし、
  Resolve のネイティブジョグ / キー操作をダイヤルに割り当て
- Windows はタスクトレイ常駐、Linux は X11 (XTEST) または uinput で注入

## 要件

- Rust stable (edition 2024)
- BLE アダプタ(Windows / Linux 両対応、btleplug 経由)
- Windows で Speed Editor エミュレーションを使う場合: usbip-win2
  (`usbip.exe` が PATH か `%ProgramFiles%\usbip\usbip.exe` にあること)
- Linux: `libdbus-1-dev` 等(btleplug が dbus を使用)

## ビルドと実行

```
cargo build --release
target/release/ulanzi-d100h-soft       # Linux
target\release\ulanzi-d100h-soft.exe   # Windows
```

起動すると Web UI が `http://127.0.0.1:17771/?token=...` で開きます
(ポートは環境変数 `ULANZI_D100H_PORT` で変更可)。
Windows ではトレイアイコンの右クリックメニューから「Web UI を開く」「終了」が選べます。

## 設定

`config.json`(Windows: `%APPDATA%\ulanzi-d100h-soft\config.json`、
Linux: `~/.config/ulanzi-d100h-soft/config.json`)にルールを保存します。
通常は Web UI から編集するので直接触る必要はありません。

ルールは優先度順に評価され、最初にマッチしたものが有効になります。

- match: `foreground` (フォアグラウンドが指定 exe) / `running` / `not_running` / `always`
- action: `keys` (キーコード) / `wheel` (修飾キー付きホイール) / `none` / `command`
- input: 7 ボタン、ノブクリック、回転 (CW/CCW)、押しながら回転 (CW/CCW)

## Linux で uinput を使う場合

Wayland や X11 無しで注入するには udev ルールを入れます。

```
sudo cp packaging/linux/70-ulanzi-d100h-uinput.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger /dev/uinput
```

## CI / リリース

GitHub Actions で Windows / Linux をビルド検証しています (`.github/workflows/ci.yml`)。
`v*` タグを push すると、Windows 版を Certum SimplySign で Authenticode 署名して
GitHub Release に添付します (`.github/workflows/release.yml`)。
署名に必要な値は Environment `CodeSining` に登録してあります。

- `secrets.CERTUM_USERNAME` — SimplySign ログイン ID
- `secrets.CERTUM_OTP_URI` — TOTP seed を含む `otpauth://` URI
- `vars.CERTUM_KEY_ID` — Code Signing 証明書の SHA-1 thumbprint

## 開発メモ (Windows)

エージェント系サンドボックス (Codex / DeepSeek Harness 等) の配下でビルドすると、
exe に Low Integrity ラベルが継承されてプロセスが Low IL で起動し、
UIPI によって `Shell_NotifyIconW` が失敗して**トレイアイコンが出ません**。
GUI の確認をするときは exe をサンドボックス外のディレクトリにコピーしてから実行してください。

## ワークスペース構成

- `src/` — アプリ本体 (BLE ワーカー、Web UI、ルールエンジン、トレイ、usbip 制御)
- `crates/dial-core` — ルール / 設定のスキーマとマッチング (プラットフォーム非依存)
- `crates/dial-win32` / `crates/dial-linux` — プロセス検出とキー / ホイール注入
- `crates/dial-usbip` — Speed Editor の usbip エミュレーション
