//! AquesTalk1 (AQUEST): the rule-based synthesizer behind the "ゆっくり"
//! voices, with AqKanji2Koe to turn kanji-kana text into the kana phonetic
//! notation AquesTalk1 reads.
//!
//! Both are proprietary libraries that may not be redistributed, so they
//! are loaded at runtime with `dlopen` from packages the user downloads
//! (see `AquestalkConfig`). The C API is small and fixed (from the
//! AquesTalk1 Linux and AqKanji2Koe Linux manuals), so it is declared here
//! by hand rather than generated from headers.
//!
//! AquesTalk1 has one shared library per voice, all named
//! `libAquesTalk.so`; each voice is loaded from its own path.

use std::ffi::{CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;

use crate::config::Config;
use crate::dsp;

/// The voices of AquesTalk1 (one library directory each), with labels.
pub const VOICES: &[(&str, &str)] = &[
    ("f1", "女性1(ゆっくり)"),
    ("f2", "女性2"),
    ("f3", "女性3"),
    ("m1", "男性1"),
    ("m2", "男性2"),
    ("r1", "ロボット"),
    ("dvd", "dvd"),
    ("jgr", "jgr"),
    ("imd1", "imd1"),
];

pub fn voice_label(voice: &str) -> String {
    VOICES
        .iter()
        .find(|(v, _)| *v == voice)
        .map_or_else(|| voice.to_string(), |(_, l)| (*l).to_string())
}

/// AquesTalk1 always produces 8 kHz audio.
const AQUESTALK_RATE: u32 = 8000;

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the signature matches the vendor's manual.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("symbol {} not found", $name))?
    };
}

/// One voice of AquesTalk1.
struct Voice {
    synthe_utf8: unsafe extern "C" fn(*const c_char, c_int, *mut c_int) -> *mut u8,
    free_wave: unsafe extern "C" fn(*mut u8),
    _lib: Library,
}

impl Voice {
    fn load(path: &Path, cfg: &crate::config::AquestalkConfig) -> Result<Self> {
        // SAFETY: loading the user's AquesTalk1 library.
        let lib = unsafe { Library::new(path) }
            .with_context(|| format!("cannot load {}", path.display()))?;
        let set_dev_key: unsafe extern "C" fn(*const c_char) -> c_int =
            sym!(lib, "AquesTalk_SetDevKey");
        let set_usr_key: unsafe extern "C" fn(*const c_char) -> c_int =
            sym!(lib, "AquesTalk_SetUsrKey");
        if let Some(key) = &cfg.dev_key {
            let key = CString::new(key.as_str())?;
            // SAFETY: NUL terminated key.
            if unsafe { set_dev_key(key.as_ptr()) } != 0 {
                bail!("AquesTalk1: the development license key is not valid");
            }
        }
        if let Some(key) = &cfg.usr_key {
            let key = CString::new(key.as_str())?;
            // SAFETY: NUL terminated key.
            if unsafe { set_usr_key(key.as_ptr()) } != 0 {
                bail!("AquesTalk1: the use license key is not valid");
            }
        }
        Ok(Self {
            synthe_utf8: sym!(lib, "AquesTalk_Synthe_Utf8"),
            free_wave: sym!(lib, "AquesTalk_FreeWave"),
            _lib: lib,
        })
    }

    /// WAV bytes for kana phonetic notation `koe`; `speed` 50..=300 (%).
    fn synthesize(&self, koe: &str, speed: i32) -> Result<Vec<u8>> {
        let koe = CString::new(koe)?;
        let mut size: c_int = 0;
        // SAFETY: NUL terminated input; the returned buffer is copied and
        // released with the library's own free function.
        unsafe {
            let wav = (self.synthe_utf8)(koe.as_ptr(), speed, &mut size);
            if wav.is_null() {
                bail!("AquesTalk1 synthesis failed (error {size})");
            }
            let bytes = std::slice::from_raw_parts(wav, size.max(0) as usize).to_vec();
            (self.free_wave)(wav);
            Ok(bytes)
        }
    }
}

/// AqKanji2Koe: kanji-kana text to AquesTalk phonetic notation.
struct Kanji2Koe {
    convert: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_char, c_int) -> c_int,
    release: unsafe extern "C" fn(*mut c_void),
    handle: *mut c_void,
    _lib: Library,
}

// SAFETY: `handle` is only used while holding the `Engine` mutex.
unsafe impl Send for Kanji2Koe {}

impl Drop for Kanji2Koe {
    fn drop(&mut self) {
        // SAFETY: created by AqKanji2Koe_Create, released once.
        unsafe { (self.release)(self.handle) };
    }
}

impl Kanji2Koe {
    fn load(lib_path: &Path, dic_dir: &Path, dev_key: Option<&str>) -> Result<Self> {
        // SAFETY: loading the user's AqKanji2Koe library.
        let lib = unsafe { Library::new(lib_path) }
            .with_context(|| format!("cannot load {}", lib_path.display()))?;
        let create: unsafe extern "C" fn(*const c_char, *mut c_int) -> *mut c_void =
            sym!(lib, "AqKanji2Koe_Create");
        let set_dev_key: unsafe extern "C" fn(*const c_char) -> c_int =
            sym!(lib, "AqKanji2Koe_SetDevKey");
        if let Some(key) = dev_key {
            let key = CString::new(key)?;
            // SAFETY: NUL terminated key.
            if unsafe { set_dev_key(key.as_ptr()) } != 0 {
                bail!("AqKanji2Koe: the development license key is not valid");
            }
        }
        let dic = CString::new(dic_dir.as_os_str().as_encoded_bytes())?;
        let mut err: c_int = 0;
        // SAFETY: NUL terminated path and a valid out pointer.
        let handle = unsafe { create(dic.as_ptr(), &mut err) };
        if handle.is_null() {
            bail!(
                "AqKanji2Koe could not open the dictionary {} (error {err})",
                dic_dir.display()
            );
        }
        Ok(Self {
            convert: sym!(lib, "AqKanji2Koe_Convert"),
            release: sym!(lib, "AqKanji2Koe_Release"),
            handle,
            _lib: lib,
        })
    }

    fn convert(&self, text: &str) -> Result<String> {
        let input = CString::new(text)?;
        // The manual recommends at least twice the input, and 256 minimum.
        let mut buf = vec![0u8; (text.len() * 4).max(256)];
        // SAFETY: valid handle, NUL terminated input, buffer of the given size.
        let rc = unsafe {
            (self.convert)(
                self.handle,
                input.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len() as c_int,
            )
        };
        if rc != 0 {
            bail!("AqKanji2Koe could not convert the text (error {rc})");
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Ok(String::from_utf8_lossy(&buf[..end]).into_owned())
    }
}

struct Engine {
    kanji2koe: Kanji2Koe,
    voices: Vec<(String, Voice)>,
    root: PathBuf,
}

static ENGINE: OnceLock<std::result::Result<Mutex<Engine>, String>> = OnceLock::new();

/// Files under `dir` (recursively) whose name starts with `prefix`.
fn find_files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if e.file_name().to_string_lossy().starts_with(prefix) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// The 64-bit library of `voice` in an AquesTalk1 package.
fn voice_library(root: &Path, voice: &str) -> Result<PathBuf> {
    find_files(root, "libAquesTalk.so")
        .into_iter()
        .find(|p| {
            let dir = p.parent();
            dir.and_then(|d| d.file_name()).is_some_and(|n| n == voice)
                && dir
                    .and_then(Path::parent)
                    .and_then(|d| d.file_name())
                    .is_some_and(|n| n.to_string_lossy().contains("64"))
        })
        .ok_or_else(|| anyhow!("no lib64/{voice}/libAquesTalk.so in {}", root.display()))
}

fn open(cfg: &Config) -> Result<Engine> {
    let (root, k2k_root) = cfg.aquestalk_paths()?;
    let k2k_lib = find_files(&k2k_root, "libAqKanji2Koe.so")
        .into_iter()
        .find(|p| !p.to_string_lossy().contains("32"))
        .ok_or_else(|| anyhow!("no libAqKanji2Koe.so in {}", k2k_root.display()))?;
    let dic = find_files(&k2k_root, "aqdic.bin")
        .into_iter()
        .next()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .ok_or_else(|| anyhow!("no aq_dic/aqdic.bin in {}", k2k_root.display()))?;
    let kanji2koe = Kanji2Koe::load(&k2k_lib, &dic, cfg.aquestalk.kanji2koe_dev_key.as_deref())?;
    Ok(Engine {
        kanji2koe,
        voices: Vec::new(),
        root,
    })
}

fn engine(cfg: &Config) -> Result<&'static Mutex<Engine>> {
    ENGINE
        .get_or_init(|| open(cfg).map(Mutex::new).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("AquesTalk: {e}"))
}

/// Converts `text` to AquesTalk phonetic notation.
pub fn to_koe(cfg: &Config, text: &str) -> Result<String> {
    engine(cfg)?.lock().unwrap().kanji2koe.convert(text)
}

/// Synthesizes kanji-kana `text` with the configured voice and speed and
/// returns mono samples at `sample_rate`.
pub fn synthesize(cfg: &Config, text: &str, sample_rate: u32) -> Result<Vec<f32>> {
    let mut e = engine(cfg)?.lock().unwrap();
    let koe = e.kanji2koe.convert(text)?;
    let voice = cfg.aquestalk.voice.as_str();
    if !e.voices.iter().any(|(v, _)| v == voice) {
        let path = voice_library(&e.root, voice)?;
        let loaded = Voice::load(&path, &cfg.aquestalk)?;
        e.voices.push((voice.to_string(), loaded));
    }
    let (_, v) = e.voices.iter().find(|(n, _)| n == voice).unwrap();
    let speed = ((cfg.voice.speed_scale * 100.0).round() as i32).clamp(50, 300);
    let mut samples = Vec::new();
    // Long text exceeds the phrase limits (errors 200-204): one sentence
    // at a time.
    for part in koe.split_inclusive('。').filter(|p| !p.trim().is_empty()) {
        let (s, rate) = dsp::decode_wav_mono(&v.synthesize(part, speed)?)?;
        debug_assert_eq!(rate, AQUESTALK_RATE);
        samples.extend(dsp::resample(&s, rate, sample_rate));
    }
    let gain = cfg.voice.volume_scale as f32;
    if gain != 1.0 {
        samples
            .iter_mut()
            .for_each(|s| *s = (*s * gain).clamp(-1.0, 1.0));
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_64_bit_voice_library() {
        let dir = std::env::temp_dir().join(format!("vvc-aqtk-{}", std::process::id()));
        for d in [
            "aqtk1_lnx/lib64/f1",
            "aqtk1_lnx/lib32/f1",
            "aqtk1_lnx/lib64/m1",
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::write(dir.join(d).join("libAquesTalk.so.2.0"), b"").unwrap();
        }
        let p = voice_library(&dir, "f1").unwrap();
        assert!(
            p.ends_with("lib64/f1/libAquesTalk.so.2.0"),
            "{}",
            p.display()
        );
        assert!(voice_library(&dir, "f2").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn labels() {
        assert_eq!(voice_label("f1"), "女性1(ゆっくり)");
        assert_eq!(voice_label("zz"), "zz");
    }
}
