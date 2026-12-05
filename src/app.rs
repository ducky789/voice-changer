//! TUI application state and key handling.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::audio::{self, DeviceEntry, Event, Level, Meters, Session, Talk};
use crate::config::{Config, IrodoriVoice};
use crate::config::TtsEngine;
use crate::engines::Style;
use crate::listen::{Listener, Subtitle};
use crate::{dsp, foreign_tts, formant};

const MAX_LOG: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// The pages of the side menu; the selected one fills the right side.
pub enum Focus {
    /// Live spectrum of the input (the start page).
    Wave,
    Input,
    Output,
    Voice,
    Params,
}

impl Focus {
    pub const ORDER: [Focus; 5] = [
        Focus::Wave,
        Focus::Input,
        Focus::Output,
        Focus::Voice,
        Focus::Params,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Focus::Wave => "音の分布",
            Focus::Input => "入力デバイス",
            Focus::Output => "出力デバイス",
            Focus::Voice => "ボイス",
            Focus::Params => "設定",
        }
    }

    fn index(self) -> usize {
        Self::ORDER.iter().position(|&f| f == self).unwrap()
    }

    fn next(self) -> Self {
        Self::ORDER[(self.index() + 1) % Self::ORDER.len()]
    }

    fn prev(self) -> Self {
        Self::ORDER[(self.index() + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }

    /// Index into `App::cursor` of pages with a list.
    pub fn list(self) -> Option<usize> {
        match self {
            Focus::Wave => None,
            Focus::Input => Some(0),
            Focus::Output => Some(1),
            Focus::Voice => Some(2),
            Focus::Params => Some(3),
        }
    }

    /// Pages with something to operate on (the waveform has nothing).
    fn interactive(self) -> bool {
        self.list().is_some()
    }
}

pub struct ParamSpec {
    pub label: &'static str,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub default: f64,
    pub get: fn(&Config) -> f64,
    pub set: fn(&mut Config, f64),
    pub fmt: fn(f64) -> String,
}

impl ParamSpec {
    pub fn is_toggle(&self) -> bool {
        self.min == 0.0 && self.max == 1.0 && self.step == 1.0
    }
}

fn fmt2(v: f64) -> String {
    format!("{v:.2}")
}

fn fmt_signed(v: f64) -> String {
    format!("{v:+.2}")
}

/// A setting typed as text, listed on the settings page after `PARAMS`.
pub struct TextParam {
    pub label: &'static str,
    pub get: fn(&Config) -> String,
    pub set: fn(&mut Config, String),
    /// Shown while the value is empty.
    pub empty: &'static str,
}

pub const TEXT_PARAMS: &[TextParam] = &[
    TextParam {
        label: "Irodori説明文",
        get: |c| c.irodori.instruct.clone(),
        set: |c, v| c.irodori.instruct = v,
        empty: "(Enter で入力)",
    },
    TextParam {
        label: "モニター出力先",
        get: |c| c.monitor.target.clone(),
        set: |c, v| c.monitor.target = v,
        empty: "既定の出力 (Enter でシンク名を入力)",
    },
];

pub const PARAMS: &[ParamSpec] = &[
    ParamSpec {
        label: "話速",
        min: 0.5,
        max: 2.0,
        step: 0.05,
        default: 1.0,
        get: |c| c.voice.speed_scale,
        set: |c, v| c.voice.speed_scale = v,
        fmt: fmt2,
    },
    ParamSpec {
        label: "音高",
        min: -0.15,
        max: 0.15,
        step: 0.01,
        default: 0.0,
        get: |c| c.voice.pitch_scale,
        set: |c, v| c.voice.pitch_scale = v,
        fmt: fmt_signed,
    },
    ParamSpec {
        label: "抑揚",
        min: 0.0,
        max: 2.0,
        step: 0.05,
        default: 1.0,
        get: |c| c.voice.intonation_scale,
        set: |c, v| c.voice.intonation_scale = v,
        fmt: fmt2,
    },
    ParamSpec {
        label: "音量",
        min: 0.0,
        max: 2.0,
        step: 0.05,
        default: 1.0,
        get: |c| c.voice.volume_scale,
        set: |c, v| c.voice.volume_scale = v,
        fmt: fmt2,
    },
    ParamSpec {
        label: "話し方",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 1.0,
        get: |c| if c.vad.push_to_talk { 1.0 } else { 0.0 },
        set: |c, v| c.vad.push_to_talk = v >= 0.5,
        fmt: |v| {
            if v >= 0.5 {
                "Spaceを押して話す".into()
            } else {
                "自動判定".into()
            }
        },
    },
    ParamSpec {
        label: "モニター",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 0.0,
        get: |c| if c.monitor.enabled { 1.0 } else { 0.0 },
        set: |c, v| c.monitor.enabled = v >= 0.5,
        fmt: |v| {
            if v >= 0.5 {
                "自分にも聞かせる".into()
            } else {
                "オフ".into()
            }
        },
    },
    ParamSpec {
        label: "モニター音量",
        min: 0.0,
        max: 2.0,
        step: 0.05,
        default: 1.0,
        get: |c| c.monitor.volume,
        set: |c, v| c.monitor.volume = v,
        fmt: fmt2,
    },
    ParamSpec {
        label: "safeモード",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 0.0,
        get: |c| if c.safe_mode { 1.0 } else { 0.0 },
        set: |c, v| c.safe_mode = v >= 0.5,
        fmt: |v| {
            if v >= 0.5 {
                "確認してから読む".into()
            } else {
                "オフ".into()
            }
        },
    },
    ParamSpec {
        label: "VADしきい値",
        min: -70.0,
        max: -10.0,
        step: 1.0,
        default: -40.0,
        get: |c| c.vad.threshold_db,
        set: |c, v| c.vad.threshold_db = v,
        fmt: |v| format!("{v:.0} dB"),
    },
    ParamSpec {
        label: "自動しきい値",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 1.0,
        get: |c| if c.vad.auto_threshold { 1.0 } else { 0.0 },
        set: |c, v| c.vad.auto_threshold = v >= 0.5,
        fmt: on_off,
    },
    ParamSpec {
        label: "雑音との差",
        min: 3.0,
        max: 30.0,
        step: 1.0,
        default: 10.0,
        get: |c| c.vad.noise_margin_db,
        set: |c, v| c.vad.noise_margin_db = v,
        fmt: |v| format!("{v:.0} dB"),
    },
    ParamSpec {
        label: "AI発話判定",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 1.0,
        get: |c| if c.vad.ai_check { 1.0 } else { 0.0 },
        set: |c, v| c.vad.ai_check = v >= 0.5,
        fmt: on_off,
    },
    ParamSpec {
        label: "無音判定",
        min: 200.0,
        max: 2000.0,
        step: 50.0,
        default: 300.0,
        get: |c| c.vad.silence_ms as f64,
        set: |c, v| c.vad.silence_ms = v as u32,
        fmt: |v| format!("{v:.0} ms"),
    },
    ParamSpec {
        label: "最短発話",
        min: 100.0,
        max: 1000.0,
        step: 50.0,
        default: 250.0,
        get: |c| c.vad.min_speech_ms as f64,
        set: |c, v| c.vad.min_speech_ms = v as u32,
        fmt: |v| format!("{v:.0} ms"),
    },
    ParamSpec {
        label: "最長発話",
        min: 3.0,
        max: 30.0,
        step: 1.0,
        default: 15.0,
        get: |c| c.vad.max_utterance_s,
        set: |c, v| c.vad.max_utterance_s = v,
        fmt: |v| format!("{v:.0} s"),
    },
    ParamSpec {
        label: "合成エンジン",
        min: 0.0,
        max: 2.0,
        step: 1.0,
        default: 0.0,
        get: |c| match c.tts_engine {
            TtsEngine::Voicevox => 0.0,
            TtsEngine::Formant => 1.0,
            TtsEngine::Irodori => 2.0,
        },
        set: |c, v| {
            c.tts_engine = match v.round() as i32 {
                1 => TtsEngine::Formant,
                2 => TtsEngine::Irodori,
                _ => TtsEngine::Voicevox,
            }
        },
        fmt: |v| {
            match v.round() as i32 {
                1 => "内蔵(フォルマント)",
                2 => "Irodori-TTS",
                _ => "VOICEVOX",
            }
            .into()
        },
    },
    ParamSpec {
        label: "内蔵の声",
        min: 0.0,
        max: (formant::VOICES.len() - 1) as f64,
        step: 1.0,
        default: 0.0,
        get: |c| {
            formant::VOICES
                .iter()
                .position(|(v, _)| *v == c.formant.voice)
                .unwrap_or(0) as f64
        },
        set: |c, v| c.formant.voice = formant::VOICES[v as usize].0.into(),
        fmt: |v| formant::VOICES[v as usize].1.into(),
    },
    ParamSpec {
        label: "Irodoriモデル",
        min: 0.0,
        max: (crate::irodori::MODELS.len() - 1) as f64,
        step: 1.0,
        default: 0.0,
        get: |c| {
            crate::irodori::MODELS
                .iter()
                .position(|m| m.name == c.irodori.model)
                .unwrap_or(0) as f64
        },
        set: |c, v| c.irodori.model = crate::irodori::MODELS[v as usize].name.into(),
        fmt: |v| crate::irodori::MODELS[v as usize].label.into(),
    },
    ParamSpec {
        label: "Irodoriの声",
        min: 0.0,
        max: 2.0,
        step: 1.0,
        default: 0.0,
        get: |c| match c.irodori.voice {
            IrodoriVoice::Description => 0.0,
            IrodoriVoice::Reference => 1.0,
            IrodoriVoice::Both => 2.0,
        },
        set: |c, v| {
            c.irodori.voice = match v as u8 {
                1 => IrodoriVoice::Reference,
                2 => IrodoriVoice::Both,
                _ => IrodoriVoice::Description,
            }
        },
        fmt: |v| {
            match v as u8 {
                1 => "参照WAV",
                2 => "参照WAV+説明文",
                _ => "説明文",
            }
            .into()
        },
    },
    ParamSpec {
        label: "Irodori声の種",
        min: 1.0,
        max: 9999.0,
        step: 1.0,
        default: 1.0,
        get: |c| c.irodori.seed as f64,
        set: |c, v| c.irodori.seed = v as u64,
        fmt: |v| format!("{v:.0}"),
    },
    ParamSpec {
        label: "Irodori話速",
        min: 0.0,
        max: 15.0,
        step: 0.5,
        default: 9.0,
        get: |c| c.irodori.mora_rate as f64,
        set: |c, v| c.irodori.mora_rate = v as f32,
        fmt: |v| {
            if v <= 0.0 {
                "モデル任せ".into()
            } else {
                format!("{v:.1} モーラ/秒")
            }
        },
    },
    ParamSpec {
        label: "Irodoriステップ",
        min: 0.0,
        max: 40.0,
        step: 1.0,
        default: 0.0,
        get: |c| c.irodori.steps as f64,
        set: |c, v| c.irodori.steps = v as u32,
        fmt: |v| {
            if v <= 0.0 {
                "既定".into()
            } else {
                format!("{v:.0}")
            }
        },
    },
    ParamSpec {
        label: "翻訳して話す",
        min: 0.0,
        max: 1.0,
        step: 1.0,
        default: 0.0,
        get: |c| if c.translate.enabled { 1.0 } else { 0.0 },
        set: |c, v| c.translate.enabled = v >= 0.5,
        fmt: on_off,
    },
    ParamSpec {
        label: "英語ボイス",
        min: 0.0,
        max: (foreign_tts::KOKORO_EN_VOICES.len() - 1) as f64,
        step: 1.0,
        default: 1.0,
        get: |c| c.foreign_tts.speaker as f64,
        set: |c, v| c.foreign_tts.speaker = v as u32,
        fmt: |v| {
            foreign_tts::KOKORO_EN_VOICES
                .get(v as usize)
                .map_or_else(|| format!("{v:.0}"), |n| foreign_tts::voice_label(n))
        },
    },
];

fn on_off(v: f64) -> String {
    if v >= 0.5 { "オン" } else { "オフ" }.into()
}

/// Subtitle lines kept for the panel.
const MAX_SUBTITLES: usize = 200;

pub struct SubtitleLine {
    pub time: String,
    pub sub: Subtitle,
}

/// Safe mode: a press of Space shorter than this speaks the waiting
/// sentence; a longer one records a new sentence instead.
const TAP: std::time::Duration = std::time::Duration::from_millis(300);

/// Utterances kept for the transcript panel.
const MAX_TRANSCRIPT: usize = 200;

/// One of the user's utterances: recognized speech or typed text.
pub struct TranscriptLine {
    pub id: u64,
    pub time: String,
    pub typed: bool,
    pub text: String,
    pub translation: Option<String>,
    /// Playback has started.
    pub spoken: bool,
    pub state: Confirm,
    /// Safe mode: the audio was made in advance and is ready to play.
    pub prepared: bool,
}

/// Safe mode: whether a recognized utterance may be spoken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    /// Spoken without asking (safe mode off, or typed text).
    None,
    /// Waiting for a tap of Space (speak) or a new recording (drop).
    Waiting,
    Accepted,
    Dropped,
}

pub struct LogLine {
    pub time: String,
    pub level: Level,
    pub tag: &'static str,
    pub text: String,
}

/// Clipped input frames within about a second that trigger the warning
/// (5 of 20 ms = 100 ms of distortion).
const CLIP_WARN_FRAMES: u64 = 5;
/// Minimum time between two clipping warnings.
const CLIP_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Spectrum view: bands from `SPECTRUM_LO` to `SPECTRUM_HI` Hz (the range
/// of the voice), shown from `SPECTRUM_FLOOR_DB` to `SPECTRUM_TOP_DB`.
/// One band per braille dot column of a wide terminal.
pub const SPECTRUM_BANDS: usize = 256;
pub const SPECTRUM_LO: f32 = 80.0;
pub const SPECTRUM_HI: f32 = 8000.0;
const SPECTRUM_FLOOR_DB: f32 = -80.0;
const SPECTRUM_TOP_DB: f32 = -10.0;

/// Spectrum bars and their peak caps (0..1), updated every UI frame.
pub struct SpectrumView {
    analyzer: dsp::SpectrumAnalyzer,
    pub bands: Vec<(f32, f32)>,
    pub bars: Vec<f64>,
    pub peaks: Vec<f64>,
}

impl Default for SpectrumView {
    fn default() -> Self {
        Self {
            analyzer: dsp::SpectrumAnalyzer::default(),
            bands: dsp::log_bands(SPECTRUM_LO, SPECTRUM_HI, SPECTRUM_BANDS),
            bars: vec![0.0; SPECTRUM_BANDS],
            peaks: vec![0.0; SPECTRUM_BANDS],
        }
    }
}

impl SpectrumView {
    /// Analyzes the latest samples of `source`. Bars rise at once and
    /// fall smoothly; peak caps fall slower.
    fn update(&mut self, source: &Mutex<audio::RecentAudio>, running: bool) {
        let levels = if running {
            let recent = source.lock().unwrap();
            let samples: Vec<f32> = recent.samples.iter().copied().collect();
            self.analyzer
                .band_levels(&samples, recent.rate, &self.bands)
        } else {
            None
        };
        for i in 0..self.bars.len() {
            let v = levels.as_ref().map_or(0.0, |l| {
                ((l[i] - SPECTRUM_FLOOR_DB) / (SPECTRUM_TOP_DB - SPECTRUM_FLOOR_DB)).clamp(0.0, 1.0)
                    as f64
            });
            self.bars[i] = v.max(self.bars[i] - 0.06);
            self.peaks[i] = self.bars[i].max(self.peaks[i] - 0.012);
        }
    }
}

pub struct App {
    /// Spectra of the microphone input and of the output (synthesized
    /// voice).
    pub spectrum: SpectrumView,
    pub spectrum_out: SpectrumView,
    /// When the input clipping warning was last shown.
    last_clip_warn: Option<std::time::Instant>,
    /// `meters.clipped_frames` at the last check, and when that was.
    clipped_seen: u64,
    clip_window: Option<std::time::Instant>,
    pub cfg: Arc<Mutex<Config>>,
    pub config_path: PathBuf,
    /// Device lists; index 0 of the UI list is "system default" (`None`).
    pub inputs: Vec<DeviceEntry>,
    pub outputs: Vec<DeviceEntry>,
    pub styles: Vec<Style>,
    /// The page shown on the right.
    pub focus: Focus,
    /// Keys go to the side menu (true) or to the page.
    pub in_menu: bool,
    pub cursor: [usize; 4],
    pub session: Option<Session>,
    /// Earphone subtitles (independent of the conversion session).
    pub listener: Option<Listener>,
    pub subtitles: VecDeque<SubtitleLine>,
    /// What the user said (or typed), newest last.
    pub transcript: VecDeque<TranscriptLine>,
    pub meters: Arc<Meters>,
    pub muted: Arc<AtomicBool>,
    /// The talk key (Space): push-to-talk records while it is held.
    pub talk: Arc<Talk>,
    /// Safe mode: when Space went down while a sentence was waiting. A
    /// release before `TAP` speaks the sentence; holding longer records a
    /// new one and drops it.
    tap_since: Option<std::time::Instant>,
    /// Safe mode: audio that was ready before its `Recognized` event.
    prepared_early: std::collections::HashSet<u64>,
    /// The terminal reports key releases. Without them Space toggles
    /// talking instead of being held.
    key_releases: bool,
    pub logs: VecDeque<LogLine>,
    pub editing: bool,
    pub input_text: String,
    /// While editing a `TEXT_PARAMS` entry: its index, and the text that
    /// was being typed to speak (restored afterwards).
    pub editing_param: Option<(usize, String)>,
    pub show_help: bool,
    pub quit: bool,
    /// `None` while loading.
    pub voicevox_ok: Option<bool>,
    pub whisper_ok: Option<bool>,
    /// Translator + foreign voice; loaded the first time translation is
    /// turned on.
    pub translate_ok: Option<bool>,
    translate_loading: bool,
    pub in_db: f32,
    pub out_db: f32,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
}

impl App {
    pub fn new(config: Config, config_path: PathBuf) -> Self {
        let (events_tx, events_rx) = std::sync::mpsc::channel();
        let mut app = Self {
            cfg: Arc::new(Mutex::new(config)),
            config_path,
            inputs: Vec::new(),
            outputs: Vec::new(),
            styles: Vec::new(),
            focus: Focus::Wave,
            in_menu: true,
            cursor: [0; 4],
            session: None,
            listener: None,
            last_clip_warn: None,
            clipped_seen: 0,
            clip_window: None,
            spectrum_out: SpectrumView::default(),
            spectrum: SpectrumView::default(),
            transcript: VecDeque::new(),
            subtitles: VecDeque::new(),
            meters: Arc::new(Meters::default()),
            muted: Arc::new(AtomicBool::new(false)),
            talk: Arc::new(Talk::default()),
            tap_since: None,
            prepared_early: Default::default(),
            key_releases: false,
            logs: VecDeque::new(),
            editing: false,
            input_text: String::new(),
            editing_param: None,
            show_help: false,
            quit: false,
            voicevox_ok: None,
            whisper_ok: None,
            translate_ok: None,
            translate_loading: false,
            in_db: -120.0,
            out_db: -120.0,
            events_tx,
            events_rx,
        };
        app.refresh_devices();
        audio::spawn_voicevox_init(app.cfg.clone(), app.events_tx.clone());
        audio::spawn_whisper_init(app.cfg.clone(), app.events_tx.clone());
        audio::spawn_irodori_init(app.cfg.clone(), app.events_tx.clone());
        if app.config().listen.enabled {
            app.start_listening();
        }
        app
    }

    pub fn config(&self) -> std::sync::MutexGuard<'_, Config> {
        self.cfg.lock().unwrap()
    }

    pub fn running(&self) -> bool {
        self.session.is_some()
    }

    pub fn log(&mut self, level: Level, tag: &'static str, text: impl Into<String>) {
        let text = text.into();
        // stderr is redirected to the log file while the TUI runs.
        eprintln!(
            "{} [{tag}] {text}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
        if self.logs.len() >= MAX_LOG {
            self.logs.pop_front();
        }
        self.logs.push_back(LogLine {
            time: chrono::Local::now().format("%H:%M:%S").to_string(),
            level,
            tag,
            text,
        });
    }

    pub fn refresh_devices(&mut self) {
        self.inputs = audio::input_devices();
        self.outputs = audio::output_devices();
        let (inp, out) = {
            let c = self.config();
            (c.input_device.clone(), c.output_device.clone())
        };
        self.cursor[0] = device_row(&self.inputs, inp.as_deref());
        self.cursor[1] = device_row(&self.outputs, out.as_deref());
    }

    pub fn style_label(&self) -> String {
        {
            let c = self.config();
            match c.tts_engine {
                TtsEngine::Formant => {
                    return format!("内蔵 {}", formant::voice_label(&c.formant.voice));
                }
                TtsEngine::Irodori => return crate::irodori::voice_label(&c.irodori),
                TtsEngine::Voicevox => {}
            }
        }
        let id = self.config().style_id;
        self.styles
            .iter()
            .find(|s| s.id == id)
            .map(Style::label)
            .unwrap_or_else(|| format!("style {id}"))
    }

    /// Drains worker events and decays the level meters. Called every frame.
    pub fn tick(&mut self) {
        self.check_tap();
        let gain = self.config().monitor.volume as f32;
        self.meters.monitor_gain.store(gain.to_bits(), Ordering::Relaxed);
        while let Ok(ev) = self.events_rx.try_recv() {
            match ev {
                Event::Log(level, text) => {
                    let tag = match level {
                        Level::Info => "情報",
                        Level::Warn => "警告",
                        Level::Error => "エラー",
                    };
                    self.log(level, tag, text)
                }
                Event::Recognized { id, text, held } => {
                    if held {
                        // Recorded again: the new sentence replaces it.
                        self.drop_waiting();
                    }
                    self.push_transcript(id, false, text.clone());
                    let ready = self.prepared_early.remove(&id);
                    if held && let Some(t) = self.transcript_mut(id) {
                        t.state = Confirm::Waiting;
                        t.prepared = ready;
                    }
                    self.log(Level::Info, "認識", text);
                }
                Event::Prepared { id } => match self.transcript_mut(id) {
                    Some(t) => t.prepared = true,
                    None => {
                        self.prepared_early.insert(id);
                    }
                },
                Event::Translated { id, text } => {
                    if let Some(t) = self.transcript_mut(id) {
                        t.translation = Some(text.clone());
                    }
                    self.log(Level::Info, "翻訳", text);
                }
                Event::Spoken {
                    id,
                    text,
                    voice,
                    timing,
                } => {
                    if let Some(t) = self.transcript_mut(id) {
                        t.spoken = true;
                    }
                    let voice = voice.unwrap_or_else(|| self.style_label());
                    self.log(Level::Info, "再生", format!("{text}  ({voice}、{timing})"));
                }
                Event::VoicevoxReady(ok) => self.voicevox_ok = Some(ok),
                Event::WhisperReady(ok) => self.whisper_ok = Some(ok),
                Event::Subtitle(sub) => {
                    let line = match &sub.translation {
                        Some(t) => format!("[{}] {} → {t}", sub.lang, sub.text),
                        None => format!("[{}] {}", sub.lang, sub.text),
                    };
                    // To the log file only; the panel shows the subtitles.
                    eprintln!(
                        "{} [字幕] {line}",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
                    );
                    if self.subtitles.len() >= MAX_SUBTITLES {
                        self.subtitles.pop_front();
                    }
                    self.subtitles.push_back(SubtitleLine {
                        time: chrono::Local::now().format("%H:%M:%S").to_string(),
                        sub,
                    });
                }
                Event::TranslatorReady(ok) => {
                    self.translate_ok = Some(ok);
                    self.translate_loading = false;
                }
                Event::Styles(styles) => {
                    let id = self.config().style_id;
                    self.cursor[2] = styles.iter().position(|s| s.id == id).unwrap_or(0);
                    self.log(
                        Level::Info,
                        "情報",
                        format!("{} 個のボイスを読み込みました", styles.len()),
                    );
                    self.styles = styles;
                }
                Event::StreamError(text) => {
                    self.log(Level::Error, "音声", text);
                    self.stop();
                }
            }
        }
        // Load the translator the first time translation is turned on
        // (with the t key or the settings panel).
        if self.config().translate.enabled && self.translate_ok.is_none() && !self.translate_loading
        {
            self.translate_loading = true;
            audio::spawn_translate_init(self.cfg.clone(), self.events_tx.clone());
        }
        self.check_clipping();
        let running = self.running();
        self.spectrum.update(&self.meters.recent, running);
        self.spectrum_out.update(&self.meters.recent_out, running);
        let (inp, out) = self.meters.take_peaks();
        // While converting, show the level the VAD compares with its
        // threshold (frame RMS); otherwise the input peak.
        let level = self.meters.take_vad_level().unwrap_or(dsp::peak_db(inp));
        self.in_db = decay(self.in_db, level);
        self.out_db = decay(self.out_db, dsp::peak_db(out));
    }

    pub fn start(&mut self) {
        if self.running() {
            return;
        }
        self.meters.recent.lock().unwrap().samples.clear();
        self.meters.recent_out.lock().unwrap().samples.clear();
        self.talk.held.store(false, Ordering::SeqCst);
        self.talk.cancel.store(false, Ordering::SeqCst);
        self.tap_since = None;
        match Session::start(
            self.cfg.clone(),
            self.meters.clone(),
            self.muted.clone(),
            self.talk.clone(),
            self.events_tx.clone(),
        ) {
            Ok(s) => {
                let mut msg = format!(
                    "変換開始: {} ({} Hz) → {} ({} Hz)",
                    s.input_name, s.input_rate, s.output_name, s.output_rate
                );
                if s.monitor.is_some() {
                    let target = self.config().monitor.target.clone();
                    msg.push_str(&format!(
                        " + モニター {}",
                        if target.is_empty() { "既定の出力" } else { &target }
                    ));
                }
                self.session = Some(s);
                self.log(Level::Info, "状態", msg);
            }
            Err(e) => self.log(Level::Error, "音声", format!("開始できません: {e:#}")),
        }
    }

    pub fn start_listening(&mut self) {
        if self.listener.is_some() {
            return;
        }
        match Listener::start(self.cfg.clone(), self.events_tx.clone()) {
            Ok(l) => {
                let msg = format!("聞き取り開始: {}", l.source);
                self.listener = Some(l);
                self.config().listen.enabled = true;
                self.log(Level::Info, "状態", msg);
            }
            Err(e) => self.log(Level::Error, "聞き取り", format!("開始できません: {e:#}")),
        }
    }

    pub fn stop_listening(&mut self) {
        if self.listener.take().is_some() {
            self.config().listen.enabled = false;
            self.log(Level::Info, "状態", "聞き取り停止");
        }
    }

    pub fn stop(&mut self) {
        if self.session.take().is_some() {
            self.log(Level::Info, "状態", "変換停止");
        }
        // Nothing left to speak them with.
        for t in &mut self.transcript {
            if t.state == Confirm::Waiting {
                t.state = Confirm::Dropped;
            }
        }
    }

    /// The oldest utterance waiting for confirmation in safe mode.
    pub fn waiting(&self) -> Option<&TranscriptLine> {
        self.transcript.iter().find(|t| t.state == Confirm::Waiting)
    }

    /// Safe mode: speaks the sentence waiting for confirmation (Space
    /// tapped).
    fn accept_waiting(&mut self) {
        let Some(t) = self
            .transcript
            .iter_mut()
            .find(|t| t.state == Confirm::Waiting)
        else {
            return;
        };
        t.state = Confirm::Accepted;
        let (id, text) = (t.id, t.text.clone());
        if let Some(s) = &self.session {
            s.play_prepared(id);
        }
        self.log(Level::Info, "確認", format!("読み上げ: {text}"));
    }

    /// Safe mode: drops the sentences waiting for confirmation (recorded
    /// again).
    fn drop_waiting(&mut self) {
        let mut dropped = Vec::new();
        for t in &mut self.transcript {
            if t.state == Confirm::Waiting {
                t.state = Confirm::Dropped;
                if let Some(s) = &self.session {
                    s.discard_prepared(t.id);
                }
                dropped.push(t.text.clone());
            }
        }
        for text in dropped {
            self.log(Level::Info, "確認", format!("破棄: {text}"));
        }
    }

    /// Safe mode: Space held past `TAP` records a new sentence, so the
    /// waiting one is dropped. Called every frame.
    fn check_tap(&mut self) {
        if self.tap_since.is_some_and(|t| t.elapsed() >= TAP) {
            self.tap_since = None;
            self.drop_waiting();
        }
    }

    fn restart_if_running(&mut self) {
        if self.running() {
            self.stop();
            self.start();
        }
    }

    pub fn save(&mut self) {
        let result = self.config().save(&self.config_path);
        match result {
            Ok(()) => {
                let msg = format!("設定を保存しました: {}", self.config_path.display());
                self.log(Level::Info, "情報", msg)
            }
            Err(e) => self.log(Level::Error, "エラー", format!("{e:#}")),
        }
    }

    fn list_len(&self, focus: Focus) -> usize {
        match focus {
            Focus::Wave => 0,
            Focus::Input => self.inputs.len() + 1,
            Focus::Output => self.outputs.len() + 1,
            Focus::Voice => self.styles.len(),
            Focus::Params => PARAMS.len() + TEXT_PARAMS.len(),
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        let len = self.list_len(self.focus);
        let Some(i) = self.focus.list() else {
            return;
        };
        if len == 0 {
            return;
        }
        self.cursor[i] = (self.cursor[i] as isize + delta).rem_euclid(len as isize) as usize;
    }

    fn choose(&mut self) {
        let Some(i) = self.focus.list() else {
            return;
        };
        let row = self.cursor[i];
        match self.focus {
            Focus::Wave => {}
            Focus::Input => {
                let dev = row.checked_sub(1).and_then(|i| self.inputs.get(i).cloned());
                self.config().input_device = dev.as_ref().map(|d| d.id.clone());
                self.log(
                    Level::Info,
                    "設定",
                    format!("入力: {}", describe(dev.as_ref())),
                );
                self.restart_if_running();
            }
            Focus::Output => {
                let dev = row
                    .checked_sub(1)
                    .and_then(|i| self.outputs.get(i).cloned());
                self.config().output_device = dev.as_ref().map(|d| d.id.clone());
                self.log(
                    Level::Info,
                    "設定",
                    format!("出力: {}", describe(dev.as_ref())),
                );
                self.restart_if_running();
            }
            Focus::Voice => {
                if let Some(style) = self.styles.get(row).cloned() {
                    self.config().style_id = style.id;
                    self.log(Level::Info, "設定", format!("ボイス: {}", style.label()));
                    audio::spawn_voice_warmup(self.cfg.clone());
                }
            }
            Focus::Params if row >= PARAMS.len() => self.edit_param(row - PARAMS.len()),
            Focus::Params => self.adjust(1.0),
        }
    }

    fn adjust(&mut self, steps: f64) {
        if self.focus != Focus::Params {
            return;
        }
        let Some(spec) = PARAMS.get(self.cursor[3]) else {
            return;
        };
        let mut c = self.config();
        let current = (spec.get)(&c);
        let v = if spec.is_toggle() {
            1.0 - current
        } else {
            ((current + spec.step * steps) / spec.step).round() * spec.step
        };
        (spec.set)(&mut c, v.clamp(spec.min, spec.max));
        let changed = (spec.get)(&c) != current;
        let reload = matches!(
            spec.label,
            "合成エンジン" | "Irodoriモデル" | "Irodoriの声"
        ) && changed
            && c.tts_engine == TtsEngine::Irodori;
        drop(c);
        if reload {
            audio::spawn_irodori_init(self.cfg.clone(), self.events_tx.clone());
        }
        if spec.label == "モニター" && changed {
            self.restart_if_running();
        }
    }

    fn reset_param(&mut self) {
        if self.focus == Focus::Params
            && let Some(spec) = PARAMS.get(self.cursor[3])
        {
            (spec.set)(&mut self.config(), spec.default);
        }
    }

    /// Opens the text input on a `TEXT_PARAMS` entry.
    fn edit_param(&mut self, i: usize) {
        let value = (TEXT_PARAMS[i].get)(&self.config());
        let typed = std::mem::replace(&mut self.input_text, value);
        self.editing_param = Some((i, typed));
        self.editing = true;
    }

    /// Ends editing a `TEXT_PARAMS` entry, storing the text if `keep`.
    fn finish_param(&mut self, keep: bool) {
        let Some((i, typed)) = self.editing_param.take() else {
            return;
        };
        self.editing = false;
        let value = std::mem::replace(&mut self.input_text, typed);
        if !keep {
            return;
        }
        let spec = &TEXT_PARAMS[i];
        let value = value.trim().to_string();
        let (changed, irodori, monitor) = {
            let mut c = self.config();
            let changed = (spec.get)(&c) != value;
            (spec.set)(&mut c, value.clone());
            (changed, c.tts_engine == TtsEngine::Irodori, c.monitor.enabled)
        };
        self.log(Level::Info, "設定", format!("{}: {value}", spec.label));
        if !changed {
            return;
        }
        if spec.label == "モニター出力先" {
            if monitor {
                self.restart_if_running();
            }
        } else if irodori {
            audio::spawn_irodori_init(self.cfg.clone(), self.events_tx.clone());
        }
    }

    /// Warns when the microphone is so loud that it distorts: whisper
    /// cannot recognize clipped speech.
    fn check_clipping(&mut self) {
        let total = self
            .meters
            .clipped_frames
            .load(std::sync::atomic::Ordering::Relaxed);
        // Count over windows of about a second.
        if self
            .clip_window
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1))
        {
            return;
        }
        self.clip_window = Some(std::time::Instant::now());
        let new = total - self.clipped_seen.min(total);
        self.clipped_seen = total;
        if new < CLIP_WARN_FRAMES {
            return;
        }
        if self
            .last_clip_warn
            .is_some_and(|t| t.elapsed() < CLIP_WARN_EVERY)
        {
            return;
        }
        self.last_clip_warn = Some(std::time::Instant::now());
        self.log(
            Level::Warn,
            "警告",
            "マイクの音が大きすぎて割れています(正しく認識できません)。OS のマイク音量かマイクブーストを下げてください",
        );
    }

    fn push_transcript(&mut self, id: u64, typed: bool, text: String) {
        if self.transcript.len() >= MAX_TRANSCRIPT {
            self.transcript.pop_front();
        }
        self.transcript.push_back(TranscriptLine {
            id,
            time: chrono::Local::now().format("%H:%M:%S").to_string(),
            typed,
            text,
            translation: None,
            spoken: false,
            state: Confirm::None,
            prepared: false,
        });
    }

    fn transcript_mut(&mut self, id: u64) -> Option<&mut TranscriptLine> {
        self.transcript.iter_mut().rev().find(|t| t.id == id)
    }

    fn submit_text(&mut self) {
        let text = std::mem::take(&mut self.input_text);
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        match &self.session {
            Some(s) => {
                let id = s.speak(text.to_string());
                self.push_transcript(id, true, text.to_string());
                self.log(Level::Info, "入力", text.to_string());
            }
            None => self.log(
                Level::Warn,
                "入力",
                "読み上げるには Space で変換を開始してください",
            ),
        }
    }

    pub fn set_key_releases(&mut self, on: bool) {
        self.key_releases = on;
        if !on && self.config().vad.push_to_talk {
            self.log(
                Level::Warn,
                "入力",
                "このターミナルはキーを離したことを伝えないので、Space を押すたびに話し始め / 話し終わりを切り替えます",
            );
        }
    }

    /// A key event of any kind: Space (press and release) is the talk key,
    /// other keys act on their press.
    pub fn on_key_event(&mut self, key: KeyEvent) {
        let typing = self.editing || self.editing_param.is_some() || self.show_help;
        if key.code == KeyCode::Char(' ') && !typing {
            self.talk_key(key.kind);
        } else if key.kind == KeyEventKind::Press {
            self.on_key(key);
        }
    }

    /// Stops talking (the window lost focus: the release may never come).
    pub fn release_talk(&mut self) {
        if self.key_releases {
            self.talk.held.store(false, Ordering::SeqCst);
            self.tap_since = None;
        }
    }

    fn talk_key(&mut self, kind: KeyEventKind) {
        let push_to_talk = self.config().vad.push_to_talk;
        let waiting = self.waiting().is_some();
        // Safe mode without a hold to tell a tap from speech (level-based
        // VAD, or no key releases while not talking): a press speaks.
        let toggling_on = !self.key_releases && !self.talk.held.load(Ordering::SeqCst);
        if waiting && kind == KeyEventKind::Press && (!push_to_talk || toggling_on) {
            self.accept_waiting();
            return;
        }
        if !push_to_talk {
            if kind == KeyEventKind::Press {
                self.log(
                    Level::Info,
                    "入力",
                    "話し方が「自動判定」なので Space は使いません(変換の開始 / 停止は p)",
                );
            }
            return;
        }
        if !self.running() {
            if kind == KeyEventKind::Press {
                self.log(Level::Warn, "入力", "p で変換を開始してから Space を押して話してください");
            }
            return;
        }
        match (kind, self.key_releases) {
            (KeyEventKind::Press, true) => {
                if !self.talk.held.swap(true, Ordering::SeqCst) && waiting {
                    self.tap_since = Some(std::time::Instant::now());
                }
            }
            (KeyEventKind::Release, true) => {
                if self.tap_since.take().is_some_and(|t| t.elapsed() < TAP) {
                    // A tap, not speech: drop what it recorded.
                    self.talk.cancel.store(true, Ordering::SeqCst);
                    self.accept_waiting();
                }
                self.talk.held.store(false, Ordering::SeqCst);
            }
            (KeyEventKind::Press, false) => {
                self.talk.held.fetch_xor(true, Ordering::SeqCst);
            }
            _ => {}
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.editing_param.is_some() {
            match key.code {
                KeyCode::Enter => self.finish_param(true),
                KeyCode::Esc => self.finish_param(false),
                KeyCode::Backspace => {
                    self.input_text.pop();
                }
                KeyCode::Char(c) => self.input_text.push(c),
                _ => {}
            }
            return;
        }
        if self.editing {
            match key.code {
                KeyCode::Enter => self.submit_text(),
                KeyCode::Esc => self.editing = false,
                KeyCode::Backspace => {
                    self.input_text.pop();
                }
                KeyCode::Char(c) => self.input_text.push(c),
                _ => {}
            }
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        let big = if key.modifiers.contains(KeyModifiers::SHIFT) {
            10.0
        } else {
            1.0
        };
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc => self.in_menu = true,
            KeyCode::Char(c @ '1'..='5') => {
                self.focus = Focus::ORDER[c as usize - '1' as usize];
                self.in_menu = !self.focus.interactive();
            }
            KeyCode::Char('p') => {
                if self.running() {
                    self.stop()
                } else {
                    self.start()
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.in_menu = !self.in_menu || !self.focus.interactive();
            }
            KeyCode::Up | KeyCode::Char('k') if self.in_menu => self.focus = self.focus.prev(),
            KeyCode::Down | KeyCode::Char('j') if self.in_menu => self.focus = self.focus.next(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') if self.in_menu => {
                self.in_menu = !self.focus.interactive();
            }
            KeyCode::Left | KeyCode::Char('h') if self.focus != Focus::Params => {
                self.in_menu = true
            }
            _ if self.in_menu => {
                self.global_key(key);
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::PageDown => self.move_cursor(10),
            KeyCode::Enter => self.choose(),
            KeyCode::Left | KeyCode::Char('h') => self.adjust(-big),
            KeyCode::Right | KeyCode::Char('l') => self.adjust(big),
            KeyCode::Char('H') => self.adjust(-10.0),
            KeyCode::Char('L') => self.adjust(10.0),
            KeyCode::Delete | KeyCode::Char('d') => self.reset_param(),
            _ => self.global_key(key),
        }
    }

    /// Keys that work the same in the menu and on every page.
    fn global_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('i') | KeyCode::Char('/') => self.editing = true,
            KeyCode::Char('x') => {
                if let Some(s) = &self.session {
                    s.flush();
                    self.log(Level::Info, "状態", "再生を中止しました");
                }
            }
            KeyCode::Char('m') => {
                let muted = !self.muted.fetch_xor(true, Ordering::SeqCst);
                let msg = if muted {
                    "ミュート: 認識のみ行います"
                } else {
                    "ミュート解除"
                };
                self.log(Level::Info, "状態", msg);
            }
            KeyCode::Char('r') => {
                self.refresh_devices();
                self.log(Level::Info, "情報", "デバイス一覧を読み直しました");
                if self.whisper_ok == Some(false) {
                    // e.g. the model download failed: try again.
                    self.whisper_ok = None;
                    audio::spawn_whisper_init(self.cfg.clone(), self.events_tx.clone());
                }
                if self.translate_ok == Some(false) {
                    // Loaded again by `tick` while translation is on.
                    self.translate_ok = None;
                }
            }
            KeyCode::Char('t') => {
                let (on, target) = {
                    let mut c = self.config();
                    c.translate.enabled = !c.translate.enabled;
                    (c.translate.enabled, c.translate.target.clone())
                };
                let msg = if on {
                    format!("翻訳オン: 話した内容を {target} に翻訳して読み上げます")
                } else {
                    "翻訳オフ".into()
                };
                self.log(Level::Info, "状態", msg);
            }
            KeyCode::Char('e') => {
                if self.listener.is_some() {
                    self.stop_listening()
                } else {
                    self.start_listening()
                }
            }
            KeyCode::Char('o') => {
                let on = {
                    let mut c = self.config();
                    c.monitor.enabled = !c.monitor.enabled;
                    c.monitor.enabled
                };
                let msg = if on {
                    "モニター: 合成した声を自分の出力にも流します"
                } else {
                    "モニター オフ"
                };
                self.log(Level::Info, "状態", msg);
                self.restart_if_running();
            }
            KeyCode::Char('c') => {
                let on = {
                    let mut c = self.config();
                    c.safe_mode = !c.safe_mode;
                    c.safe_mode
                };
                let msg = if on {
                    "safeモード: 認識した文は Space を短く押すと読み上げ、長押しで録り直すと破棄します"
                } else {
                    "safeモード オフ"
                };
                self.log(Level::Info, "状態", msg);
            }
            KeyCode::Char('s') => self.save(),
            KeyCode::Char('?') => self.show_help = true,
            _ => {}
        }
    }
}

fn describe(dev: Option<&DeviceEntry>) -> String {
    dev.map(|d| format!("{} ({})", d.label, d.id))
        .unwrap_or_else(|| "既定のデバイス".into())
}

/// UI row of the configured device; row 0 is "system default".
pub fn device_row(devices: &[DeviceEntry], chosen: Option<&str>) -> usize {
    chosen
        .and_then(|n| {
            devices
                .iter()
                .position(|d| d.id == n || d.id.split_once(':').is_some_and(|(_, id)| id == n))
        })
        .map(|i| i + 1)
        .unwrap_or(0)
}

/// Peak meter ballistics: instant attack, ~20 dB/s release at 30 fps.
fn decay(current: f32, new: f32) -> f32 {
    new.max(current - 0.7).max(-120.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_defaults_match_config() {
        let c = Config::default();
        for p in PARAMS {
            assert_eq!((p.get)(&c), p.default, "{}", p.label);
            assert!(p.min <= p.default && p.default <= p.max, "{}", p.label);
        }
    }

    #[test]
    fn focus_cycles() {
        assert_eq!(Focus::Params.next(), Focus::Wave);
        assert_eq!(Focus::Wave.prev(), Focus::Params);
        assert_eq!(Focus::Wave.next(), Focus::Input);
    }

    #[test]
    fn device_row_lookup() {
        let d = |id: &str| DeviceEntry {
            id: id.into(),
            label: "x".into(),
        };
        let devs = vec![d("alsa:default"), d("alsa:pipewire")];
        assert_eq!(device_row(&devs, None), 0);
        assert_eq!(device_row(&devs, Some("alsa:pipewire")), 2);
        assert_eq!(device_row(&devs, Some("pipewire")), 2);
        assert_eq!(device_row(&devs, Some("zz")), 0);
    }
}
