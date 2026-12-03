//! HTTP clients for whisper-server (speech recognition) and VOICEVOX (synthesis).

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::Value;

use crate::config::{Config, VoiceParams};
use crate::dsp;

const BODY_LIMIT: u64 = 64 * 1024 * 1024;

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build()
        .into()
}

fn join(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// Returns true when the server answers an HTTP request at `path`.
pub fn ping(base: &str, path: &str) -> bool {
    agent(Duration::from_secs(2))
        .get(join(base, path))
        .call()
        .is_ok()
}

/// A selectable VOICEVOX voice (speaker + style).
#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    pub id: u32,
    pub speaker: String,
    pub style: String,
}

impl Style {
    pub fn label(&self) -> String {
        format!("{} / {}", self.speaker, self.style)
    }
}

#[derive(Deserialize)]
pub(crate) struct SpeakerJson {
    name: String,
    styles: Vec<StyleJson>,
}

#[derive(Deserialize)]
struct StyleJson {
    name: String,
    id: u32,
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

pub struct Voicevox {
    base: String,
    agent: ureq::Agent,
}

impl Voicevox {
    pub fn new(base: &str) -> Self {
        Self {
            base: base.to_string(),
            agent: agent(Duration::from_secs(60)),
        }
    }

    pub fn styles(&self) -> Result<Vec<Style>> {
        let speakers: Vec<SpeakerJson> = self
            .agent
            .get(join(&self.base, "speakers"))
            .call()
            .context("VOICEVOX /speakers failed")?
            .body_mut()
            .read_json()?;
        Ok(parse_styles(speakers))
    }

    /// Synthesizes `text` and returns mono samples at `sample_rate`.
    pub fn synthesize(
        &self,
        text: &str,
        style_id: u32,
        voice: &VoiceParams,
        sample_rate: u32,
    ) -> Result<Vec<f32>> {
        let speaker = style_id.to_string();
        let mut query: Value = self
            .agent
            .post(join(&self.base, "audio_query"))
            .query("text", text)
            .query("speaker", &speaker)
            .send_empty()
            .context("VOICEVOX /audio_query failed")?
            .body_mut()
            .read_json()?;
        apply_voice(&mut query, voice, sample_rate)?;
        let wav = self
            .agent
            .post(join(&self.base, "synthesis"))
            .query("speaker", &speaker)
            .header("Content-Type", "application/json")
            .send(serde_json::to_vec(&query)?)
            .context("VOICEVOX /synthesis failed")?
            .body_mut()
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_vec()?;
        let (samples, rate) = dsp::decode_wav_mono(&wav)?;
        Ok(dsp::resample(&samples, rate, sample_rate))
    }
}

/// Parses a speaker metadata list (VOICEVOX `/speakers` or a model's metas).
pub fn styles_from_json(json: &str) -> Result<Vec<Style>> {
    Ok(parse_styles(
        serde_json::from_str(json).context("invalid speaker metadata")?,
    ))
}

fn parse_styles(speakers: Vec<SpeakerJson>) -> Vec<Style> {
    speakers
        .into_iter()
        .flat_map(|sp| {
            let name = sp.name;
            sp.styles
                .into_iter()
                .filter(|s| s.kind.as_deref().is_none_or(|k| k == "talk"))
                .map(move |s| Style {
                    id: s.id,
                    speaker: name.clone(),
                    style: s.name,
                })
        })
        .collect()
}

pub(crate) fn apply_voice(query: &mut Value, voice: &VoiceParams, sample_rate: u32) -> Result<()> {
    let obj = query
        .as_object_mut()
        .ok_or_else(|| anyhow!("audio_query did not return an object"))?;
    obj.insert("speedScale".into(), voice.speed_scale.into());
    obj.insert("pitchScale".into(), voice.pitch_scale.into());
    obj.insert("intonationScale".into(), voice.intonation_scale.into());
    obj.insert("volumeScale".into(), voice.volume_scale.into());
    obj.insert("outputSamplingRate".into(), sample_rate.into());
    obj.insert("outputStereo".into(), false.into());
    Ok(())
}

/// Synthesizes with the backend selected in the config (embedded VOICEVOX
/// CORE or the VOICEVOX engine over HTTP).
pub fn synthesize(cfg: &Config, text: &str, style_id: u32, sample_rate: u32) -> Result<Vec<f32>> {
    match cfg.embedded_core()? {
        Some(paths) => crate::vvcore::global(&paths, cfg.voicevox_cpu_threads)?.synthesize(
            text,
            style_id,
            &cfg.voice,
            sample_rate,
        ),
        None => {
            Voicevox::new(&cfg.voicevox_url).synthesize(text, style_id, &cfg.voice, sample_rate)
        }
    }
}

/// Lists the voices of the selected backend. For the embedded backend this
/// also initializes VOICEVOX CORE, which takes a few seconds.
pub fn styles(cfg: &Config) -> Result<Vec<Style>> {
    match cfg.embedded_core()? {
        Some(paths) => Ok(crate::vvcore::global(&paths, cfg.voicevox_cpu_threads)?.styles()),
        None => Voicevox::new(&cfg.voicevox_url).styles(),
    }
}

/// Human readable name of the active synthesis backend.
pub fn backend_label(cfg: &Config) -> String {
    match cfg.embedded_core() {
        Ok(Some(paths)) => match crate::vvcore::global(&paths, cfg.voicevox_cpu_threads) {
            // The nixpkgs build reports 0.0.0.
            Ok(core) if core.version != "0.0.0" => {
                format!("VOICEVOX CORE {} (embedded)", core.version)
            }
            Ok(_) => "VOICEVOX CORE (embedded)".into(),
            Err(_) => "VOICEVOX CORE (embedded, failed to load)".into(),
        },
        Ok(None) => format!("VOICEVOX engine {}", cfg.voicevox_url),
        Err(_) => "VOICEVOX CORE (misconfigured)".into(),
    }
}

pub struct Whisper {
    base: String,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct WhisperJson {
    text: String,
}

impl Whisper {
    pub const SAMPLE_RATE: u32 = 16000;

    pub fn new(base: &str) -> Self {
        Self {
            base: base.to_string(),
            agent: agent(Duration::from_secs(120)),
        }
    }

    /// Transcribes 16 kHz mono samples.
    pub fn transcribe(&self, samples_16k: &[f32], language: &str) -> Result<String> {
        let wav = dsp::encode_wav_i16(samples_16k, Self::SAMPLE_RATE)?;
        let boundary = format!(
            "vvchanger{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let body = multipart(
            &boundary,
            &[
                ("response_format", "json"),
                ("language", language),
                ("temperature", "0.0"),
            ],
            ("file", "audio.wav", "audio/wav", &wav),
        );
        let resp: WhisperJson = self
            .agent
            .post(join(&self.base, "inference"))
            .header(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send(body)
            .context("whisper /inference failed")?
            .body_mut()
            .read_json()?;
        Ok(clean_transcript(&resp.text))
    }
}

fn multipart(boundary: &str, fields: &[(&str, &str)], file: (&str, &str, &str, &[u8])) -> Vec<u8> {
    let mut body = Vec::with_capacity(file.3.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    let (name, filename, mime, data) = file;
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Joins whisper's line-split segments, drops non-speech annotations such
/// as `(音楽)` or `[BLANK_AUDIO]`, and trims whitespace.
fn clean_transcript(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' | '（' | '[' | '【' => depth += 1,
            ')' | '）' | ']' | '】' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_skip_non_talk() {
        let json = r#"[{"name":"ずんだもん","speaker_uuid":"x","styles":[
            {"name":"ノーマル","id":3,"type":"talk"},
            {"name":"ハミング","id":3001,"type":"frame_decode"}]}]"#;
        let speakers: Vec<SpeakerJson> = serde_json::from_str(json).unwrap();
        let styles = parse_styles(speakers);
        assert_eq!(styles.len(), 1);
        assert_eq!(styles[0].label(), "ずんだもん / ノーマル");
        assert_eq!(styles[0].id, 3);
    }

    #[test]
    fn voice_params_override_query() {
        let mut q: Value = serde_json::json!({"speedScale": 1.0, "accent_phrases": []});
        let v = VoiceParams {
            speed_scale: 1.5,
            pitch_scale: 0.1,
            ..Default::default()
        };
        apply_voice(&mut q, &v, 48000).unwrap();
        assert_eq!(q["speedScale"], 1.5);
        assert_eq!(q["pitchScale"], 0.1);
        assert_eq!(q["outputSamplingRate"], 48000);
    }

    #[test]
    fn transcript_is_joined() {
        assert_eq!(
            clean_transcript(" 今日は\n いい天気 \n\n"),
            "今日は いい天気"
        );
        assert_eq!(clean_transcript("(音楽)"), "");
        assert_eq!(clean_transcript("[BLANK_AUDIO]\nはい（笑）"), "はい");
    }

    #[test]
    fn multipart_layout() {
        let body = multipart(
            "B",
            &[("language", "ja")],
            ("file", "a.wav", "audio/wav", b"RIFF"),
        );
        let s = String::from_utf8(body).unwrap();
        assert!(
            s.starts_with("--B\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nja\r\n")
        );
        assert!(
            s.contains("filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\r\n--B--\r\n")
        );
    }
}
