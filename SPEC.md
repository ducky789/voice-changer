# vvc 仕様書

マイクの声を **音声認識(whisper.cpp) → VOICEVOX で再合成** して、別の声で出力デバイスへ流す Rust 製 TUI ボイスチェンジャー。コマンド名は `vvc`。

翻訳機能もある。

- **翻訳して話す**: 自分の日本語をローカル LLM で英語に翻訳し、英語の合成音声(Kokoro)で出す。
- **字幕**: イヤホンに流れる音(相手の声)をすべて文字に起こし、設定した言語(`language`)以外なら翻訳して TUI に表示する。

whisper.cpp、VOICEVOX CORE、llama.cpp、sherpa-onnx はすべて **プロセス内で動く**。別に起動するサーバーは無い。

> RVC などの「声質変換 AI」は使わない。認識・翻訳・合成はどれもニューラルネットのモデルを使うが、すべてローカルで動き、クラウドには何も送らない(初回のモデルのダウンロードを除く)。

## 1. 目的と範囲

| やること | やらないこと |
| --- | --- |
| マイク入力の発話区間を検出し、文字に起こして VOICEVOX の声で読み上げる | 声質をリアルタイムに変える(RVC 等) |
| 入力・出力デバイス、ボイス(話者・スタイル)、読み上げパラメータを TUI で設定 | GUI |
| 変換の開始・停止、再生の中止、ミュート | 英語以外の言語での読み上げ(翻訳はできるが、合成は英語のみ) |
| 文字入力からの読み上げ | HTTP の外部エンジン(voicevox-engine、whisper-server)やクラウドの翻訳 API との連携 |
| 自分の声を英語に翻訳して読み上げる | 相手の声の翻訳を読み上げる(字幕表示のみ) |
| イヤホンの音の文字起こしと翻訳(字幕) | |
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

翻訳がオンのときは、TTS ワーカーが VOICEVOX の代わりに「LLM で翻訳 → Kokoro で英語の音声合成」を行う。字幕は変換とは別に動く。

```
 ┌───────────────────┐ 16kHz f32 ┌─────┐   ┌──────────────────────┐   ┌──────────────┐
 │ PipeWire キャプチャ │──ring────▶│ VAD │──▶│ whisper (言語を自動判定) │──▶│ LLM で翻訳     │──▶ 字幕パネル
 │ (既定の出力の monitor)│          └─────┘   └──────────────────────┘   │ (設定言語以外) │
 └───────────────────┘                                                 └──────────────┘
```

- **cpal**(ALSA バックエンド)で音声を入出力する。PipeWire 環境では `alsa:pipewire` / `alsa:default` を選ぶと PipeWire に接続される。
- 字幕の入力だけは **PipeWire に直接**(pipewire-rs)つなぐ。ALSA 経由ではシンク(出力)の monitor を選べないため。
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

### 2.3 llama.cpp(翻訳)の組み込み

whisper-rs は whisper.cpp と一緒に **ggml を静的にリンク**する。llama.cpp の Rust crate(llama-cpp-sys-2)も ggml を同梱しているので、両方をリンクするとシンボルが衝突してリンクできない(確認済み)。そのため **llama.cpp は VOICEVOX CORE と同じく実行時に `dlopen` で読み込む**。

- nixpkgs の `llama-cpp`(`lib/libllama.so` と自前の共有 ggml、`bin/` に CPU 世代別・GPU の ggml バックエンド)を使う。vvc 本体は ggml のシンボルを動的シンボル表に出さないので、読み込んだ libllama は自分の ggml だけを使う。
- 構造体(`llama_model_params` など)の定義は、ビルド時に bindgen で **同じビルドの `llama.h`** から生成する(build.rs、環境変数 `VVCHANGER_LLAMA_INCLUDE`)。関数は `libloading` で解決する。
- ggml のバックエンドは `ggml_backend_load_all_from_path` で `bin/`(無ければ `lib/`)から読み込む。CPU は実行時に CPU の世代を判定して最適なものが選ばれる。
- 翻訳器はプロセスで 1 つ。読み込みに成功したものだけを覚える。読み込み直後に一度翻訳しておく(GPU のシェーダーのコンパイルなど)。
- GPU 版では `translate.gpu_layers`(既定 99 = 全層)を GPU に載せる。GPU のメモリが足りずにモデルかコンテキストを作れなかったら、層の数を半分ずつ減らして(32, 16, … , 0 = CPU のみ)作り直す。GTX 1650(4GB)で whisper を 2 つ(kotoba + large-v3-turbo)載せたとき、既定の PLaMo 3 Translate 2B は全層が載る(VRAM 使用量は約 3.5GB)。TranslateGemma 4B では 16 層になり、翻訳 1 文が約 2 秒だった。実際の層の数はログの「翻訳: llama.cpp (…, GPU 16 層)」でわかる。
- 推論は貪欲法。1 文ごとに KV キャッシュを消す(文脈は引き継がない)。最大 256 トークン、コンテキスト 2048。
- プロンプトはモデル名で切り替える。

| モデル | プロンプト |
| --- | --- |
| `translategemma-*` | モデルカードの形式。ユーザーの発言 1 つに「You are a professional {原語} ({コード}) to {訳語} ({コード}) translator. …」と本文 |
| `plamo-*translate*`(既定) | チャットテンプレートを使わず、モデルカードの PFML3 を直接組み立てる(`<\|plamo:tag\|>dataset<\|plamo:msg\|>translation<\|plamo:tag\|>input<\|plamo:msg\|>{本文}<\|plamo:tag\|>output<\|plamo:key\|>lang<\|plamo:val\|>{訳語コード}<\|plamo:msg\|>`)。`<\|plamo:tag\|>` か `<\|plamo:bos\|>` が出たら止める |
| `hy-mt*` / `hunyuan-mt*` | ユーザーの発言 1 つに「Translate the following segment into {訳語}, without additional explanation.」+ 本文(中国語が絡むときはモデルカードの中国語版) |
| `lfm2-*-enjp-*` | システムプロンプト「Translate to {訳語}.」+ 本文 |
| それ以外 | システムプロンプト「Translate the user's {原語} text into {訳語}. Reply with the translation only.」+ 本文 |

チャットテンプレートはモデル(GGUF)に入っているものを `llama_chat_apply_template` で適用する。

### 2.4 sherpa-onnx(英語の音声合成)の組み込み

VOICEVOX は日本語しか読めないので、翻訳した英語は **Kokoro-82M**(v0.19、英語、11 声、Apache-2.0)で読み上げる。Kokoro は **sherpa-onnx** の C API で動かし、これも `dlopen` で読み込む。

- nixpkgs の `sherpa-onnx`(`lib/libsherpa-onnx-c-api.so`)を使う。構造体(`SherpaOnnxOfflineTtsConfig` など)は llama.cpp と同じく、ビルド時に `c-api.h` から生成する(`VVCHANGER_SHERPA_INCLUDE`)。
- モデル(`model.onnx`、`voices.bin`、`tokens.txt`、`espeak-ng-data`)は flake で取得する(`nix/kokoro.nix`)。英語の読み(G2P)は sherpa-onnx に組み込みの espeak-ng が行う。
- sherpa-onnx は `libonnxruntime.so.1`、VOICEVOX CORE は名前の違う `libvoicevox_onnxruntime.so` を使うので、同じプロセスで衝突しない(確認済み)。
- 初期化に失敗したらその結果を覚えておき、再起動するまで再試行しない。
- 話速(`voice.speed_scale`)と音量(`voice.volume_scale`)は VOICEVOX と共通。

### 2.4.1 speech.cpp(Irodori-TTS)の組み込み

日本語の読み上げに **Irodori-TTS v4.1**(Aratako、MIT、flow matching の DiT + DAC-VAE、48kHz)も選べる。Python 版は使わず、ggml で実装した **speech.cpp**(MIT)の `speech worker` を子プロセスとして動かし、標準入出力の JSON Lines(protocol 4、`docs/worker.md`)でやり取りする(`src/irodori.rs`)。

- 別プロセスなので、speech.cpp の ggml が whisper.cpp や llama.cpp の ggml とぶつからない。v3 のときに使っていた CrispASR(`dlopen`)は、ggml の改名や GPU 初期化の排他が必要だったうえ、v4 に対応していない。
- speech.cpp は nixpkgs に無いので flake でビルドする(`nix/speech-cpp.nix`、v0.12.0、CPU / Vulkan。CUDA 版は上流で未検証なので、CUDA 版の vvc も Vulkan 版を使う)。`speech` は ggml を静的リンクしていて、モデルの取得に `curl` を使う。
- プログラムは `irodori.speech`、`$VVCHANGER_SPEECH`、`PATH` の `speech` の順に探す。
- NVIDIA の Optimus のノート PC では、Vulkan のドライバを全部読むと NVIDIA の GPU が一覧に出ない(内蔵 GPU だけになる)。`irodori.vulkan_icd = "auto"`(既定)では、NVIDIA の ICD(`/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json` など)があれば子プロセスにだけ `VK_DRIVER_FILES` / `VK_ICD_FILENAMES` で渡す。
- 起動時に `speech pull` でモデルを取得し(初回のみ、`~/.cache/speech.cpp/models`)、ワーカーを起動して `ready` を待つ。ワーカーが落ちたら次の合成で起動し直す。ワーカーの標準エラー出力は最後の 20 行を取っておき、エラーのときに表示する。
- モデル、参照 WAV(パス・大きさ・更新時刻)、GPU の設定を変えたときだけワーカーを起動し直す。声の決め方、説明文、乱数の種、ステップ、話速は文ごとのリクエストで渡すので、変えてもすぐ効く。

| 名前 | speech.cpp のモデル | 内容 |
| --- | --- | --- |
| `v4.1-mf`(既定) | `irodori-tts-mf:q5_k`(0.95GB) | MeanFlow 蒸留版。4 ステップで速い |
| `v4.1` | `irodori-tts:q5_k`(0.94GB) | 元のモデル。既定では 16 ステップ(上流の既定は 40) |

- Q5_K は speech.cpp の表で読み間違い(CER)が一番少ない型(MF で 5.0%)。他の speech.cpp のモデル名や `.gguf` のパスも `irodori.model` に書ける。
- GTX 1650(Vulkan)での実測: v4.1 MF で 5 秒の文を約 1.6 秒で合成、VRAM 約 1.1GB。初回はシェーダーのコンパイルで数秒遅い。
- 参照音声(`irodori.reference`、120 秒までの WAV)は、無音区間を縮めてから `speech voice` で声ファイルにし、`~/.cache/vvchanger/models/irodori-voices/<内容のハッシュ>.voice.gguf` に置く。ワーカーには `--add-voice` で渡す。使う権利のある声だけを使うこと。
- v3 のモデル名(`600m-v3-voicedesign` / `500m-v3`)が書かれた設定は、読み込み時に `v4.1-mf` と、それぞれ「説明文」/「参照WAV」(参照音声が無ければ説明文)に置き換える。

### 2.5 スレッド

| スレッド | 役割 |
| --- | --- |
| UI(メイン) | 画面描画、キー入力、設定の保存 |
| cpal 入力コールバック | 入力をモノラル f32 にしてリングへ書く。ピークレベルを記録する |
| VAD | 20ms ごとに RMS を計算し、発話区間を切り出して STT へ送る |
| STT ワーカー | whisper で文字に起こす(whisper の作業領域はこのスレッドが持つ) |
| TTS ワーカー | VOICEVOX で合成し、出力リングへ書く |
| cpal 出力コールバック | 出力リングから読み、全チャンネルへ同じ値を書く。空なら無音 |
| 初期化(2 本) | 起動時に VOICEVOX CORE と whisper モデルを並行して読み込み、結果をヘッダーに出す |
| 翻訳の初期化 | 翻訳を初めてオンにしたときに、翻訳モデルと Kokoro を読み込む |
| PipeWire(字幕) | PipeWire のメインループ。受け取った音声を字幕用のリングへ書く |
| VAD / STT(字幕) | 字幕用の発話区間検出と、認識・翻訳 |

## 3. 処理の詳細

### 3.1 発話区間検出(VAD)

**Space を押して話す**(`vad.push_to_talk`、設定の「話し方」、既定でオン): 変換中に Space を押している間を 1 つの発話にする(`dsp::PushToTalk`)。押す直前の 150ms と、離した後の 80ms(`TALK_TAIL_MS`。語尾が離すのより少し遅れるため)も含める。押していた時間が 150ms 未満なら押し間違いとして捨て、`max_utterance_s` を超えたら区切る。発話の終わりを無音で判定しないので、自動判定の `silence_ms`(300ms)の待ちが無く、息継ぎで文が分かれることも、雑音を発話と取り違えることも無い。

- キーを離したことは kitty キーボードプロトコル(crossterm の `PushKeyboardEnhancementFlags` で `REPORT_EVENT_TYPES`)で受け取る。ghostty、kitty、WezTerm、foot などが対応している。対応していないターミナル(tmux など)では、Space を押すたびに話し始め / 話し終わりを切り替える(起動時にログで知らせる)。
- ウィンドウからフォーカスが外れたら話し終わりにする(離したことを受け取れないため)。
- 変換を始める前に Space を押すと、`p` で開始するよう案内する。字幕側(イヤホンの音)は常に下の自動判定。

**自動判定**(`push_to_talk = false`): エネルギーベースの単純な VAD(AI 不使用)。

1. 入力を 20ms のフレームに区切り、RMS を dBFS で求める。
2. RMS がしきい値を **3 フレーム(60ms)続けて**超えたら発話開始。直前 300ms(プリロール)も含めて録音を始める。
3. `silence_ms` の間しきい値を下回ったら発話終了。
4. しきい値を超えたフレームの合計が `min_speech_ms` 未満なら捨てる(咳やクリック音対策)。
5. `max_utterance_s` を超えたら強制的に区切る。

**しきい値の自動調整**(`auto_threshold`、既定でオン): 直近 5 秒のフレームの RMS のうち下から 10% の値を背景の雑音とみなし、しきい値を「雑音 + `noise_margin_db`(既定 10 dB)」と `threshold_db` の高いほうにする。話していても文の間には短い無音があるので、話し中でも雑音の推定はずれにくい。静かな部屋では `threshold_db` がそのまま使われる。起動直後の 200ms は雑音を測るだけで発話を始めない。

固定のしきい値では、マイクの雑音がしきい値を超えると「発話中」のまま終わらず、文字起こしに進まない(ヘッドセットのマイクで雑音が約 -37 dB、しきい値 -40 dB のときに実際に起きた)。自動調整ではこのときしきい値が約 -28 dB になる。

レベルメーターは変換中、VAD がしきい値と比べている値(フレームの RMS)を出す。`│` が実際に使われているしきい値の位置で、自動調整中は右に「しきい値 -28dB(自動)」と出る。

### 3.2 音声認識

- 区間の音声を 16kHz にリサンプリングする(4 次ローパス + 線形補間)。
- **AI 発話判定**(`vad.ai_check`、既定でオン): whisper に渡す前に、whisper.cpp 内蔵の **Silero VAD**(`ggml-silero-v6.2.0.bin`、885KB、初回に `ggml-org/whisper-vad` からダウンロード)で人の声がどれだけ含まれるかを調べ、0.2 秒未満なら捨てる(ログファイルにだけ記録)。音量だけの VAD は雑音・打鍵音・クリック音も区間にしてしまい、whisper はそれを「ご視聴ありがとうございました」(small など)や「ごめん」(kotoba-whisper)のような文章にしてしまう。実測では、声の録音は 3.6〜4.0 秒が声と判定され、雑音・音割れ・ハム音はすべて 0 秒だった。kotoba-whisper は雑音でも「発話でない確率」が 0 になるので、whisper 自身の判定では見分けられない。Silero を読み込めないときは警告を 1 回出して、判定なしで続ける。字幕側にも同じ判定をかける。
- whisper がセグメントごとに出す「発話でない確率」が 0.6 以上のセグメントは捨てる(large-v3-turbo などで効く)。
- whisper の結果から `(音楽)` や `[BLANK_AUDIO]` などの括弧書き(非音声の注記)を取り除き、セグメントをつなげる。
- **safeモード**(`safe_mode`、`c` キーまたは設定の「safeモード」、既定でオフ): 認識した文をすぐには合成せず、「認識した発言」欄に黄色で「← Space短押し:読み上げ / 長押し:録り直す」と出して待つ。待っている間に**合成を済ませておき**(`JobKind::Prepare`、できると「✓合成済み」)、**Space を短く押す**(300ms 未満、`app::TAP`)とすぐに再生する(`JobKind::Play`。合成が終わる前に押したときは終わり次第)。この押下で録れた音は捨てる(`Talk::cancel`)。**Space を長押しして録り直す**と、300ms を超えた時点で待ちの文を破棄する(取り消し線と「破棄」を付けて残す)。新しい文が認識されると、それが次の確認待ちになる。自動判定(`push_to_talk = false`)では話し直すだけで新しい文に置き換わり、Space を押すと読み上げる。キーを離したことを伝えないターミナルでは、話していないときの Space は読み上げになる(録り直すには先に読み上げるかsafeモードを切る)。ミュート中は待たせない。変換を止めると待ちの文は破棄になる。確認してから再生したときのログには、待っている間の合成時間を出す。録り直しで破棄した文の合成は途中で止め、できた音も捨てる。
- 空文字列、無音で whisper がよく出す決まり文句(`ignore_phrases`、句読点・記号・空白は無視して比較)だけの結果、通話では言わない定番の幻聴(「ご視聴ありがとう」「チャンネル登録」「高評価」「次回もお楽しみに」「字幕作成」など)を含む結果は捨てる。

### 3.3 音声合成

1. `voicevox_synthesizer_create_audio_query` で音声クエリを作る。
2. クエリの `speedScale` / `pitchScale` / `intonationScale` / `volumeScale` を設定値で上書きする。
3. **分割して合成する**: クエリのアクセント句を、最初は 6 モーラ程度、以降は 20 モーラ程度(句読点などの間があればそこ)で区切り、区切りごとに `voicevox_synthesizer_synthesis` で WAV を作る。できたものから出力デバイスのサンプルレートにリサンプリングして出力リングへ書くので、最初の数モーラができた時点(約 0.35〜0.5 秒)で再生が始まり、残りは再生中に合成する(合成は実時間の約 1/3 の速さなので途切れない)。アクセントと抑揚は文全体から作った 1 つのクエリのものを使い、つなぎ目では前後の無音(`prePhonemeLength` / `postPhonemeLength`)を 0 にする。CPU のスレッド数(`voicevox_cpu_threads`)を変えても合成の速さはほぼ変わらなかった。
4. 再生待ちの音声は順番に再生する。「再生中止」で、待ちの文と再生中の音声を捨てる(世代番号で古いジョブを無効にする)。
5. 起動時とボイスを切り替えたときに 1 モーラだけ合成しておく(そのボイスの最初の合成はモデルの準備で約 1 秒余計にかかるため)。

### 3.3.1 内蔵の合成エンジン(フォルマント合成)

設定 `tts_engine = "formant"`(TUI の設定「合成エンジン」で「内蔵(フォルマント)」)で、vvc に組み込んだ Rust 製の規則合成で読み上げる(`src/formant.rs`)。軽くて機械的な「ゆっくり」風の声を目指して一から書いたもので、他の製品のコードやデータは使っていない。外部のライブラリやライセンスキーは要らない。翻訳して話すときは Kokoro のまま。

- **読みとアクセント**: VOICEVOX CORE の中の Open JTalk(`voicevox_open_jtalk_rc_analyze`)で、文をアクセント句(モーラの子音・母音、アクセント核、句の後の間、疑問文か)にする。音声モデルは読み込まない。
- **長さ**: 音素ごとの規則。1 モーラ約 0.13 秒、句末のモーラは 1.25 倍、読点の間は 0.22 秒。`voice.speed_scale` で割る。
- **音の高さ**: 東京式アクセントの型(1 型は頭高、0 型は 2 モーラ目から高い、n 型は n モーラ目まで高い)で各モーラの高さを決め、句ごとに少しずつ下げる(間でリセット)。文末は下げ、疑問文は上げる。`voice.intonation_scale` で高低の幅、`voice.pitch_scale` で全体の高さ(±0.15 で約 ±6 半音)を変える。
- **音**: 声帯音源(Rosenberg 型の声門波、ロボットはのこぎり波)と雑音を、4 つのフォルマント共振器の縦続接続に通す。摩擦音と破裂は並列の帯域フィルタで作る。パラメータは 1ms ごとに決めて前後に平滑化し、子音の調音位置(両唇・歯茎・軟口蓋・硬口蓋)から母音へフォルマントが移るようにする。22.05kHz で作り、出力デバイスのレートにリサンプリングする。音量は発話ごとにピークで正規化してから `voice.volume_scale` をかける。
- 声は 7 種(`y1` ゆっくり風(既定)、`f1` 女性1、`f2` 女性2(高め)、`m1` 男性1、`m2` 男性2(低め)、`c1` 子ども、`r1` ロボット)。TUI の設定「内蔵の声」で選ぶ。
- `y1` は AquesTalk1 の女性1 に雰囲気を寄せた声。評価版の出力を耳で聞くのと同じ程度の大まかな統計(声の高さ、話す速さ、帯域ごとのエネルギー)だけを測って合わせた。波形やパラメータを写したものではない。高めの声、約 15% 速い話速、ゆらぎ無し、強い高域減衰と 3.6kHz の帯域制限(電話程度の音質)、弱い摩擦音:

| | 長さ(5 文の平均) | F0 10/50/90% | エネルギー <1k / 1-3k / 3-4k / >4k Hz |
| --- | --- | --- | --- |
| AquesTalk1 f1(評価版) | 2.02 秒 | 235 / 270 / 334 Hz | 93% / 6% / 0.3% / 0.3% |
| 内蔵 y1 | 2.03 秒 | 217 / 261 / 313 Hz | 93% / 5% / 1.3% / 0.1% |
| 内蔵 f1 | 2.33 秒 | 187 / 218 / 255 Hz | 69% / 16% / 7.2% / 8.0% |
- 速さ: 6.8 秒の文の合成が 7〜23ms(Ryzen 7 5800H)。VOICEVOX CORE がまだ開かれていなければ、最初の 1 回は開くのに時間がかかる。
- `vvc --say TEXT --tts-engine formant [--wav out.wav]` で試せる。`vvc --tts-bench FILE` で、FILE の各行を VOICEVOX と内蔵エンジンで合成して時間を比べる。
- 以前あった AquesTalk1 エンジン(dlopen で読み込む方式)は削除した。設定の `tts_engine = "aquestalk"` は内蔵エンジンとして読む。

聞き取りやすさの確認として、合成した音声を whisper(kotoba-whisper)で文字起こしした例(声 f1):

| 文 | 文字起こし |
| --- | --- |
| ありがとうございます。 | ありがとうございます。 |
| 大丈夫です、すぐに行きます。 | 大丈夫です。すぐに行きます。 |
| 美味しいご飯を食べに行こう。 | おいしいごはんを食べに行こう |
| ちょっと待ってね。 | ちょっと待ってね |
| 銀行の前で十分後に会いましょう。 | 人工の前で10分後に会いましょう |
| 午後三時からでよろしいですか。 | どうぞサンジーからでよろしいですか |

文頭の「が行」、「ぎゅ」などの拗音、男性の声では軟口蓋音(か行・が行)が別の音に聞こえやすい。

### 3.3.2 Irodori-TTS

設定 `tts_engine = "irodori"`(TUI の「合成エンジン」で「Irodori-TTS」)で、Irodori-TTS(2.4.1)で読み上げる。発話全体を一度に合成し、出力デバイスのレートにリサンプリングして `voice.volume_scale` をかける。`voice` の話速・音高・抑揚の設定は効かない。翻訳して話すときは Kokoro のまま。

- 起動時と、エンジンやモデル、声の決め方を変えたときに、裏でワーカーを起動して 1 文合成しておく(初回はダウンロード)。
- 声の決め方は `irodori.voice`(TUI の「Irodoriの声」)で選ぶ。「説明文」(`description`)は `irodori.instruct`(TUI の「Irodori説明文」。Enter で文字入力欄が開き、Enter で決定、Esc で取り消し)の文から声を作る。「参照WAV」(`reference`)は `irodori.reference` の WAV の声をまねる。「参照WAV+説明文」(`both`)は参照の声のまま、話し方を説明文に寄せる。
- `irodori.mora_rate`(TUI の「Irodori話速」)は 1 秒あたりのモーラ数。モデルの長さ予測は文ごとにばらつく(v3 では 9〜16 モーラ/秒)ので、Open JTalk で数えたモーラ数と読点の数から各文の長さ(モーラ ÷ 話速 + 読点 × 0.25 秒 + 前後の無音 0.6 秒、0.5〜30 秒)を決め、リクエストの `seconds` で指定する。Open JTalk が使えないときは文字から見積もる(かな 1、漢字 2 モーラ)。0 でモデルの予測に任せるが、予測は短い文(「はい。」に 2 秒など)に長すぎる時間を割り当てることがあり、余った時間に関係のない声が入る。既定の 9.0 はモデルの予測の平均に近い。
- 参照音声は、一番大きい部分より 30 dB 以上小さい 0.2 秒を超える無音を 0.2 秒に縮めてから声ファイルにする。無音区間の背景雑音までまねて、生成音声の無音に雑音が乗るため。生成音声も、40 dB 以上小さい区間を先頭 0.03 秒・文中 0.3 秒・末尾 0.15 秒に縮める。
- `irodori.seed`(TUI の「Irodori声の種」、1〜9999)は初期ノイズの乱数の種。文ごとに同じ種でノイズを作り直すので、同じ種なら同じ文はいつも同じ声と抑揚になる。種を変えると別の話者になる。ただし話者は文の内容にも左右されるため、文が違えば同じ種でも声が多少変わる。
- `irodori.steps`(TUI の「Irodoriステップ」)はサンプリングの段数。0(既定)ではモデルごとの推奨(MF は 4、v4.1 は 16)。
- `vvc --say TEXT --tts-engine irodori [--wav out.wav]` で試せる。`VVCHANGER_DEBUG_IRODORI=1` で speech.cpp のログを標準エラー出力に出す。

### 3.4 ボイス

- 各モデルのメタデータから一覧を作り、`type == "talk"` のスタイルを「話者名 / スタイル名」として並べる。
- ボイスを変えると、次の合成から新しいスタイル ID が使われる。

### 3.5 翻訳して話す

`t` キー(または設定の「翻訳して話す」)でオンにする。オンのとき、認識した文(と文字入力の文)は次のように処理する。

1. `language`(既定 `ja`)から `translate.target`(既定 `en`)へ LLM で翻訳する。空になったら捨てる。
2. 訳文を Kokoro の英語ボイス(`foreign_tts.speaker`)で合成し、出力デバイスへ流す。
3. ログ欄に「認識」(原文)、「翻訳」、「再生」(訳文と英語ボイス名)が出る。

- `translate.target` が `language` と同じなら翻訳せず VOICEVOX で読む。`en` 以外にすると、合成できないのでエラーをログに出す。
- 再生中止とミュートは翻訳オフのときと同じように効く。

### 3.6 字幕(イヤホンの音の文字起こしと翻訳)

`e` キーで開始 / 停止する(変換の開始・停止とは独立)。`listen.enabled` がオンなら起動時に始まる。

1. PipeWire に capture ストリームを作り、`listen.source` の音を **16kHz モノラル f32**(変換は PipeWire が行う)で受け取る。
   - 空(既定): 既定の出力(シンク)の monitor。イヤホンで聞いている音すべて。
   - `monitor:<シンク名>`: そのシンクの monitor。通話アプリの出力先だけを聞くときなど。
   - それ以外: そのノード(入力デバイス)。例: スマホの受話音声をつないだ入力。
2. マイクと同じ VAD(設定値も共通)で発話区間を切り出す。
3. 多言語の whisper モデル(`listen.whisper_model`、既定は GPU 版 `large-v3-turbo-q5_0`、CPU 版 `small`)で、**言語を自動判定**しながら文字に起こす。マイク用と同じモデルなら同じものを共有する(1 つの作業領域を順番に使う)。kotoba-whisper は日本語専用なので字幕には向かない。
4. 判定した言語が `language` と違えば、LLM で `language` に翻訳する。
5. 字幕パネルに「時刻 [言語] 原文」と、翻訳があれば「→ 訳文」を出す。ログファイルにも書く。

開始時に、字幕用の whisper モデルと翻訳モデルを裏で読み込んでおく。

### 3.6.1 モニター出力(自分にも聞かせる)

出力デバイスを仮想マイク(Discord などに渡す `vc_out`)にすると、自分には合成した声が聞こえない。**モニター**(`monitor.enabled`、`o` キーまたは設定の「モニター」、既定でオフ)をオンにすると、同じ声をもう 1 つの出力(ヘッドホンなど)にも流す。

- PipeWire に直接つなぐ再生ストリーム(`src/monitor.rs`、pipewire-rs)。ノード名 `vvc-monitor`、アプリ名 `vvc monitor` なので、本来の出力(ALSA 経由、アプリ名 `vvc`)とは別のストリームとして扱われる。pavucontrol で本来の出力を `vc_out` へ移しても、モニターは動かない(WirePlumber はそれぞれの行き先を覚える)。
- 行き先は `monitor.target`(設定の「モニター出力先」)の PipeWire シンクのノード名。空なら既定の出力。
- 合成スレッドが本来の出力のリングに書くたびに、同じサンプルをモニター用のリング(60 秒)にも書く。モニター側があふれても待たずに捨てるので、本来の出力は遅れない。
- 音量は `monitor.volume`(設定の「モニター音量」、0〜2)。すぐに反映される。再生中止(`x`)はモニターも止める。
- オン / オフと行き先を変えると、変換中なら開き直す。開けないときはエラーをログに出し、モニターなしで続ける。

### 3.7 遅延の目安

発話の終わりから声が出るまで: `silence_ms`(既定 300ms、Space を押して話すときは離した後の 80ms)+ 認識時間 + 最初の部分の合成時間。再生のたびにログに「無音待ち 0.60 + 認識 0.80 + 合成 0.50 = 1.90 秒」のように内訳を出す。

実測(GPU 版、GTX 1650 Vulkan、kotoba-whisper、ずんだもん。VOICEVOX で作った 2〜7 秒の発話を仮想マイクに流した):

| | 無音待ち | 認識 | 合成 | 合計 |
| --- | --- | --- | --- | --- |
| 改善前 | 0.60 | 1.36〜1.50 | 0.55〜2.29 | 2.6〜4.4 秒 |
| 改善後 | 0.60 | 0.73〜0.89 | 0.44〜0.70 | **1.8〜2.1 秒** |

改善の内容:
- **whisper の窓を 15 秒に**(`whisper_short_window`、既定でオン): whisper のエンコーダは常に 30 秒分を処理する。`audio_ctx` で 15 秒(長い発話は発話 + 3 秒)に縮めると kotoba-whisper の認識が 1.1 秒 → 0.5 秒になる。発話の長さぎりぎり(1.0〜1.5 倍)まで縮めると語の繰り返しや欠落が出て、10 秒では「うん」が「プン!」になったが、15 秒では試した 16 文すべてで 30 秒と同じ結果(句読点の違いを除く)だった。字幕側(多言語の言語判定)は 30 秒のまま。
- **whisper が同じ区間を 2 回出したら 1 つにする**(4 文字以上の同じ文が続いたとき)。
- **VOICEVOX を分割して合成**し、最初の部分から再生する(3.3)。
- **ボイスの事前準備**(3.3)。

`silence_ms`(設定の「無音判定」)は既定 300ms(以前は 600ms)。テスト音声での合計は 600ms で 1.9〜2.1 秒、400ms で 1.4〜1.9 秒、200ms で 1.2〜1.7 秒。200ms では「はい、わかりました」が「、」で 2 つに分かれ、短い「はい」が最短発話より短くて捨てられることがあったので、間の 300ms にしている。息継ぎで文が切れるときは上げる。

既定のモデルはビルドで変わる。GPU 版(CUDA / Vulkan)は日本語の精度が高い `kotoba-whisper-v2.0-q5_0`、CPU 版は `small`(kotoba-whisper は CPU では 3.5 秒の音声に約 12 秒かかるため)。設定ファイルで `whisper_model` を書けばどちらでも上書きできる。

kotoba-whisper の出力には句読点が付かない(文の区切りは空白になる)。VOICEVOX はそのまま読み上げられる。

翻訳(PLaMo 3 Translate 2B Q4_K_M、1 文の平均。読み込み・準備の後。他のモデルは 5.2 の比較を参照):

| 実行場所 | 時間 |
| --- | --- |
| CPU(16 スレッド) | 0.9 秒 |
| Vulkan(GTX 1650、`VK_ICD_FILENAMES` で NVIDIA を選択) | **0.34 秒** |

Kokoro: 3.65 秒の英語を CPU で約 1.2 秒(初回の読み込みは約 0.9 秒)。

翻訳して話すときの遅延は、発話の終わりから `silence_ms` + 認識 + 翻訳 + Kokoro。GPU 版でおよそ 2.5〜4 秒。

## 4. TUI

### 4.1 画面

```
 vvc  ● 変換中  VOICEVOX ✓  whisper ✓  翻訳→en ✓  ボイス: Bella (US, female)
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
╭ 認識した発言 待機 ─────────────────────────────────────────────────────────────────╮
│23:51:25 明日の打ち合わせは午後三時からでよろしいですか ♪                           │
│         → Would you be available to meet tomorrow from 3:00 PM?                    │
╰────────────────────────────────────────────────────────────────────────────────────╯
╭ 字幕 (e) ● 既定の出力 待機 ───────────────────────────────────────────────────────╮
│03:18:20 [en] Hi, thanks for joining the call. Can you hear me clearly?            │
│         → こんにちは、お電話ありがとうございます。こちらは聞こえていますでしょうか？│
│03:18:23 [ja] こんにちは。今日はよろしくお願いします。                              │
╰────────────────────────────────────────────────────────────────────────────────────╯
╭ ログ ──────────────────────────────────────────────────────────────────────────────╮
│23:51:25 認識   明日の打ち合わせは午後三時からでよろしいですか                      │
│23:51:27 翻訳   Would you be available to meet tomorrow from 3:00 PM?               │
│23:51:28 再生   Would you be available to meet tomorrow from 3:00 PM?  (Bella (US, …│
╰────────────────────────────────────────────────────────────────────────────────────╯
╭ 文字入力 (i) ──────────────────────────────────────────────────────────────────────╮
│i を押すと文字を入力して読み上げられます                                            │
╰────────────────────────────────────────────────────────────────────────────────────╯
 p:開始/停止 Space:押して話す Tab:移動 Enter:決定 ←→:調整 i:文字入力 t:翻訳 e:字幕 x:再生中止 m:ミュート ?:ヘルプ q:終了
```

- ヘッダーのエンジン表示: `…` 読み込み中、`✓` 使用可能、`✗` 失敗(理由はログ欄)。翻訳がオンのときは「翻訳→en」と英語ボイスを出す。
- 上半分は左のメニュー(1 音の分布 / 2 入力デバイス / 3 出力デバイス / 4 ボイス / 5 設定)と、選んだページの 2 つに分かれる。起動時は「音の分布」。
- 「音の分布」ページ: 上に入力(マイク)、下に出力(読み上げる声)の**いまの周波数分布**(スペクトル)を同じ形で並べる。出力は出力デバイスのコールバックで実際に再生した音を記録する(音声スレッドを止めないよう、UI が使用中の回は記録を飛ばす)。タイトルに入力は発話中・待機、出力は再生中・無音を出す。直近 4096 サンプル(48kHz で 85ms、1 ビン 11.7Hz)を Hann 窓 + FFT(`rustfft`)にかけ、80Hz〜8kHz を対数間隔の **256 帯域**に分けて、帯域ごとの強さ(-80〜-10 dBFS)を ratatui の `Canvas` に**点字の点**(1 文字に横 2 × 縦 4 点)で描く。横幅 120 文字なら 1 点の列が 1 帯域になる。1 ビンより狭い低い帯域は、前後のビンの間を補間する。高さで緑 → 黄 → 赤に色を変え、ピークは白い点で示す。棒はすぐ上がってなめらかに下がり、ピークはさらにゆっくり下がる。下に周波数の目盛り(100 / 200 / 500 / 1k / 2k / 4k / 7kHz)。声は主に 100Hz〜4kHz に出る。
- 「認識した発言」パネル(レベルの下、常に表示): 自分の声を文字にしたものと文字入力した文(`[入力]` 付き)を新しいものが下になるように出す。翻訳して話すときは次の行に `→ 英訳`、読み上げが始まったら `♪` を付ける。タイトルに発話中かどうかと処理待ちの数を出す。
- 字幕パネルは字幕を動かしている間(または字幕が 1 つでもある間)だけ出る。新しいものが下。タイトルに入力元と発話中かどうかを出す。
- デバイスは ALSA で同じ名前のものが多いので、**デバイス ID を先頭に**、名前を灰色で後ろに出す。
- 既定値から変えた設定値は黄色で表示する。

### 4.2 キー操作

| キー | 動作 |
| --- | --- |
| `p` | 変換の開始 / 停止(オーディオストリームを開く / 閉じる) |
| `Space` | 押している間に話す(「話し方」が「Spaceを押して話す」のとき。3.1) |
| `↑` `↓` / `k` `j` | メニューでページを選ぶ / ページ内のカーソル移動(`PageUp` `PageDown` も可) |
| `Enter` / `→` (メニュー) | 選んだページに入る |
| `Esc` / `Tab` / `←`(設定以外) | メニューに戻る |
| `1`〜`5` | ページへ直接移動(1 = 音の分布) |
| `Enter` | 入力・出力デバイスを選ぶ / ボイスを選ぶ / 設定値を 1 段上げる |
| `←` `→` / `h` `l` | 設定値を変える(`Shift` 付き、または `H` `L` で 10 倍) |
| `Del` / `d` | 選んでいる設定値を既定値に戻す |
| `i` / `/` | 文字入力モード(`Enter` で読み上げ、続けて入力できる。`Esc` で抜ける) |
| `x` | 再生中止(再生待ちも捨てる) |
| `m` | ミュート切り替え(認識はするが読み上げない) |
| `c` | safeモードの切り替え(3.2) |
| `o` | モニター出力の切り替え(3.6.1) |
| `Space`(safeモードで確認待ちのとき) | 短く押すと読み上げる / 長押しで録り直す(待ちの文は破棄) |
| `t` | 翻訳して話すのオン / オフ |
| `e` | 字幕の開始 / 停止 |
| `r` | デバイス一覧を読み直す。whisper・翻訳モデルの読み込みに失敗していたら再試行する |
| `s` | 設定を保存 |
| `?` | ヘルプの表示(何かキーで閉じる) |
| `q` / `Ctrl+C` | 終了(設定は自動保存) |

変換中にデバイスを変えると、ストリームを開き直す。文字入力からの読み上げは変換中のみ(出力ストリームが必要なため)。

### 4.3 設定項目

| 項目 | キー | 範囲 | 刻み | 既定値 |
| --- | --- | --- | --- | --- |
| 話速 | `voice.speed_scale` | 0.50〜2.00 | 0.05 | 1.00 |
| 音高 | `voice.pitch_scale` | -0.15〜+0.15 | 0.01 | 0.00 |
| 抑揚 | `voice.intonation_scale` | 0.00〜2.00 | 0.05 | 1.00 |
| 音量 | `voice.volume_scale` | 0.00〜2.00 | 0.05 | 1.00 |
| 話し方 | `vad.push_to_talk` | Spaceを押して話す / 自動判定 | — | Spaceを押して話す |
| モニター | `monitor.enabled` | 自分にも聞かせる / オフ | — | オフ |
| モニター音量 | `monitor.volume` | 0.00〜2.00 | 0.05 | 1.00 |
| safeモード | `safe_mode` | 確認してから読む / オフ | — | オフ |
| VAD しきい値 | `vad.threshold_db` | -70〜-10 dB | 1 | -40 dB(自動調整中は下限) |
| 自動しきい値 | `vad.auto_threshold` | オン / オフ | — | オン |
| 雑音との差 | `vad.noise_margin_db` | 3〜30 dB | 1 | 10 dB |
| AI発話判定 | `vad.ai_check` | オン / オフ | — | オン |
| 無音判定 | `vad.silence_ms` | 200〜2000 ms | 50 | 300 ms |
| 最短発話 | `vad.min_speech_ms` | 100〜1000 ms | 50 | 250 ms |
| 最長発話 | `vad.max_utterance_s` | 3〜30 s | 1 | 15 s |
| 合成エンジン | `tts_engine` | VOICEVOX / 内蔵(フォルマント) / Irodori-TTS | — | VOICEVOX |
| Irodoriモデル | `irodori.model` | v4.1 MF(速い) / v4.1(丁寧) | — | v4.1 MF |
| Irodoriの声 | `irodori.voice` | 説明文 / 参照WAV / 参照WAV+説明文 | — | 説明文 |
| Irodori話速 | `irodori.mora_rate` | 0(モデル任せ)〜15 モーラ/秒 | 0.5 | 9.0 |
| Irodori声の種 | `irodori.seed` | 1〜9999 | 1 | 1 |
| Irodoriステップ | `irodori.steps` | 0(既定)〜40 | 1 | 既定 |
| Irodori説明文 | `irodori.instruct` | 文字列(Enter で編集) | — | 若い女性の声。明るく、… |
| モニター出力先 | `monitor.target` | PipeWire のシンク名(Enter で編集) | — | 空(既定の出力) |
| 翻訳して話す | `translate.enabled` | オン / オフ | — | オフ |
| 英語ボイス | `foreign_tts.speaker` | Kokoro の 11 声 | 1 | Bella (US, female) |

## 5. 設定ファイル

`$XDG_CONFIG_HOME/vvchanger/config.toml`(通常 `~/.config/vvchanger/config.toml`)。無ければ既定値で起動し、終了時に書き出す。書かれていない項目は既定値になる。

```toml
input_device = "alsa:pipewire"      # 省略時はシステムの既定デバイス
output_device = "alsa:pipewire"
# voicevox_core_dir = "/path/to/voicevox_core"            # 省略時は $VVCHANGER_VOICEVOX_CORE
# open_jtalk_dict = "/path/to/open_jtalk_dic_utf_8-1.11"   # 省略時は $VVCHANGER_OPEN_JTALK_DICT
voicevox_cpu_threads = 0            # 0 = ライブラリの既定
whisper_model = "small"             # モデル名、または .bin ファイルのパス(既定: CPU 版は small、GPU 版は kotoba-whisper-v2.0-q5_0)
                                    # 既定のままなら保存時に書き出さない(ビルドの既定に従う)
whisper_threads = 0                 # 0 = 自動
whisper_short_window = true         # 認識の窓を 15 秒にして約 2 倍速くする
tts_engine = "voicevox"             # "voicevox"、"formant"(3.3.1)または "irodori"(3.3.2)
safe_mode = false                   # 認識した文を Enter で確認してから読み上げる(Delete で破棄)
whisper_use_gpu = true              # GPU 版のとき GPU を使う
whisper_gpu_device = 0              # GPU が複数あるときの番号
whisper_flash_attn = true           # 既定: GPU 版はオン、CPU 版はオフ(CPU では遅くなる)
language = "ja"
style_id = 3
ignore_phrases = ["ご視聴ありがとうございました", "チャンネル登録をお願いします"]

[formant]
voice = "y1"                        # 内蔵合成の声: y1 f1 f2 m1 m2 c1 r1(3.3.1)

[irodori]
# speech = "/path/to/speech"         # speech.cpp のプログラム。省略時は $VVCHANGER_SPEECH、無ければ PATH の speech
model = "v4.1-mf"                   # "v4.1-mf"、"v4.1"、または speech.cpp のモデル名か .gguf のパス
voice = "description"               # "description"(説明文)、"reference"(参照WAV)、"both"
instruct = "若い女性の声。明るく、はっきりと自然に話している。"   # 声と話し方の説明
# reference = "/path/to/voice.wav"   # この声に似せる(120 秒まで、使う権利のある声だけ)
mora_rate = 9.0                     # 1 秒あたりのモーラ数。0 = モデルの予測
steps = 0                           # サンプリングの段数。0 = モデルごとの推奨
seed = 1                            # 同じ種なら同じ文は同じ音声
use_gpu = true
device = ""                         # speech.cpp のデバイス名("Vulkan0" など)。空 = 自動
vulkan_icd = "auto"                 # 子プロセスに渡す Vulkan ICD。"auto" = NVIDIA のがあれば、"" = 渡さない
threads = 0

[voice]
speed_scale = 1.0
pitch_scale = 0.0
intonation_scale = 1.0
volume_scale = 1.0

[vad]
threshold_db = -40.0                # 自動調整中は下限
auto_threshold = true               # しきい値を雑音に合わせて上げる
noise_margin_db = 10.0              # 雑音からどれだけ上をしきい値にするか
ai_check = true                     # Silero VAD で声が無い区間を捨てる
silence_ms = 300
min_speech_ms = 250
max_utterance_s = 15.0
push_to_talk = true                 # Space を押している間を発話にする(false = 音量で自動判定)

[translate]
enabled = false                     # 自分の声を翻訳して英語で読み上げる(t キー)
target = "en"
model = "plamo-3-translate-2b-q4_k_m"   # 名前、hf:<owner>/<repo>/<file>.gguf、または .gguf のパス
# llama_cpp_dir = "/path/to/llama.cpp"  # 省略時は $VVCHANGER_LLAMA_CPP
gpu_layers = 99                     # GPU 版の llama.cpp のとき GPU に載せる層の数
threads = 0                         # 0 = 自動

[foreign_tts]
# sherpa_onnx_dir = "/path/to/sherpa-onnx"   # 省略時は $VVCHANGER_SHERPA_ONNX
# kokoro_dir = "/path/to/kokoro-en-v0_19"   # 省略時は $VVCHANGER_KOKORO
speaker = 1                         # Kokoro のボイス番号(1 = Bella)
threads = 0

[listen]
enabled = false                     # 起動時に字幕を始める(e キー)
source = ""                         # "" = 既定の出力 / "monitor:<シンク名>" / 入力ノード名
whisper_model = "small"             # 多言語モデル(既定: CPU 版は small、GPU 版は large-v3-turbo-q5_0)

[monitor]
enabled = false                     # 合成した声を自分の出力にも流す(o キー)
target = ""                         # PipeWire のシンク名。"" = 既定の出力
volume = 1.0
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

### 5.2 翻訳モデル

名前で書くと、初回に Hugging Face から `~/.cache/vvchanger/models/<名前>.gguf` へダウンロードする。

| 名前 | 取得元 | サイズ | 目安 |
| --- | --- | --- | --- |
| `translategemma-4b-it-q4_k_m` | `mradermacher/translategemma-4b-it-GGUF` | 2.5GB | Google の翻訳専用モデル(Gemma 3 ベース、55 言語、任意の方向)。GPU 向け |
| `translategemma-4b-it-<量子化>` | 同上 | | `q8_0`、`q5_k_m` など |
| `lfm2-350m-enjp-mt-q5_k_m` | `LiquidAI/LFM2-350M-ENJP-MT-GGUF` | 260MB | 日本語⇔英語専用。CPU でも速い。短い挨拶などは不安定 |
| `plamo-3-translate-2b-q4_k_m`(既定) | `pfnet/plamo-3-translate-2b-GGUF` | 1.8GB | PFN の翻訳専用モデル(53 言語)。下の比較で品質・速度とも最良。PLaMo Community License(個人・非商用は無償、商用は要登録) |
| `hy-mt2-1.8b-q4_k_m` / `hy-mt1.5-1.8b-q4_k_m` / `hy-mt1.5-7b-q4_k_m` | `tencent/Hy-MT2-1.8B-GGUF` など | 1.1GB / 1.1GB / 4.6GB | Tencent の翻訳専用モデル(33 言語)。中国語に強い |
| `hf:<owner>/<repo>/<file>.gguf` | 指定どおり | | 任意の GGUF。上の表に無いモデルは「それ以外」のプロンプトになる |

#### 比較(2026-12、GTX 1650 / 16 スレッド CPU、Q4_K_M、貪欲デコード)

通話・ゲームを想定した 26 文(日→英 10、英→日 10、中→日 3、韓→日 3)を `vvc --translate-bench` で翻訳し、自作の参照訳との chrF と 1 文の平均時間を測った。参照訳が 1 つだけなので chrF は目安(訳し方の好みで上下する)。

| モデル | 日→英 | 英→日 | 中→日 | 韓→日 | Vulkan | CPU | VRAM |
| --- | --- | --- | --- | --- | --- | --- | --- |
| PLaMo 3 Translate 2B | **68** | **50** | 54 | **78** | 0.34s | 0.88s | 1.9GB |
| HY-MT1.5 7B | 60 | 45 | 55 | 67 | 3.2s(16 層) | 4.5s | 2.7GB(一部) |
| Qwen3-4B-Instruct-2507 | 61 | 40 | 49 | 49 | 0.69s | 2.4s | 3.0GB |
| TranslateGemma 4B | 56 | 29 | 36 | 50 | 0.79s | 3.4s | 3.2GB |
| Hy-MT2 1.8B | 48 | 41 | 51 | 42 | 0.40s | 1.1s | 1.5GB |
| HY-MT1.5 1.8B | 48 | 42 | **64** | 43 | 0.44s | 1.1s | 1.5GB |
| LFM2-350M-ENJP-MT | 55 | 36 | × | × | 0.11s | 0.73s | 0.4GB |

- PLaMo は口語の訳(「聞こえてる？」「左後ろに誰かいるよ！」)が自然で、誤訳がほぼ無かった。
- TranslateGemma は丁寧すぎる訳と誤訳(「アクションアイテム」→「取り締まるべき事項」など)が目立つ。
- Qwen3 は英語が混ざる(「earlier にマイクが…」)ことがある。
- LFM2 は日英専用なので中国語・韓国語は訳せない。

### 5.3 環境変数

| 変数 | 内容 |
| --- | --- |
| `VVCHANGER_VOICEVOX_CORE` | VOICEVOX CORE のディレクトリ(設定ファイルが優先) |
| `VVCHANGER_OPEN_JTALK_DICT` | Open JTalk 辞書のディレクトリ(設定ファイルが優先) |
| `VVCHANGER_LLAMA_CPP` | llama.cpp のディレクトリ(`lib/libllama.so`)。設定ファイルが優先 |
| `VVCHANGER_SHERPA_ONNX` | sherpa-onnx のディレクトリ(`lib/libsherpa-onnx-c-api.so`)。設定ファイルが優先 |
| `VVCHANGER_KOKORO` | Kokoro のモデルのディレクトリ。設定ファイルが優先 |
| `VVCHANGER_SPEECH` | speech.cpp の `speech` プログラム。設定ファイルが優先 |
| `VVCHANGER_DEBUG_IRODORI` | 設定すると speech.cpp(Irodori)のログを標準エラー出力に出す |
| `VVCHANGER_LLAMA_INCLUDE` / `VVCHANGER_SHERPA_INCLUDE` | ビルド時: `llama.h` / `sherpa-onnx/c-api/c-api.h` のあるディレクトリ(構造体の生成に使う) |
| `VVCHANGER_DUMP_DIR` | 指定すると、whisper に渡した発話を WAV で保存する(デバッグ用) |
| `GGML_*` | ビルド時に whisper.cpp の CMake 設定として渡される |

### 5.4 ログ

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
  --say-en <TEXT> [--wav <PATH>]  英語のボイス(Kokoro)で合成だけ行う(動作確認用)
  --transcribe <WAV>          TUI を出さずに WAV ファイルを文字に起こす(動作確認用)
  --translate <TEXT> [--from <LANG>] [--to <LANG>]
                              TUI を出さずに翻訳だけ行う(既定: language → translate.target)
  --translate-model <NAME|PATH>  翻訳モデル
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
| `packages.<system>.vvchanger` | `vvc` 本体(whisper.cpp 組み込み。VOICEVOX CORE・llama.cpp・sherpa-onnx は含まない) |
| `packages.<system>.vvchanger-full`(= `default`) | VOICEVOX CORE、Open JTalk 辞書、llama.cpp(CPU)、sherpa-onnx、Kokoro、speech.cpp の場所を設定したラッパー付き |
| `packages.<system>.vvchanger-cuda` | whisper と llama.cpp(`llama-cpp-cuda`)を NVIDIA GPU(CUDA)で動かす版 |
| `packages.<system>.vvchanger-vulkan` | whisper と llama.cpp(`llama-cpp-vulkan`)を Vulkan で動かす版(NVIDIA / AMD / Intel) |
| `packages.<system>.kokoro-en` | Kokoro-82M v0.19(英語)の sherpa-onnx 用モデル |
| `packages.<system>.speech-cpp` / `speech-cpp-vulkan` | Irodori-TTS を動かす speech.cpp(2.4.1)。CPU 版の vvc は CPU 版、CUDA 版と Vulkan 版の vvc は Vulkan 版を使う |
| `packages.<system>.vvchanger-cuda-unwrapped` / `vvchanger-vulkan-unwrapped` | 上の 2 つの VOICEVOX CORE 無し版 |
| `packages.<system>.open-jtalk-dict` | Open JTalk 辞書 1.11 |
| `apps.<system>.default` / `cuda` / `vulkan` | `nix run .`、`nix run .#cuda`、`nix run .#vulkan` で起動 |
| `devShells.<system>.default` | Rust ツールチェーン、`pkg-config`、`alsa-lib`、`pipewire`、`cmake`、libclang。VOICEVOX CORE・llama.cpp・sherpa-onnx・Kokoro・ggml の環境変数も設定済み |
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

- `cargo test`: VAD、リサンプリング、WAV、設定ファイル、whisper の結果の整形、VOICEVOX のクエリ書き換えとメタデータ解析、VOICEVOX CORE のディレクトリ解決、翻訳のプロンプトとモデルの URL、字幕の翻訳判定など。Nix のビルドでも実行される。
- `vvc --say` / `vvc --say-en` / `vvc --transcribe` / `vvc --translate` で合成・認識・翻訳を個別に確認できる。
- 字幕の結合テスト(手動): null sink(`pactl load-module module-null-sink sink_name=vvc_test_out`)を作り、`listen.source = "monitor:vvc_test_out"` で字幕を始め、`paplay -d vvc_test_out en.wav` で英語の音声を流す。
- 結合テスト(手動): PipeWire の null sink を作り、その monitor を vvc の入力につなぎ、合成音声を `paplay` で流す。`VVCHANGER_DUMP_DIR` で whisper に渡した音声を確認できる。

## 10. 今後の拡張候補

- 実行時に CPU を判定して SIMD の種類を選ぶ(今は x86-64-v3 固定)
- sherpa-onnx などの逐次認識エンジンへの切り替え(話している途中から認識して遅延を減らす)
- VOICEVOX のユーザー辞書の編集
- PipeWire ネイティブ(`pipewire-rs`)での入出力とノード名指定
- GPU 版 ONNX Runtime での VOICEVOX 合成
- 英語以外の読み上げ(Kokoro の多言語版や Piper の各言語のボイス。sherpa-onnx の同じ API で動く)
- 字幕の翻訳の読み上げ(イヤホンへ)
- 文の途中で言語が変わる発話への対応(今は発話ごとに 1 つの言語として判定する)
