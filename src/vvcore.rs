//! Embedded VOICEVOX CORE (C API, loaded at runtime with `dlopen`).
//!
//! The library, ONNX Runtime and voice models come from a VOICEVOX CORE
//! directory. Two layouts are supported:
//!
//! - nixpkgs `voicevox-core`: `lib/libvoicevox_core.so`,
//!   `lib/libvoicevox_onnxruntime.so*`, `lib/model/*.vvm`
//! - official downloader: `c_api/lib/libvoicevox_core.so`,
//!   `onnxruntime/lib/libvoicevox_onnxruntime.so*`, `models/vvms/*.vvm`,
//!   `dict/open_jtalk_dic_utf_8-1.11`
//!
//! Loading the library at runtime keeps vvchanger itself free of the
//! (non-free) VOICEVOX binaries: without them only the HTTP backend works.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;
use serde_json::Value;

use crate::config::VoiceParams;
use crate::dsp;
use crate::engines::{self, Style};

type Opaque = c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct LoadOnnxruntimeOptions {
    filename: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InitializeOptions {
    acceleration_mode: i32,
    cpu_num_threads: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SynthesisOptions {
    enable_interrogative_upspeak: bool,
}

const RESULT_OK: i32 = 0;
const RESULT_MODEL_ALREADY_LOADED: i32 = 18;
const RESULT_STYLE_ALREADY_LOADED: i32 = 26;

struct Api {
    get_version: unsafe extern "C" fn() -> *const c_char,
    error_message: unsafe extern "C" fn(i32) -> *const c_char,
    ort_versioned_filename: unsafe extern "C" fn() -> *const c_char,
    ort_unversioned_filename: unsafe extern "C" fn() -> *const c_char,
    ort_load_once: unsafe extern "C" fn(LoadOnnxruntimeOptions, *mut *const Opaque) -> i32,
    open_jtalk_new: unsafe extern "C" fn(*const c_char, *mut *mut Opaque) -> i32,
    open_jtalk_analyze: unsafe extern "C" fn(*const Opaque, *const c_char, *mut *mut c_char) -> i32,
    default_initialize_options: unsafe extern "C" fn() -> InitializeOptions,
    synthesizer_new: unsafe extern "C" fn(
        *const Opaque,
        *const Opaque,
        InitializeOptions,
        *mut *mut Opaque,
    ) -> i32,
    model_open: unsafe extern "C" fn(*const c_char, *mut *mut Opaque) -> i32,
    model_metas_json: unsafe extern "C" fn(*const Opaque) -> *mut c_char,
    load_voice_model: unsafe extern "C" fn(*const Opaque, *const Opaque) -> i32,
    create_audio_query:
        unsafe extern "C" fn(*const Opaque, *const c_char, u32, *mut *mut c_char) -> i32,
    default_synthesis_options: unsafe extern "C" fn() -> SynthesisOptions,
    synthesis: unsafe extern "C" fn(
        *const Opaque,
        *const c_char,
        u32,
        SynthesisOptions,
        *mut usize,
        *mut *mut u8,
    ) -> i32,
    json_free: unsafe extern "C" fn(*mut c_char),
    wav_free: unsafe extern "C" fn(*mut u8),
    // Must outlive the function pointers above.
    _lib: Library,
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the signature matches voicevox_core.h of VOICEVOX CORE 0.16.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("symbol {} not found in libvoicevox_core", $name))?
    };
}

impl Api {
    fn load(path: &Path) -> Result<Self> {
        // SAFETY: loading a shared library runs its initializers; we trust
        // the configured VOICEVOX CORE installation.
        let lib = unsafe { Library::new(path) }
            .with_context(|| format!("cannot load {}", path.display()))?;
        Ok(Self {
            get_version: sym!(lib, "voicevox_get_version"),
            error_message: sym!(lib, "voicevox_error_result_to_message"),
            ort_versioned_filename: sym!(lib, "voicevox_get_onnxruntime_lib_versioned_filename"),
            ort_unversioned_filename: sym!(
                lib,
                "voicevox_get_onnxruntime_lib_unversioned_filename"
            ),
            ort_load_once: sym!(lib, "voicevox_onnxruntime_load_once"),
            open_jtalk_new: sym!(lib, "voicevox_open_jtalk_rc_new"),
            open_jtalk_analyze: sym!(lib, "voicevox_open_jtalk_rc_analyze"),
            default_initialize_options: sym!(lib, "voicevox_make_default_initialize_options"),
            synthesizer_new: sym!(lib, "voicevox_synthesizer_new"),
            model_open: sym!(lib, "voicevox_voice_model_file_open"),
            model_metas_json: sym!(lib, "voicevox_voice_model_file_create_metas_json"),
            load_voice_model: sym!(lib, "voicevox_synthesizer_load_voice_model"),
            create_audio_query: sym!(lib, "voicevox_synthesizer_create_audio_query"),
            default_synthesis_options: sym!(lib, "voicevox_make_default_synthesis_options"),
            synthesis: sym!(lib, "voicevox_synthesizer_synthesis"),
            json_free: sym!(lib, "voicevox_json_free"),
            wav_free: sym!(lib, "voicevox_wav_free"),
            _lib: lib,
        })
    }

    fn check(&self, code: i32, what: &str) -> Result<()> {
        if code == RESULT_OK {
            return Ok(());
        }
        // SAFETY: returns a static NUL terminated string for any code.
        let msg = unsafe { CStr::from_ptr((self.error_message)(code)) }.to_string_lossy();
        bail!("{what}: {msg} (code {code})")
    }

    /// Copies and frees a JSON string returned by the library.
    fn take_json(&self, ptr: *mut c_char) -> Result<String> {
        if ptr.is_null() {
            bail!("VOICEVOX CORE returned a null JSON pointer");
        }
        // SAFETY: `ptr` is a NUL terminated string owned by the library.
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { (self.json_free)(ptr) };
        Ok(s)
    }
}

struct VoiceModel {
    handle: *mut Opaque,
    style_ids: Vec<u32>,
    loaded: bool,
}

/// Paths of a VOICEVOX CORE installation.
#[derive(Debug, Clone)]
pub struct CorePaths {
    pub core_lib: PathBuf,
    pub onnxruntime_dir: PathBuf,
    pub models_dir: PathBuf,
    pub dict_dir: PathBuf,
}

impl CorePaths {
    /// Resolves the layout under `root`. `dict` overrides the dictionary path.
    pub fn resolve(root: &Path, dict: Option<&Path>) -> Result<Self> {
        let first = |cands: &[PathBuf]| cands.iter().find(|p| p.exists()).cloned();
        let core_lib = first(&[
            root.join("lib/libvoicevox_core.so"),
            root.join("c_api/lib/libvoicevox_core.so"),
        ])
        .ok_or_else(|| anyhow!("libvoicevox_core.so not found under {}", root.display()))?;
        let onnxruntime_dir = first(&[root.join("onnxruntime/lib"), root.join("lib")]).unwrap();
        let models_dir = first(&[
            root.join("lib/model"),
            root.join("models/vvms"),
            root.join("model"),
        ])
        .ok_or_else(|| anyhow!("voice model directory not found under {}", root.display()))?;
        let dict_dir = match dict {
            Some(d) => d.to_path_buf(),
            None => first(&[root.join("dict/open_jtalk_dic_utf_8-1.11")])
                .ok_or_else(|| anyhow!("Open JTalk dictionary not configured (open_jtalk_dict)"))?,
        };
        Ok(Self {
            core_lib,
            onnxruntime_dir,
            models_dir,
            dict_dir,
        })
    }
}

pub struct Core {
    api: Api,
    jtalk: *mut Opaque,
    synthesizer: *mut Opaque,
    models: Mutex<Vec<VoiceModel>>,
    styles: Vec<Style>,
    pub version: String,
}

// SAFETY: VOICEVOX CORE's synthesizer and model handles are thread safe
// (the C API takes them by const pointer and synchronizes internally).
// Mutation of our own bookkeeping goes through the `models` mutex.
unsafe impl Send for Core {}
unsafe impl Sync for Core {}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| anyhow!("string contains NUL"))
}

fn path_cstring(p: &Path) -> Result<CString> {
    cstring(
        p.to_str()
            .ok_or_else(|| anyhow!("non UTF-8 path: {}", p.display()))?,
    )
}

impl Core {
    /// Loads the library, ONNX Runtime and the dictionary, and reads the
    /// metadata of every voice model. Models are loaded lazily on first use.
    pub fn open(paths: &CorePaths, cpu_threads: u16) -> Result<Self> {
        let api = Api::load(&paths.core_lib)?;
        // SAFETY: static string.
        let version = unsafe { CStr::from_ptr((api.get_version)()) }
            .to_string_lossy()
            .into_owned();

        let ort_path = [api.ort_versioned_filename, api.ort_unversioned_filename]
            .iter()
            .map(|f| {
                // SAFETY: static string.
                let name = unsafe { CStr::from_ptr(f()) }
                    .to_string_lossy()
                    .into_owned();
                paths.onnxruntime_dir.join(name)
            })
            .find(|p| p.exists())
            .ok_or_else(|| {
                anyhow!(
                    "libvoicevox_onnxruntime not found in {}",
                    paths.onnxruntime_dir.display()
                )
            })?;
        let ort_c = path_cstring(&ort_path)?;
        let mut ort: *const Opaque = std::ptr::null();
        // SAFETY: valid options and out pointer.
        api.check(
            unsafe {
                (api.ort_load_once)(
                    LoadOnnxruntimeOptions {
                        filename: ort_c.as_ptr(),
                    },
                    &mut ort,
                )
            },
            "failed to load ONNX Runtime",
        )?;

        let dict_c = path_cstring(&paths.dict_dir)?;
        let mut jtalk: *mut Opaque = std::ptr::null_mut();
        // SAFETY: valid path and out pointer.
        api.check(
            unsafe { (api.open_jtalk_new)(dict_c.as_ptr(), &mut jtalk) },
            "failed to load Open JTalk dictionary",
        )?;

        // SAFETY: plain value constructor.
        let mut init = unsafe { (api.default_initialize_options)() };
        if cpu_threads > 0 {
            init.cpu_num_threads = cpu_threads;
        }
        let mut synthesizer: *mut Opaque = std::ptr::null_mut();
        // SAFETY: handles created above; the synthesizer keeps its own references.
        api.check(
            unsafe { (api.synthesizer_new)(ort, jtalk, init, &mut synthesizer) },
            "failed to create synthesizer",
        )?;

        let mut files: Vec<PathBuf> = std::fs::read_dir(&paths.models_dir)
            .with_context(|| format!("cannot read {}", paths.models_dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "vvm"))
            .collect();
        files.sort_by_key(|p| {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            (stem.parse::<u32>().unwrap_or(u32::MAX), stem.to_string())
        });

        let mut models = Vec::new();
        let mut styles = Vec::new();
        for file in files {
            let c = path_cstring(&file)?;
            let mut handle: *mut Opaque = std::ptr::null_mut();
            // SAFETY: valid path and out pointer.
            api.check(
                unsafe { (api.model_open)(c.as_ptr(), &mut handle) },
                &format!("cannot open {}", file.display()),
            )?;
            // SAFETY: valid model handle; the returned string is freed by take_json.
            let metas = api.take_json(unsafe { (api.model_metas_json)(handle) })?;
            let model_styles = engines::styles_from_json(&metas)?;
            models.push(VoiceModel {
                handle,
                style_ids: model_styles.iter().map(|s| s.id).collect(),
                loaded: false,
            });
            styles.extend(model_styles);
        }
        if styles.is_empty() {
            bail!("no voice models found in {}", paths.models_dir.display());
        }

        Ok(Self {
            api,
            jtalk,
            synthesizer,
            models: Mutex::new(models),
            styles: merge_speakers(styles),
            version,
        })
    }

    pub fn styles(&self) -> Vec<Style> {
        self.styles.clone()
    }

    fn ensure_loaded(&self, style_id: u32) -> Result<()> {
        let mut models = self.models.lock().unwrap();
        let model = models
            .iter_mut()
            .find(|m| m.style_ids.contains(&style_id))
            .ok_or_else(|| anyhow!("style {style_id} is not in any voice model"))?;
        if model.loaded {
            return Ok(());
        }
        // SAFETY: both handles are valid for the lifetime of `self`.
        let code = unsafe { (self.api.load_voice_model)(self.synthesizer, model.handle) };
        if code != RESULT_MODEL_ALREADY_LOADED && code != RESULT_STYLE_ALREADY_LOADED {
            self.api.check(code, "failed to load voice model")?;
        }
        model.loaded = true;
        Ok(())
    }

    pub fn synthesize(
        &self,
        text: &str,
        style_id: u32,
        voice: &VoiceParams,
        sample_rate: u32,
    ) -> Result<Vec<f32>> {
        let mut query = self.audio_query(text, style_id)?;
        engines::apply_voice(&mut query, voice, sample_rate)?;
        self.synthesize_query(&query, style_id, sample_rate)
    }

    /// Synthesizes `text` in pieces of a few accent phrases and hands each
    /// to `on_chunk` as soon as it is ready, so playback can start before
    /// the whole sentence is synthesized. The accents and intonation come
    /// from one query for the whole text. Stops early when `on_chunk`
    /// returns false.
    pub fn synthesize_chunks(
        &self,
        text: &str,
        style_id: u32,
        voice: &VoiceParams,
        sample_rate: u32,
        on_chunk: &mut dyn FnMut(Vec<f32>) -> bool,
    ) -> Result<()> {
        let mut query = self.audio_query(text, style_id)?;
        engines::apply_voice(&mut query, voice, sample_rate)?;
        let phrases = query["accent_phrases"]
            .as_array()
            .cloned()
            .ok_or_else(|| anyhow!("audio query without accent_phrases"))?;
        let shape: Vec<(usize, bool)> = phrases
            .iter()
            .map(|p| {
                let moras = p["moras"].as_array().map_or(0, |m| m.len());
                (moras, !p["pause_mora"].is_null())
            })
            .collect();
        let groups = chunk_phrases(&shape);
        let last = groups.len().saturating_sub(1);
        for (i, range) in groups.into_iter().enumerate() {
            let mut part = query.clone();
            part["accent_phrases"] = Value::Array(phrases[range].to_vec());
            // No silence where the pieces join.
            if i > 0 {
                part["prePhonemeLength"] = 0.0.into();
            }
            if i < last {
                part["postPhonemeLength"] = 0.0.into();
            }
            if !on_chunk(self.synthesize_query(&part, style_id, sample_rate)?) {
                break;
            }
        }
        Ok(())
    }

    /// Reading and accents of `text` from Open JTalk alone (no voice
    /// model): the accent phrases of an audio query, with zero lengths and
    /// pitches.
    pub fn analyze(&self, text: &str) -> Result<Value> {
        let text_c = cstring(text)?;
        let mut out: *mut c_char = std::ptr::null_mut();
        // SAFETY: valid Open JTalk handle, NUL terminated text and out pointer.
        self.api.check(
            unsafe { (self.api.open_jtalk_analyze)(self.jtalk, text_c.as_ptr(), &mut out) },
            "text analysis failed",
        )?;
        Ok(serde_json::from_str(&self.api.take_json(out)?)?)
    }

    fn audio_query(&self, text: &str, style_id: u32) -> Result<Value> {
        self.ensure_loaded(style_id)?;
        let text_c = cstring(text)?;
        let mut query_ptr: *mut c_char = std::ptr::null_mut();
        // SAFETY: valid synthesizer, NUL terminated text and out pointer.
        self.api.check(
            unsafe {
                (self.api.create_audio_query)(
                    self.synthesizer,
                    text_c.as_ptr(),
                    style_id,
                    &mut query_ptr,
                )
            },
            "failed to create audio query",
        )?;
        Ok(serde_json::from_str(&self.api.take_json(query_ptr)?)?)
    }

    fn synthesize_query(&self, query: &Value, style_id: u32, sample_rate: u32) -> Result<Vec<f32>> {
        let query_c = cstring(&serde_json::to_string(query)?)?;
        let mut len: usize = 0;
        let mut wav: *mut u8 = std::ptr::null_mut();
        // SAFETY: plain value constructor; then valid handles and out pointers.
        let opts = unsafe { (self.api.default_synthesis_options)() };
        self.api.check(
            unsafe {
                (self.api.synthesis)(
                    self.synthesizer,
                    query_c.as_ptr(),
                    style_id,
                    opts,
                    &mut len,
                    &mut wav,
                )
            },
            "synthesis failed",
        )?;
        // SAFETY: the library returned a buffer of `len` bytes; copy, then free it.
        let bytes = unsafe { std::slice::from_raw_parts(wav, len) }.to_vec();
        unsafe { (self.api.wav_free)(wav) };

        let (samples, rate) = dsp::decode_wav_mono(&bytes)?;
        Ok(dsp::resample(&samples, rate, sample_rate))
    }
}

/// Moras in the first piece: small, so that playback starts early.
const FIRST_CHUNK_MORAS: usize = 6;
/// Moras in the later pieces (each is synthesized while the previous one
/// plays, at about a third of real time).
const CHUNK_MORAS: usize = 20;

/// Groups accent phrases, given as (moras, followed by a pause), into
/// pieces: a piece ends at a pause once it has a few moras, or when it
/// reaches its size. A short tail joins the previous piece.
fn chunk_phrases(phrases: &[(usize, bool)]) -> Vec<std::ops::Range<usize>> {
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    let (mut start, mut moras) = (0, 0);
    for (i, &(m, pause)) in phrases.iter().enumerate() {
        moras += m;
        let target = if groups.is_empty() {
            FIRST_CHUNK_MORAS
        } else {
            CHUNK_MORAS
        };
        if moras >= target || (pause && moras >= 4) {
            groups.push(start..i + 1);
            start = i + 1;
            moras = 0;
        }
    }
    if start < phrases.len() {
        match groups.last_mut() {
            Some(g) if moras < 4 => g.end = phrases.len(),
            _ => groups.push(start..phrases.len()),
        }
    }
    groups
}

static CORE: OnceLock<std::result::Result<Core, String>> = OnceLock::new();

/// Returns the process wide VOICEVOX CORE instance, opening it on first use.
/// A failed initialization is cached; restart the program after fixing it.
pub fn global(paths: &CorePaths, cpu_threads: u16) -> Result<&'static Core> {
    CORE.get_or_init(|| Core::open(paths, cpu_threads).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("VOICEVOX CORE: {e}"))
}

/// Several model files can contain styles of the same speaker; group the
/// list by speaker while keeping the first-seen order.
fn merge_speakers(styles: Vec<Style>) -> Vec<Style> {
    let mut order: Vec<String> = Vec::new();
    for s in &styles {
        if !order.contains(&s.speaker) {
            order.push(s.speaker.clone());
        }
    }
    let mut out = Vec::with_capacity(styles.len());
    for sp in order {
        out.extend(styles.iter().filter(|s| s.speaker == sp).cloned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_start_small_and_break_at_pauses() {
        // 今日は(3) ちょっと(3) 声の(3) 調子が(3) 悪いので(5、) チャットで(4) ...
        let p = [
            (3, false),
            (3, false),
            (3, false),
            (3, false),
            (5, true),
            (4, false),
            (5, false),
            (6, false),
            (2, false),
        ];
        let g = chunk_phrases(&p);
        assert_eq!(g[0], 0..2, "first piece: 6 moras");
        assert_eq!(g[1], 2..5, "ends at the pause");
        assert_eq!(g.last().unwrap().end, p.len());
        // Every phrase in exactly one piece, in order.
        let flat: Vec<usize> = g.iter().flat_map(|r| r.clone()).collect();
        assert_eq!(flat, (0..p.len()).collect::<Vec<_>>());
        // A short tail joins the previous piece.
        assert_eq!(chunk_phrases(&[(6, false), (2, false)]), vec![0..2]);
        assert_eq!(chunk_phrases(&[(2, false)]), vec![0..1]);
        assert!(chunk_phrases(&[]).is_empty());
    }

    #[test]
    fn merge_keeps_speaker_groups() {
        let s = |id, sp: &str| Style {
            id,
            speaker: sp.into(),
            style: "x".into(),
        };
        let merged = merge_speakers(vec![s(1, "A"), s(2, "B"), s(3, "A")]);
        let ids: Vec<u32> = merged.iter().map(|s| s.id).collect();
        assert_eq!(ids, vec![1, 3, 2]);
    }

    #[test]
    fn resolve_nixpkgs_layout() {
        let dir = std::env::temp_dir().join(format!("vvchanger-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("lib/model")).unwrap();
        std::fs::write(dir.join("lib/libvoicevox_core.so"), b"").unwrap();
        let p = CorePaths::resolve(&dir, Some(Path::new("/dict"))).unwrap();
        assert_eq!(p.core_lib, dir.join("lib/libvoicevox_core.so"));
        assert_eq!(p.onnxruntime_dir, dir.join("lib"));
        assert_eq!(p.models_dir, dir.join("lib/model"));
        assert!(CorePaths::resolve(&dir, None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
