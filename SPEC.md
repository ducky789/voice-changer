# vvchanger 仕様書

マイクの声を **音声認識(whisper.cpp) → VOICEVOX で再合成** して、別の声で出力デバイスへ流す Rust 製 TUI ボイスチェンジャー。VOICEVOX は **VOICEVOX CORE をプロセス内に埋め込んで**使う(エンジンの別起動は不要)。

> RVC などの「声質変換 AI」は使わない。認識(whisper.cpp)と合成(VOICEVOX)はどちらもニューラルネットのモデルを使うが、すべてローカルで動き、クラウドには何も送らない。

## 1. 目的と範囲

| やること | やらないこと |
| --- | --- |
| マイク入力の発話区間を検出し、文字に起こして VOICEVOX の声で読み上げる | 声質をリアルタイムに変える(RVC 等) |
| 入力・出力デバイス、ボイス(話者・スタイル)、読み上げパラメータを TUI で設定 | GUI |
| 変換の開始・停止、再生の中止、ミュート | 日本語以外への翻訳 |
| 文字入力からの読み上げ | whisper.cpp の埋め込み(別プロセスの whisper-server を使う) |
| NixOS 向け flake(パッケージ、whisper-server の systemd サービス) | Windows / macOS 向けのパッケージ |

想定用途は通話や配信。出力デバイスに PipeWire の仮想マイク(例: `plan-c-wired.md` の `vc_out`)を選べば、通話アプリにはその声が届く。

## 2. 全体構成

```
 ┌──────────┐  f32 mono  ┌──────────────┐ 16kHz WAV ┌────────────────┐
 │ cpal 入力 │──ring────▶│ VAD スレッド  │──────────▶│ STT ワーカー     │── HTTP ──▶ whisper-server
 └──────────┘            │ (発話区間検出) │           │                 │◀── text ──
                         └──────────────┘           └───────┬────────┘
                                ▲ 再生中は入力を無視               │ text
 TUI の文字入力 ────────────────────────────────────────────────┤
                                                              ▼
 ┌──────────┐  f32 mono                               ┌────────────────────────────┐
 │ cpal 出力 │◀──ring──────────────────────────────────│ TTS ワーカー                │
 └──────────┘                                         │  埋め込み: VOICEVOX CORE    │
                                                      │  (libvoicevox_core.so)     │
                                                      │  HTTP: voicevox-engine     │
                                                      └────────────────────────────┘
```

- **cpal**(ALSA バックエンド)で音声を入出力する。PipeWire 環境では `alsa:pipewire` / `alsa:default` を選ぶと PipeWire に接続される。
- 音声データはロックフリーのリングバッファ(`ringbuf`)でスレッド間を渡す。オーディオのコールバックではロックも I/O もしない。
- UI とワーカーのやり取りは `std::sync::mpsc` のメッセージで行う。

### 2.1 VOICEVOX の組み込み方

公式の Rust crate `voicevox_core` は crates.io に公開されていない。そのため **VOICEVOX CORE の C API(`libvoicevox_core.so`)を実行時に `dlopen`(`libloading`)で読み込む**。

- 必要なもの: `libvoicevox_core.so`、`libvoicevox_onnxruntime.so`、音声モデル(`*.vvm`)、Open JTalk 辞書。
- nixpkgs の `voicevox-core`(0.16 系)の `wrapped` 出力に、ライブラリ・ONNX Runtime・モデルがそろっている。辞書は flake で別に取得する。
- 実行時に読み込むので、vvchanger 本体のビルドは VOICEVOX(unfree)に依存しない。VOICEVOX CORE が無い環境では HTTP バックエンドで動く。
- 初期化時に全モデルのメタデータだけを読み、モデル本体は **そのボイスを初めて使うときに読み込む**(起動を速く、メモリを少なくするため)。
- VOICEVOX CORE はグローバルに 1 つだけ作る。初期化に失敗したらその結果を覚えておき、再起動するまで再試行しない。

| バックエンド | 設定 `voicevox_backend` | 内容 |
| --- | --- | --- |
| 自動(既定) | `auto` | VOICEVOX CORE のディレクトリが設定されていれば埋め込み、なければ HTTP |
| 埋め込み | `embedded` | VOICEVOX CORE をプロセス内で使う |
| HTTP | `http` | 別に起動した voicevox-engine(`voicevox_url`)を使う |

VOICEVOX CORE のディレクトリは次の 2 つのレイアウトに対応する。

| レイアウト | ライブラリ | ONNX Runtime | モデル | 辞書 |
| --- | --- | --- | --- | --- |
| nixpkgs `voicevox-core.wrapped` | `lib/libvoicevox_core.so` | `lib/` | `lib/model/*.vvm` | 別指定 |
| 公式ダウンローダー | `c_api/lib/libvoicevox_core.so` | `onnxruntime/lib/` | `models/vvms/*.vvm` | `dict/open_jtalk_dic_utf_8-1.11` |

### 2.2 スレッド

| スレッド | 役割 |
| --- | --- |
| UI(メイン) | 画面描画、キー入力、設定の保存 |
| cpal 入力コールバック | 入力をモノラル f32 にしてリングへ書く。ピークレベルを記録する |
| VAD | 20ms ごとに RMS を計算し、発話区間を切り出して STT へ送る |
| STT ワーカー | 16kHz / 16bit WAV にして whisper-server へ POST する |
| TTS ワーカー | VOICEVOX で合成し、出力リングへ書く |
| cpal 出力コールバック | 出力リングから読み、全チャンネルへ同じ値を書く。空なら無音 |
| ヘルスチェック | 3 秒ごとにエンジンの状態を確認する。埋め込みの場合は初回に VOICEVOX CORE を初期化する |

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

### 3.2 音声認識(whisper-server)

- 区間の音声を 16kHz にリサンプリングし(4 次ローパス + 線形補間)、16bit PCM WAV にする。
- `POST {whisper_url}/inference` に multipart で送る(`file`, `response_format=json`, `language`, `temperature=0`)。
- 返ってきた `text` から `(音楽)` や `[BLANK_AUDIO]` などの括弧書き(非音声の注記)を取り除き、改行をつなげる。
- 空文字列や、無音で whisper がよく出す決まり文句(`ignore_phrases`)だけの結果は捨てる。

### 3.3 音声合成

1. 音声クエリを作る(埋め込み: `voicevox_synthesizer_create_audio_query`、HTTP: `POST /audio_query`)。
2. クエリの `speedScale` / `pitchScale` / `intonationScale` / `volumeScale` を設定値で上書きする。
3. 合成して WAV を受け取り(埋め込み: `voicevox_synthesizer_synthesis`、HTTP: `POST /synthesis`)、出力デバイスのサンプルレートにリサンプリングして出力リングへ書く。
4. 再生待ちの音声は順番に再生する。「再生中止」で、待ちの文と再生中の音声を捨てる(世代番号で古いジョブを無効にする)。

### 3.4 ボイス

- 埋め込みでは各モデルのメタデータ、HTTP では `GET /speakers` から一覧を作り、`type == "talk"` のスタイルを「話者名 / スタイル名」として並べる。
- ボイスを変えると、次の合成から新しいスタイル ID が使われる。

### 3.5 遅延の目安

発話の終わりから声が出るまで: `silence_ms`(既定 600ms)+ 認識時間 + 合成時間。CPU のみ・whisper small の場合、短い文で 1〜3 秒程度。VOICEVOX CORE(CPU)の合成は 3 秒の音声で 1〜1.5 秒程度(初回はモデル読み込みが加わる)。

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
| `r` | デバイス一覧とボイス一覧を読み直す |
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
voicevox_backend = "auto"           # auto / embedded / http
# voicevox_core_dir = "/path/to/voicevox_core"   # 省略時は $VVCHANGER_VOICEVOX_CORE
# open_jtalk_dict = "/path/to/open_jtalk_dic_utf_8-1.11"  # 省略時は $VVCHANGER_OPEN_JTALK_DICT
voicevox_cpu_threads = 0            # 0 = ライブラリの既定
voicevox_url = "http://127.0.0.1:50021"   # http バックエンド用
whisper_url = "http://127.0.0.1:8178"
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

### 5.1 環境変数

| 変数 | 内容 |
| --- | --- |
| `VVCHANGER_VOICEVOX_CORE` | VOICEVOX CORE のディレクトリ(設定ファイルが優先) |
| `VVCHANGER_OPEN_JTALK_DICT` | Open JTalk 辞書のディレクトリ(設定ファイルが優先) |
| `VVCHANGER_DUMP_DIR` | 指定すると、whisper に送った発話を WAV で保存する(デバッグ用) |

### 5.2 ログ

TUI の表示中は、標準エラー出力をログファイル `$XDG_STATE_HOME/vvchanger/vvchanger.log`(通常 `~/.local/state/vvchanger/vvchanger.log`)へ切り替える。VOICEVOX CORE や ALSA のメッセージで画面が崩れないようにするため。TUI のログ欄の内容も同じファイルに書く。

## 6. コマンドライン

```
vvchanger [OPTIONS]

  --list-devices              入出力デバイスの ID と名前を出して終了
  --input <ID>                入力デバイス(設定ファイルより優先)
  --output <ID>               出力デバイス
  --backend <auto|embedded|http>
  --voicevox-core <DIR>       VOICEVOX CORE のディレクトリ
  --open-jtalk-dict <DIR>     Open JTalk 辞書のディレクトリ
  --voicevox-url <URL>        voicevox-engine の URL(http バックエンド)
  --whisper-url <URL>         whisper-server の URL
  --style <ID>                VOICEVOX のスタイル ID
  --start                     起動と同時に変換を始める
  --say <TEXT> [--wav <PATH>] TUI を出さずに合成だけ行う(動作確認用)
  --config <PATH>             設定ファイルのパス
```

## 7. エラー処理

- whisper-server に接続できないときは、ヘッダーに `✗` を出し、ログに理由を書く。変換は止めず、接続が戻れば次の発話から処理される。
- VOICEVOX CORE の初期化に失敗したときは、ヘッダーの VOICEVOX を `✗` にし、ログに理由を出す(設定を直して再起動)。
- デバイスが開けないときは変換を開始せず、ログにエラーを出す。
- オーディオストリームのエラー(デバイスの抜去など)はログに出し、変換を止める。
- パニックしたときも端末と標準エラー出力を元に戻す。

## 8. Nix flake

### 8.1 出力

| 出力 | 内容 |
| --- | --- |
| `packages.<system>.vvchanger` | TUI 本体(VOICEVOX は同梱しない。HTTP か、自分で用意した VOICEVOX CORE を使う) |
| `packages.<system>.vvchanger-full`(= `default`) | VOICEVOX CORE と Open JTalk 辞書を埋め込んだ版(ラッパーが環境変数を設定) |
| `packages.<system>.whisper` | whisper-server の起動スクリプト(初回にモデルをダウンロード) |
| `packages.<system>.open-jtalk-dict` | Open JTalk 辞書 1.11 |
| `apps.<system>.default` | `nix run` で `vvchanger-full` を起動 |
| `apps.<system>.whisper` | `nix run .#whisper` で whisper-server を起動 |
| `devShells.<system>.default` | Rust ツールチェーン、`pkg-config`、`alsa-lib`。VOICEVOX CORE の環境変数も設定済み |
| `nixosModules.default` | TUI のインストールと whisper-server(必要なら voicevox-engine)の systemd サービス |
| `overlays.default` | `pkgs.vvchanger`、`pkgs.vvchanger-full` を追加 |

対象システム: `x86_64-linux`, `aarch64-linux`。VOICEVOX の音声モデルと ONNX Runtime は unfree なので、flake 内部では該当パッケージだけ unfree を許可している。

### 8.2 すぐ試す

```sh
nix run .#whisper            # 端末 1: whisper-server(初回は small モデルを約 470MB ダウンロード)
nix run .                    # 端末 2: vvchanger(VOICEVOX CORE 埋め込み)
nix run . -- --say "こんにちは" --wav test.wav   # 合成だけ試す
```

### 8.3 NixOS モジュール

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
            builtins.elem (lib.getName pkg) [
              "voicevox-core" "voicevox-models" "voicevox-onnxruntime" "voicevox-engine"
            ];

          services.vvchanger = {
            enable = true;             # VOICEVOX CORE 埋め込み版をインストール
            whisper.enable = true;     # whisper-server を 127.0.0.1:8178 で起動
            whisper.model = "small";   # 初回起動時に Hugging Face からダウンロード
          };
        })
      ];
    };
  };
}
```

| オプション | 既定値 | 説明 |
| --- | --- | --- |
| `services.vvchanger.enable` | `false` | TUI を `environment.systemPackages` に入れる |
| `services.vvchanger.embedVoicevox` | `true` | VOICEVOX CORE 埋め込み版を使う(`false` なら本体のみ) |
| `services.vvchanger.package` | 上の設定に従う | TUI のパッケージ |
| `services.vvchanger.whisper.enable` | `false` | `vvchanger-whisper.service` を作る |
| `services.vvchanger.whisper.package` | `pkgs.whisper-cpp` | GPU を使うなら `pkgs.whisper-cpp.override { cudaSupport = true; }` |
| `services.vvchanger.whisper.host` / `port` | `127.0.0.1` / `8178` | 待ち受けアドレス |
| `services.vvchanger.whisper.model` | `"small"` | ggml モデル名(`base`, `small`, `medium`, `large-v3-turbo-q5_0` など) |
| `services.vvchanger.whisper.modelFile` | `null` | モデルファイルのパス。指定するとダウンロードしない |
| `services.vvchanger.whisper.language` | `"ja"` | 認識する言語 |
| `services.vvchanger.whisper.threads` | `4` | 推論スレッド数 |
| `services.vvchanger.whisper.extraArgs` | `[]` | 追加の引数 |
| `services.vvchanger.voicevox.enable` | `false` | `vvchanger-voicevox.service`(voicevox-engine)を作る。HTTP バックエンドを使うときだけ必要 |
| `services.vvchanger.voicevox.package` | `pkgs.voicevox-engine` | エンジンのパッケージ |
| `services.vvchanger.voicevox.host` / `port` | `127.0.0.1` / `50021` | 待ち受けアドレス |
| `services.vvchanger.voicevox.cpuThreads` | `null` | 合成スレッド数 |
| `services.vvchanger.voicevox.extraArgs` | `[]` | 追加の引数(`--use_gpu` など) |

サービスはどちらも `DynamicUser` で動き、状態は `/var/lib/vvchanger-*` に置く。既定では localhost だけで待ち受ける。

## 9. テスト

- `cargo test`: VAD、リサンプリング、WAV、設定ファイル、whisper の結果の整形、multipart、VOICEVOX のクエリ書き換え、VOICEVOX CORE のディレクトリ解決など。Nix のビルドでも実行される。
- 結合テスト(手動): PipeWire の null sink を作り、その monitor を vvchanger の入力につなぎ、合成音声を `paplay` で流す。`VVCHANGER_DUMP_DIR` で whisper に送った音声を確認できる。

## 10. 今後の拡張候補

- whisper.cpp の埋め込み(`whisper-rs`)で、whisper-server も不要にする
- whisper のストリーミング認識(発話の途中から合成を始めて遅延を減らす)
- VOICEVOX のユーザー辞書の編集
- 出力を物理デバイスと仮想マイクの両方へ同時に流す(モニター出力)
- PipeWire ネイティブ(`pipewire-rs`)での入出力とノード名指定
- GPU 版 ONNX Runtime での VOICEVOX 合成
