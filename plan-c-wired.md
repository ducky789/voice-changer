# 案C 詳細:NixOS + NVIDIA GPU + 有線接続でスマホの通話をAI変換する

[phone-call-setup.md](phone-call-setup.md) の案C(有線接続)を具体化したもの。
目標:スマホの通常の電話(キャリアの番号)で、相手に **AIで変換した中性的な声だけ** を届ける。

> 注意:ここにある設定やケーブル構成は未検証の設計案。PipeWire / WirePlumber や w-okada voice-changer のバージョンによって、項目名や挙動が違うことがある。必ず「7. テスト手順」で確認してから使うこと。

---

## 1. 全体構成

元の声がハードウェアの段階で混ざらないように、**物理マイク用のデバイス** と **スマホ接続用のデバイス** を別々にするのが要点。

```
┌──────────── NixOS PC ─────────────────────────────────────────────┐
│                                                                    │
│ [USBマイク] ──→ w-okada (RVC, CUDA) ──→ vc_out ──→ vc_mic          │
│  (デバイス①)                                         │             │
│                                                       ├─→ to_phone ─┼─→ [USBサウンドアダプタ②] 出力(緑)
│                                                       │             │        │
│                                                       └─(任意)→ ヘッドホン  │    アッテネーター
│                                                                    │        │
│ ヘッドホン ←── from_phone ←──────────────────────────────────────┼── [USBサウンドアダプタ②] 入力(桃)
└────────────────────────────────────────────────────────────────────┘        │        ↑
                                                                              ↓        │
                                                     [4極→3極 分岐ケーブル] マイク(桃)  ヘッドホン(緑)
                                                                              │
                                                                     [スマホ 4極ジャック / USB-C変換]
```

| デバイス | 役割 | 元の声 |
|---|---|---|
| ① USBマイク(またはオーディオインターフェース) | 自分の声を拾う。**w-okada にだけ** つなぐ | あり |
| ② USBサウンドアダプタ(マイク入力とヘッドホン出力が別端子のもの) | スマホ専用の送話・受話経路 | **なし**(変換後の声だけ) |

1台のオーディオインターフェースで兼用しないのは、**ダイレクトモニター(ハードウェアミックス)** をオンにすると、物理マイクの音が出力に混ざってスマホへ流れてしまうため。

---

## 2. 用意するもの

| 品目 | 目安 | 備考 |
|---|---|---|
| USBマイク | 手持ちの物でよい | ヘッドセット型ならスマホの音も聞きやすい |
| USBサウンドアダプタ | 1,000円前後 | ピンク(マイク)と緑(ヘッドホン)の 3.5mm 端子が別々にあるもの |
| 4極(CTIA)→3極×2 分岐ケーブル | 数百円〜 | 「PC用ヘッドセットをスマホで使う」向けの、**オス4極 → メス2本(マイク・ヘッドホン)** のもの |
| アッテネーター(減衰器) | -20〜-30dB | 既製の減衰ケーブルか、下記の自作回路 |
| 3.5mm オス-オス ケーブル ×2 | | 送話用と受話用 |
| USB-C → 3.5mm 変換(スマホにイヤホンジャックがない場合) | | **ヘッドセットマイクに対応した DAC 内蔵のもの**(Apple 純正の USB-C → 3.5mm 変換など)。アナログパススルーの安価品は使えないことがある |
| グラウンドループアイソレーター(任意) | | 「ブーン」というハムノイズが出る場合に、受話・送話の経路へ入れる |
| 密閉型ヘッドホン | | スピーカーは不可(相手の声がマイクに回り込み、エコーになる) |

### アッテネーターの自作例(参考)

PCのヘッドホン出力(数百mV)は、スマホのマイク入力(数mV〜数十mV)には大きすぎる。またスマホのマイク端子にはバイアス電圧がかかっているため、直流をカットするコンデンサも入れる。

```
PC 出力(緑・Tip) ──┤├── 22kΩ ──┬──→ スマホ側 マイク(桃・Tip)
                    10µF          │
                                 2.2kΩ
                                  │
PC 出力 GND(Sleeve) ─────────────┴──→ スマホ側 GND(Sleeve)
```

- 減衰量は約 -21dB。足りない分は PipeWire 側の音量で調整する。
- 2.2kΩ は、スマホに「マイク付きヘッドセット」として認識させるためのもの。抵抗が小さすぎる(数百Ω以下)と、マイクなしのイヤホンやボタン押下と誤認されることがある。
- 自作に不安があれば、既製の減衰ケーブル(-20〜-30dB)を使う。

---

## 3. NixOS 設定

### 3.1 NVIDIA ドライバ

```nix
# configuration.nix の一部
{ config, pkgs, ... }:
{
  services.xserver.videoDrivers = [ "nvidia" ];
  hardware.graphics.enable = true;
  hardware.nvidia = {
    modesetting.enable = true;
    open = true;   # RTX 20 シリーズ (Turing) 以降なら true、それより古い GPU は false
    package = config.boot.kernelPackages.nvidiaPackages.stable;
  };
}
```

適用したら `nvidia-smi` で GPU が見えることを確認する。

### 3.2 w-okada を動かす環境(nix-ld)

w-okada voice-changer の Linux 版(CUDA 版)は、ビルド済みのバイナリとして配布されている。NixOS で動かすには nix-ld を使う。

```nix
{
  programs.nix-ld = {
    enable = true;
    libraries = with pkgs; [
      stdenv.cc.cc.lib
      zlib
      glib
      libGL
      alsa-lib
      libpulseaudio
      portaudio
      xorg.libX11
      config.hardware.nvidia.package   # libcuda.so
    ];
  };

  environment.systemPackages = with pkgs; [
    chromium   # w-okada の Web UI 用
    qpwgraph   # 配線を確認・固定する
    pavucontrol
  ];
}
```

起動手順:

1. GitHub の w-okada/voice-changer のリリースページから、**Linux 用 CUDA 版** をダウンロードする(ファイル名や配布形式はバージョンごとに確認すること)。
2. 専用ディレクトリに展開して、起動スクリプトを実行する。
   ```bash
   mkdir -p ~/apps/vcclient && cd ~/apps/vcclient
   # 展開したら付属の起動スクリプトを実行
   LD_LIBRARY_PATH=/run/opengl-driver/lib ./start_http.sh   # スクリプト名はリリースに合わせる
   ```
3. ブラウザで表示された URL(例:`http://localhost:18888`)を開く。

> nix-ld で動かない場合の代替:`buildFHSEnv` で FHS 環境を作るか、Podman + `hardware.nvidia-container-toolkit.enable = true;`(`--device nvidia.com/gpu=all`)のコンテナで動かす。コンテナの場合は、音声の入出力をブラウザ側(クライアントデバイスモード)で行うのが簡単だが、そのぶん遅延は増える。

### 3.3 PipeWire:仮想デバイスとスマホ用の配線

`<...>` の部分は、`wpctl status` と `wpctl inspect <ID>` で調べた `node.name` に置き換える。

```nix
{
  security.rtkit.enable = true;
  services.pulseaudio.enable = false;
  services.pipewire = {
    enable = true;
    alsa.enable = true;
    pulse.enable = true;
    jack.enable = true;

    extraConfig.pipewire."90-voicechanger" = {
      "context.modules" = [
        # w-okada の出力先 (vc_out) → 仮想マイク (vc_mic)
        {
          name = "libpipewire-module-loopback";
          args = {
            "node.description" = "VoiceChanger";
            "capture.props" = {
              "node.name" = "vc_out";
              "node.description" = "VC Out";
              "media.class" = "Audio/Sink";
              "audio.position" = [ "MONO" ];
            };
            "playback.props" = {
              "node.name" = "vc_mic";
              "node.description" = "VC Mic";
              "media.class" = "Audio/Source";
              "audio.position" = [ "MONO" ];
            };
          };
        }

        # 送話:vc_mic → USBサウンドアダプタ②の出力(→ スマホのマイク)
        {
          name = "libpipewire-module-loopback";
          args = {
            "node.description" = "To Phone";
            "capture.props" = {
              "node.name" = "to_phone_in";
              "target.object" = "vc_mic";
              "audio.position" = [ "MONO" ];
              "node.dont-fallback" = true;   # vc_mic が見つからなくても、物理マイクに代わりにつながない
              "node.passive" = true;
            };
            "playback.props" = {
              "node.name" = "to_phone_out";
              "target.object" = "<adapter2_sink_node_name>";   # 例: alsa_output.usb-XXXX.analog-stereo
              "audio.position" = [ "FL" "FR" ];
              "node.dont-fallback" = true;
            };
          };
        }

        # 受話:USBサウンドアダプタ②の入力(← スマホのヘッドホン出力)→ ヘッドホン
        {
          name = "libpipewire-module-loopback";
          args = {
            "node.description" = "From Phone";
            "capture.props" = {
              "node.name" = "from_phone_in";
              "target.object" = "<adapter2_source_node_name>";   # 例: alsa_input.usb-XXXX.mono-fallback
              "node.dont-fallback" = true;
            };
            "playback.props" = {
              "node.name" = "from_phone_out";
              "target.object" = "<headphone_sink_node_name>";
            };
          };
        }
      ];
    };

    # USBサウンドアダプタ②がデフォルトのデバイスに選ばれないようにする(他のアプリの音がスマホへ流れるのを防ぐ)
    wireplumber.extraConfig."90-phone-adapter" = {
      "monitor.alsa.rules" = [
        {
          matches = [
            { "node.name" = "<adapter2_sink_node_name>"; }
            { "node.name" = "<adapter2_source_node_name>"; }
          ];
          actions.update-props = {
            "priority.session" = 0;
            "priority.driver" = 0;
          };
        }
      ];
    };
  };
}
```

設定のあとに、次のコマンドを実行する。

```bash
sudo nixos-rebuild switch
systemctl --user restart pipewire wireplumber
wpctl set-default <vc_mic の ID>   # 他のアプリの既定のマイクも変換後の声にする
```

### 3.4(任意)ノイズ抑制

w-okada に入る前にノイズを取り除くと、変換の質が上がる。`pkgs.rnnoise-plugin` を PipeWire の filter-chain に挟み、w-okada の入力をそのフィルタの出力にする。

---

## 4. w-okada の設定

| 項目 | 推奨値 | 備考 |
|---|---|---|
| 音声デバイスのモード | **サーバーデバイスモード** | ブラウザを経由しないぶん遅延が小さい |
| 入力 | ① USBマイク | **ここだけ** に物理マイクを指定する |
| 出力 | `VC Out` | |
| モデル | RVC v2(中性的な声のモデル) | ライセンス上利用が許可されたもの |
| f0 検出 | `rmvpe` | 精度が高い(GPU 前提) |
| ピッチ | 男性の声が元なら +3〜+6、女性の声が元なら -2〜-4 | 実際に聞きながら調整する |
| index ratio | 0.5〜0.75 | 高いほど元の声らしさが減るが、滑舌が崩れやすい |
| GPU | 0(CUDA) | |
| chunk | 小さくするほど遅延が減る。音が途切れたら上げる | 通話では遅延を優先する |
| passthrough | **オフ** | |

通話では相手の声はモノラル・狭帯域(電話品質)になる。PCで録音して満足できる音質でも、電話を通すと高域が削られるので、最終的な調整は実際の通話で行う。

---

## 5. スマホ側の設定

- **Bluetooth をオフ**にする(イヤホンなどへ通話がルーティングされるのを防ぐ)。
- 分岐ケーブルを挿したら、スマホが「マイク付きヘッドセット」として認識していることを確認する(Android では通知やステータスバーにアイコンが出ることが多い)。
- 通話中に **スマホ本体のマイクを指で軽くたたいて**、相手に音が届かないことを確認する。
- 長時間通話するなら、充電と音声出力を同時にできる USB-C 分岐アダプタ(PD 対応)を使うか、事前に充電しておく。
- 通話の音量を最大近くにして、PC側の受話音量で調整すると、ノイズの比率が小さくなる。

---

## 6. レベル合わせ

1. PipeWire の `to_phone_out` の音量を 30% くらいから始める(pavucontrol で調整)。
2. スマホのボイスレコーダーアプリで、ヘッドセットマイク(=PCから送った音)を録音する。
3. 大声で話しても音が割れず、普通に話して十分な音量になるまで、`to_phone_out` の音量とアッテネーターを調整する。
4. 受話側(`from_phone_in`)も、音が割れない範囲で調整する。

---

## 7. テスト手順(元の声が漏れていないかの確認)

### 7.1 配線の確認

```bash
# 物理マイクのノードから出ている線を一覧表示する
pw-link -l | rg -A5 '<physical_mic_node_name>'
```

物理マイクの出力が、**w-okada の入力だけ** につながっていることを確認する。qpwgraph でも目視で確認し、パッチベイ機能で配線を固定しておく。

### 7.2 フェイルセーフの確認

- w-okada を停止すると、スマホへの送話が **無音** になること(スマホのボイスレコーダーで録音して確認する)。
- PipeWire を再起動したあとに、`to_phone` が物理マイクにつながっていないこと。

### 7.3 通話テスト

1. 別の電話(家族や自分の固定電話など)にかけ、相手側で録音する。
2. 録音を聞いて、次の点を確認する。
   - 元の声が二重に聞こえない
   - スマホ本体のマイクの音が入っていない
   - ハムノイズやエコーがない
   - 遅延が許容範囲内(目安は 0.3 秒以内)

---

## 8. トラブルシューティング

| 症状 | 原因と対策 |
|---|---|
| 相手に何も聞こえない | 分岐ケーブルの規格違い(CTIA / OMTP)、スマホがヘッドセットとして認識していない、または `to_phone` の配線が抜けている。`pw-link -l` で確認する |
| 相手に元の声が聞こえる | スマホ本体のマイクが使われている(認識の問題)か、物理マイクから `to_phone` へ配線がある |
| 「ブーン」というノイズが出る | グラウンドループ。アイソレーターを入れるか、ノートPCなら電源を抜いて試す |
| 音が割れる | アッテネーターが足りない。`to_phone_out` の音量を下げる |
| 音が途切れる | w-okada の chunk を上げる。PipeWire の quantum を調整する(`pw-metadata -n settings 0 clock.force-quantum 512` など) |
| エコーがある | ヘッドホンの音漏れが物理マイクに入っている。密閉型ヘッドホンにする、またはマイクのゲインを下げる |
| w-okada が GPU を使わない | `nvidia-smi` で確認する。`LD_LIBRARY_PATH=/run/opengl-driver/lib` がないと libcuda が見つからない |

---

## 9. 運用時のチェックリスト

- [ ] w-okada が GPU で起動していて、モデルが読み込まれている
- [ ] 配線が「物理マイク → w-okada だけ」になっている
- [ ] passthrough がオフ
- [ ] スマホの Bluetooth がオフ
- [ ] ヘッドホンを使っている
- [ ] 通話の最初に、相手に声の聞こえ方がおかしくないか確認する

---

## 10. AIを使わない従来型ボイスチェンジャーの構成

w-okada の部分を、ピッチシフトやフォルマント操作などの DSP 処理に置き換える構成。送話・受話の配線(`vc_out` → `vc_mic` → `to_phone`)、スマホ側の設定、テスト手順はそのまま使える。

### 10.1 AI方式との比較

| 項目 | AI(RVC) | 従来型(DSP) |
|---|---|---|
| 遅延 | 0.1〜0.3秒 | 0.01〜0.1秒程度 |
| 必要なもの | NVIDIA GPU、モデル | CPU だけ(ハードウェア機なら PC も不要) |
| 声の自然さ | 高い(別人の声になる) | 機械っぽくなりやすい。大きく変えるほど不自然になる |
| 元の声の特徴 | かなり消える | **声質がかなり残る** |
| 元に戻されるリスク | 小さい | **逆方向のピッチシフトで、ある程度元に近い声に戻せる** |
| 安定性 | GPU やドライバに依存する | 非常に安定している |

身元を隠す目的なら AI 方式の方が向いている。従来型は「遅延を小さくしたい」「GPU を使いたくない」「確実に動いてほしい」場合に向く。

### 10.2 方式A:PipeWire の filter-chain + Rubber Band(PCだけで完結)

Rubber Band の LADSPA プラグインでピッチを変え、PipeWire の内蔵 EQ で高域を少し持ち上げる。
**w-okada と同時に動かさないこと**(両方が `vc_out` に出力すると二重の声になる)。そのため、常駐させずに必要なときだけ起動する別の設定ファイルにしている。

#### NixOS 設定

```nix
{
  environment.systemPackages = with pkgs; [
    rubberband    # ladspa-rubberband.so を含む(含まれているかは下のコマンドで確認)
    ladspa-sdk    # analyseplugin でポート名を調べる
  ];
  environment.sessionVariables.LADSPA_PATH = "${pkgs.rubberband}/lib/ladspa";
}
```

```bash
# プラグインがあるか、コントロールのポート名は何かを確認する
analyseplugin "$LADSPA_PATH/ladspa-rubberband.so"
```

#### `~/.config/pipewire/dsp-voice.conf`

```
context.properties = { log.level = 0 }

context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}

context.modules = [
    { name = libpipewire-module-rt flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }

    { name = libpipewire-module-filter-chain
      args = {
        node.description = "DSP Voice"
        media.name       = "DSP Voice"
        filter.graph = {
          nodes = [
            {
              type   = ladspa
              name   = pitch
              plugin = "ladspa-rubberband"
              label  = "rubberband-pitchshifter-mono"   # 名前は analyseplugin で確認する
              control = {
                "Semitones"          = 4    # 男性の声が元なら +3〜+5、女性の声が元なら -2〜-4
                "Cents"              = 0
                "Formant Preserving" = 0    # 0: フォルマントも一緒に動く / 1: フォルマントを保つ
              }
            }
            {
              type  = builtin
              name  = brighten
              label = bq_highshelf
              control = { "Freq" = 3000.0 "Q" = 0.7 "Gain" = 3.0 }
            }
          ]
          links = [
            { output = "pitch:Output" input = "brighten:In" }   # ポート名は analyseplugin で確認する
          ]
        }
        capture.props = {
          node.name          = "dsp_voice_in"
          target.object      = "<physical_mic_node_name>"
          audio.position     = [ MONO ]
          node.dont-fallback = true
          stream.dont-remix  = true
        }
        playback.props = {
          node.name          = "dsp_voice_out"
          target.object      = "vc_out"   # 以降の配線は AI 方式と同じ
          audio.position     = [ MONO ]
          node.dont-fallback = true
        }
      }
    }
]
```

#### 起動と停止

```bash
# w-okada を止めてから起動する
pipewire -c dsp-voice.conf
# 停止は Ctrl+C。停止すると vc_out に何も入らなくなり、送話は無音になる
```

#### 中性的な声にするための調整

- **フォルマントを保つ(1)** と、声の高さだけが変わる。そのため、男性の声が元だと「高い声で歌う男性」のように聞こえやすい。
- **フォルマントを保たない(0)** と、声質も一緒に変わる。大きく変えると「早回し」のような声になるため、中性的にしたいときは **+2〜+4 半音** くらいに抑える。
- 高域を少し持ち上げる(`bq_highshelf`)と、明るく軽い印象になる。逆に女性の声を下げる場合は、`Gain` をマイナスにするか低域を足す。
- **Wet-Dry Mix のような「原音を混ぜる」コントロールがある場合は、必ず処理後の音 100% にする**(どちらの端が処理後の音かは、テストで確認する)。

> ピッチとフォルマントを独立に動かしたい場合は、Carla(`pkgs.carla`)で Linux 対応の LV2 / VST3 プラグインを読み込み、PipeWire の JACK 互換レイヤー経由で「物理マイク → Carla → `vc_out`」とつなぐ方法もある。プラグインごとに機能や Linux 対応状況が違うので、使う前に確認すること。

### 10.3 方式B:ハードウェアのボイスチェンジャー(PC不要)

Roland VT-4 などのボイストランスフォーマーは、ピッチとフォルマントをスライダーで独立に調整でき、遅延もほとんどない。PC を使わずにスマホへ直接つなげる。

```
[ダイナミックマイク] → [VT-4] → 出力 → アッテネーター → [4極→3極 分岐ケーブル] マイク(桃) → スマホ
                                                        ヘッドホン(緑) → ヘッドホン
```

- 電源は USB から取る(モバイルバッテリーでも動くかは要確認)。
- VT-4 の出力はライン/ヘッドホンレベルなので、2章と同じアッテネーターが必要。
- **原音と処理後の音のバランスを調整する機能がある場合は、処理後の音だけになるように設定する**(取扱説明書で確認すること)。
- USB でつなぐと PC のオーディオインターフェースとしても使える。その場合は、VT-4 をデバイス①の代わりにして、その出力を `vc_out` へ流せば、PC の配線とも組み合わせられる。
- 中性的な声の目安:PITCH を少し上げ(または下げ)、FORMANT は PITCH より控えめに同じ方向へ動かす。

### 10.4 従来型での「元の声の漏れ」チェックの追加項目

- [ ] 原音を混ぜる設定(Wet-Dry Mix、BALANCE など)が処理後の音 100% になっている
- [ ] w-okada と DSP の両方が `vc_out` に出力していない(二重の声にならない)
- [ ] `pw-link -l` で、物理マイクの出力先が `dsp_voice_in` だけになっている
- [ ] DSP を止めると、送話が無音になる

---

## 補足

- AIで変換しても、話し方の癖や抑揚は残る。身元を完全に隠すことまではできない。
- なりすましや詐欺目的での使用は違法。正当な用途でのみ使う。
- 緊急通報(110 / 119)をするときは、ケーブルを抜いて通常の状態で話すこと(変換による遅延や失敗が起きないようにするため)。
