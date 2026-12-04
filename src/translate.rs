//! Machine translation with a local LLM: llama.cpp loaded at runtime with
//! `dlopen`.
//!
//! llama.cpp is not linked in because whisper.cpp (compiled in through
//! whisper-rs) already carries its own static copy of ggml, and the two
//! copies clash at link time. Loading `libllama.so` with its own shared ggml
//! keeps them apart: vvc does not export its ggml symbols, so the loaded
//! library only ever sees its own. The struct layouts come from the same
//! build's `llama.h` (see build.rs).

use std::ffi::{CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use libloading::Library;

use crate::config::Config;

#[allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/llama_types.rs"));
}

type Opaque = c_void;

struct Api {
    log_set: unsafe extern "C" fn(ffi::ggml_log_callback, *mut c_void),
    backend_load_all_from_path: unsafe extern "C" fn(*const c_char),
    backend_init: unsafe extern "C" fn(),
    model_default_params: unsafe extern "C" fn() -> ffi::llama_model_params,
    context_default_params: unsafe extern "C" fn() -> ffi::llama_context_params,
    sampler_chain_default_params: unsafe extern "C" fn() -> ffi::llama_sampler_chain_params,
    model_load_from_file:
        unsafe extern "C" fn(*const c_char, ffi::llama_model_params) -> *mut Opaque,
    model_free: unsafe extern "C" fn(*mut Opaque),
    model_get_vocab: unsafe extern "C" fn(*const Opaque) -> *const Opaque,
    model_chat_template: unsafe extern "C" fn(*const Opaque, *const c_char) -> *const c_char,
    init_from_model: unsafe extern "C" fn(*mut Opaque, ffi::llama_context_params) -> *mut Opaque,
    free: unsafe extern "C" fn(*mut Opaque),
    get_memory: unsafe extern "C" fn(*const Opaque) -> *mut Opaque,
    memory_clear: unsafe extern "C" fn(*mut Opaque, bool),
    chat_apply_template: unsafe extern "C" fn(
        *const c_char,
        *const ffi::llama_chat_message,
        usize,
        bool,
        *mut c_char,
        i32,
    ) -> i32,
    tokenize: unsafe extern "C" fn(
        *const Opaque,
        *const c_char,
        i32,
        *mut ffi::llama_token,
        i32,
        bool,
        bool,
    ) -> i32,
    token_to_piece:
        unsafe extern "C" fn(*const Opaque, ffi::llama_token, *mut c_char, i32, i32, bool) -> i32,
    vocab_is_eog: unsafe extern "C" fn(*const Opaque, ffi::llama_token) -> bool,
    batch_get_one: unsafe extern "C" fn(*mut ffi::llama_token, i32) -> ffi::llama_batch,
    decode: unsafe extern "C" fn(*mut Opaque, ffi::llama_batch) -> i32,
    sampler_chain_init: unsafe extern "C" fn(ffi::llama_sampler_chain_params) -> *mut Opaque,
    sampler_chain_add: unsafe extern "C" fn(*mut Opaque, *mut Opaque),
    sampler_init_greedy: unsafe extern "C" fn() -> *mut Opaque,
    sampler_sample: unsafe extern "C" fn(*mut Opaque, *mut Opaque, i32) -> ffi::llama_token,
    sampler_reset: unsafe extern "C" fn(*mut Opaque),
    sampler_free: unsafe extern "C" fn(*mut Opaque),
    // Must outlive the function pointers above.
    _lib: Library,
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        // SAFETY: the signature matches llama.h of the build the types were
        // generated from.
        *unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("symbol {} not found in libllama", $name))?
    };
}

impl Api {
    fn load(path: &Path) -> Result<Self> {
        // SAFETY: loading a shared library runs its initializers; we trust
        // the configured llama.cpp installation.
        let lib = unsafe { Library::new(path) }
            .with_context(|| format!("cannot load {}", path.display()))?;
        Ok(Self {
            log_set: sym!(lib, "llama_log_set"),
            // Exported by libggml, a dependency of libllama; dlsym on the
            // libllama handle searches its dependencies too.
            backend_load_all_from_path: sym!(lib, "ggml_backend_load_all_from_path"),
            backend_init: sym!(lib, "llama_backend_init"),
            model_default_params: sym!(lib, "llama_model_default_params"),
            context_default_params: sym!(lib, "llama_context_default_params"),
            sampler_chain_default_params: sym!(lib, "llama_sampler_chain_default_params"),
            model_load_from_file: sym!(lib, "llama_model_load_from_file"),
            model_free: sym!(lib, "llama_model_free"),
            model_get_vocab: sym!(lib, "llama_model_get_vocab"),
            model_chat_template: sym!(lib, "llama_model_chat_template"),
            init_from_model: sym!(lib, "llama_init_from_model"),
            free: sym!(lib, "llama_free"),
            get_memory: sym!(lib, "llama_get_memory"),
            memory_clear: sym!(lib, "llama_memory_clear"),
            chat_apply_template: sym!(lib, "llama_chat_apply_template"),
            tokenize: sym!(lib, "llama_tokenize"),
            token_to_piece: sym!(lib, "llama_token_to_piece"),
            vocab_is_eog: sym!(lib, "llama_vocab_is_eog"),
            batch_get_one: sym!(lib, "llama_batch_get_one"),
            decode: sym!(lib, "llama_decode"),
            sampler_chain_init: sym!(lib, "llama_sampler_chain_init"),
            sampler_chain_add: sym!(lib, "llama_sampler_chain_add"),
            sampler_init_greedy: sym!(lib, "llama_sampler_init_greedy"),
            sampler_sample: sym!(lib, "llama_sampler_sample"),
            sampler_reset: sym!(lib, "llama_sampler_reset"),
            sampler_free: sym!(lib, "llama_sampler_free"),
            _lib: lib,
        })
    }
}

unsafe extern "C" fn discard_log(_: ffi::ggml_log_level, _: *const c_char, _: *mut c_void) {}

/// Finds `libllama.so` and the directory of the ggml backend plugins
/// (`libggml-cpu-*.so`, `libggml-vulkan.so`, ...) in a llama.cpp install.
/// nixpkgs puts the plugins in `bin/`, a plain CMake install in `lib/`.
fn locate(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let lib = root.join("lib").join("libllama.so");
    if !lib.exists() {
        bail!("libllama.so not found in {}/lib", root.display());
    }
    let has_backends = |dir: &Path| {
        std::fs::read_dir(dir).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("libggml-cpu"))
        })
    };
    let backends = [root.join("bin"), root.join("lib")]
        .into_iter()
        .find(|d| has_backends(d))
        .unwrap_or_else(|| root.join("lib"));
    Ok((lib, backends))
}

// ---------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------

/// English name of a whisper / ISO 639-1 language code, for prompts.
pub fn language_name(code: &str) -> &str {
    const NAMES: &[(&str, &str)] = &[
        ("ja", "Japanese"),
        ("en", "English"),
        ("zh", "Chinese"),
        ("ko", "Korean"),
        ("es", "Spanish"),
        ("fr", "French"),
        ("de", "German"),
        ("it", "Italian"),
        ("pt", "Portuguese"),
        ("ru", "Russian"),
        ("ar", "Arabic"),
        ("hi", "Hindi"),
        ("id", "Indonesian"),
        ("th", "Thai"),
        ("vi", "Vietnamese"),
        ("tr", "Turkish"),
        ("nl", "Dutch"),
        ("pl", "Polish"),
        ("uk", "Ukrainian"),
        ("sv", "Swedish"),
        ("ms", "Malay"),
        ("tl", "Tagalog"),
    ];
    NAMES
        .iter()
        .find(|(c, _)| *c == code)
        .map_or(code, |(_, n)| n)
}

/// How a model family wants to be asked for a translation.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PromptStyle {
    /// Google TranslateGemma: one user turn with a fixed instruction.
    TranslateGemma,
    /// Liquid AI LFM2-*-ENJP-MT: system prompt "Translate to <lang>."
    Lfm2EnJp,
    /// Tencent HY-MT / Hunyuan-MT: one user turn, no system prompt.
    HyMt,
    /// PFN PLaMo Translate: a raw PFML3 prompt instead of a chat template.
    Plamo,
    /// Any other instruction-tuned model.
    Generic,
}

fn prompt_style(model: &str) -> PromptStyle {
    let m = model.to_ascii_lowercase();
    let file = m.rsplit('/').next().unwrap_or(&m);
    if file.contains("translategemma") {
        PromptStyle::TranslateGemma
    } else if file.contains("lfm2") && file.contains("enjp") {
        PromptStyle::Lfm2EnJp
    } else if file.contains("hy-mt") || file.contains("hunyuan-mt") {
        PromptStyle::HyMt
    } else if file.contains("plamo") && file.contains("translate") {
        PromptStyle::Plamo
    } else {
        PromptStyle::Generic
    }
}

/// Chat messages (role, content) asking to translate `text`.
fn messages(style: PromptStyle, from: &str, to: &str, text: &str) -> Vec<(&'static str, String)> {
    let (src, tgt) = (language_name(from), language_name(to));
    match style {
        // The prompt format from the TranslateGemma model card.
        PromptStyle::TranslateGemma => vec![(
            "user",
            format!(
                "You are a professional {src} ({from}) to {tgt} ({to}) translator. Your goal is to \
                 accurately convey the meaning and nuances of the original {src} text while \
                 adhering to {tgt} grammar, vocabulary, and cultural sensitivities.\n\
                 Produce only the {tgt} translation, without any additional explanations or \
                 commentary. Please translate the following {src} text into {tgt}:\n\n\n{text}"
            ),
        )],
        PromptStyle::Lfm2EnJp => vec![
            ("system", format!("Translate to {tgt}.")),
            ("user", text.to_string()),
        ],
        // The prompt templates from the HY-MT model card: Chinese for pairs
        // with Chinese, English otherwise.
        PromptStyle::HyMt if from == "zh" || to == "zh" => vec![(
            "user",
            format!("将以下文本翻译为{tgt}，注意只需要输出翻译后的结果，不要额外解释：\n\n{text}"),
        )],
        PromptStyle::HyMt => vec![(
            "user",
            format!(
                "Translate the following segment into {tgt}, without additional explanation.\n\n{text}"
            ),
        )],
        PromptStyle::Generic | PromptStyle::Plamo => vec![
            (
                "system",
                format!(
                    "Translate the user's {src} text into {tgt}. Reply with the translation only."
                ),
            ),
            ("user", text.to_string()),
        ],
    }
}

/// The complete prompt for styles that bypass the chat template.
fn raw_prompt(style: PromptStyle, to: &str, text: &str) -> Option<String> {
    match style {
        // PFML3, from the PLaMo 3 Translate model card. llama.cpp adds the
        // BOS token itself.
        PromptStyle::Plamo => Some(format!(
            "<|plamo:tag|>dataset<|plamo:msg|>translation<|plamo:tag|>input<|plamo:msg|>{text}\
             <|plamo:tag|>output<|plamo:key|>lang<|plamo:val|>{to}<|plamo:msg|>"
        )),
        _ => None,
    }
}

/// Text that ends the translation when the model emits it (besides the
/// end-of-generation tokens).
fn stop_markers(style: PromptStyle) -> &'static [&'static str] {
    match style {
        PromptStyle::Plamo => &["<|plamo:tag|>", "<|plamo:bos|>"],
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// Translator
// ---------------------------------------------------------------------------

/// Upper bound of generated tokens per sentence (a runaway guard).
const MAX_NEW_TOKENS: usize = 256;
const N_CTX: u32 = 2048;

struct Inner {
    model: *mut Opaque,
    ctx: *mut Opaque,
    sampler: *mut Opaque,
    vocab: *const Opaque,
    /// The model's chat template (owned by the model).
    template: *const c_char,
}

pub struct Translator {
    api: Api,
    inner: Mutex<Inner>,
    style: PromptStyle,
    pub model_path: PathBuf,
    /// Where the ggml backend plugins were loaded from.
    backends: PathBuf,
    /// Layers that ended up on the GPU (when it has a GPU backend).
    gpu_layers: i32,
}

// SAFETY: the llama.cpp handles are only touched while holding `inner`.
unsafe impl Send for Translator {}
unsafe impl Sync for Translator {}

impl Drop for Translator {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap();
        // SAFETY: handles created in `open`, freed once.
        unsafe {
            (self.api.sampler_free)(inner.sampler);
            (self.api.free)(inner.ctx);
            (self.api.model_free)(inner.model);
        }
    }
}

impl Translator {
    fn open(
        llama_dir: &Path,
        model_path: &Path,
        cfg: &crate::config::TranslateConfig,
    ) -> Result<Self> {
        let (lib_path, backends) = locate(llama_dir)?;
        let api = Api::load(&lib_path)?;
        let backends_c = path_cstring(&backends)?;
        let model_c = path_cstring(model_path)?;
        // SAFETY: plain C calls with valid arguments; returned handles are
        // checked for null before use.
        unsafe {
            (api.log_set)(Some(discard_log), std::ptr::null_mut());
            (api.backend_load_all_from_path)(backends_c.as_ptr());
            (api.backend_init)();

            let mut cp = (api.context_default_params)();
            cp.n_ctx = N_CTX;
            cp.n_batch = N_CTX;
            let threads = match cfg.threads {
                0 => std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32,
                n => n as i32,
            };
            cp.n_threads = threads;
            cp.n_threads_batch = threads;

            // The GPU may already hold the whisper models: when the model
            // or its context does not fit, retry with fewer layers on the
            // GPU, down to none.
            let mut loaded = None;
            for layers in gpu_layer_attempts(cfg.gpu_layers) {
                let mut mp = (api.model_default_params)();
                mp.n_gpu_layers = layers;
                let model = (api.model_load_from_file)(model_c.as_ptr(), mp);
                if model.is_null() {
                    continue;
                }
                let ctx = (api.init_from_model)(model, cp);
                if ctx.is_null() {
                    (api.model_free)(model);
                    continue;
                }
                loaded = Some((model, ctx, layers));
                break;
            }
            let Some((model, ctx, gpu_layers)) = loaded else {
                bail!("failed to load {}", model_path.display());
            };
            let sampler = (api.sampler_chain_init)((api.sampler_chain_default_params)());
            (api.sampler_chain_add)(sampler, (api.sampler_init_greedy)());
            let vocab = (api.model_get_vocab)(model);
            let template = (api.model_chat_template)(model, std::ptr::null());
            Ok(Self {
                inner: Mutex::new(Inner {
                    model,
                    ctx,
                    sampler,
                    vocab,
                    template,
                }),
                api,
                style: prompt_style(&model_path.to_string_lossy()),
                model_path: model_path.to_path_buf(),
                backends,
                gpu_layers,
            })
        }
    }

    /// Translates `text` from language `from` into `to` (whisper language
    /// codes such as `ja`, `en`).
    pub fn translate(&self, text: &str, from: &str, to: &str) -> Result<String> {
        let text = text.trim();
        if text.is_empty() || from == to {
            return Ok(text.to_string());
        }
        let inner = self.inner.lock().unwrap();
        let prompt = match raw_prompt(self.style, to, text) {
            Some(p) => p,
            None => self.apply_template(&inner, &messages(self.style, from, to, text))?,
        };
        let stops = stop_markers(self.style);
        let api = &self.api;
        // SAFETY: handles are valid while `inner` is locked; buffers are
        // sized as passed.
        unsafe {
            (api.memory_clear)((api.get_memory)(inner.ctx), true);
            (api.sampler_reset)(inner.sampler);

            let prompt_c = CString::new(prompt.as_str())?;
            let mut tokens = vec![0 as ffi::llama_token; prompt.len() + 16];
            let n = (api.tokenize)(
                inner.vocab,
                prompt_c.as_ptr(),
                prompt.len() as i32,
                tokens.as_mut_ptr(),
                tokens.len() as i32,
                true,
                true,
            );
            if n < 0 {
                bail!("tokenization failed ({n})");
            }
            tokens.truncate(n as usize);
            if tokens.len() + MAX_NEW_TOKENS > N_CTX as usize {
                bail!("text too long to translate ({} tokens)", tokens.len());
            }

            let mut out: Vec<u8> = Vec::new();
            let mut batch = (api.batch_get_one)(tokens.as_mut_ptr(), tokens.len() as i32);
            let mut token: ffi::llama_token;
            for _ in 0..MAX_NEW_TOKENS {
                let rc = (api.decode)(inner.ctx, batch);
                if rc != 0 {
                    bail!("llama_decode failed ({rc})");
                }
                token = (api.sampler_sample)(inner.sampler, inner.ctx, -1);
                if (api.vocab_is_eog)(inner.vocab, token) {
                    break;
                }
                let mut piece = [0u8; 256];
                let k = (api.token_to_piece)(
                    inner.vocab,
                    token,
                    piece.as_mut_ptr().cast(),
                    piece.len() as i32,
                    0,
                    // Render control tokens only when a stop marker is one.
                    !stops.is_empty(),
                );
                if k > 0 {
                    out.extend_from_slice(&piece[..k as usize]);
                }
                if let Some(cut) = find_stop(&out, stops) {
                    out.truncate(cut);
                    break;
                }
                batch = (api.batch_get_one)(&mut token, 1);
            }
            Ok(String::from_utf8_lossy(&out).trim().to_string())
        }
    }

    fn apply_template(&self, inner: &Inner, msgs: &[(&str, String)]) -> Result<String> {
        if inner.template.is_null() {
            bail!("the model has no chat template");
        }
        let owned: Vec<(CString, CString)> = msgs
            .iter()
            .map(|(r, c)| Ok((CString::new(*r)?, CString::new(c.as_str())?)))
            .collect::<Result<_>>()?;
        let chat: Vec<ffi::llama_chat_message> = owned
            .iter()
            .map(|(r, c)| ffi::llama_chat_message {
                role: r.as_ptr(),
                content: c.as_ptr(),
            })
            .collect();
        let mut buf = vec![0u8; 4096];
        loop {
            // SAFETY: `chat` points into `owned`, alive for this call.
            let n = unsafe {
                (self.api.chat_apply_template)(
                    inner.template,
                    chat.as_ptr(),
                    chat.len(),
                    true,
                    buf.as_mut_ptr().cast(),
                    buf.len() as i32,
                )
            };
            if n < 0 {
                bail!("the model's chat template is not supported by llama.cpp");
            }
            if (n as usize) <= buf.len() {
                buf.truncate(n as usize);
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
            buf.resize(n as usize, 0);
        }
    }

    pub fn label(&self) -> String {
        let name = self
            .model_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let gpu = std::fs::read_dir(&self.backends).is_ok_and(|rd| {
            rd.flatten().any(|e| {
                let f = e.file_name().to_string_lossy().into_owned();
                f.starts_with("libggml-vulkan") || f.starts_with("libggml-cuda")
            })
        });
        let place = match (gpu, self.gpu_layers) {
            (false, _) | (true, 0) => String::new(),
            (true, n) if !(0..99).contains(&n) => ", GPU".into(),
            (true, n) => format!(", GPU {n} 層"),
        };
        format!("llama.cpp ({name}{place})")
    }
}

/// GPU layer counts to try: the configured one, then halves, then 0 (CPU).
/// A negative count means all layers, like 99.
fn gpu_layer_attempts(configured: i32) -> Vec<i32> {
    let mut n = if configured < 0 { 99 } else { configured };
    let mut v = vec![n];
    // Models of interest have fewer than 64 layers: start halving from 32.
    n = n.min(64);
    while n > 1 {
        n /= 2;
        v.push(n);
    }
    if *v.last().unwrap() != 0 {
        v.push(0);
    }
    v.dedup();
    v
}

fn path_cstring(p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| anyhow!("NUL in path {}", p.display()))
}

/// Only a successfully loaded translator is cached, so a failed download
/// can be retried.
static TRANSLATOR: Mutex<Option<Arc<Translator>>> = Mutex::new(None);

/// Returns the loaded translator, downloading the model first when it is
/// given by name and not cached yet. `progress` receives status messages.
pub fn translator(cfg: &Config, progress: &dyn Fn(String)) -> Result<Arc<Translator>> {
    let mut slot = TRANSLATOR.lock().unwrap();
    if let Some(t) = slot.as_ref() {
        return Ok(t.clone());
    }
    let tc = &cfg.translate;
    let llama_dir = cfg.llama_cpp_dir()?;
    let (path, url) = tc.model_location()?;
    if !path.exists() {
        let url = url.ok_or_else(|| anyhow!("translation model not found: {}", path.display()))?;
        crate::engines::download(&url, &path, progress)
            .with_context(|| format!("failed to download {url}"))?;
    }
    progress(format!("翻訳モデルを読み込んでいます: {}", path.display()));
    let t = Arc::new(Translator::open(&llama_dir, &path, tc)?);
    // The first run on a GPU compiles shaders / kernels; do it now.
    progress("翻訳を準備しています…".into());
    t.translate("こんにちは", "ja", "en")?;
    *slot = Some(t.clone());
    Ok(t)
}

/// Byte offset of the first stop marker in `out`.
fn find_stop(out: &[u8], stops: &[&str]) -> Option<usize> {
    stops
        .iter()
        .filter_map(|m| out.windows(m.len()).position(|w| w == m.as_bytes()))
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles_from_model_names() {
        assert_eq!(
            prompt_style("/m/translategemma-4b-it.Q4_K_M.gguf"),
            PromptStyle::TranslateGemma
        );
        assert_eq!(
            prompt_style("LFM2-350M-ENJP-MT-Q5_K_M.gguf"),
            PromptStyle::Lfm2EnJp
        );
        assert_eq!(prompt_style("HY-MT1.5-1.8B-Q4_K_M.gguf"), PromptStyle::HyMt);
        assert_eq!(
            prompt_style("plamo-3-translate-2b-Q4_K_M.gguf"),
            PromptStyle::Plamo
        );
        assert_eq!(prompt_style("qwen3-4b.gguf"), PromptStyle::Generic);
    }

    #[test]
    fn translategemma_prompt() {
        let m = messages(PromptStyle::TranslateGemma, "ja", "en", "こんにちは");
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, "user");
        assert!(
            m[0].1
                .starts_with("You are a professional Japanese (ja) to English (en)")
        );
        assert!(m[0].1.ends_with("into English:\n\n\nこんにちは"));
    }

    #[test]
    fn lfm2_prompt() {
        let m = messages(PromptStyle::Lfm2EnJp, "en", "ja", "Hello");
        assert_eq!(m[0], ("system", "Translate to Japanese.".into()));
        assert_eq!(m[1], ("user", "Hello".into()));
    }

    #[test]
    fn hy_mt_prompt() {
        let m = messages(PromptStyle::HyMt, "ja", "en", "こんにちは");
        assert_eq!(
            m,
            vec![(
                "user",
                "Translate the following segment into English, without additional explanation.\n\nこんにちは".into()
            )]
        );
        let m = messages(PromptStyle::HyMt, "zh", "ja", "你好");
        assert!(m[0].1.starts_with("将以下文本翻译为Japanese"));
    }

    #[test]
    fn plamo_prompt_and_stop() {
        assert_eq!(
            raw_prompt(PromptStyle::Plamo, "en", "会議").unwrap(),
            "<|plamo:tag|>dataset<|plamo:msg|>translation<|plamo:tag|>input<|plamo:msg|>会議\
             <|plamo:tag|>output<|plamo:key|>lang<|plamo:val|>en<|plamo:msg|>"
        );
        assert!(raw_prompt(PromptStyle::Generic, "en", "x").is_none());
        let stops = stop_markers(PromptStyle::Plamo);
        assert_eq!(find_stop(b"Meeting<|plamo:tag|>x", stops), Some(7));
        assert_eq!(find_stop(b"Meeting", stops), None);
    }

    #[test]
    fn gpu_layer_fallback() {
        assert_eq!(gpu_layer_attempts(99), vec![99, 32, 16, 8, 4, 2, 1, 0]);
        assert_eq!(gpu_layer_attempts(10), vec![10, 5, 2, 1, 0]);
        assert_eq!(gpu_layer_attempts(0), vec![0]);
        assert_eq!(gpu_layer_attempts(-1)[0], 99);
    }

    #[test]
    fn unknown_language_code_is_kept() {
        assert_eq!(language_name("ja"), "Japanese");
        assert_eq!(language_name("xx"), "xx");
    }
}
