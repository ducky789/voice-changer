# vvchanger 仕様書

マイクの声を **音声認識(whisper.cpp) → VOICEVOX で再合成** して、別の声で出力デバイスへ流す Rust 製 TUI ボイスチェンジャー。

> RVC などの「声質変換 AI」は使わない。認識(whisper.cpp)と合成(VOICEVOX)はどちらもニューラルネットのモデルを使うが、すべてローカルで動き、クラウドには何も送らない。

## 1. 目的と範囲

| やること | やらないこと |
| --- | --- |
| マイク入力の発話区間を検出し、文字に起こして VOICEVOX の声で読み上げる | 声質をリアルタイムに変える(RVC 等) |
| 入力・出力デバイス、話者(ボイス)、読み上げパラメータを TUI で設定 | GUI |
| 変換の開始・停止、再生の中止 | 英語など日本語以外への翻訳 |
| 文字入力からの読み上げ | VOICEVOX / whisper.cpp 本体の実装 |
| NixOS 向け flake(TUI のパッケージ + 両エンジンの systemd サービス) | Windows / macOS 向けのパッケージ |

想定用途は通話や配信。出力デバイスに PipeWire の仮想マイク(例: `plan-c-wired.md` の `vc_out`)を選べば、通話アプリにはその声が届く。

## 2. 全体構成

```
 ┌──────────┐  f32 mono  ┌──────────────┐ 16kHz WAV ┌────────────────┐
 │ cpal 入力 │──ring────▶│ VAD スレッド  │──────────▶│ STT ワーカー     │── HTTP ──▶ whisper-server
 └──────────┘            │ (発話区間検出) │           │ (/inference)    │◀── text ──
                         └──────────────┘           └───────┬────────┘
                                ▲ 再生中は入力を無視               │ text
 TUI の文字入力 ────────────────────────────────────────────────┤
                                                              ▼
 ┌──────────┐  f32 mono  ┌──────────────┐  WAV      ┌────────────────┐
 │ cpal 出力 │◀──ring────│ (デコード)    │◀──────────│ TTS ワーカー     │── HTTP ──▶ voicevox-engine
 └──────────┘            └──────────────┘           │ audio_query →   │◀── WAV ──
                                                    │ synthesis       │
                                                    └────────────────┘
```

- **cpal**(ALSA バックエンド)で音声を入出力する。PipeWire 環境では `pipewire` / `default` デバイス経由で PipeWire に接続される。
- 音声データはロックフリーのリングバッファ(`ringbuf`)でスレッド間を渡す。オーディオのコールバックではロックも I/O もしない。
- UI とワーカーのやり取りは `std::sync::mpsc` のメッセージで行う。
- HTTP クライアントは同期型(`ureq`)。各ワーカーは専用スレッドで動く。

### 2.1 スレッド

| スレッド | 役割 |
| --- | --- |
| UI(メイン) | 画面描画、キー入力、設定の保存 |
| cpal 入力コールバック | 入力をモノラル f32 にしてリングへ書く。ピークレベルを記録する |
| VAD | 20ms ごとに RMS を計算し、発話区間を切り出して STT へ送る |
| STT ワーカー | 16kHz / 16bit WAV にして whisper-server へ POST する |
| TTS ワーカー | VOICEVOX で合成し、出力リングへ書く |
| cpal 出力コールバック | 出力リングから読み、全チャンネルへ同じ値を書く。空なら無音 |
| ヘルスチェック | 3 秒ごとに両エンジンの生存を確認する |

## 3. 処理の詳細

### 3.1 発話区間検出(VAD)

エネルギーベースの単純な VAD(AI 不使用)。

1. 入力を 20ms のフレームに区切り、RMS を dBFS で求める。
2. RMS が `vad_threshold_db` を超えたら発話開始。直前 300ms(プリロール)も含めて録音を始める。
3. `silence_ms` の間しきい値を下回ったら発話終了。
4. 発話の長さが `min_speech_ms` 未満なら捨てる(咳やクリック音対策)。
5. `max_utterance_s` を超えたら強制的に区切る。
6. **半二重モード**(既定でオン): 合成音声を再生している間と、再生後 300ms は入力を無視する。スピーカー出力をマイクが拾って無限ループになるのを防ぐ。

### 3.2 音声認識(whisper-server)

- 区間の音声を 16kHz にリサンプリングし(ローパス + 線形補間)、16bit PCM WAV にする。
- `POST {whisper_url}/inference` に multipart で送る(`file`, `response_format=json`, `language`, `temperature=0`)。
- 返ってきた `text` の前後の空白と改行を取り除く。空文字列、または無音で whisper がよく出す決まり文句(「ご視聴ありがとうございました」など、`ignore_phrases` で設定)だけの結果は捨てる。

### 3.3 音声合成(voicevox-engine)

1. `POST {voicevox_url}/audio_query?text=…&speaker={style_id}` でクエリを作る。
2. クエリの `speedScale` / `pitchScale` / `intonationScale` / `volumeScale` を TUI の設定値で上書きし、`outputSamplingRate` を出力デバイスのサンプルレートにする(リサンプリングは VOICEVOX に任せる)。
3. `POST {voicevox_url}/synthesis?speaker={style_id}` で WAV を受け取り、デコードして出力リングへ書く。
4. 再生待ちの音声はキューに積み、順番に再生する。「再生中止」でキューとリングを空にする。

### 3.4 話者(ボイス)

- `GET {voicevox_url}/speakers` で話者一覧を取り、`type == "talk"` のスタイルを「話者名 / スタイル名」として並べる。
- ボイスを変えると、次の合成から新しいスタイル ID が使われる(再生中の音声はそのまま)。

### 3.5 遅延の目安

発話の終わりから声が出るまで: `silence_ms`(既定 600ms)+ 認識時間 + 合成時間。CPU だけで small モデルを使う場合、短い文で 1〜3 秒程度。GPU 版の whisper.cpp を使うと短くなる。

## 4. TUI

### 4.1 画面

```
┌ vvchanger ─ ● 変換中 ─ VOICEVOX ✓ ─ whisper ✓ ─────────────────────────────┐
├ 入力デバイス ──────────┬ ボイス ─────────────────┬ 設定 ─────────────────────┤
│ ▶ pipewire          ✓ │ ▶ ずんだもん / ノーマル ✓ │ ▶ 話速        1.00       │
│   default             │   四国めたん / ノーマル    │   音高       +0.00       │
├ 出力デバイス ──────────┤   春日部つむぎ / ノーマル  │   抑揚        1.00       │
│ ▶ pipewire          ✓ │   …                      │   …                     │
├ 入力レベル ────────────────────────────────────────────────────────────────┤
│ ███████████░░░░░░░░░│░░░░░░░  -28 dB  [発話中]                             │
├ ログ ──────────────────────────────────────────────────────────────────────┤
│ 12:00:01 認識  こんにちは                                                  │
│ 12:00:02 再生  こんにちは (ずんだもん / ノーマル)                             │
├ 文字入力 ──────────────────────────────────────────────────────────────────┤
│ > _                                                                       │
└ Space:開始/停止 Tab:移動 Enter:決定 ←→:調整 i:文字入力 x:再生中止 ?:ヘルプ q:終了 ┘
```

レベルメーターの `│` は VAD のしきい値の位置。

### 4.2 キー操作

| キー | 動作 |
| --- | --- |
| `Space` | 変換の開始 / 停止(オーディオストリームを開く / 閉じる) |
| `Tab` / `Shift+Tab` | パネル間の移動(入力 → 出力 → ボイス → 設定) |
| `↑` `↓` / `k` `j` | カーソル移動 |
| `Enter` | 入力・出力デバイスを選ぶ / ボイスを選ぶ |
| `←` `→` / `h` `l` | 設定値を変える(`Shift` 付きで 10 倍) |
| `Del` / `d` | 選んでいる設定値を既定値に戻す |
| `i` / `/` | 文字入力モード(`Enter` で読み上げ、`Esc` で抜ける) |
| `x` | 再生中止(再生待ちのキューも空にする) |
| `m` | ミュート切り替え(認識はするが読み上げない) |
| `r` | デバイス一覧と話者一覧を読み直す |
| `s` | 設定を保存 |
| `?` | ヘルプの表示 / 非表示 |
| `q` / `Ctrl+C` | 終了(設定は自動保存) |

変換中にデバイスを変えると、ストリームを開き直す。

### 4.3 設定項目

| 項目 | キー | 範囲 | 既定値 |
| --- | --- | --- | --- |
| 話速 | `speed_scale` | 0.50〜2.00 | 1.00 |
| 音高 | `pitch_scale` | -0.15〜+0.15 | 0.00 |
| 抑揚 | `intonation_scale` | 0.00〜2.00 | 1.00 |
| 音量 | `volume_scale` | 0.00〜2.00 | 1.00 |
| VAD しきい値 | `vad_threshold_db` | -70〜-10 dB | -40 dB |
| 無音判定 | `silence_ms` | 200〜2000 ms | 600 ms |
| 最短発話 | `min_speech_ms` | 100〜1000 ms | 250 ms |
| 最長発話 | `max_utterance_s` | 3〜30 s | 15 s |
| 半二重 | `half_duplex` | オン / オフ | オン |

## 5. 設定ファイル

`$XDG_CONFIG_HOME/vvchanger/config.toml`(通常 `~/.config/vvchanger/config.toml`)。無ければ既定値で起動し、終了時に書き出す。

```toml
input_device = "pipewire"
output_device = "pipewire"
voicevox_url = "http://127.0.0.1:50021"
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

## 6. コマンドライン

```
vvchanger [OPTIONS]

  --list-devices          入出力デバイスの一覧を出して終了
  --input <NAME>          入力デバイス名(設定ファイルより優先)
  --output <NAME>         出力デバイス名
  --voicevox-url <URL>    VOICEVOX エンジンの URL
  --whisper-url <URL>     whisper-server の URL
  --style <ID>            VOICEVOX のスタイル ID
  --start                 起動と同時に変換を始める
  --config <PATH>         設定ファイルのパス
```

## 7. エラー処理

- エンジンに接続できないときは、ヘッダーに `✗` を出し、ログに理由を書く。変換は止めず、接続が戻れば自動で再開する。
- デバイスが開けないときは変換を開始せず、ログにエラーを出す。
- オーディオストリームのエラー(デバイスの抜去など)はログに出し、変換を止める。
- TUI が異常終了しても端末を元の状態に戻す(panic フック)。

## 8. Nix flake

### 8.1 出力

| 出力 | 内容 |
| --- | --- |
| `packages.<system>.default` / `vvchanger` | TUI 本体 |
| `apps.<system>.default` | `nix run` で TUI を起動 |
| `devShells.<system>.default` | Rust ツールチェーン、`pkg-config`、`alsa-lib` |
| `nixosModules.default` | TUI のインストールと、両エンジンの systemd サービス |
| `overlays.default` | `pkgs.vvchanger` を追加 |

対象システム: `x86_64-linux`, `aarch64-linux`。

### 8.2 NixOS モジュール

```nix
{
  inputs.vvchanger.url = "github:<owner>/vvchanger";

  outputs = { nixpkgs, vvchanger, ... }: {
    nixosConfigurations.myhost = nixpkgs.lib.nixosSystem {
      modules = [
        vvchanger.nixosModules.default
        {
          # voicevox-core は unfree ライセンス
          nixpkgs.config.allowUnfreePredicate = pkg:
            builtins.elem (nixpkgs.lib.getName pkg) [ "voicevox-core" "voicevox-engine" ];

          services.vvchanger = {
            enable = true;                 # TUI をインストール
            voicevox.enable = true;        # voicevox-engine を 127.0.0.1:50021 で起動
            whisper.enable = true;         # whisper-server を 127.0.0.1:8178 で起動
            whisper.model = "small";       # 初回起動時に Hugging Face からダウンロード
          };
        }
      ];
    };
  };
}
```

| オプション | 既定値 | 説明 |
| --- | --- | --- |
| `services.vvchanger.enable` | `false` | TUI を `environment.systemPackages` に入れる |
| `services.vvchanger.package` | flake の `vvchanger` | TUI のパッケージ |
| `services.vvchanger.voicevox.enable` | `false` | `vvchanger-voicevox.service` を作る |
| `services.vvchanger.voicevox.package` | `pkgs.voicevox-engine` | エンジンのパッケージ |
| `services.vvchanger.voicevox.host` / `port` | `127.0.0.1` / `50021` | 待ち受けアドレス |
| `services.vvchanger.voicevox.cpuThreads` | `null` | 合成スレッド数 |
| `services.vvchanger.voicevox.extraArgs` | `[]` | 追加の引数(`--use_gpu` など) |
| `services.vvchanger.whisper.enable` | `false` | `vvchanger-whisper.service` を作る |
| `services.vvchanger.whisper.package` | `pkgs.whisper-cpp` | GPU を使うなら `pkgs.whisper-cpp.override { cudaSupport = true; }` |
| `services.vvchanger.whisper.host` / `port` | `127.0.0.1` / `8178` | 待ち受けアドレス |
| `services.vvchanger.whisper.model` | `"small"` | ggml モデル名(`base`, `small`, `medium`, `large-v3-turbo-q5_0` など) |
| `services.vvchanger.whisper.modelFile` | `null` | モデルファイルのパス。指定するとダウンロードしない |
| `services.vvchanger.whisper.language` | `"ja"` | 認識する言語 |
| `services.vvchanger.whisper.threads` | `4` | 推論スレッド数 |
| `services.vvchanger.whisper.extraArgs` | `[]` | 追加の引数 |

サービスはどちらも `DynamicUser` で動き、状態は `/var/lib/vvchanger-*` に置く。ネットワークは既定で localhost だけで待ち受ける。

### 8.3 NixOS 以外で Nix を使う場合

`nix run .#engines` で、両エンジンを前面で起動するスクリプトを動かせる(モデルは `~/.cache/vvchanger` にダウンロード)。voicevox-engine は unfree なので `NIXPKGS_ALLOW_UNFREE=1 nix run --impure .#engines` とする。

## 9. 今後の拡張候補

- whisper のストリーミング認識(発話の途中から合成を始めて遅延を減らす)
- VOICEVOX のユーザー辞書の編集
- 出力を物理デバイスと仮想マイクの両方へ同時に流す(モニター出力)
- PipeWire ネイティブ(`pipewire-rs`)での入出力とノード名指定
