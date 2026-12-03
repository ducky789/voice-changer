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
    pub threshold_db: f64,
    pub silence_ms: u32,
    pub min_speech_ms: u32,
    pub max_utterance_s: f64,
    pub half_duplex: bool,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            threshold_db: -40.0,
            silence_ms: 600,
            min_speech_ms: 250,
            max_utterance_s: 15.0,
            half_duplex: true,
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
    /// cache directory on first use) or a path to a `.bin` file.
    pub whisper_model: String,
    /// whisper inference threads; 0 = automatic.
    pub whisper_threads: u16,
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            voicevox_core_dir: None,
            open_jtalk_dict: None,
            voicevox_cpu_threads: 0,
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
                toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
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
    pub fn whisper_model_location(&self) -> (PathBuf, Option<String>) {
        let m = self.whisper_model.trim();
        if m.contains('/') || m.ends_with(".bin") {
            return (PathBuf::from(m), None);
        }
        let file = format!("ggml-{m}.bin");
        let dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("vvchanger")
            .join("models");
        let url = whisper_model_url(m);
        (dir.join(file), Some(url))
    }

    /// True when `text` should be discarded as a known whisper hallucination.
    pub fn is_ignored(&self, text: &str) -> bool {
        let t = text.trim();
        t.is_empty() || self.ignore_phrases.iter().any(|p| p.trim() == t)
    }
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
    fn default_model_depends_on_build() {
        let gpu = cfg!(any(feature = "cuda", feature = "vulkan"));
        assert_eq!(DEFAULT_WHISPER_MODEL == "small", !gpu);
        let (path, url) = Config::default().whisper_model_location();
        assert!(path.ends_with(format!("ggml-{DEFAULT_WHISPER_MODEL}.bin")));
        assert!(url.is_some());
    }

    #[test]
    fn ignore_phrases() {
        let c = Config::default();
        assert!(c.is_ignored("  "));
        assert!(c.is_ignored("ご視聴ありがとうございました"));
        assert!(!c.is_ignored("こんにちは"));
    }
}
