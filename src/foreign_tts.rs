//! Speech synthesis for languages other than Japanese (VOICEVOX only reads
//! Japanese): Kokoro-82M run by sherpa-onnx, whose C API is loaded at
//! runtime with `dlopen` like VOICEVOX CORE and llama.cpp.
//!
//! sherpa-onnx links its own `libonnxruntime.so.1`; VOICEVOX CORE uses the
//! separately named `libvoicevox_onnxruntime.so`, so the two do not clash.
//! The config struct layouts come from the same build's `c-api.h` (see
//! build.rs).

use std::ffi::{CString, c_char};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;

use crate::config::{Config, ForeignTtsConfig};

#[allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/sherpa_types.rs"));
}

type Tts = std::ffi::c_void;

struct Api {
    create: unsafe extern "C" fn(*const ffi::SherpaOnnxOfflineTtsConfig) -> *const Tts,
    destroy: unsafe extern "C" fn(*const Tts),
    num_speakers: unsafe extern "C" fn(*const Tts) -> i32,
    generate: unsafe extern "C" fn(
        *const Tts,
        *const c_char,
        i32,
        f32,
    ) -> *const ffi::SherpaOnnxGeneratedAudio,
    destroy_audio: unsafe extern "C" fn(*const ffi::SherpaOnnxGeneratedAudio),
    // Must outlive the function pointers above.
    _lib: Library,
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the signature matches c-api.h of the build the types were
        // generated from.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("symbol {} not found in libsherpa-onnx-c-api", $name))?
    };
}

impl Api {
    fn load(path: &Path) -> Result<Self> {
        // SAFETY: loading a shared library runs its initializers; we trust
        // the configured sherpa-onnx installation.
        let lib = unsafe { Library::new(path) }
            .with_context(|| format!("cannot load {}", path.display()))?;
        Ok(Self {
            create: sym!(lib, "SherpaOnnxCreateOfflineTts"),
            destroy: sym!(lib, "SherpaOnnxDestroyOfflineTts"),
            num_speakers: sym!(lib, "SherpaOnnxOfflineTtsNumSpeakers"),
            generate: sym!(lib, "SherpaOnnxOfflineTtsGenerate"),
            destroy_audio: sym!(lib, "SherpaOnnxDestroyOfflineTtsGeneratedAudio"),
            _lib: lib,
        })
    }
}

/// Voices of Kokoro v0.19 (English), in speaker id order.
pub const KOKORO_EN_VOICES: &[&str] = &[
    "af",
    "af_bella",
    "af_nicole",
    "af_sarah",
    "af_sky",
    "am_adam",
    "am_michael",
    "bf_emma",
    "bf_isabella",
    "bm_george",
    "bm_lewis",
];

/// Display label of a Kokoro voice: `af_bella` -> `Bella (US, female)`.
pub fn voice_label(name: &str) -> String {
    let (prefix, given) = name.split_once('_').unwrap_or((name, "default"));
    let accent = if prefix.starts_with('b') { "UK" } else { "US" };
    let gender = if prefix.ends_with('m') {
        "male"
    } else {
        "female"
    };
    let mut given = given.to_string();
    if let Some(c) = given.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    format!("{given} ({accent}, {gender})")
}

/// Display label of the configured speaker.
pub fn speaker_label(cfg: &Config) -> String {
    let id = cfg.foreign_tts.speaker;
    KOKORO_EN_VOICES
        .get(id as usize)
        .map_or_else(|| format!("Kokoro speaker {id}"), |v| voice_label(v))
}

/// The files of a Kokoro model directory as distributed by sherpa-onnx.
struct KokoroFiles {
    model: PathBuf,
    voices: PathBuf,
    tokens: PathBuf,
    espeak_data: PathBuf,
}

impl KokoroFiles {
    fn find(dir: &Path) -> Result<Self> {
        let model = ["model.onnx", "model.int8.onnx"]
            .iter()
            .map(|f| dir.join(f))
            .find(|p| p.exists())
            .ok_or_else(|| anyhow!("no model.onnx in {}", dir.display()))?;
        let files = Self {
            model,
            voices: dir.join("voices.bin"),
            tokens: dir.join("tokens.txt"),
            espeak_data: dir.join("espeak-ng-data"),
        };
        for p in [&files.voices, &files.tokens, &files.espeak_data] {
            if !p.exists() {
                bail!("{} not found", p.display());
            }
        }
        Ok(files)
    }
}

pub struct Kokoro {
    api: Api,
    tts: *const Tts,
    num_speakers: i32,
    /// sherpa-onnx's generator is not documented as thread safe.
    lock: Mutex<()>,
}

// SAFETY: `tts` is only used while holding `lock`.
unsafe impl Send for Kokoro {}
unsafe impl Sync for Kokoro {}

impl Drop for Kokoro {
    fn drop(&mut self) {
        // SAFETY: created in `open`, destroyed once.
        unsafe { (self.api.destroy)(self.tts) };
    }
}

fn cstring(p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| anyhow!("NUL in path {}", p.display()))
}

impl Kokoro {
    fn open(lib_dir: &Path, model_dir: &Path, cfg: &ForeignTtsConfig) -> Result<Self> {
        let api = Api::load(&lib_dir.join("lib").join("libsherpa-onnx-c-api.so"))?;
        let files = KokoroFiles::find(model_dir)?;
        let model = cstring(&files.model)?;
        let voices = cstring(&files.voices)?;
        let tokens = cstring(&files.tokens)?;
        let data = cstring(&files.espeak_data)?;
        let provider = CString::new("cpu")?;
        let mut config = ffi::SherpaOnnxOfflineTtsConfig::default();
        config.model.kokoro.model = model.as_ptr();
        config.model.kokoro.voices = voices.as_ptr();
        config.model.kokoro.tokens = tokens.as_ptr();
        config.model.kokoro.data_dir = data.as_ptr();
        config.model.kokoro.length_scale = 1.0;
        config.model.num_threads = match cfg.threads {
            0 => std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32,
            n => n as i32,
        };
        config.model.provider = provider.as_ptr();
        config.max_num_sentences = 1;
        // SAFETY: every pointer in `config` outlives the call.
        let tts = unsafe { (api.create)(&config) };
        if tts.is_null() {
            bail!("failed to load the Kokoro model in {}", model_dir.display());
        }
        let num_speakers = unsafe { (api.num_speakers)(tts) };
        Ok(Self {
            api,
            tts,
            num_speakers,
            lock: Mutex::new(()),
        })
    }

    /// Synthesizes `text` with voice `speaker` and returns mono samples and
    /// their sample rate.
    pub fn synthesize(&self, text: &str, speaker: u32, speed: f32) -> Result<(Vec<f32>, u32)> {
        if speaker as i32 >= self.num_speakers {
            bail!(
                "voice {speaker} does not exist (the model has {})",
                self.num_speakers
            );
        }
        let text = CString::new(text)?;
        let _guard = self.lock.lock().unwrap();
        // SAFETY: `tts` is valid; the returned audio is copied and freed.
        unsafe {
            let audio = (self.api.generate)(self.tts, text.as_ptr(), speaker as i32, speed);
            if audio.is_null() {
                bail!("Kokoro synthesis failed");
            }
            let a = &*audio;
            let samples = if a.samples.is_null() || a.n <= 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(a.samples, a.n as usize).to_vec()
            };
            let rate = a.sample_rate as u32;
            (self.api.destroy_audio)(audio);
            Ok((samples, rate))
        }
    }

    pub fn label(&self) -> String {
        format!("Kokoro ({} voices)", self.num_speakers)
    }
}

static KOKORO: OnceLock<std::result::Result<Kokoro, String>> = OnceLock::new();

/// Returns the process wide Kokoro instance, loading it on first use. A
/// failed load is cached (it is a configuration error); restart to retry.
pub fn kokoro(cfg: &Config) -> Result<&'static Kokoro> {
    KOKORO
        .get_or_init(|| {
            let open = || {
                let (lib_dir, model_dir) = cfg.foreign_tts_paths()?;
                Kokoro::open(&lib_dir, &model_dir, &cfg.foreign_tts)
            };
            open().map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| anyhow!("Kokoro: {e}"))
}

/// Synthesizes `text` with the configured foreign-language voice and
/// returns mono samples at `sample_rate`.
pub fn synthesize(cfg: &Config, text: &str, sample_rate: u32) -> Result<Vec<f32>> {
    let k = kokoro(cfg)?;
    let (samples, rate) =
        k.synthesize(text, cfg.foreign_tts.speaker, cfg.voice.speed_scale as f32)?;
    let gain = cfg.voice.volume_scale as f32;
    let mut out = crate::dsp::resample(&samples, rate, sample_rate);
    if gain != 1.0 {
        out.iter_mut()
            .for_each(|s| *s = (*s * gain).clamp(-1.0, 1.0));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_labels() {
        assert_eq!(voice_label("af_bella"), "Bella (US, female)");
        assert_eq!(voice_label("bm_george"), "George (UK, male)");
        assert_eq!(voice_label("af"), "Default (US, female)");
    }
}
