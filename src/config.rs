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

/// Which VOICEVOX implementation synthesizes speech.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// Embedded when a VOICEVOX CORE directory is configured, HTTP otherwise.
    #[default]
    Auto,
    /// VOICEVOX CORE loaded into this process.
    Embedded,
    /// A separately running VOICEVOX engine (`voicevox_url`).
    Http,
}

pub const ENV_CORE_DIR: &str = "VVCHANGER_VOICEVOX_CORE";
pub const ENV_DICT_DIR: &str = "VVCHANGER_OPEN_JTALK_DICT";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// `None` means the host default device.
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub voicevox_backend: Backend,
    /// VOICEVOX CORE directory for the embedded backend
    /// (falls back to the `VVCHANGER_VOICEVOX_CORE` environment variable).
    pub voicevox_core_dir: Option<PathBuf>,
    /// Open JTalk dictionary directory
    /// (falls back to the `VVCHANGER_OPEN_JTALK_DICT` environment variable).
    pub open_jtalk_dict: Option<PathBuf>,
    /// Inference threads of the embedded backend; 0 = library default.
    pub voicevox_cpu_threads: u16,
    pub voicevox_url: String,
    pub whisper_url: String,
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
            voicevox_backend: Backend::Auto,
            voicevox_core_dir: None,
            open_jtalk_dict: None,
            voicevox_cpu_threads: 0,
            voicevox_url: "http://127.0.0.1:50021".into(),
            whisper_url: "http://127.0.0.1:8178".into(),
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

    /// Resolves the embedded VOICEVOX CORE paths, or `None` for the HTTP backend.
    pub fn embedded_core(&self) -> Result<Option<CorePaths>> {
        let env_path = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let dir = self
            .voicevox_core_dir
            .clone()
            .or_else(|| env_path(ENV_CORE_DIR));
        let dict = self
            .open_jtalk_dict
            .clone()
            .or_else(|| env_path(ENV_DICT_DIR));
        match (self.voicevox_backend, dir) {
            (Backend::Http, _) | (Backend::Auto, None) => Ok(None),
            (Backend::Embedded, None) => {
                anyhow::bail!(
                    "voicevox_backend = \"embedded\" needs voicevox_core_dir or ${ENV_CORE_DIR}"
                )
            }
            (_, Some(dir)) => CorePaths::resolve(&dir, dict.as_deref()).map(Some),
        }
    }

    /// True when `text` should be discarded as a known whisper hallucination.
    pub fn is_ignored(&self, text: &str) -> bool {
        let t = text.trim();
        t.is_empty() || self.ignore_phrases.iter().any(|p| p.trim() == t)
    }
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
        assert_eq!(c.voicevox_url, "http://127.0.0.1:50021");
    }

    #[test]
    fn ignore_phrases() {
        let c = Config::default();
        assert!(c.is_ignored("  "));
        assert!(c.is_ignored("ご視聴ありがとうございました"));
        assert!(!c.is_ignored("こんにちは"));
    }
}
