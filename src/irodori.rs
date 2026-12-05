//! Irodori-TTS v4.1 (Aratako, MIT): a Japanese flow-matching TTS, run by
//! speech.cpp (MIT) as a child process: `speech worker` speaks JSON Lines
//! on stdin and stdout (docs/worker.md, protocol 4).
//!
//! A separate process keeps speech.cpp's ggml apart from whisper.cpp's and
//! llama.cpp's, and lets it see its own GPU driver (see `vulkan_icd`).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::config::{Config, IrodoriConfig, IrodoriVoice};

/// A model vvc offers by name.
pub struct ModelInfo {
    pub name: &'static str,
    pub label: &'static str,
    /// speech.cpp's name for it (fetched on first use).
    spec: &'static str,
    /// Steps when `irodori.steps` is 0; None = the model's own.
    steps: Option<u32>,
}

/// Q5_K: the lowest reading errors of the types in speech.cpp's table
/// (docs/models/irodori-tts.md), in 0.95 GB.
pub const MODELS: &[ModelInfo] = &[
    ModelInfo {
        name: "v4.1-mf",
        label: "v4.1 MF(速い)",
        spec: "irodori-tts-mf:q5_k",
        steps: None,
    },
    ModelInfo {
        name: "v4.1",
        label: "v4.1(丁寧)",
        spec: "irodori-tts:q5_k",
        // 40 by default; 16 reads as accurately in less than half the time.
        steps: Some(16),
    },
];

pub fn model_info(name: &str) -> Option<&'static ModelInfo> {
    MODELS.iter().find(|m| m.name == name)
}

/// speech.cpp's model name or path for `cfg.model`.
fn model_spec(cfg: &IrodoriConfig) -> &str {
    model_info(&cfg.model).map_or(cfg.model.as_str(), |m| m.spec)
}

/// The name a reference voice is added under.
const VOICE_NAME: &str = "me";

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

/// Length of a pause between accent phrases (a comma).
const PAUSE_SECONDS: f32 = 0.25;
/// Silence the model puts around a sentence.
const EDGE_SECONDS: f32 = 0.6;
/// speech.cpp's range of `seconds`.
const SECONDS_RANGE: (f32, f32) = (0.5, 30.0);

/// Vulkan driver manifests of NVIDIA's driver, by distribution.
const NVIDIA_ICDS: &[&str] = &[
    "/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json",
    "/usr/share/vulkan/icd.d/nvidia_icd.json",
    "/etc/vulkan/icd.d/nvidia_icd.json",
];

/// Lines of the worker's log kept for error messages.
const LOG_LINES: usize = 20;

/// What a running worker was started with: a change restarts it.
#[derive(Debug, Clone, PartialEq)]
struct WorkerKey {
    program: PathBuf,
    spec: String,
    /// The reference file, with its size and time to notice a new one.
    reference: Option<(PathBuf, u64, std::time::SystemTime)>,
    use_gpu: bool,
    device: String,
    vulkan_icd: String,
    threads: u16,
}

impl WorkerKey {
    fn new(cfg: &Config) -> Self {
        let i = &cfg.irodori;
        let reference = i.reference.as_ref().and_then(|p| {
            let m = std::fs::metadata(p).ok()?;
            Some((p.clone(), m.len(), m.modified().ok()?))
        });
        Self {
            program: cfg.speech_program(),
            spec: model_spec(i).to_string(),
            reference,
            use_gpu: i.use_gpu,
            device: i.device.clone(),
            vulkan_icd: i.vulkan_icd.clone(),
            threads: i.threads,
        }
    }
}

/// The worker's pipes.
struct Pipes {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Drop for Pipes {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Irodori {
    key: WorkerKey,
    pipes: Mutex<Pipes>,
    /// The last lines of the worker's stderr.
    log: Arc<Mutex<VecDeque<String>>>,
    sample_rate: u32,
    /// Whether a reference voice was added.
    has_voice: bool,
    /// Set when the worker stopped answering: the next call restarts it.
    dead: AtomicBool,
}

impl Irodori {
    fn start(key: WorkerKey, progress: &dyn Fn(String)) -> Result<Self> {
        let program = &key.program;
        progress(format!("Irodori-TTS のモデルを準備しています(初回はダウンロード): {}", key.spec));
        run(command(program, &key).args(["pull", &key.spec]))
            .context("fetching the Irodori-TTS model")?;
        let voice = match &key.reference {
            Some((path, ..)) => Some(voice_file(program, &key, path, progress)?),
            None => None,
        };

        let mut cmd = command(program, &key);
        cmd.args(["worker", &key.spec]);
        if let Some(v) = &voice {
            cmd.arg("--add-voice").arg(format!("{VOICE_NAME}={}", v.display()));
        }
        if !key.use_gpu {
            cmd.args(["--device", "CPU"]);
        } else if !key.device.is_empty() {
            cmd.args(["--device", &key.device]);
        }
        if key.threads > 0 {
            cmd.args(["--threads", &key.threads.to_string()]);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to run {}", program.display()))?;
        let log = Arc::new(Mutex::new(VecDeque::new()));
        let stderr = child.stderr.take().expect("piped");
        let sink = log.clone();
        let echo = std::env::var_os("VVCHANGER_DEBUG_IRODORI").is_some();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if echo {
                    eprintln!("[speech] {line}");
                }
                let mut l = sink.lock().unwrap();
                if l.len() >= LOG_LINES {
                    l.pop_front();
                }
                l.push_back(line);
            }
        });
        let mut pipes = Pipes {
            stdin: child.stdin.take().expect("piped"),
            stdout: BufReader::new(child.stdout.take().expect("piped")),
            child,
            next_id: 0,
        };
        let ready = read_message(&mut pipes.stdout).map_err(|e| with_log(e, &log))?;
        match ready["type"].as_str() {
            Some("ready") => {}
            Some("fatal") => bail!("speech worker: {}", error_text(&ready["error"])),
            _ => bail!("speech worker: unexpected first message {ready}"),
        }
        let sample_rate = ready["model"]["sample_rate"].as_u64().unwrap_or(48000) as u32;
        Ok(Self {
            has_voice: voice.is_some(),
            key,
            pipes: Mutex::new(pipes),
            log,
            sample_rate,
            dead: AtomicBool::new(false),
        })
    }

    /// Speaks one sentence; returns mono samples and their rate.
    pub fn speak(
        &self,
        cfg: &IrodoriConfig,
        text: &str,
        seconds: Option<f32>,
    ) -> Result<(Vec<f32>, u32)> {
        let result = self.request(cfg, text, seconds);
        if let Err(e) = &result
            && e.downcast_ref::<WorkerGone>().is_some()
        {
            self.dead.store(true, Ordering::SeqCst);
        }
        result.map(|pcm| (pcm, self.sample_rate))
    }

    fn request(&self, cfg: &IrodoriConfig, text: &str, seconds: Option<f32>) -> Result<Vec<f32>> {
        let mut req = json!({
            "type": "synthesize",
            "text": text,
            "voice": self.voice(cfg)?,
            "seed": cfg.seed,
        });
        let instruct = cfg.instruct.trim();
        if cfg.voice != IrodoriVoice::Reference && !instruct.is_empty() {
            req["instructions"] = json!(instruct);
        }
        let steps = match cfg.steps {
            0 => model_info(&cfg.model).and_then(|m| m.steps),
            n => Some(n),
        };
        if let Some(n) = steps {
            req["steps"] = json!(n);
        }
        if let Some(s) = seconds {
            req["seconds"] = json!(s);
        }
        let gone = |e: anyhow::Error| with_log(e.context(WorkerGone), &self.log);
        let mut p = self.pipes.lock().unwrap();
        p.next_id += 1;
        let id = p.next_id.to_string();
        req["id"] = json!(id);
        writeln!(p.stdin, "{req}")
            .and_then(|()| p.stdin.flush())
            .map_err(|e| gone(e.into()))?;
        let mut pcm = Vec::new();
        loop {
            let msg = read_message(&mut p.stdout).map_err(gone)?;
            if msg["id"].as_str() != Some(id.as_str()) {
                // An error about a line it could not tie to a request.
                if msg["type"] == "error" {
                    bail!("speech worker: {}", error_text(&msg["error"]));
                }
                continue;
            }
            match msg["type"].as_str() {
                Some("chunk") => {
                    let data = decode_base64(msg["pcm"].as_str().unwrap_or_default())?;
                    pcm.extend(
                        data.as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&b| i16::from_le_bytes(b) as f32 / 32768.0),
                    );
                }
                Some("end") => return Ok(pcm),
                Some("error") => bail!("Irodori-TTS: {}", error_text(&msg["error"])),
                Some("cancelled") => bail!("Irodori-TTS: cancelled"),
                _ => {}
            }
        }
    }

    /// The request's `voice`: the added reference, or `none`.
    fn voice(&self, cfg: &IrodoriConfig) -> Result<&'static str> {
        if cfg.voice == IrodoriVoice::Description {
            return Ok("none");
        }
        if !self.has_voice {
            match &cfg.reference {
                Some(p) => bail!("the reference voice {} does not exist", p.display()),
                None => bail!("no reference voice: set irodori.reference to a WAV file"),
            }
        }
        Ok(VOICE_NAME)
    }

    pub fn label(&self) -> String {
        format!("Irodori-TTS ({})", self.key.spec)
    }
}

/// The worker exited or its pipes broke.
#[derive(Debug)]
struct WorkerGone;

impl std::fmt::Display for WorkerGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the speech worker stopped")
    }
}

/// Adds the worker's last log lines to `e`.
fn with_log(e: anyhow::Error, log: &Mutex<VecDeque<String>>) -> anyhow::Error {
    let lines: Vec<String> = log.lock().unwrap().iter().cloned().collect();
    if lines.is_empty() {
        e
    } else {
        e.context(format!("speech's log:\n{}", lines.join("\n")))
    }
}

fn read_message(r: &mut impl BufRead) -> Result<Value> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        bail!("the speech worker exited");
    }
    serde_json::from_str(&line).with_context(|| format!("not a JSON line from the worker: {line:?}"))
}

fn error_text(e: &Value) -> String {
    let msg = e["message"].as_str().unwrap_or("unknown error");
    match e["code"].as_str() {
        Some(code) => format!("{msg} ({code})"),
        None => msg.to_string(),
    }
}

/// `speech` with the environment the settings ask for.
fn command(program: &Path, key: &WorkerKey) -> Command {
    let mut cmd = Command::new(program);
    if key.use_gpu
        && let Some(icd) = vulkan_icd(&key.vulkan_icd)
    {
        // VK_ICD_FILENAMES for older loaders.
        cmd.env("VK_DRIVER_FILES", &icd).env("VK_ICD_FILENAMES", &icd);
    }
    cmd
}

/// The Vulkan driver manifest to give the worker, if any.
fn vulkan_icd(setting: &str) -> Option<String> {
    match setting {
        "" => None,
        "auto" => NVIDIA_ICDS
            .iter()
            .find(|p| Path::new(p).is_file())
            .map(|p| p.to_string()),
        path => Some(path.to_string()),
    }
}

/// Runs a short `speech` command, failing with its output.
fn run(cmd: &mut Command) -> Result<()> {
    let out = cmd.output().context("failed to run speech")?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        bail!("{}", text.trim());
    }
    Ok(())
}

/// The voice file of the reference at `path`, made once per recording:
/// its silent stretches cut, then encoded by `speech voice`.
fn voice_file(
    program: &Path,
    key: &WorkerKey,
    path: &Path,
    progress: &dyn Fn(String),
) -> Result<PathBuf> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    // FNV-1a: stable across builds, unlike `DefaultHasher`.
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    let dir = crate::config::models_dir().join("irodori-voices");
    let out = dir.join(format!("{hash:016x}.voice.gguf"));
    if out.is_file() {
        return Ok(out);
    }
    progress(format!("参照音声を声ファイルにしています: {}", path.display()));
    let (pcm, rate) = crate::dsp::decode_wav_mono(&bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    let pcm = crate::dsp::squeeze_silence(&pcm, rate, &REFERENCE_SILENCE);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let wav = dir.join(format!("{hash:016x}.part.wav"));
    let part = dir.join(format!("{hash:016x}.part.voice.gguf"));
    std::fs::write(&wav, crate::dsp::encode_wav_i16(&pcm, rate)?)?;
    let result = run(command(program, key)
        .arg("voice")
        .arg(&key.spec)
        .arg(&wav)
        .arg(&part));
    let _ = std::fs::remove_file(&wav);
    result.with_context(|| format!("making a voice file of {}", path.display()))?;
    std::fs::rename(&part, &out)?;
    Ok(out)
}

/// Decodes standard base64 (with or without padding).
fn decode_base64(s: &str) -> Result<Vec<u8>> {
    let value = |c: u8| -> Result<u32> {
        Ok(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("invalid base64 from the worker"),
        } as u32)
    };
    let bytes = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for group in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in group.iter().enumerate() {
            n |= value(c)? << (18 - 6 * i);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..group.len()]);
    }
    Ok(out)
}

/// Output length for `text` at `cfg.irodori.mora_rate`, from the moras and
/// pauses Open JTalk finds (estimated from the characters without it);
/// None when the rate is off (the model then predicts the length, which
/// for a short sentence can leave room for invented speech).
fn fixed_seconds(cfg: &Config, text: &str) -> Option<f32> {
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
    Some(seconds.clamp(SECONDS_RANGE.0, SECONDS_RANGE.1))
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
fn count_moras(phrases: &Value) -> (usize, usize) {
    let phrases = phrases.as_array().map_or(&[][..], |a| a.as_slice());
    let moras = phrases
        .iter()
        .map(|p| p["moras"].as_array().map_or(0, |m| m.len()))
        .sum();
    let pauses = phrases.iter().filter(|p| !p["pause_mora"].is_null()).count();
    (moras, pauses)
}

/// The running worker.
static IRODORI: Mutex<Option<Arc<Irodori>>> = Mutex::new(None);

/// Returns the worker for the current settings, starting it (and fetching
/// the model) on first use or after a setting it was started with changed.
/// The voice, description, seed, steps and rate apply per request.
pub fn irodori(cfg: &Config, progress: &dyn Fn(String)) -> Result<Arc<Irodori>> {
    let mut slot = IRODORI.lock().unwrap();
    let key = WorkerKey::new(cfg);
    if let Some(i) = slot.as_ref()
        && i.key == key
        && !i.dead.load(Ordering::SeqCst)
    {
        return Ok(i.clone());
    }
    // Stop the old worker (GPU memory) before starting the new one.
    *slot = None;
    let i = Arc::new(Irodori::start(key, progress)?);
    *slot = Some(i.clone());
    Ok(i)
}

/// Synthesizes `text` with Irodori-TTS and returns mono samples at
/// `sample_rate`.
pub fn synthesize(cfg: &Config, text: &str, sample_rate: u32) -> Result<Vec<f32>> {
    let i = irodori(cfg, &|_| {})?;
    let (samples, rate) = i.speak(&cfg.irodori, text, fixed_seconds(cfg, text))?;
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

/// Display label of the configured voice.
pub fn voice_label(cfg: &IrodoriConfig) -> String {
    let model = model_info(&cfg.model).map_or(cfg.model.as_str(), |m| m.label);
    let voice = match cfg.voice {
        IrodoriVoice::Description => "説明文",
        IrodoriVoice::Reference => "参照音声",
        IrodoriVoice::Both => "参照音声+説明文",
    };
    format!("Irodori {model} ({voice})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decoded() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("YQ==").unwrap(), b"a");
        assert_eq!(decode_base64("YWI=").unwrap(), b"ab");
        assert_eq!(decode_base64("YWJj").unwrap(), b"abc");
        assert_eq!(decode_base64("AAD/fw==").unwrap(), [0, 0, 0xff, 0x7f]);
        assert!(decode_base64("a*").is_err());
    }

    #[test]
    fn worker_messages() {
        let mut r = std::io::Cursor::new(b"{\"type\":\"ready\"}\n".to_vec());
        assert_eq!(read_message(&mut r).unwrap()["type"], "ready");
        assert!(read_message(&mut r).is_err());
        let e = json!({"code": "out_of_range", "message": "too long"});
        assert_eq!(error_text(&e), "too long (out_of_range)");
    }

    #[test]
    fn model_specs() {
        let mut cfg = IrodoriConfig::default();
        assert_eq!(model_spec(&cfg), "irodori-tts-mf:q5_k");
        cfg.model = "irodori-tts-large".into();
        assert_eq!(model_spec(&cfg), "irodori-tts-large");
        assert_eq!(vulkan_icd(""), None);
        assert_eq!(vulkan_icd("/x.json").as_deref(), Some("/x.json"));
    }

    #[test]
    fn moras_estimated_without_open_jtalk() {
        assert_eq!(estimate_moras("はい。"), (2, 0));
        assert_eq!(estimate_moras("了解です、きょう。"), (4 + 2 + 2, 1));
    }

    #[test]
    fn moras_and_pauses_counted() {
        let phrases = json!([
            {"moras": [{}, {}], "pause_mora": {}},
            {"moras": [{}, {}, {}], "pause_mora": null},
        ]);
        assert_eq!(count_moras(&phrases), (5, 1));
        assert_eq!(count_moras(&json!(null)), (0, 0));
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
