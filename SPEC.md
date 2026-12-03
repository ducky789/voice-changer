# vvc 仕様書

マイクの声を **音声認識(whisper.cpp) → VOICEVOX で再合成** して、別の声で出力デバイスへ流す Rust 製 TUI ボイスチェンジャー。コマンド名は `vvc`。

whisper.cpp と VOICEVOX CORE はどちらも **プロセス内に組み込む**。別に起動するサーバーは無い。

> RVC などの「声質変換 AI」は使わない。認識(whisper.cpp)と合成(VOICEVOX)はどちらもニューラルネットのモデルを使うが、すべてローカルで動き、クラウドには何も送らない(初回の whisper モデルのダウンロードを除く)。

## 1. 目的と範囲

| やること | やらないこと |
| --- | --- |
| マイク入力の発話区間を検出し、文字に起こして VOICEVOX の声で読み上げる | 声質をリアルタイムに変える(RVC 等) |
| 入力・出力デバイス、ボイス(話者・スタイル)、読み上げパラメータを TUI で設定 | GUI |
| 変換の開始・停止、再生の中止、ミュート | 日本語以外への翻訳 |
| 文字入力からの読み上げ | HTTP の外部エンジン(voicevox-engine、whisper-server)との連携 |
| NixOS 向け flake | Windows / macOS 向けのパッケージ |

想定用途は通話や配信。出力デバイスに PipeWire の仮想マイク(例: `plan-c-wired.md` の `vc_out`)を選べば、通話アプリにはその声が届く。

## 2. 全体構成

```
 ┌──────────┐  f32 mono  ┌──────────────┐ 16kHz f32 ┌──────────────────────┐
 │ cpal 入力 │──ring────▶│ VAD スレッド  │──────────▶│ STT ワーカー           │
 └──────────┘            │ (発話区間検出) │           │ whisper.cpp (whisper-rs)│
                         └──────────────┘           └──────────┬───────────┘
                                ▲ 再生中は入力を無視                  │ text
 TUI の文字入力 ───────────────────────────────────────────────────┤
                                                                 ▼
 ┌──────────┐  f32 mono                               ┌──────────────────────┐
 │ cpal 出力 │◀──ring──────────────────────────────────│ TTS ワーカー           │
 └──────────┘                                         │ VOICEVOX CORE (dlopen)│
                                                      └──────────────────────┘
```

- **cpal**(ALSA バックエンド)で音声を入出力する。PipeWire 環境では `alsa:pipewire` / `alsa:default` を選ぶと PipeWire に接続される。
- 音声データはロックフリーのリングバッファ(`ringbuf`)でスレッド間を渡す。オーディオのコールバックではロックも I/O もしない。
- UI とワーカーのやり取りは `std::sync::mpsc` のメッセージで行う。

### 2.1 whisper.cpp の組み込み

- **whisper-rs** crate(whisper.cpp の Rust バインディング)を使う。whisper.cpp はビルド時にソースからコンパイルし、静的にリンクする(cmake と libclang が必要)。
- モデル(ggml 形式)は設定 `whisper_model` で指定する。
  - 名前(`kotoba-whisper-v2.0-q5_0`、`small`、`large-v3-turbo-q5_0` など)を書くと、初回に Hugging Face から `~/.cache/vvchanger/models/ggml-<名前>.bin` へダウンロードする。`kotoba-whisper-` で始まる名前は `kotoba-tech/<名前から -q5_0 などを除いたもの>-ggml`、それ以外は公式の `ggerganov/whisper.cpp` から取得する。進み具合はログ欄に出る。途中で失敗したら `r` キーで再試行できる。
  - `.bin` のパスを書くと、そのファイルを使う(ダウンロードしない)。
- 読み込みに成功したモデルだけを覚えておく(失敗したら再試行できるようにするため)。
- 推論は貪欲法(greedy)、温度 0、発話ごとに文脈を引き継がない(`no_context`)。1.1 秒より短い音声は無音で埋める。
- 読み込み直後に 1 秒の無音で一度推論しておく(ウォームアップ)。GPU 版は初回の推論でカーネルやシェーダーのコンパイル、GPU メモリの確保に数秒かかるため、最初の発話が遅れないようにする。whisper の作業領域(state)は 1 つだけ作り、ウォームアップと本番で使い回す。
- スレッド数は `whisper_threads`(0 なら CPU コア数、最大 8)。
- **CPU 最適化**: Nix のコンパイララッパーは `-march=native` を外すので、そのままだと SIMD 無しでビルドされて遅い。flake では x86_64 向けに AVX2/FMA/F16C(x86-64-v3、Haswell 以降)を明示し、OpenMP も有効にしている。
- **GPU 版**: Cargo feature `cuda`(NVIDIA)または `vulkan`(Vulkan ドライバのある GPU)でビルドすると、whisper の推論を GPU で行う。flake にはどちらのパッケージもある(8 章)。GPU が使えないときは CPU で動く。ログ欄の「音声認識: whisper.cpp (ggml-kotoba-whisper-v2.0-q5_0.bin, Vulkan)」のように、どの方式でビルドされたかが出る。

### 2.2 VOICEVOX CORE の組み込み

公式の Rust crate `voicevox_core` は crates.io に公開されていない。そのため **VOICEVOX CORE の C API(`libvoicevox_core.so`)を実行時に `dlopen`(`libloading`)で読み込む**。

- 必要なもの: `libvoicevox_core.so`、`libvoicevox_onnxruntime.so`、音声モデル(`*.vvm`)、Open JTalk 辞書。
- nixpkgs の `voicevox-core`(0.16 系)の `wrapped` 出力に、ライブラリ・ONNX Runtime・モデルがそろっている。辞書は flake で別に取得する。
- 実行時に読み込むので、vvc 本体のビルドは VOICEVOX(unfree)に依存しない。
- 初期化時に全モデルのメタデータだけを読み、モデル本体は **そのボイスを初めて使うときに読み込む**。
- VOICEVOX CORE はグローバルに 1 つだけ作る。初期化に失敗したらその結果を覚えておき、再起動するまで再試行しない(原因は設定の誤りなので)。

VOICEVOX CORE のディレクトリは次の 2 つのレイアウトに対応する。

| レイアウト | ライブラリ | ONNX Runtime | モデル | 辞書 |
| --- | --- | --- | --- | --- |
| nixpkgs `voicevox-core.wrapped` | `lib/libvoicevox_core.so` | `lib/` | `lib/model/*.vvm` | 別指定 |
| 公式ダウンローダー | `c_api/lib/libvoicevox_core.so` | `onnxruntime/lib/` | `models/vvms/*.vvm` | `dict/open_jtalk_dic_utf_8-1.11` |

### 2.3 スレッド

| スレッド | 役割 |
| --- | --- |
| UI(メイン) | 画面描画、キー入力、設定の保存 |
| cpal 入力コールバック | 入力をモノラル f32 にしてリングへ書く。ピークレベルを記録する |
| VAD | 20ms ごとに RMS を計算し、発話区間を切り出して STT へ送る |
| STT ワーカー | whisper で文字に起こす(whisper の作業領域はこのスレッドが持つ) |
| TTS ワーカー | VOICEVOX で合成し、出力リングへ書く |
| cpal 出力コールバック | 出力リングから読み、全チャンネルへ同じ値を書く。空なら無音 |
| 初期化(2 本) | 起動時に VOICEVOX CORE と whisper モデルを並行して読み込み、結果をヘッダーに出す |

## 3. 処理の詳細

### 3.1 発話区間検出(VAD)

エネルギーベースの単純な VAD(AI 不使用)。

1. 入力を 20ms のフレームに区切り、RMS を dBFS で求める。
2. RMS が `threshold_db` を **3 フレーム(60ms)続けて**超えたら発話開始。直前 300ms(プリロール)も含めて録音を始める。
3. `silence_ms` の間しきい値を下回ったら発話終了。
4. しきい値を超えたフレームの合計が `min_speech_ms` 未満なら捨てる(咳やクリック音対策)。
5. `max_utterance_s` を超えたら強制的に区切る。
6. **半二重モード**(既定でオン): 合成音声を再生している間と、再生後 300ms は入力を無視し、途中の発話も捨てる。スピーカーの音をマイクが拾って無限ループになるのを防ぐ。

しきい値はマイクのノイズより上にする。レベルメーターの `│` がしきい値の位置。

### 3.2 音声認識

- 区間の音声を 16kHz にリサンプリングする(4 次ローパス + 線形補間)。
- whisper の結果から `(音楽)` や `[BLANK_AUDIO]` などの括弧書き(非音声の注記)を取り除き、セグメントをつなげる。
- 空文字列や、無音で whisper がよく出す決まり文句(`ignore_phrases`)だけの結果は捨てる。

### 3.3 音声合成

1. `voicevox_synthesizer_create_audio_query` で音声クエリを作る。
2. クエリの `speedScale` / `pitchScale` / `intonationScale` / `volumeScale` を設定値で上書きする。
3. `voicevox_synthesizer_synthesis` で WAV を作り、出力デバイスのサンプルレートにリサンプリングして出力リングへ書く。
4. 再生待ちの音声は順番に再生する。「再生中止」で、待ちの文と再生中の音声を捨てる(世代番号で古いジョブを無効にする)。

### 3.4 ボイス

- 各モデルのメタデータから一覧を作り、`type == "talk"` のスタイルを「話者名 / スタイル名」として並べる。
- ボイスを変えると、次の合成から新しいスタイル ID が使われる。

### 3.5 遅延の目安

発話の終わりから声が出るまで: `silence_ms`(既定 600ms)+ 認識時間 + 合成時間。

| 処理 | 計測値(CPU のみ、16 スレッドの x86_64) |
| --- | --- |
| whisper tiny で 3.5 秒の音声を認識 | 0.3〜0.4 秒(SIMD 有効時) |
| VOICEVOX で 3.5 秒の音声を合成 | 1.5 秒前後(初回はモデル読み込みを含む) |

既定のモデルはビルドで変わる。GPU 版(CUDA / Vulkan)は日本語の精度が高い `kotoba-whisper-v2.0-q5_0`、CPU 版は `small`(kotoba-whisper は CPU では 3.5 秒の音声に約 12 秒かかるため)。設定ファイルで `whisper_model` を書けばどちらでも上書きできる。

kotoba-whisper の出力には句読点が付かない(文の区切りは空白になる)。VOICEVOX はそのまま読み上げられる。

## 4. TUI

### 4.1 画面

```
 vvchanger  ● 変換中  VOICEVOX ✓  whisper ✓  ボイス: 四国めたん / ノーマル
╭ 入力デバイス ───────────────╮╭ ボイス ────────────────────╮╭ 設定 ───────────────────╮
│   (既定のデバイス)          ││▶✓ 四国めたん / ノーマル    ││▶話速            1.00    │
│▶✓ pipewire  PipeWire Sound… ││   四国めたん / あまあま    ││ 音高           +0.00    │
│   default  Default ALSA O…  ││   ずんだもん / ノーマル    ││ VADしきい値   -40 dB    │
╰─────────────────────────────╯│   …                        ││ …                       │
╭ 出力デバイス ───────────────╮│                            ││                         │
│▶✓ pipewire  PipeWire Sound… ││                            ││                         │
╰─────────────────────────────╯╰────────────────────────────╯╰─────────────────────────╯
╭ レベル ────────────────────────────────────────────────────────────────────────────╮
│マイク ████████░░░░░│░░░░░░░  -28dB 発話中    出力 ░░░░░░░░░░░░░░░░  -99dB          │
╰────────────────────────────────────────────────────────────────────────────────────╯
╭ ログ ──────────────────────────────────────────────────────────────────────────────╮
│23:51:25 認識   今日はいい天気ですね 散歩に行きましょう                              │
│23:51:26 再生   今日はいい天気ですね 散歩に行きましょう  (四国めたん / ノーマル)     │
╰────────────────────────────────────────────────────────────────────────────────────╯
╭ 文字入力 (i) ──────────────────────────────────────────────────────────────────────╮
│i を押すと文字を入力して読み上げられます                                            │
╰────────────────────────────────────────────────────────────────────────────────────╯
 Space:開始/停止 Tab:移動 Enter:決定 ←→:調整 i:文字入力 x:再生中止 m:ミュート ?:ヘルプ q:終了
```

- ヘッダーのエンジン表示: `…` 読み込み中、`✓` 使用可能、`✗` 失敗(理由はログ欄)。
- デバイスは ALSA で同じ名前のものが多いので、**デバイス ID を先頭に**、名前を灰色で後ろに出す。
- 既定値から変えた設定値は黄色で表示する。

### 4.2 キー操作

| キー | 動作 |
| --- | --- |
| `Space` | 変換の開始 / 停止(オーディオストリームを開く / 閉じる) |
| `Tab` / `Shift+Tab` | パネル間の移動(入力 → 出力 → ボイス → 設定) |
| `↑` `↓` / `k` `j`、`PageUp` `PageDown` | カーソル移動 |
| `Enter` | 入力・出力デバイスを選ぶ / ボイスを選ぶ / 設定値を 1 段上げる |
| `←` `→` / `h` `l` | 設定値を変える(`Shift` 付き、または `H` `L` で 10 倍) |
| `Del` / `d` | 選んでいる設定値を既定値に戻す |
| `i` / `/` | 文字入力モード(`Enter` で読み上げ、続けて入力できる。`Esc` で抜ける) |
| `x` | 再生中止(再生待ちも捨てる) |
| `m` | ミュート切り替え(認識はするが読み上げない) |
| `r` | デバイス一覧を読み直す。whisper の読み込みに失敗していたら再試行する |
| `s` | 設定を保存 |
| `?` | ヘルプの表示(何かキーで閉じる) |
| `q` / `Esc` / `Ctrl+C` | 終了(設定は自動保存) |

変換中にデバイスを変えると、ストリームを開き直す。文字入力からの読み上げは変換中のみ(出力ストリームが必要なため)。

### 4.3 設定項目

| 項目 | キー | 範囲 | 刻み | 既定値 |
| --- | --- | --- | --- | --- |
| 話速 | `voice.speed_scale` | 0.50〜2.00 | 0.05 | 1.00 |
| 音高 | `voice.pitch_scale` | -0.15〜+0.15 | 0.01 | 0.00 |
| 抑揚 | `voice.intonation_scale` | 0.00〜2.00 | 0.05 | 1.00 |
| 音量 | `voice.volume_scale` | 0.00〜2.00 | 0.05 | 1.00 |
| VAD しきい値 | `vad.threshold_db` | -70〜-10 dB | 1 | -40 dB |
| 無音判定 | `vad.silence_ms` | 200〜2000 ms | 50 | 600 ms |
| 最短発話 | `vad.min_speech_ms` | 100〜1000 ms | 50 | 250 ms |
| 最長発話 | `vad.max_utterance_s` | 3〜30 s | 1 | 15 s |
| 半二重 | `vad.half_duplex` | オン / オフ | — | オン |

## 5. 設定ファイル

`$XDG_CONFIG_HOME/vvchanger/config.toml`(通常 `~/.config/vvchanger/config.toml`)。無ければ既定値で起動し、終了時に書き出す。書かれていない項目は既定値になる。

```toml
input_device = "alsa:pipewire"      # 省略時はシステムの既定デバイス
output_device = "alsa:pipewire"
# voicevox_core_dir = "/path/to/voicevox_core"            # 省略時は $VVCHANGER_VOICEVOX_CORE
# open_jtalk_dict = "/path/to/open_jtalk_dic_utf_8-1.11"   # 省略時は $VVCHANGER_OPEN_JTALK_DICT
voicevox_cpu_threads = 0            # 0 = ライブラリの既定
whisper_model = "small"             # モデル名、または .bin ファイルのパス(既定: CPU 版は small、GPU 版は kotoba-whisper-v2.0-q5_0)
whisper_threads = 0                 # 0 = 自動
whisper_use_gpu = true              # GPU 版のとき GPU を使う
whisper_gpu_device = 0              # GPU が複数あるときの番号
whisper_flash_attn = true           # 既定: GPU 版はオン、CPU 版はオフ(CPU では遅くなる)
language = "ja"
style_id = 3
ignore_phrases = ["ご視聴ありがとうございました", "チャンネル登録をお願いします"]

[voice]
speed_scale = 1.0
pitch_scale = 0.0
intonation_scale = 1.0
volume_scale = 1.0

[vad]
threshold_db = -40.0
silence_ms = 600
min_speech_ms = 250
max_utterance_s = 15.0
half_duplex = true
```

デバイスは cpal のデバイス ID(`alsa:pipewire` など)で保存する。`pipewire` のようにホスト名を省いた ID や、表示名でも見つけられる。

### 5.1 whisper のモデル

| モデル | サイズ | 目安 |
| --- | --- | --- |
| `tiny` | 75MB | 速いが日本語の誤認識が多い。動作確認向け |
| `base` | 142MB | |
| `small`(CPU 版の既定) | 466MB | CPU でも実用的な速さ |
| `small-q5_1` | 190MB | small の量子化版。GPU で速い |
| `large-v3-turbo-q5_0` | 547MB | 多言語で精度が高い。GPU 向け(CPU では非常に遅い) |
| `kotoba-whisper-v2.0-q5_0`(GPU 版の既定) | 538MB | 日本語向け(下記)。GPU 向け |
| `kotoba-whisper-v2.0` | 1.5GB | 上の量子化前の版 |
| `kotoba-whisper-bilingual-v1.0(-q5_0)` | 1.5GB / 538MB | 日本語と英語の両方向け |

**kotoba-whisper** は Kotoba Technologies が large-v3 を元に日本語で学習した蒸留モデル。デコーダを小さくしてあり、large-v3 に近い日本語精度で速い。v2.1 / v2.2 も公開されているが、モデルの重みは v2.0 と同じで(保存形式が違うだけ)、Python の Transformers 上で句読点付与や話者分離を足したものなので、whisper.cpp で使える最新版は v2.0 になる。
| `medium` | 1.5GB | |

### 5.2 環境変数

| 変数 | 内容 |
| --- | --- |
| `VVCHANGER_VOICEVOX_CORE` | VOICEVOX CORE のディレクトリ(設定ファイルが優先) |
| `VVCHANGER_OPEN_JTALK_DICT` | Open JTalk 辞書のディレクトリ(設定ファイルが優先) |
| `VVCHANGER_DUMP_DIR` | 指定すると、whisper に渡した発話を WAV で保存する(デバッグ用) |
| `GGML_*` | ビルド時に whisper.cpp の CMake 設定として渡される |

### 5.3 ログ

TUI の表示中は、標準エラー出力をログファイル `$XDG_STATE_HOME/vvchanger/vvchanger.log`(通常 `~/.local/state/vvchanger/vvchanger.log`)へ切り替える。VOICEVOX CORE や ALSA のメッセージで画面が崩れないようにするため。TUI のログ欄の内容も同じファイルに書く。whisper.cpp のログは捨てる。

## 6. コマンドライン

```
vvc [OPTIONS]

  --list-devices              入出力デバイスの ID と名前を出して終了
  --input <ID>                入力デバイス(設定ファイルより優先)
  --output <ID>               出力デバイス
  --whisper-model <NAME|PATH> whisper のモデル
  --voicevox-core <DIR>       VOICEVOX CORE のディレクトリ
  --open-jtalk-dict <DIR>     Open JTalk 辞書のディレクトリ
  --style <ID>                VOICEVOX のスタイル ID
  --start                     起動と同時に変換を始める
  --say <TEXT> [--wav <PATH>] TUI を出さずに合成だけ行う(動作確認用)
  --transcribe <WAV>          TUI を出さずに WAV ファイルを文字に起こす(動作確認用)
  --config <PATH>             設定ファイルのパス
```

## 7. エラー処理

- VOICEVOX CORE または whisper モデルの読み込みに失敗したときは、ヘッダーを `✗` にし、ログ欄に理由を出す。
- whisper モデルのダウンロードは、接続に 20 秒以上かかるアドレスを飛ばして次のアドレスを試す(IPv6 が通らない環境で止まらないように)。途中で切れたファイルは捨てる。
- デバイスが開けないときは変換を開始せず、ログにエラーを出す。
- オーディオストリームのエラー(デバイスの抜去など)はログに出し、変換を止める。
- パニックしたときも端末と標準エラー出力を元に戻す。

## 8. Nix flake

### 8.1 出力

| 出力 | 内容 |
| --- | --- |
| `packages.<system>.vvchanger` | `vvc` 本体(whisper.cpp 組み込み、VOICEVOX CORE は含まない) |
| `packages.<system>.vvchanger-full`(= `default`) | VOICEVOX CORE と Open JTalk 辞書の場所を設定したラッパー付き |
| `packages.<system>.vvchanger-cuda` | whisper を NVIDIA GPU(CUDA)で動かす版。VOICEVOX CORE 付き |
| `packages.<system>.vvchanger-vulkan` | whisper を Vulkan で動かす版(NVIDIA / AMD / Intel)。VOICEVOX CORE 付き |
| `packages.<system>.vvchanger-cuda-unwrapped` / `vvchanger-vulkan-unwrapped` | 上の 2 つの VOICEVOX CORE 無し版 |
| `packages.<system>.open-jtalk-dict` | Open JTalk 辞書 1.11 |
| `apps.<system>.default` / `cuda` / `vulkan` | `nix run .`、`nix run .#cuda`、`nix run .#vulkan` で起動 |
| `devShells.<system>.default` | Rust ツールチェーン、`pkg-config`、`alsa-lib`、`cmake`、libclang。VOICEVOX CORE と ggml の環境変数も設定済み |
| `nixosModules.default` | `vvc` のインストール |
| `overlays.default` | `pkgs.vvchanger`、`pkgs.vvchanger-full` を追加 |

対象システム: `x86_64-linux`, `aarch64-linux`。VOICEVOX の音声モデルと ONNX Runtime、CUDA ツールキットは unfree なので、flake 内部では該当パッケージだけ unfree を許可している。

### 8.2 GPU 版

| 版 | 対応 GPU | ビルド | 備考 |
| --- | --- | --- | --- |
| CUDA | NVIDIA | CUDA ツールキット(unfree、数 GB)が必要。時間がかかる | 一般に最速 |
| Vulkan | Vulkan ドライバのある GPU | 軽い | NVIDIA でも動く。CUDA よりやや遅いことが多い |

- どちらも実行時に `/run/opengl-driver` の GPU ドライバを使う(NixOS では `hardware.graphics.enable = true;`、NVIDIA ならプロプライエタリドライバが必要)。
- **Vulkan 版の GPU の選び方**: 内蔵 GPU と NVIDIA GPU の両方があるノート PC では、Vulkan から見える GPU が環境によって違う。
  - `VK_ICD_FILENAMES` が設定されていると、そこに書かれたドライバしか見えない。NVIDIA を使うには `VK_ICD_FILENAMES=/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json vvc` のように起動する。
  - 複数見えているときは設定 `whisper_gpu_device` で番号を選ぶ。
- 実測(3.5 秒の音声の認識時間。GTX 1650 / Ryzen 内蔵 GPU / CPU 16 スレッド。ウォームアップ後):

| 実行場所 | small(F16、CPU 版の既定) | small-q5_1 | large-v3-turbo-q5_0 | kotoba-whisper-v2.0-q5_0(GPU 版の既定) |
| --- | --- | --- | --- | --- |
| CPU | 2.1 秒 | — | 24.8 秒 | 11.6 秒 |
| Vulkan(AMD 内蔵 GPU) | 0.96 秒 | — | 3.6 秒 | 2.9 秒 |
| Vulkan(GTX 1650) | **0.32 秒** | **0.28 秒** | **1.13 秒** | **1.09 秒** |
| CUDA(GTX 1650) | 1.25 秒 | 0.50 秒 | 2.5 秒 | 2.4 秒 |

- **GTX 1650 では Vulkan 版が最速**。GTX 1650 はテンソルコアが無く、F16 モデルの行列計算を cuBLAS で行う CUDA 版は遅くなる。テンソルコアのある RTX 系では CUDA 版のほうが速い可能性がある(未計測)。
- 量子化モデル(`small-q5_1` など)はファイルが小さく(190MB)、GPU では速い。精度は F16 とほぼ同じだった(上の例では同じ結果)。
- CUDA 版は既定で nixpkgs の `cudaCapabilities` に従い、多くの GPU 世代向けにコンパイルするので非常に時間がかかる。自分の GPU の世代だけに絞ると速い。

| GPU | アーキテクチャ |
| --- | --- |
| GTX 16xx / RTX 20xx | `75` |
| RTX 30xx | `86` |
| RTX 40xx | `89` |
| RTX 50xx | `120` |

```sh
# GTX 1650 向けに CUDA 版をビルドして起動する例
nix run --impure --expr 'let f = builtins.getFlake (toString ./.); in
  f.packages.x86_64-linux.vvchanger-cuda.override (o: { vvchanger = o.vvchanger.override { cudaArchitectures = "75"; }; })'
```

NixOS では `services.vvchanger.cudaArchitectures` で指定する(8.4)。

- nixpkgs の既定の CUDA は 13 系で、**Turing(GTX 16xx / RTX 20xx)より古い GPU には対応していない**。GTX 10xx などでは CUDA 12 でビルドする(`vvchanger.override { cudaPackages = pkgs.cudaPackages_12; cudaArchitectures = "61"; }`)か、Vulkan 版を使う。
- whisper-rs-sys は CUDA 13 で無くなった `libculibos` を常にリンクしようとするので、ビルド時だけ空のライブラリで代用している。

### 8.3 すぐ試す

```sh
nix run .                                   # TUI を起動(CPU 版。初回は whisper の small モデルを約 470MB ダウンロード)
nix run . -- --say "こんにちは" --wav test.wav
nix run . -- --transcribe test.wav
nix run .#vulkan                            # whisper を GPU(Vulkan)で動かす
```

### 8.4 NixOS モジュール

```nix
{
  inputs.vvchanger.url = "github:<owner>/vvchanger";

  outputs = { nixpkgs, vvchanger, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      modules = [
        vvchanger.nixosModules.default
        ({ lib, ... }: {
          # VOICEVOX の音声モデルと ONNX Runtime は unfree
          nixpkgs.config.allowUnfreePredicate = pkg:
            builtins.elem (lib.getName pkg) [ "voicevox-core" "voicevox-models" "voicevox-onnxruntime" ];

          services.vvchanger = {
            enable = true;
            acceleration = "cuda";      # null(CPU) / "cuda" / "vulkan"
            cudaArchitectures = "75";   # 自分の GPU だけ(GTX 1650 なら 75)
          };
          # CUDA を使う場合は CUDA パッケージも unfree として許可する
          # (例: nixpkgs.config.allowUnfree = true;)
        })
      ];
    };
  };
}
```

| オプション | 既定値 | 説明 |
| --- | --- | --- |
| `services.vvchanger.enable` | `false` | `vvc` を `environment.systemPackages` に入れる |
| `services.vvchanger.acceleration` | `null` | whisper を動かす場所: `null`(CPU)、`"cuda"`、`"vulkan"` |
| `services.vvchanger.cudaArchitectures` | `null` | CUDA 版のコンパイル対象(例: `"75"`)。`null` なら nixpkgs の `cudaCapabilities` |
| `services.vvchanger.package` | 上の設定に従う VOICEVOX CORE 付きの vvc | インストールするパッケージ |

`acceleration` を設定すると `hardware.graphics.enable` も既定でオンになる。

## 9. テスト

- `cargo test`: VAD、リサンプリング、WAV、設定ファイル、whisper の結果の整形、VOICEVOX のクエリ書き換えとメタデータ解析、VOICEVOX CORE のディレクトリ解決など。Nix のビルドでも実行される。
- `vvc --say` / `vvc --transcribe` で合成と認識を個別に確認できる。
- 結合テスト(手動): PipeWire の null sink を作り、その monitor を vvc の入力につなぎ、合成音声を `paplay` で流す。`VVCHANGER_DUMP_DIR` で whisper に渡した音声を確認できる。

## 10. 今後の拡張候補

- 実行時に CPU を判定して SIMD の種類を選ぶ(今は x86-64-v3 固定)
- sherpa-onnx などの逐次認識エンジンへの切り替え(話している途中から認識して遅延を減らす)
- VOICEVOX のユーザー辞書の編集
- 出力を物理デバイスと仮想マイクの両方へ同時に流す(モニター出力)
- PipeWire ネイティブ(`pipewire-rs`)での入出力とノード名指定
- GPU 版 ONNX Runtime での VOICEVOX 合成
