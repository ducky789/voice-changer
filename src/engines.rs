//! Speech recognition (whisper.cpp via whisper-rs) and speech synthesis
//! (VOICEVOX CORE), both running inside this process.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::Value;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
    WhisperVadContext, WhisperVadContextParams,
};

use crate::config::{Config, VoiceParams};

// ---------------------------------------------------------------------------
// VOICEVOX
// ---------------------------------------------------------------------------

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
struct SpeakerJson {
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

/// Parses VOICEVOX speaker metadata (a voice model's metas JSON) and keeps
/// the talk styles.
pub fn styles_from_json(json: &str) -> Result<Vec<Style>> {
    let speakers: Vec<SpeakerJson> =
        serde_json::from_str(json).context("invalid speaker metadata")?;
    Ok(speakers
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
        .collect())
}

/// Overrides the user adjustable fields of an audio query.
pub(crate) fn apply_voice(query: &mut Value, voice: &VoiceParams, sample_rate: u32) -> Result<()> {
    let obj = query
        .as_object_mut()
        .ok_or_else(|| anyhow!("audio query is not a JSON object"))?;
    obj.insert("speedScale".into(), voice.speed_scale.into());
    obj.insert("pitchScale".into(), voice.pitch_scale.into());
    obj.insert("intonationScale".into(), voice.intonation_scale.into());
    obj.insert("volumeScale".into(), voice.volume_scale.into());
    obj.insert("outputSamplingRate".into(), sample_rate.into());
    obj.insert("outputStereo".into(), false.into());
    Ok(())
}

fn core(cfg: &Config) -> Result<&'static crate::vvcore::Core> {
    crate::vvcore::global(&cfg.core_paths()?, cfg.voicevox_cpu_threads)
}

/// Synthesizes `text` and returns mono samples at `sample_rate`.
pub fn synthesize(cfg: &Config, text: &str, style_id: u32, sample_rate: u32) -> Result<Vec<f32>> {
    core(cfg)?.synthesize(text, style_id, &cfg.voice, sample_rate)
}

/// Synthesizes `text` in pieces, handing each to `on_chunk` as soon as it
/// is ready (see [`crate::vvcore::Core::synthesize_chunks`]).
pub fn synthesize_chunks(
    cfg: &Config,
    text: &str,
    style_id: u32,
    sample_rate: u32,
    on_chunk: &mut dyn FnMut(Vec<f32>) -> bool,
) -> Result<()> {
    core(cfg)?.synthesize_chunks(text, style_id, &cfg.voice, sample_rate, on_chunk)
}

/// Accent phrases of `text` from Open JTalk (no voice model needed).
pub fn analyze(cfg: &Config, text: &str) -> Result<Value> {
    core(cfg)?.analyze(text)
}

/// Lists the voices. The first call initializes VOICEVOX CORE.
pub fn styles(cfg: &Config) -> Result<Vec<Style>> {
    Ok(core(cfg)?.styles())
}

/// Human readable name of the synthesis engine.
pub fn voicevox_label(cfg: &Config) -> String {
    match core(cfg) {
        // The nixpkgs build reports 0.0.0.
        Ok(c) if c.version != "0.0.0" => format!("VOICEVOX CORE {}", c.version),
        Ok(_) => "VOICEVOX CORE".into(),
        Err(_) => "VOICEVOX CORE (not loaded)".into(),
    }
}

// ---------------------------------------------------------------------------
// whisper
// ---------------------------------------------------------------------------

pub const WHISPER_SAMPLE_RATE: u32 = 16000;

/// The whisper.cpp backend compiled into this build.
pub const ACCELERATION: &str = if cfg!(feature = "cuda") {
    "CUDA"
} else if cfg!(feature = "vulkan") {
    "Vulkan"
} else {
    "CPU"
};

/// Held while a ggml copy sets up its GPU backend. Irodori sets ggml
/// environment variables for its own copy during that time (see
/// `irodori.rs`); whisper's copy must not see them.
pub static GPU_INIT: Mutex<()> = Mutex::new(());

pub struct Whisper {
    // The state keeps the model alive too; held here for clarity.
    _ctx: WhisperContext,
    /// Working buffers of whisper. Kept and reused: creating a state
    /// allocates GPU buffers and the first inference on it is slow.
    state: Mutex<WhisperState>,
    pub model_path: PathBuf,
}

/// Loaded models (the mic's and the listening side's, which may be the
/// same). Only successfully loaded models are cached, so a failed download
/// can be retried.
static WHISPERS: Mutex<Vec<Arc<Whisper>>> = Mutex::new(Vec::new());

/// Returns the whisper model for the user's own speech.
pub fn whisper(cfg: &Config, progress: &dyn Fn(String)) -> Result<Arc<Whisper>> {
    whisper_model(cfg, &cfg.whisper_model, progress)
}

/// Returns the loaded whisper model `name` (see
/// [`crate::config::whisper_model_location`]), downloading it first when
/// it is given by name and not cached yet. `progress` receives status
/// messages.
pub fn whisper_model(cfg: &Config, name: &str, progress: &dyn Fn(String)) -> Result<Arc<Whisper>> {
    let mut cache = WHISPERS.lock().unwrap();
    let (path, url) = crate::config::whisper_model_location(name);
    if let Some(w) = cache.iter().find(|w| w.model_path == path) {
        return Ok(w.clone());
    }
    if !path.exists() {
        let url = url.ok_or_else(|| anyhow!("whisper model not found: {}", path.display()))?;
        download(&url, &path, progress).with_context(|| format!("failed to download {url}"))?;
    }
    progress(format!(
        "whisper モデルを読み込んでいます: {}",
        path.display()
    ));
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("non UTF-8 model path"))?;
    let mut params = WhisperContextParameters::default();
    params
        .use_gpu(cfg.whisper_use_gpu)
        .gpu_device(cfg.whisper_gpu_device)
        .flash_attn(cfg.whisper_flash_attn);
    let ctx = {
        let _gpu = GPU_INIT.lock().unwrap();
        WhisperContext::new_with_params(path_str, params)
    }
    .map_err(|e| anyhow!("failed to load whisper model {}: {e}", path.display()))?;
    let state = ctx
        .create_state()
        .map_err(|e| anyhow!("failed to create whisper state: {e}"))?;
    let w = Arc::new(Whisper {
        _ctx: ctx,
        state: Mutex::new(state),
        model_path: path,
    });
    // The first inference compiles GPU kernels / shaders and sets up
    // buffers, which can take seconds; do it now rather than on the user's
    // first utterance.
    progress("whisper を準備しています…".into());
    w.transcribe(
        &vec![0.0; WHISPER_SAMPLE_RATE as usize],
        &cfg.language,
        cfg.whisper_threads,
        cfg.whisper_short_window,
    )?;
    cache.push(w.clone());
    Ok(w)
}

impl Whisper {
    /// Transcribes 16 kHz mono samples spoken in `language`.
    /// `short_window` uses a shorter encoder window (see `audio_ctx`):
    /// about twice as fast for short utterances.
    pub fn transcribe(
        &self,
        samples_16k: &[f32],
        language: &str,
        threads: u16,
        short_window: bool,
    ) -> Result<String> {
        transcribe_with(
            &mut self.state.lock().unwrap(),
            samples_16k,
            language,
            threads,
            short_window,
        )
    }

    /// Transcribes 16 kHz mono samples in any language and returns the text
    /// with the detected language code (`en`, `ja`, ...).
    pub fn transcribe_detect(&self, samples_16k: &[f32], threads: u16) -> Result<(String, String)> {
        let mut state = self.state.lock().unwrap();
        // The full window: the short one is only tested with Japanese.
        let text = transcribe_with(&mut state, samples_16k, "auto", threads, false)?;
        let lang = whisper_rs::get_lang_str(state.full_lang_id_from_state())
            .unwrap_or("")
            .to_string();
        Ok((text, lang))
    }

    pub fn label(&self) -> String {
        let name = self
            .model_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("whisper.cpp ({name}, {})", ACCELERATION)
    }
}

// ---------------------------------------------------------------------------
// Speech check (Silero VAD)
// ---------------------------------------------------------------------------

/// Silero VAD in whisper.cpp's format (885 KB).
const SILERO_MODEL: &str = "ggml-silero-v6.2.0.bin";
const SILERO_URL: &str =
    "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin";
/// Silero rates one window of 512 samples (32 ms at 16 kHz).
const SILERO_WINDOW_S: f32 = 512.0 / WHISPER_SAMPLE_RATE as f32;
/// Windows rated at least this likely to be speech count as speech.
const SILERO_SPEECH_PROB: f32 = 0.5;
/// Utterances with less speech than this are not sent to whisper.
pub const MIN_SPEECH_S: f32 = 0.2;

static SILERO: Mutex<Option<WhisperVadContext>> = Mutex::new(None);

/// Loads Silero VAD (downloading it on first use) unless it is loaded.
pub fn load_speech_check(progress: &dyn Fn(String)) -> Result<()> {
    let mut slot = SILERO.lock().unwrap();
    if slot.is_some() {
        return Ok(());
    }
    let path = crate::config::models_dir().join(SILERO_MODEL);
    if !path.exists() {
        download(SILERO_URL, &path, progress)
            .with_context(|| format!("failed to download {SILERO_URL}"))?;
    }
    let mut params = WhisperVadContextParams::new();
    params.set_n_threads(2);
    params.set_use_gpu(false);
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("non UTF-8 model path"))?;
    *slot = Some(
        WhisperVadContext::new(path_str, params)
            .map_err(|e| anyhow!("failed to load {}: {e}", path.display()))?,
    );
    Ok(())
}

/// Seconds of human speech that Silero VAD finds in 16 kHz `samples`.
/// Unlike the energy VAD it tells voices from noise (clicks, fans,
/// typing), which whisper would otherwise turn into made-up text.
pub fn speech_seconds(samples_16k: &[f32], progress: &dyn Fn(String)) -> Result<f32> {
    load_speech_check(progress)?;
    let mut slot = SILERO.lock().unwrap();
    let vad = slot.as_mut().expect("loaded above");
    vad.detect_speech(samples_16k)
        .map_err(|e| anyhow!("Silero VAD failed: {e}"))?;
    let windows = vad
        .probabilities()
        .iter()
        .filter(|&&p| p >= SILERO_SPEECH_PROB)
        .count();
    Ok(windows as f32 * SILERO_WINDOW_S)
}

/// whisper's encoder always works on a 30 s window (1500 frames of 20 ms).
/// Utterances are a few seconds long, so a shorter window is much faster:
/// with kotoba-whisper on a GTX 1650, 15 s takes 0.5 s instead of 1.1 s.
/// Windows close to the length of the audio make whisper repeat or drop
/// words, and 10 s turned "うん" into "プン!"; 15 s, or the audio plus
/// 3 s when longer, gave the same text as the full window on every test
/// sentence.
const SHORT_WINDOW_S: f32 = 15.0;
const WINDOW_MARGIN_S: f32 = 3.0;

/// Encoder frames for `samples` of 16 kHz audio with the short window.
fn audio_ctx(samples: usize) -> i32 {
    let secs = samples as f32 / WHISPER_SAMPLE_RATE as f32;
    let window = SHORT_WINDOW_S.max(secs + WINDOW_MARGIN_S);
    ((window * 50.0).ceil() as i32).min(1500)
}

/// Segments with a higher no-speech probability are dropped.
const NO_SPEECH_PROB: f32 = 0.6;

fn transcribe_with(
    state: &mut WhisperState,
    samples_16k: &[f32],
    language: &str,
    threads: u16,
    short_window: bool,
) -> Result<String> {
    let threads = match threads {
        0 => std::thread::available_parallelism().map_or(4, |n| n.get().min(8)),
        n => n as usize,
    };
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_language(Some(language));
    params.set_n_threads(threads as i32);
    params.set_temperature(0.0);
    // Utterances are independent; carrying context over invites repeats.
    params.set_no_context(true);
    params.set_suppress_blank(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);

    if short_window {
        params.set_audio_ctx(audio_ctx(samples_16k.len()));
    }

    // whisper needs at least ~1 s of audio; pad short utterances with silence.
    let min_len = WHISPER_SAMPLE_RATE as usize * 11 / 10;
    let padded;
    let input = if samples_16k.len() < min_len {
        padded = {
            let mut v = samples_16k.to_vec();
            v.resize(min_len, 0.0);
            v
        };
        &padded[..]
    } else {
        samples_16k
    };

    state
        .full(params, input)
        .map_err(|e| anyhow!("whisper inference failed: {e}"))?;
    // Segments whisper itself rates as probably not speech are where it
    // makes up text from noise ("ご視聴ありがとうございました").
    let text: Vec<String> = state
        .as_iter()
        .inspect(|seg| {
            if std::env::var_os("VVCHANGER_DEBUG_WHISPER").is_some() {
                eprintln!(
                    "whisper segment: no_speech={:.2} {:?}",
                    seg.no_speech_probability(),
                    seg.to_string()
                );
            }
        })
        .filter(|seg| seg.no_speech_probability() < NO_SPEECH_PROB)
        .map(|seg| seg.to_string())
        .collect::<Vec<_>>();
    Ok(clean_transcript(&drop_repeated_segments(text).join("\n")))
}

/// Drops a segment that repeats the one before it (punctuation and
/// spaces aside). whisper sometimes decodes the end of an utterance twice
/// ("よろしくお願いします よろしくお願いします"); a real repeat of a whole
/// sentence in one breath is rare. Short ones ("はい はい") are kept.
fn drop_repeated_segments(segments: Vec<String>) -> Vec<String> {
    let key = |s: &str| -> String { s.chars().filter(|c| c.is_alphanumeric()).collect() };
    let mut out: Vec<String> = Vec::new();
    for seg in segments {
        let k = key(&seg);
        if k.chars().count() >= 4 && out.last().is_some_and(|prev| key(prev) == k) {
            continue;
        }
        out.push(seg);
    }
    out
}

/// Downloads `url` to `dest` through a `.part` file, reporting progress.
pub(crate) fn download(url: &str, dest: &Path, progress: &dyn Fn(String)) -> Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    progress(format!("モデルをダウンロードしています: {url}"));
    // A connect timeout makes ureq fall back to the next address (e.g. IPv4
    // when IPv6 is unroutable) instead of hanging on the first one.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(20)))
        .timeout_recv_response(Some(std::time::Duration::from_secs(60)))
        .build()
        .into();
    let resp = agent.get(url).call()?;
    let total: Option<u64> = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let mut reader = resp.into_body().into_reader();
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let mut file = std::fs::File::create(&part)?;
    let mut buf = vec![0u8; 1 << 16];
    let (mut done, mut next_report) = (0u64, 0u64);
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        done += n as u64;
        if done >= next_report {
            next_report = done + 50 * 1024 * 1024;
            let mb = done / (1024 * 1024);
            progress(match total {
                Some(t) => format!("ダウンロード中 {mb} / {} MB", t / (1024 * 1024)),
                None => format!("ダウンロード中 {mb} MB"),
            });
        }
    }
    file.sync_all()?;
    if total.is_some_and(|t| t != done) {
        let _ = std::fs::remove_file(&part);
        anyhow::bail!("download truncated ({done} bytes)");
    }
    std::fs::rename(&part, dest)?;
    progress(format!("ダウンロード完了: {}", dest.display()));
    Ok(())
}

/// Joins whisper's segments, drops non-speech annotations such as `(音楽)`
/// or `[BLANK_AUDIO]`, and trims whitespace.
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
    fn repeated_segments_are_dropped() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            drop_repeated_segments(v(&[
                "今日は",
                "よろしくお願いします",
                "よろしくお願いします。"
            ])),
            v(&["今日は", "よろしくお願いします"])
        );
        assert_eq!(
            drop_repeated_segments(v(&["はい", "はい"])),
            v(&["はい", "はい"])
        );
        assert_eq!(
            drop_repeated_segments(v(&["お願いします", "了解", "お願いします"])),
            v(&["お願いします", "了解", "お願いします"])
        );
    }

    #[test]
    fn short_window_covers_the_audio() {
        let sr = WHISPER_SAMPLE_RATE as usize;
        assert_eq!(audio_ctx(sr), 750, "15 s for short utterances");
        assert_eq!(audio_ctx(14 * sr), 850, "audio + 3 s");
        assert_eq!(audio_ctx(40 * sr), 1500, "never above 30 s");
    }

    #[test]
    fn styles_skip_non_talk() {
        let json = r#"[{"name":"ずんだもん","speaker_uuid":"x","styles":[
            {"name":"ノーマル","id":3,"type":"talk"},
            {"name":"ハミング","id":3001,"type":"frame_decode"}]}]"#;
        let styles = styles_from_json(json).unwrap();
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
    fn transcript_is_cleaned() {
        assert_eq!(
            clean_transcript(" 今日は\n いい天気 \n\n"),
            "今日は いい天気"
        );
        assert_eq!(clean_transcript("(音楽)"), "");
        assert_eq!(clean_transcript("[BLANK_AUDIO]\nはい（笑）"), "はい");
    }
}
