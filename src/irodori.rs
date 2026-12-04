//! Irodori-TTS (Aratako, MIT): a Japanese flow-matching TTS, run by
//! CrispASR's ggml runtime. Its C ABI (`include/crispasr_session.h`) is
//! loaded at runtime with `dlopen`, like VOICEVOX CORE and llama.cpp.
//!
//! CrispASR brings its own ggml, renamed to `libcrispasr-ggml*` by
//! nix/crispasr.nix so that it does not get mixed up with llama.cpp's.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;

use crate::config::{Config, IrodoriConfig};

type Session = c_void;

/// `crispasr_open_params_v1` (abi_version 2) from crispasr_c_api.cpp.
#[repr(C)]
struct OpenParams {
    abi_version: c_int,
    n_threads: c_int,
    use_gpu: c_int,
    verbosity: c_int,
    flash_attn: c_int,
    n_gpu_layers: c_int,
    reserved: [c_int; 6],
}

struct Api {
    open: unsafe extern "C" fn(*const c_char, *const c_char, *const OpenParams) -> *mut Session,
    close: unsafe extern "C" fn(*mut Session),
    set_codec_path: unsafe extern "C" fn(*mut Session, *const c_char) -> c_int,
    set_instruct: unsafe extern "C" fn(*mut Session, *const c_char) -> c_int,
    set_voice_samples: unsafe extern "C" fn(*mut Session, *const f32, i32, i32, *const c_char) -> c_int,
    set_tts_steps: unsafe extern "C" fn(*mut Session, c_int) -> c_int,
    set_tts_seed: unsafe extern "C" fn(*mut Session, u64) -> c_int,
    synthesize: unsafe extern "C" fn(*mut Session, *const c_char, *mut c_int) -> *mut f32,
    output_sample_rate: unsafe extern "C" fn(*mut Session) -> c_int,
    last_synth_error: unsafe extern "C" fn(*mut Session) -> *const c_char,
    pcm_free: unsafe extern "C" fn(*mut f32),
    set_gpu_backend: unsafe extern "C" fn(*const c_char),
    // Must outlive the function pointers above.
    _lib: Library,
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the signature matches crispasr_session.h.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("symbol {} not found in libcrispasr", $name))?
    };
}

impl Api {
    fn load(path: &Path) -> Result<Self> {
        // SAFETY: loading a shared library runs its initializers; we trust
        // the configured CrispASR installation.
        let lib = unsafe { Library::new(path) }
            .with_context(|| format!("cannot load {}", path.display()))?;
        Ok(Self {
            open: sym!(lib, "crispasr_session_open_with_params"),
            close: sym!(lib, "crispasr_session_close"),
            set_codec_path: sym!(lib, "crispasr_session_set_codec_path"),
            set_instruct: sym!(lib, "crispasr_session_set_instruct"),
            set_voice_samples: sym!(lib, "crispasr_session_set_voice_samples"),
            set_tts_steps: sym!(lib, "crispasr_session_set_tts_steps"),
            set_tts_seed: sym!(lib, "crispasr_session_set_tts_seed"),
            synthesize: sym!(lib, "crispasr_session_synthesize"),
            output_sample_rate: sym!(lib, "crispasr_session_output_sample_rate"),
            last_synth_error: sym!(lib, "crispasr_session_last_synth_error"),
            pcm_free: sym!(lib, "crispasr_pcm_free"),
            set_gpu_backend: sym!(lib, "crispasr_set_gpu_backend"),
            _lib: lib,
        })
    }
}

/// A downloadable Irodori model: (name, model GGUF, codec GGUF, Hugging
/// Face repository). Each model has its own DAC-VAE codec file.
pub struct ModelInfo {
    pub name: &'static str,
    pub label: &'static str,
    model: &'static str,
    codec: &'static str,
    repo: &'static str,
    /// Takes a voice description (`instruct`).
    pub voice_design: bool,
}

pub const MODELS: &[ModelInfo] = &[
    ModelInfo {
        name: "600m-v3-voicedesign",
        label: "600M VoiceDesign",
        model: "irodori-tts-600m-v3-voicedesign-q4_k.gguf",
        codec: "dacvae-ja-32dim-f16.gguf",
        repo: "cstr/irodori-tts-voicedesign-GGUF",
        voice_design: true,
    },
    ModelInfo {
        name: "500m-v3",
        label: "500M",
        model: "irodori-tts-500m-v3-q4_k.gguf",
        codec: "dacvae-ja-32dim-f16.gguf",
        repo: "cstr/irodori-tts-GGUF",
        voice_design: false,
    },
];

pub fn model_info(name: &str) -> Option<&'static ModelInfo> {
    MODELS.iter().find(|m| m.name == name)
}

/// Model and codec files of `cfg.model`, downloading them when the model
/// is given by name and not cached yet. A `.gguf` path needs `cfg.codec`.
fn model_files(cfg: &IrodoriConfig, progress: &dyn Fn(String)) -> Result<(PathBuf, PathBuf)> {
    if cfg.model.ends_with(".gguf") {
        let codec = cfg
            .codec
            .clone()
            .ok_or_else(|| anyhow!("irodori.codec must be set when irodori.model is a path"))?;
        return Ok((PathBuf::from(&cfg.model), codec));
    }
    let info = model_info(&cfg.model).ok_or_else(|| {
        let names: Vec<_> = MODELS.iter().map(|m| m.name).collect();
        anyhow!(
            "unknown Irodori model {:?} (known: {}, or a .gguf path)",
            cfg.model,
            names.join(", ")
        )
    })?;
    let dir = crate::config::models_dir().join(format!("irodori-{}", info.name));
    let fetch = |file: &str| -> Result<PathBuf> {
        let path = dir.join(file);
        if !path.exists() {
            let url = format!("https://huggingface.co/{}/resolve/main/{file}", info.repo);
            crate::engines::download(&url, &path, progress)
                .with_context(|| format!("failed to download {url}"))?;
        }
        Ok(path)
    };
    let model = fetch(info.model)?;
    let codec = match &cfg.codec {
        Some(c) => c.clone(),
        None => fetch(info.codec)?,
    };
    Ok((model, codec))
}

fn cstring(p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| anyhow!("NUL in path {}", p.display()))
}

pub struct Irodori {
    api: &'static Api,
    session: *mut Session,
    sample_rate: u32,
    model_name: String,
    /// The session is not documented as thread safe.
    lock: Mutex<()>,
}

// SAFETY: `session` is only used while holding `lock`.
unsafe impl Send for Irodori {}
unsafe impl Sync for Irodori {}

impl Drop for Irodori {
    fn drop(&mut self) {
        // SAFETY: opened in `open`, closed once.
        unsafe { (self.api.close)(self.session) };
    }
}

impl Irodori {
    fn open(api: &'static Api, cfg: &IrodoriConfig, progress: &dyn Fn(String)) -> Result<Self> {
        let reference = reference(cfg)?;
        let (model, codec) = model_files(cfg, progress)?;
        progress(format!("Irodori-TTS を読み込んでいます: {}", model.display()));
        let threads = match cfg.threads {
            0 => std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as c_int,
            n => n as c_int,
        };
        let params = OpenParams {
            abi_version: 2,
            n_threads: threads,
            use_gpu: cfg.use_gpu as c_int,
            // VVCHANGER_DEBUG_IRODORI=1 or 2: CrispASR's own log on stderr.
            verbosity: std::env::var("VVCHANGER_DEBUG_IRODORI")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            flash_attn: 1,
            n_gpu_layers: -1,
            reserved: [0; 6],
        };
        let model_c = cstring(&model)?;
        let codec_c = cstring(&codec)?;
        let backend = CString::new("irodori-tts")?;
        // SAFETY: valid NUL-terminated strings and params for each call;
        // the session is checked for NULL before use.
        unsafe {
            if !cfg.gpu_backend.is_empty() {
                let b = CString::new(cfg.gpu_backend.as_str())?;
                (api.set_gpu_backend)(b.as_ptr());
            }
            let session = {
                let _gpu = crate::engines::GPU_INIT.lock().unwrap();
                // Read by CrispASR's ggml when it sets up the GPU:
                // - Vulkan's integer dot product kernels (Q4_K weights x
                //   activations quantized to Q8_1) turn the DiT output
                //   into NaN (silence) on a GTX 1650 once the text has
                //   more than 8 tokens.
                // - The codec runs on the CPU under Vulkan by default (a
                //   precaution); on the GPU it is 3x faster and verified
                //   correct here.
                let vars = [
                    ("GGML_VK_DISABLE_INTEGER_DOT_PRODUCT", !cfg.gpu_int_dot),
                    ("CRISPASR_IRODORI_CODEC_GPU", cfg.codec_gpu),
                ];
                for (k, on) in vars {
                    if on && std::env::var_os(k).is_none() {
                        std::env::set_var(k, "1");
                    }
                }
                let s = (api.open)(model_c.as_ptr(), backend.as_ptr(), &params);
                for (k, on) in vars {
                    if on {
                        std::env::remove_var(k);
                    }
                }
                s
            };
            if session.is_null() {
                bail!("failed to load the Irodori model {}", model.display());
            }
            // Close the session if a later step fails.
            let mut this = Self {
                sample_rate: 0,
                model_name: model
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                lock: Mutex::new(()),
                session,
                api,
            };
            if (this.api.set_codec_path)(session, codec_c.as_ptr()) != 0 {
                bail!("failed to load the codec {}", codec.display());
            }
            // The base model has no caption encoder; a .gguf path may be
            // either, and the library ignores what it cannot use.
            let voice_design = model_info(&cfg.model).is_none_or(|m| m.voice_design);
            if voice_design && !cfg.instruct.trim().is_empty() {
                let text = CString::new(cfg.instruct.trim())?;
                (this.api.set_instruct)(session, text.as_ptr());
            }
            if let Some(reference) = reference {
                let pcm = reference_samples(reference)?;
                let n = i32::try_from(pcm.0.len())?;
                if (this.api.set_voice_samples)(session, pcm.0.as_ptr(), n, pcm.1 as i32, std::ptr::null()) != 0 {
                    bail!(
                        "failed to use {} as the reference voice (it must be a WAV file, and the codec \
                         must contain the DAC-VAE encoder; run with VVCHANGER_DEBUG_IRODORI=1 for details)",
                        reference.display()
                    );
                }
            }
            (this.api.set_tts_steps)(session, cfg.steps.max(1) as c_int);
            // A fixed seed keeps the voice the same from one sentence to
            // the next (without a reference the model invents a speaker).
            (this.api.set_tts_seed)(session, cfg.seed);
            let rate = (this.api.output_sample_rate)(session);
            this.sample_rate = if rate > 0 { rate as u32 } else { 48000 };
            Ok(this)
        }
    }

    /// Synthesizes `text` and returns mono samples and their sample rate.
    /// `frames`: the output length in codec frames (40 ms each); None lets
    /// the model's duration predictor choose.
    pub fn synthesize(&self, text: &str, frames: Option<u32>) -> Result<(Vec<f32>, u32)> {
        let text = CString::new(text)?;
        let _guard = self.lock.lock().unwrap();
        let mut n: c_int = 0;
        // SAFETY: the session is valid; the PCM is copied and freed. The
        // variable is read by CrispASR during this call only (the lock
        // keeps calls apart).
        unsafe {
            if let Some(f) = frames {
                std::env::set_var(T_LATENT_VAR, f.to_string());
            }
            let pcm = (self.api.synthesize)(self.session, text.as_ptr(), &mut n);
            if frames.is_some() {
                std::env::remove_var(T_LATENT_VAR);
            }
            if pcm.is_null() {
                let err = (self.api.last_synth_error)(self.session);
                let msg = if err.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(err).to_string_lossy().into_owned()
                };
                bail!("Irodori-TTS synthesis failed: {msg}");
            }
            let samples = std::slice::from_raw_parts(pcm, n.max(0) as usize).to_vec();
            (self.api.pcm_free)(pcm);
            Ok((samples, self.sample_rate))
        }
    }

    pub fn label(&self) -> String {
        format!("Irodori-TTS ({})", self.model_name)
    }
}

/// Silence in a reference voice: long pauses carry only background noise,
/// which the model imitates along with the voice.
const REFERENCE_SILENCE: crate::dsp::Squeeze = crate::dsp::Squeeze {
    below_db: 30.0,
    lead: 0.05,
    gap: 0.2,
    tail: 0.05,
};
/// Silence in synthesized speech: the start is trimmed to speak sooner,
/// the end keeps a pause before the next sentence.
const OUTPUT_SILENCE: crate::dsp::Squeeze = crate::dsp::Squeeze {
    below_db: 40.0,
    lead: 0.03,
    gap: 0.3,
    tail: 0.15,
};

/// The reference WAV as mono samples, with its silent stretches cut.
fn reference_samples(path: &Path) -> Result<(Vec<f32>, u32)> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let (pcm, rate) =
        crate::dsp::decode_wav_mono(&bytes).with_context(|| format!("reading {}", path.display()))?;
    Ok((crate::dsp::squeeze_silence(&pcm, rate, &REFERENCE_SILENCE), rate))
}

/// Read by CrispASR on each synthesis: the output length in codec frames,
/// instead of the duration predictor's.
const T_LATENT_VAR: &str = "CRISPASR_IRODORI_T_LATENT";
/// One codec frame: 1920 samples at 48 kHz.
const FRAME_SECONDS: f32 = 0.04;
/// Length of a pause between accent phrases (a comma).
const PAUSE_SECONDS: f32 = 0.25;
/// Silence the model puts around a sentence (its own predictions carry
/// about 0.8 s).
const EDGE_SECONDS: f32 = 0.6;

/// Output length for `text` at `cfg.irodori.mora_rate`, from the moras and
/// pauses Open JTalk finds (estimated from the characters without it);
/// None when the rate is off (the model then predicts the length, which
/// for a short sentence can leave room for invented speech).
fn fixed_frames(cfg: &Config, text: &str) -> Option<u32> {
    let rate = cfg.irodori.mora_rate;
    if rate <= 0.0 {
        return None;
    }
    let (moras, pauses) = crate::engines::analyze(cfg, text)
        .map(|a| count_moras(&a))
        .unwrap_or_else(|_| estimate_moras(text));
    if moras == 0 {
        return None;
    }
    let seconds = moras as f32 / rate + pauses as f32 * PAUSE_SECONDS + EDGE_SECONDS;
    Some((seconds / FRAME_SECONDS).round() as u32)
}

/// Rough moras and pauses of `text` from its characters: a kana is one
/// mora (small ones join the one before), a kanji about two, a Latin
/// letter or digit one; commas are pauses.
fn estimate_moras(text: &str) -> (usize, usize) {
    let mut moras = 0;
    let mut pauses = 0;
    for c in text.chars() {
        match c {
            'ゃ' | 'ゅ' | 'ょ' | 'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ' | 'ャ' | 'ュ' | 'ョ' | 'ァ' | 'ィ' | 'ゥ'
            | 'ェ' | 'ォ' => {}
            '、' | ',' | '，' => pauses += 1,
            '\u{3041}'..='\u{309f}' | '\u{30a0}'..='\u{30ff}' => moras += 1,
            '\u{4e00}'..='\u{9fff}' | '々' => moras += 2,
            c if c.is_alphanumeric() => moras += 1,
            _ => {}
        }
    }
    (moras, pauses)
}

/// Moras and pauses in Open JTalk's accent phrases.
fn count_moras(phrases: &serde_json::Value) -> (usize, usize) {
    let phrases = phrases.as_array().map_or(&[][..], |a| a.as_slice());
    let moras = phrases
        .iter()
        .map(|p| p["moras"].as_array().map_or(0, |m| m.len()))
        .sum();
    let pauses = phrases.iter().filter(|p| !p["pause_mora"].is_null()).count();
    (moras, pauses)
}

/// The loaded model and the settings it was opened with: changing a
/// setting that is applied at load time reopens it.
static IRODORI: Mutex<Option<(IrodoriConfig, std::sync::Arc<Irodori>)>> = Mutex::new(None);
/// The library is loaded once and never unloaded (ggml's GPU backends
/// keep global state). A failed load is cached: restart to retry.
static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();

fn api(cfg: &Config) -> Result<&'static Api> {
    API.get_or_init(|| {
        cfg.crispasr_dir()
            .and_then(|dir| Api::load(&dir.join("lib").join("libcrispasr.so")))
            .map_err(|e| format!("{e:#}"))
    })
    .as_ref()
    .map_err(|e| anyhow!("CrispASR: {e}"))
}

/// Returns the Irodori instance for the current settings, loading it (and
/// downloading the model) on first use.
pub fn irodori(cfg: &Config, progress: &dyn Fn(String)) -> Result<std::sync::Arc<Irodori>> {
    let mut slot = IRODORI.lock().unwrap();
    // The speaking rate is applied per sentence, not at load time.
    let wanted = IrodoriConfig {
        mora_rate: 0.0,
        ..cfg.irodori.clone()
    };
    if let Some((c, i)) = slot.as_ref()
        && *c == wanted
    {
        return Ok(i.clone());
    }
    let api = api(cfg)?;
    // Free the old model (GPU memory) before loading the new one.
    *slot = None;
    let i = std::sync::Arc::new(Irodori::open(api, &cfg.irodori, progress)?);
    *slot = Some((wanted, i.clone()));
    Ok(i)
}

/// Synthesizes `text` with Irodori-TTS and returns mono samples at
/// `sample_rate`.
pub fn synthesize(cfg: &Config, text: &str, sample_rate: u32) -> Result<Vec<f32>> {
    let i = irodori(cfg, &|_| {})?;
    let (samples, rate) = i.synthesize(text, fixed_frames(cfg, text))?;
    let samples = crate::dsp::squeeze_silence(&samples, rate, &OUTPUT_SILENCE);
    let gain = cfg.voice.volume_scale as f32;
    let mut out = crate::dsp::resample(&samples, rate, sample_rate);
    if gain != 1.0 {
        out.iter_mut()
            .for_each(|s| *s = (*s * gain).clamp(-1.0, 1.0));
    }
    Ok(out)
}

/// Synthesizes `text` one sentence at a time, handing each to `on_chunk`
/// as soon as it is ready: playback starts after the first sentence
/// instead of the whole utterance. Stops when `on_chunk` returns false.
pub fn synthesize_chunks(
    cfg: &Config,
    text: &str,
    sample_rate: u32,
    on_chunk: &mut dyn FnMut(Vec<f32>) -> bool,
) -> Result<()> {
    for sentence in sentences(text) {
        if !on_chunk(synthesize(cfg, &sentence, sample_rate)?) {
            break;
        }
    }
    Ok(())
}

/// Splits after sentence-ending punctuation. A piece too short to be
/// worth a separate call ("はい。") is joined to the next one.
fn sentences(text: &str) -> Vec<String> {
    const MIN_CHARS: usize = 6;
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        cur.push(c);
        if matches!(c, '。' | '！' | '？' | '!' | '?' | '\n') && cur.trim().chars().count() >= MIN_CHARS {
            out.push(cur.trim().to_string());
            cur.clear();
        }
    }
    if !cur.trim().is_empty() {
        match out.last_mut() {
            Some(last) if cur.trim().chars().count() < MIN_CHARS => last.push_str(cur.trim()),
            _ => out.push(cur.trim().to_string()),
        }
    }
    out
}

/// The reference voice to imitate, checked before the model is
/// downloaded or loaded. A VoiceDesign model takes its voice from
/// `instruct` and ignores the reference: its published codec has no
/// encoder, so cloning would fail. A custom `codec` is left to CrispASR.
fn reference(cfg: &IrodoriConfig) -> Result<Option<&Path>> {
    let Some(reference) = cfg.reference.as_deref() else {
        return Ok(None);
    };
    if cfg.codec.is_none() && model_info(&cfg.model).is_some_and(|m| m.voice_design) {
        return Ok(None);
    }
    if !reference.is_file() {
        bail!("the reference voice {} does not exist", reference.display());
    }
    Ok(Some(reference))
}

/// Display label of the configured voice.
pub fn voice_label(cfg: &IrodoriConfig) -> String {
    let model = model_info(&cfg.model).map_or("custom", |m| m.label);
    if model_info(&cfg.model).is_some_and(|m| m.voice_design) {
        format!("Irodori {model} (説明文)")
    } else if reference(cfg).is_ok_and(|r| r.is_some()) {
        format!("Irodori {model} (参照音声)")
    } else {
        format!("Irodori {model}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_ignored_by_voice_design() {
        let wav = std::env::temp_dir().join("vvc-irodori-ref-test.wav");
        std::fs::write(&wav, b"").unwrap();
        let mut cfg = IrodoriConfig {
            model: "600m-v3-voicedesign".into(),
            reference: Some(wav.clone()),
            ..Default::default()
        };
        assert_eq!(reference(&cfg).unwrap(), None);
        cfg.model = "500m-v3".into();
        assert_eq!(reference(&cfg).unwrap(), Some(wav.as_path()));
        cfg.reference = Some(wav.with_extension("missing"));
        assert!(reference(&cfg).is_err());
        cfg.reference = None;
        assert_eq!(reference(&cfg).unwrap(), None);
        std::fs::remove_file(wav).ok();
    }

    #[test]
    fn moras_estimated_without_open_jtalk() {
        assert_eq!(estimate_moras("はい。"), (2, 0));
        assert_eq!(estimate_moras("了解です、きょう。"), (4 + 2 + 2, 1));
    }

    #[test]
    fn moras_and_pauses_counted() {
        let phrases = serde_json::json!([
            {"moras": [{}, {}], "pause_mora": {}},
            {"moras": [{}, {}, {}], "pause_mora": null},
        ]);
        assert_eq!(count_moras(&phrases), (5, 1));
        assert_eq!(count_moras(&serde_json::json!(null)), (0, 0));
    }

    #[test]
    fn sentences_split_and_merge() {
        assert_eq!(
            sentences("はい。明日の会議は三時からです。資料をお願いします！"),
            vec!["はい。明日の会議は三時からです。", "資料をお願いします！"]
        );
        assert_eq!(sentences("こんにちは"), vec!["こんにちは"]);
        assert_eq!(
            sentences("今日はいい天気ですね。うん"),
            vec!["今日はいい天気ですね。うん"]
        );
        assert!(sentences("  ").is_empty());
    }
}
