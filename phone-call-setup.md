# NixOS + AIボイスチェンジャーでスマホの電話も加工する構成案

前提:変換は NixOS 機で行う。スマホ単体では、他アプリや通話に仮想マイクを渡せない(特に iOS)。
目標:相手に届くのは **AIで変換した中性的な声だけ** にし、元の声は一切流さない。

---

## 全体像

```
[物理マイク] ─→ [AI変換 (w-okada / RVC / Beatrice)] ─→ [仮想シンク vc_out]
                                                            │
                                                            ├─→ 仮想マイク vc_mic ─→ PCアプリ (Discord, ソフトフォン等)
                                                            └─→ スマホへの送話 (Bluetooth HFP / 有線)
[スマホの受話音声] ─→ PC ─→ ヘッドホン
```

鉄則:**物理マイクは AI変換ソフトにだけつなぐ**。それ以外のノード(スマホへの送話、アプリ)には、変換済みの音声だけを流す。

---

## 構成の比較

| 案 | 方式 | 音質 | 手軽さ | スマホの電話番号で通話 | おすすめ度 |
|---|---|---|---|---|---|
| A | PCのソフトフォン + IP電話番号(必要ならスマホから転送) | ◎ | ◎ | △(転送で対応) | ★★★ |
| B | PCを Bluetooth ヘッドセット(HFP Hands-Free)にする | △(8〜16kHz) | ○ | ◎ | ★★☆ |
| C | 有線(オーディオインターフェース ⇄ スマホの4極ジャック / USB-C) | ○ | △ | ◎ | ★★☆ |
| D | Android を root 化してオーディオHALを改造 | - | × | ◎ | 非推奨 |

---

## 共通部分:NixOS の基本設定

### PipeWire と仮想デバイス

```nix
# configuration.nix
{
  security.rtkit.enable = true;
  services.pulseaudio.enable = false;   # 古いチャンネルでは hardware.pulseaudio.enable
  services.pipewire = {
    enable = true;
    alsa.enable = true;
    pulse.enable = true;
    jack.enable = true;

    # AI変換の出力先 (vc_out) と、アプリが選ぶ仮想マイク (vc_mic)
    extraConfig.pipewire."90-voicechanger" = {
      "context.modules" = [
        {
          name = "libpipewire-module-loopback";
          args = {
            "node.description" = "VoiceChanger";
            "capture.props" = {
              "node.name" = "vc_out";
              "node.description" = "VC Out (変換ソフトの出力先)";
              "media.class" = "Audio/Sink";
              "audio.position" = [ "MONO" ];
            };
            "playback.props" = {
              "node.name" = "vc_mic";
              "node.description" = "VC Mic (変換後の声)";
              "media.class" = "Audio/Source";
              "audio.position" = [ "MONO" ];
            };
          };
        }
      ];
    };
  };

  environment.systemPackages = with pkgs; [
    qpwgraph      # 配線をGUIで確認・固定する
    pavucontrol
    helvum
  ];
}
```

- 既定の入力を `vc_mic` にしておく:`wpctl set-default <vc_mic の ID>`(ID は `wpctl status` で確認できる)
- 配線は qpwgraph で目視確認する。**物理マイク → AI変換ソフト** 以外の線がないことを必ず確認する。

### AI変換エンジンを NixOS で動かす

w-okada voice-changer や RVC は、ビルド済みバイナリと pip の依存を前提にしているため、NixOS ではそのまま動かないことが多い。次のどれかで動かす。

1. **nix-ld**(手軽)
   ```nix
   programs.nix-ld.enable = true;
   programs.nix-ld.libraries = with pkgs; [ stdenv.cc.cc.lib zlib libGL glib portaudio ];
   ```
   この上で、配布されているバイナリや `uv` / `venv` の Python 環境を使う。
2. **buildFHSEnv**:FHS 互換のシェルを作り、その中で pip install する。
3. **Podman / Docker + GPU**(NVIDIA の場合)
   ```nix
   hardware.nvidia-container-toolkit.enable = true;
   virtualisation.podman.enable = true;
   ```
   w-okada にはサーバーモードがあり、ブラウザUIから操作できる。音声はクライアント(ブラウザ)側の入出力を使うので、ブラウザで入力に物理マイク、出力に `vc_out` を選ぶ。

**中性的な声の目安**:男性の声が元ならピッチ +3〜+6 半音、女性の声が元なら -2〜-4 半音。フォルマントはピッチより控えめに動かす。ターゲットモデルは中性的な声で、ライセンス上利用が許可されたものを選ぶ。

**passthrough(素通し)はオフ**。変換ソフトが落ちたら無音になる構成にしておく(上の loopback 構成ならそうなる)。

---

## 案A:PCのソフトフォン + IP電話番号(いちばん確実)

```
物理マイク → AI変換 → vc_out → vc_mic → ソフトフォン (Linphone / Baresip) → SIP → 相手
スマホの番号への着信 ──(キャリアの転送サービス)──→ IP電話番号 → ソフトフォン
```

- SIP に対応した IP電話サービス(050番号など)を契約し、NixOS 上のソフトフォンで使う。
  - `pkgs.linphone`、`pkgs.baresip` など
  - ソフトフォンの入力デバイスを `vc_mic` にする
- スマホの番号でかかってきた電話を受けたい場合は、キャリアの転送電話サービスで IP電話番号へ転送する。
- 発信もこの番号から行う(相手には IP電話番号が表示される)。
- 長所:帯域が広く音質が良い。Bluetooth の不安定さがない。ルーティングも単純。
- 短所:相手に表示される番号が変わる。サービスによっては **110 / 119 などの緊急通報ができない**(緊急通報はスマホから直接かける)。

---

## 案B:PCを Bluetooth ヘッドセットにする(スマホの番号のまま)

スマホから見て、PCが「Bluetooth ヘッドセット」になる構成。通話音声はPCを通る。

```
スマホ ──HFP──→ PC (bluez_input: 相手の声)   → ヘッドホン
スマホ ←─HFP─── PC (bluez_output: 送話)       ← vc_out (変換後の声)
```

### NixOS 設定

```nix
{
  hardware.bluetooth = {
    enable = true;
    powerOnBoot = true;
    settings.General = {
      Enable = "Source,Sink,Media,Socket";
      # スマホがPCをオーディオ機器として認識しない場合は、
      # Class of Device を「ヘッドセット」にすると改善することがある
      # Class = "0x240404";
    };
  };

  services.pipewire.wireplumber.extraConfig."10-bluez-hfp-hf" = {
    "monitor.bluez.properties" = {
      "bluez5.roles" = [ "a2dp_sink" "a2dp_source" "hsp_hs" "hfp_hf" "hfp_ag" ];
      "bluez5.hfphsp-backend" = "native";
      "bluez5.enable-msbc" = true;   # 16kHz の mSBC(スマホ側も対応している場合)
    };
  };
}
```

### 手順

1. `bluetoothctl` でスマホとペアリングする(`scan on` → `pair` → `trust` → `connect`)。
2. 通話中に `wpctl status` を実行し、`bluez_input.*`(相手の声)と `bluez_output.*`(スマホへの送話)が現れることを確認する。
3. 配線(qpwgraph で設定するか、`pw-link` を使う):
   - AI変換の出力 → `bluez_output.*`(または `vc_mic` → `bluez_output.*`)
   - `bluez_input.*` → ヘッドホン
   - **物理マイク → `bluez_output.*` の線は作らない**(WirePlumber が自動でつないでいたら切る)
4. 自動接続が邪魔な場合は、qpwgraph のパッチベイ機能で配線を固定する。

### 注意

- HFP の音声は CVSD(8kHz)か mSBC(16kHz)で狭帯域。AI変換の質感はかなり削られるが、電話の音質としては普通。
- `hfp_hf` ロールの対応状況は PipeWire / BlueZ のバージョンとスマホの機種に左右される。うまくいかない場合は oFono バックエンド(`bluez5.hfphsp-backend = "ofono"`)を試すか、案Aか案Cにする。
- 遅延は AI変換分(0.1〜0.3秒)に Bluetooth 分が加わる。

---

## 案C:有線接続

```
AI変換 → vc_out → [オーディオインターフェース出力] → (減衰) → スマホの4極ジャックの MIC 端子
スマホの4極ジャックの ヘッドホン端子 → [オーディオインターフェース入力] → ヘッドホン
```

- スマホに 3.5mm 4極(TRRS / CTIA)のヘッドセットジャックがあればそれを使う。なければ、ヘッドセット対応の USB-C オーディオアダプタを使う。
- PCのライン出力はスマホのマイク入力には大きすぎるため、**減衰(アッテネーター)が必要**。例:-20〜-40dB のアッテネーターケーブルや、TRRS 分岐ケーブル + ボリューム。
- ノイズが乗る場合はグラウンドループアイソレーターを入れる。
- 4極ヘッドセット端子を持つミキサーやオーディオインターフェースを使うと配線が楽になる(購入前に、スマホへの送話に使えるか仕様を確認する)。
- **物理マイクはPCにだけつなぎ、ミキサーの送話系統には入れない**。ミキサーを使う場合は、マイクのチャンネルがループバック側やスマホ側に混ざらないことを確認する。
- 長所:Bluetooth より安定していて設定も単純。短所:ケーブル類が必要で、持ち運びにくい。

---

## 案D:Android の root 化(参考)

オーディオHALや Magisk モジュールで通話の上り音声を差し替える方法も理論上はあるが、機種依存が強く、通話の安定性やセキュリティのリスクが大きいため非推奨。

---

## 元の声が漏れないためのチェックリスト

- [ ] 物理マイクにつながっているのは AI変換ソフトだけ(qpwgraph で確認)
- [ ] 変換ソフトの passthrough(素通し)はオフ
- [ ] 変換ソフトを止めると、送話が **無音** になる
- [ ] スマホ自体のマイクは使われていない(案B・案Cでは通話がPC側にルーティングされていることを確認。スマホで通話を受けた直後は、スマホ本体のマイクに戻っていることがある)
- [ ] ヘッドホンを使う(スピーカーだと相手の声がマイクに回り込み、エコーになる)
- [ ] 本番前に、別の電話へかけて録音し、元の声が混ざっていないか確認する

## 補足

- AIで変換しても、話し方の癖や抑揚は残る。身元を完全に隠すことまではできない。
- なりすましや詐欺目的での使用は違法。正当な用途でのみ使う。

---

## おすすめの進め方

1. 共通部分(PipeWire の仮想デバイスと AI変換エンジン)を構築し、PC上で録音して音質を詰める。
2. まず **案A** で通話を試す(いちばん確実)。
3. スマホの番号のまま使いたい場合は **案B** を試し、不安定なら **案C** にする。
