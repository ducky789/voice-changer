use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::vvcore::CorePaths;

/// VOICEVOX synthesis parameters applied on top of every audio query.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VoiceParams {
    pub speed_scale: f64,
    pub pitch_scale: f64,
    pub intonation_scale: f64,
    pub volume_scale: f64,
}

impl Default for VoiceParams {
    fn default() -> Self {
        Self {
            speed_scale: 1.0,
            pitch_scale: 0.0,
            intonation_scale: 1.0,
            volume_scale: 1.0,
        }
    }
}

/// Energy based voice activity detection settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VadConfig {
    /// Level above which a frame counts as speech. With `auto_threshold`
    /// this is the minimum.
    pub threshold_db: f64,
    /// Raise the threshold to the measured background noise plus
    /// `noise_margin_db`.
    pub auto_threshold: bool,
    pub noise_margin_db: f64,
    /// Check each utterance with Silero VAD (AI) before recognition and
    /// drop it when it holds no voice.
    pub ai_check: bool,
    pub silence_ms: u32,
    pub min_speech_ms: u32,
    pub max_utterance_s: f64,
    /// Speak while holding Space instead of having the level find the
    /// utterances: no wait of `silence_ms` after speech.
    pub push_to_talk: bool,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            threshold_db: -40.0,
            auto_threshold: true,
            noise_margin_db: 10.0,
            ai_check: true,
            silence_ms: 300,
            min_speech_ms: 250,
            max_utterance_s: 15.0,
            push_to_talk: true,
        }
    }
}

/// Default whisper model: the Japanese-tuned kotoba-whisper on GPU builds;
/// on the CPU it takes ~12 s per utterance, so use the lighter `small`.
pub const DEFAULT_WHISPER_MODEL: &str = if cfg!(any(feature = "cuda", feature = "vulkan")) {
    "kotoba-whisper-v2.0-q5_0"
} else {
    "small"
};

pub const ENV_CORE_DIR: &str = "VVCHANGER_VOICEVOX_CORE";
pub const ENV_DICT_DIR: &str = "VVCHANGER_OPEN_JTALK_DICT";
pub const ENV_LLAMA_DIR: &str = "VVCHANGER_LLAMA_CPP";
pub const ENV_SHERPA_DIR: &str = "VVCHANGER_SHERPA_ONNX";
pub const ENV_KOKORO_DIR: &str = "VVCHANGER_KOKORO";
pub const ENV_SPEECH: &str = "VVCHANGER_SPEECH";

/// Default whisper model for the listening side: it must handle any
/// language (kotoba-whisper only knows Japanese).
pub const DEFAULT_LISTEN_WHISPER_MODEL: &str = if cfg!(any(feature = "cuda", feature = "vulkan")) {
    "large-v3-turbo-q5_0"
} else {
    "small"
};

/// Live subtitles of what plays in the earphones: recognized in any
/// language and translated into `language` when it is another language.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ListenConfig {
    /// Listen when vvc starts (the e key toggles it).
    pub enabled: bool,
    /// PipeWire node to listen to: empty = the default output (what plays
    /// in the earphones), `monitor:<sink name>` = what plays on that sink,
    /// any other node name = that capture source (e.g. a phone line input).
    pub source: String,
    /// Multilingual whisper model (name or `.bin` path).
    #[serde(skip_serializing_if = "is_default_listen_whisper_model")]
    pub whisper_model: String,
}

/// The synthesized voice also played on a second output (the user's
/// headphones), for when the main output goes to a virtual microphone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MonitorConfig {
    pub enabled: bool,
    /// PipeWire sink node name; empty = the default output.
    pub target: String,
    pub volume: f64,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target: String::new(),
            volume: 1.0,
        }
    }
}

fn is_default_whisper_model(m: &str) -> bool {
    m == DEFAULT_WHISPER_MODEL
}

fn is_default_listen_whisper_model(m: &str) -> bool {
    m == DEFAULT_LISTEN_WHISPER_MODEL
}

impl Default for ListenConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            source: String::new(),
            whisper_model: DEFAULT_LISTEN_WHISPER_MODEL.into(),
        }
    }
}

/// Which engine reads the user's (Japanese) speech aloud.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TtsEngine {
    #[default]
    Voicevox,
    /// The built-in formant synthesizer (`formant.rs`). Configs from
    /// before the AquesTalk1 engine was removed say "aquestalk".
    #[serde(alias = "aquestalk")]
    Formant,
    /// Irodori-TTS run by speech.cpp (`irodori.rs`).
    Irodori,
}

/// Where an Irodori voice comes from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum IrodoriVoice {
    /// `instruct` alone chooses the voice.
    #[default]
    Description,
    /// The voice of `reference`.
    Reference,
    /// The voice of `reference`, speaking as `instruct` says where it can.
    Both,
}

/// Irodori-TTS v4.1, run by speech.cpp's `speech worker`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IrodoriConfig {
    /// speech.cpp's `speech` program; falls back to the `VVCHANGER_SPEECH`
    /// environment variable, then to `speech` on PATH.
    pub speech: Option<PathBuf>,
    /// A name from `irodori::MODELS`, or any speech.cpp model name or
    /// `.gguf` path. Fetched by speech.cpp on first use.
    pub model: String,
    pub voice: IrodoriVoice,
    /// A description of the voice and the way of speaking.
    pub instruct: String,
    /// A WAV file (5-120 s) whose voice is imitated. Use only a voice you
    /// have the right to use.
    pub reference: Option<PathBuf>,
    /// Speaking rate in moras per second (counted by Open JTalk), the same
    /// for every sentence; 0 = the length the model predicts, which varies
    /// from one sentence to the next.
    pub mora_rate: f32,
    /// Sampling steps; 0 = the model's recommendation (see `irodori::MODELS`).
    pub steps: u32,
    /// Random seed: a fixed one gives the same audio for the same text;
    /// another seed, another speaker when the voice is described.
    pub seed: u64,
    pub use_gpu: bool,
    /// speech.cpp device (`speech devices`: "Vulkan0", "CPU"); empty =
    /// speech.cpp's choice.
    pub device: String,
    /// Vulkan driver manifest(s) for the worker: "auto" = NVIDIA's when
    /// installed (on Optimus laptops the NVIDIA GPU is not listed next to
    /// the integrated one), "" = the loader's default, or a path.
    pub vulkan_icd: String,
    /// CPU threads; 0 = automatic.
    pub threads: u16,
}

impl Default for IrodoriConfig {
    fn default() -> Self {
        Self {
            speech: None,
            model: "v4.1-mf".into(),
            voice: IrodoriVoice::Description,
            instruct: "若い女性の声。明るく、はっきりと自然に話している。".into(),
            reference: None,
            mora_rate: 9.0,
            steps: 0,
            seed: 1,
            use_gpu: true,
            device: String::new(),
            vulkan_icd: "auto".into(),
            threads: 0,
        }
    }
}

impl IrodoriConfig {
    /// Settings of the v3 models (run by CrispASR) in terms of v4.1: the
    /// VoiceDesign model spoke from the description, the base model from
    /// the reference.
    fn migrate(&mut self) {
        let voice = match self.model.as_str() {
            "600m-v3-voicedesign" => IrodoriVoice::Description,
            "500m-v3" if self.reference.is_some() => IrodoriVoice::Reference,
            "500m-v3" => IrodoriVoice::Description,
            _ => return,
        };
        self.voice = voice;
        self.model = Self::default().model;
        self.steps = 0;
    }
}

/// The built-in formant synthesizer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FormantConfig {
    /// Voice: one of `formant::VOICES`.
    pub voice: String,
}

impl Default for FormantConfig {
    fn default() -> Self {
        Self { voice: "y1".into() }
    }
}

/// Speech synthesis for the translated speech (Kokoro via sherpa-onnx).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ForeignTtsConfig {
    /// sherpa-onnx installation (`lib/libsherpa-onnx-c-api.so`); falls back
    /// to the `VVCHANGER_SHERPA_ONNX` environment variable.
    pub sherpa_onnx_dir: Option<PathBuf>,
    /// Kokoro model directory (model.onnx, voices.bin, tokens.txt,
    /// espeak-ng-data); falls back to `VVCHANGER_KOKORO`.
    pub kokoro_dir: Option<PathBuf>,
    /// Kokoro speaker id (see `foreign_tts::KOKORO_EN_VOICES`).
    pub speaker: u32,
    /// CPU threads; 0 = automatic.
    pub threads: u16,
}

impl Default for ForeignTtsConfig {
    fn default() -> Self {
        Self {
            sherpa_onnx_dir: None,
            kokoro_dir: None,
            // af_bella
            speaker: 1,
            threads: 0,
        }
    }
}

/// Default translation model: Google TranslateGemma 4B (55 languages, any
/// direction), 4-bit.
pub const DEFAULT_TRANSLATE_MODEL: &str = "plamo-3-translate-2b-q4_k_m";

/// Machine translation with a local LLM (llama.cpp).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TranslateConfig {
    /// Translate the user's own speech into `target` and speak it with the
    /// foreign-language voice.
    pub enabled: bool,
    /// Target language of the user's speech (whisper language code).
    pub target: String,
    /// GGUF model: a known name (`plamo-3-translate-2b-q4_k_m`,
    /// `translategemma-4b-it-q4_k_m`, `hy-mt2-1.8b-q4_k_m`,
    /// `lfm2-350m-enjp-mt-q5_k_m`), `hf:<owner>/<repo>/<file>.gguf`, or a
    /// path to a `.gguf` file.
    pub model: String,
    /// llama.cpp installation directory (`lib/libllama.so`); falls back to
    /// the `VVCHANGER_LLAMA_CPP` environment variable.
    pub llama_cpp_dir: Option<PathBuf>,
    /// Layers offloaded to the GPU when llama.cpp has a GPU backend.
    pub gpu_layers: i32,
    /// CPU threads; 0 = automatic.
    pub threads: u16,
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target: "en".into(),
            model: DEFAULT_TRANSLATE_MODEL.into(),
            llama_cpp_dir: None,
            gpu_layers: 99,
            threads: 0,
        }
    }
}

impl TranslateConfig {
    /// Where the model lives, and the URL to fetch it from when it is given
    /// by name.
    pub fn model_location(&self) -> Result<(PathBuf, Option<String>)> {
        let m = self.model.trim();
        if let Some(spec) = m.strip_prefix("hf:") {
            let mut parts = spec.splitn(3, '/');
            let (Some(owner), Some(repo), Some(file)) = (parts.next(), parts.next(), parts.next())
            else {
                anyhow::bail!("expected hf:<owner>/<repo>/<file>.gguf, got {m}");
            };
            let name = file.rsplit('/').next().unwrap_or(file);
            return Ok((
                models_dir().join(name),
                Some(format!(
                    "https://huggingface.co/{owner}/{repo}/resolve/main/{file}"
                )),
            ));
        }
        if m.contains('/') || m.ends_with(".gguf") {
            return Ok((PathBuf::from(m), None));
        }
        let url = gguf_model_url(m).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown translation model {m}: use a .gguf path or hf:<owner>/<repo>/<file>.gguf"
            )
        })?;
        Ok((models_dir().join(format!("{m}.gguf")), Some(url)))
    }
}

/// Download URL of a translation model given by name: `<model>-<quant>`
/// with a quantization such as `q4_k_m`, `q8_0` or `f16`.
fn gguf_model_url(name: &str) -> Option<String> {
    let (base, quant) = name.rsplit_once('-')?;
    if !(quant.starts_with('q') || quant == "f16" || quant == "bf16") {
        return None;
    }
    // Quantized files are named with upper case (Q4_K_M), float ones not.
    let q = if quant.starts_with('q') {
        quant.to_ascii_uppercase()
    } else {
        quant.to_string()
    };
    if base.starts_with("translategemma-") {
        return Some(format!(
            "https://huggingface.co/mradermacher/{base}-GGUF/resolve/main/{base}.{q}.gguf"
        ));
    }
    if base.starts_with("plamo-") {
        return Some(format!(
            "https://huggingface.co/pfnet/{base}-GGUF/resolve/main/{base}-{q}.gguf"
        ));
    }
    // tencent/Hy-MT2-1.8B-GGUF, tencent/HY-MT1.5-7B-GGUF
    if let Some(rest) = base.strip_prefix("hy-mt") {
        let rest = rest.to_ascii_uppercase();
        let family = if rest.starts_with('1') {
            "HY-MT"
        } else {
            "Hy-MT"
        };
        let base = format!("{family}{rest}");
        return Some(format!(
            "https://huggingface.co/tencent/{base}-GGUF/resolve/main/{base}-{q}.gguf"
        ));
    }
    if base.starts_with("lfm2-") {
        let base = base.to_ascii_uppercase();
        let q = q.to_ascii_uppercase();
        return Some(format!(
            "https://huggingface.co/LiquidAI/{base}-GGUF/resolve/main/{base}-{q}.gguf"
        ));
    }
    None
}

/// Cache directory of downloaded models.
pub fn models_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("vvchanger")
        .join("models")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// `None` means the host default device.
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// VOICEVOX CORE directory
    /// (falls back to the `VVCHANGER_VOICEVOX_CORE` environment variable).
    pub voicevox_core_dir: Option<PathBuf>,
    /// Open JTalk dictionary directory
    /// (falls back to the `VVCHANGER_OPEN_JTALK_DICT` environment variable).
    pub open_jtalk_dict: Option<PathBuf>,
    /// VOICEVOX inference threads; 0 = library default.
    pub voicevox_cpu_threads: u16,
    /// whisper.cpp ggml model: a name such as `small` or
    /// `kotoba-whisper-v2.0-q5_0` (downloaded into the
    /// cache directory on first use) or a path to a `.bin` file. Not
    /// written to the file while it is the build's default, so that a
    /// saved config follows the default of the build that reads it.
    #[serde(skip_serializing_if = "is_default_whisper_model")]
    pub whisper_model: String,
    /// whisper inference threads; 0 = automatic.
    pub whisper_threads: u16,
    /// Use a 15 s encoder window instead of 30 s for the user's speech:
    /// about twice as fast (see `engines::audio_ctx`).
    pub whisper_short_window: bool,
    /// Use the GPU when this build supports one (CUDA / Vulkan builds).
    pub whisper_use_gpu: bool,
    /// GPU index when several are available (e.g. iGPU + discrete GPU).
    pub whisper_gpu_device: i32,
    /// Flash attention in whisper. Defaults to on for GPU builds, where it
    /// is usually faster, and off on the CPU, where it is slower.
    pub whisper_flash_attn: bool,
    pub language: String,
    pub style_id: u32,
    /// Recognition results consisting only of these phrases are dropped
    /// (whisper tends to hallucinate them on noise).
    pub ignore_phrases: Vec<String>,
    pub voice: VoiceParams,
    pub vad: VadConfig,
    pub translate: TranslateConfig,
    pub foreign_tts: ForeignTtsConfig,
    pub listen: ListenConfig,
    /// Engine for the user's speech: VOICEVOX, the built-in formant
    /// synthesizer or Irodori-TTS.
    pub tts_engine: TtsEngine,
    pub formant: FormantConfig,
    pub irodori: IrodoriConfig,
    pub monitor: MonitorConfig,
    /// Safe mode: show each recognized utterance and speak it only after
    /// Enter (Delete drops it).
    pub safe_mode: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            voicevox_core_dir: None,
            open_jtalk_dict: None,
            voicevox_cpu_threads: 0,
            whisper_short_window: true,
            whisper_model: DEFAULT_WHISPER_MODEL.into(),
            whisper_threads: 0,
            whisper_use_gpu: true,
            whisper_gpu_device: 0,
            whisper_flash_attn: cfg!(any(feature = "cuda", feature = "vulkan")),
            language: "ja".into(),
            style_id: 3,
            ignore_phrases: vec![
                "ご視聴ありがとうございました".into(),
                "ご視聴ありがとうございました。".into(),
                "チャンネル登録をお願いします".into(),
                "チャンネル登録よろしくお願いします".into(),
            ],
            voice: VoiceParams::default(),
            vad: VadConfig::default(),
            translate: TranslateConfig::default(),
            foreign_tts: ForeignTtsConfig::default(),
            listen: ListenConfig::default(),
            tts_engine: TtsEngine::default(),
            formant: FormantConfig::default(),
            irodori: IrodoriConfig::default(),
            monitor: MonitorConfig::default(),
            safe_mode: false,
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("vvchanger")
            .join("config.toml")
    }

    /// Loads the config, falling back to defaults when the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut config: Self = toml::from_str(&text)
                    .with_context(|| format!("failed to parse {}", path.display()))?;
                config.irodori.migrate();
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self)?;
        std::fs::write(path, text).with_context(|| format!("failed to write {}", path.display()))
    }

    /// Resolves the VOICEVOX CORE installation from the config or environment.
    pub fn core_paths(&self) -> Result<CorePaths> {
        let env_path = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let dir = self
            .voicevox_core_dir
            .clone()
            .or_else(|| env_path(ENV_CORE_DIR))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "VOICEVOX CORE not configured: set voicevox_core_dir or ${ENV_CORE_DIR}"
                )
            })?;
        let dict = self
            .open_jtalk_dict
            .clone()
            .or_else(|| env_path(ENV_DICT_DIR));
        CorePaths::resolve(&dir, dict.as_deref())
    }

    /// Where the whisper model lives, and the URL to fetch it from when it
    /// is given by name.
    #[cfg(test)]
    pub fn whisper_model_location(&self) -> (PathBuf, Option<String>) {
        whisper_model_location(&self.whisper_model)
    }

    /// The llama.cpp installation used for translation.
    pub fn llama_cpp_dir(&self) -> Result<PathBuf> {
        dir_or_env(
            &self.translate.llama_cpp_dir,
            ENV_LLAMA_DIR,
            "llama.cpp",
            "translate.llama_cpp_dir",
        )
    }

    /// The sherpa-onnx installation and the Kokoro model directory.
    pub fn foreign_tts_paths(&self) -> Result<(PathBuf, PathBuf)> {
        let f = &self.foreign_tts;
        Ok((
            dir_or_env(
                &f.sherpa_onnx_dir,
                ENV_SHERPA_DIR,
                "sherpa-onnx",
                "foreign_tts.sherpa_onnx_dir",
            )?,
            dir_or_env(
                &f.kokoro_dir,
                ENV_KOKORO_DIR,
                "the Kokoro model",
                "foreign_tts.kokoro_dir",
            )?,
        ))
    }

    /// speech.cpp's program, which runs Irodori-TTS.
    pub fn speech_program(&self) -> PathBuf {
        self.irodori
            .speech
            .clone()
            .or_else(|| std::env::var_os(ENV_SPEECH).filter(|v| !v.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("speech"))
    }

    /// True when `text` should be discarded as a known whisper
    /// hallucination: it contains one of `HALLUCINATIONS`, or it is one of
    /// `ignore_phrases` (punctuation, symbols and spaces aside).
    pub fn is_ignored(&self, text: &str) -> bool {
        let t = normalize_phrase(text);
        t.is_empty()
            || HALLUCINATIONS.iter().any(|h| t.contains(h))
            || self.ignore_phrases.iter().any(|p| normalize_phrase(p) == t)
    }
}

/// Phrases that whisper makes up from silence or noise (it learned them
/// from the end of videos). Nobody says them in a call, so any recognized
/// text containing one is dropped.
const HALLUCINATIONS: &[&str] = &[
    "ご視聴ありがとう",
    "ご視聴いただきありがとう",
    "ご覧いただきありがとう",
    "チャンネル登録",
    "高評価",
    "次回もお楽しみに",
    "字幕作成",
    "字幕提供",
];

/// Drops whitespace, punctuation and symbols for phrase matching.
fn normalize_phrase(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric() && !c.is_whitespace())
        .collect()
}

/// Where whisper model `name` (a model name or a `.bin` path) lives, and the
/// URL to fetch it from when it is given by name.
pub fn whisper_model_location(name: &str) -> (PathBuf, Option<String>) {
    let m = name.trim();
    if m.contains('/') || m.ends_with(".bin") {
        return (PathBuf::from(m), None);
    }
    let file = format!("ggml-{m}.bin");
    (models_dir().join(file), Some(whisper_model_url(m)))
}

/// A directory from the config, else from an environment variable.
fn dir_or_env(value: &Option<PathBuf>, env: &str, what: &str, key: &str) -> Result<PathBuf> {
    value
        .clone()
        .or_else(|| {
            std::env::var_os(env)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .ok_or_else(|| anyhow::anyhow!("{what} not configured: set {key} or ${env}"))
}

/// Download URL of a ggml model given by name.
///
/// - `kotoba-whisper-<ver>[-q5_0]` (Japanese fine-tunes by Kotoba
///   Technologies): `kotoba-tech/kotoba-whisper-<ver>-ggml`
/// - anything else (`small`, `large-v3-turbo-q5_0`, ...): the official
///   models in `ggerganov/whisper.cpp`
fn whisper_model_url(name: &str) -> String {
    let file = format!("ggml-{name}.bin");
    if name.starts_with("kotoba-whisper-") {
        let base = ["-q5_0", "-q5_1", "-q8_0"]
            .iter()
            .find_map(|q| name.strip_suffix(q))
            .unwrap_or(name);
        return format!("https://huggingface.co/kotoba-tech/{base}-ggml/resolve/main/{file}");
    }
    format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{file}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml() {
        let mut c = Config {
            input_device: Some("pipewire".into()),
            ..Default::default()
        };
        c.voice.pitch_scale = 0.05;
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(c, back);
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let c: Config = toml::from_str("style_id = 8\n[vad]\nsilence_ms = 900\n").unwrap();
        assert_eq!(c.style_id, 8);
        assert_eq!(c.vad.silence_ms, 900);
        assert_eq!(c.vad.threshold_db, -40.0);
        assert_eq!(c.whisper_model, DEFAULT_WHISPER_MODEL);
    }

    #[test]
    fn whisper_model_location() {
        let mut c = Config {
            whisper_model: "kotoba-whisper-v2.0-q5_0".into(),
            ..Default::default()
        };
        let (path, url) = c.whisper_model_location();
        assert!(path.ends_with("vvchanger/models/ggml-kotoba-whisper-v2.0-q5_0.bin"));
        assert_eq!(
            url.as_deref(),
            Some(
                "https://huggingface.co/kotoba-tech/kotoba-whisper-v2.0-ggml/resolve/main/ggml-kotoba-whisper-v2.0-q5_0.bin"
            )
        );
        c.whisper_model = "kotoba-whisper-bilingual-v1.0".into();
        assert_eq!(
            c.whisper_model_location().1.as_deref(),
            Some(
                "https://huggingface.co/kotoba-tech/kotoba-whisper-bilingual-v1.0-ggml/resolve/main/ggml-kotoba-whisper-bilingual-v1.0.bin"
            )
        );
        c.whisper_model = "large-v3-turbo-q5_0".into();
        assert_eq!(
            c.whisper_model_location().1.as_deref(),
            Some(
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin"
            )
        );
        c.whisper_model = "/models/custom.bin".into();
        assert_eq!(
            c.whisper_model_location(),
            (PathBuf::from("/models/custom.bin"), None)
        );
    }

    #[test]
    fn irodori_v3_settings_migrated() {
        let load = |irodori: &str| {
            let dir = std::env::temp_dir().join(format!("vvc-migrate-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.toml");
            std::fs::write(&path, format!("[irodori]\n{irodori}\n")).unwrap();
            let c = Config::load(&path).unwrap();
            std::fs::remove_dir_all(&dir).ok();
            c.irodori
        };
        let c = load("model = \"600m-v3-voicedesign\"\nsteps = 16");
        assert_eq!((c.model.as_str(), c.voice, c.steps), ("v4.1-mf", IrodoriVoice::Description, 0));
        let c = load("model = \"500m-v3\"\nreference = \"/a.wav\"\ngpu_int_dot = false");
        assert_eq!((c.model.as_str(), c.voice), ("v4.1-mf", IrodoriVoice::Reference));
        let c = load("model = \"v4.1\"\nvoice = \"both\"");
        assert_eq!((c.model.as_str(), c.voice), ("v4.1", IrodoriVoice::Both));
    }

    #[test]
    fn default_model_depends_on_build() {
        let gpu = cfg!(any(feature = "cuda", feature = "vulkan"));
        assert_eq!(DEFAULT_WHISPER_MODEL == "small", !gpu);
        let (path, url) = Config::default().whisper_model_location();
        assert!(path.ends_with(format!("ggml-{DEFAULT_WHISPER_MODEL}.bin")));
        assert!(url.is_some());
    }

    #[test]
    fn translate_model_location() {
        let mut t = TranslateConfig::default();
        let (path, _) = t.model_location().unwrap();
        assert!(path.ends_with("vvchanger/models/plamo-3-translate-2b-q4_k_m.gguf"));
        t.model = "translategemma-4b-it-q4_k_m".into();
        let (path, url) = t.model_location().unwrap();
        assert!(path.ends_with("vvchanger/models/translategemma-4b-it-q4_k_m.gguf"));
        assert_eq!(
            url.as_deref(),
            Some(
                "https://huggingface.co/mradermacher/translategemma-4b-it-GGUF/resolve/main/translategemma-4b-it.Q4_K_M.gguf"
            )
        );
        t.model = "lfm2-350m-enjp-mt-q5_k_m".into();
        assert_eq!(
            t.model_location().unwrap().1.as_deref(),
            Some(
                "https://huggingface.co/LiquidAI/LFM2-350M-ENJP-MT-GGUF/resolve/main/LFM2-350M-ENJP-MT-Q5_K_M.gguf"
            )
        );
        t.model = "plamo-3-translate-2b-q4_k_m".into();
        assert_eq!(
            t.model_location().unwrap().1.as_deref(),
            Some(
                "https://huggingface.co/pfnet/plamo-3-translate-2b-GGUF/resolve/main/plamo-3-translate-2b-Q4_K_M.gguf"
            )
        );
        t.model = "hy-mt2-1.8b-q4_k_m".into();
        assert_eq!(
            t.model_location().unwrap().1.as_deref(),
            Some(
                "https://huggingface.co/tencent/Hy-MT2-1.8B-GGUF/resolve/main/Hy-MT2-1.8B-Q4_K_M.gguf"
            )
        );
        t.model = "hy-mt1.5-7b-q4_k_m".into();
        assert_eq!(
            t.model_location().unwrap().1.as_deref(),
            Some(
                "https://huggingface.co/tencent/HY-MT1.5-7B-GGUF/resolve/main/HY-MT1.5-7B-Q4_K_M.gguf"
            )
        );
        t.model = "hf:someone/repo/sub/model.Q8_0.gguf".into();
        let (path, url) = t.model_location().unwrap();
        assert!(path.ends_with("vvchanger/models/model.Q8_0.gguf"));
        assert_eq!(
            url.as_deref(),
            Some("https://huggingface.co/someone/repo/resolve/main/sub/model.Q8_0.gguf")
        );
        t.model = "/m/x.gguf".into();
        assert_eq!(
            t.model_location().unwrap(),
            (PathBuf::from("/m/x.gguf"), None)
        );
        t.model = "unknown-model".into();
        assert!(t.model_location().is_err());
    }

    #[test]
    fn ignore_phrases() {
        let c = Config::default();
        assert!(c.is_ignored("  "));
        assert!(c.is_ignored("ご視聴ありがとうございました"));
        assert!(c.is_ignored("ご視聴ありがとうございます! ではまた!"));
        assert!(c.is_ignored("チャンネル登録よろしくね。"));
        assert!(c.is_ignored("。"));
        assert!(!c.is_ignored("ではまた明日"));
        assert!(!c.is_ignored("こんにちは"));
    }
}
