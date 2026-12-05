//! Audio device handling and the conversion session
//! (mic -> VAD -> whisper -> VOICEVOX -> output device, or with translation
//! on: whisper -> LLM translation -> Kokoro -> output device).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use ringbuf::HeapRb;
use ringbuf::traits::{Consumer, Observer, Producer, Split};

use crate::config::Config;
use crate::dsp::{self, PushToTalk, Vad};
use crate::{engines, foreign_tts, translate};

/// How long the mic stays deaf after playback ends in half-duplex mode.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// Messages from worker threads to the UI.
#[derive(Debug)]
pub enum Event {
    Log(Level, String),
    /// The user's speech as text; `id` identifies the utterance in the
    /// later `Translated` / `Spoken` events.
    Recognized {
        id: u64,
        text: String,
        /// Safe mode: not queued for synthesis until the user confirms it
        /// (`Session::speak_as`).
        held: bool,
    },
    /// The user's speech translated into the target language.
    Translated {
        id: u64,
        text: String,
    },
    /// Text that started playing; `voice` names a non-VOICEVOX voice.
    Spoken {
        id: u64,
        text: String,
        voice: Option<String>,
        /// Delay by stage (see `timing_text`).
        timing: String,
    },
    VoicevoxReady(bool),
    WhisperReady(bool),
    TranslatorReady(bool),
    /// Safe mode: the audio of a held utterance is ready to play.
    Prepared {
        id: u64,
    },
    /// A line of the earphone subtitles.
    Subtitle(crate::listen::Subtitle),
    Styles(Vec<crate::engines::Style>),
    StreamError(String),
}

/// The latest samples of a stream, for the spectrum view.
#[derive(Debug, Default)]
pub struct RecentAudio {
    pub samples: VecDeque<f32>,
    pub rate: u32,
}

/// Samples kept for the spectrum view (enough for one FFT window).
const RECENT_SAMPLES: usize = 8192;

impl RecentAudio {
    fn push(&mut self, samples: &[f32], rate: u32) {
        self.rate = rate;
        self.samples.extend(samples.iter().copied());
        let excess = self.samples.len().saturating_sub(RECENT_SAMPLES);
        self.samples.drain(..excess);
    }
}

/// Mostly lock-free values shared between the audio callbacks, workers and the UI.
#[derive(Default)]
pub struct Meters {
    in_peak: AtomicU32,
    out_peak: AtomicU32,
    /// Loudest frame RMS (linear) the VAD saw since the last UI read.
    vad_rms: AtomicU32,
    /// The VAD threshold in dB (f32 bits; 0 = not running).
    vad_threshold: AtomicU32,
    /// Input frames that hit full scale (distorted, which ruins
    /// recognition).
    pub clipped_frames: AtomicU64,
    /// The latest input samples (spectrum view).
    pub recent: Mutex<RecentAudio>,
    /// The latest output samples, as played (spectrum view).
    pub recent_out: Mutex<RecentAudio>,
    pub vad_active: AtomicBool,
    pub playing: AtomicBool,
    /// Utterances waiting for recognition or synthesis.
    pub pending: AtomicUsize,
    /// Volume of the monitor output (f32 bits).
    pub monitor_gain: Arc<AtomicU32>,
}

impl Meters {
    fn store_max(cell: &AtomicU32, value: f32) {
        let _ = cell.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            (value > f32::from_bits(old)).then_some(value.to_bits())
        });
    }

    fn push_recent(&self, frame: &[f32], rate: u32) {
        self.recent.lock().unwrap().push(frame, rate);
    }

    /// Records the peak of a block of captured audio.
    pub fn record_input_peak(&self, peak: f32) {
        Self::store_max(&self.in_peak, peak);
    }

    /// Returns and resets the loudest VAD frame level (dB RMS, the value
    /// compared with the threshold) since the last call.
    pub fn take_vad_level(&self) -> Option<f32> {
        let bits = self.vad_rms.swap(0, Ordering::Relaxed);
        (self.vad_threshold.load(Ordering::Relaxed) != 0)
            .then(|| 20.0 * f32::from_bits(bits).max(1e-6).log10())
    }

    /// The threshold the VAD currently uses, while it runs.
    pub fn vad_threshold(&self) -> Option<f32> {
        match self.vad_threshold.load(Ordering::Relaxed) {
            0 => None,
            bits => Some(f32::from_bits(bits)),
        }
    }

    /// Returns and resets the input / output peaks since the last call.
    pub fn take_peaks(&self) -> (f32, f32) {
        (
            f32::from_bits(self.in_peak.swap(0, Ordering::Relaxed)),
            f32::from_bits(self.out_peak.swap(0, Ordering::Relaxed)),
        )
    }
}

fn host() -> cpal::Host {
    cpal::default_host()
}

/// An audio device as shown in the UI. `id` is cpal's stable device id
/// (e.g. `alsa:pipewire`) and is what the config stores.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceEntry {
    pub id: String,
    pub label: String,
}

fn device_id(d: &cpal::Device) -> String {
    d.id()
        .map(|id| id.to_string())
        .unwrap_or_else(|_| d.to_string())
}

fn entries(devices: Result<impl Iterator<Item = cpal::Device>, cpal::Error>) -> Vec<DeviceEntry> {
    let mut out: Vec<DeviceEntry> = Vec::new();
    for d in devices.into_iter().flatten() {
        let id = device_id(&d);
        if !out.iter().any(|e| e.id == id) {
            out.push(DeviceEntry {
                label: d.to_string(),
                id,
            });
        }
    }
    out
}

pub fn input_devices() -> Vec<DeviceEntry> {
    entries(host().input_devices())
}

pub fn output_devices() -> Vec<DeviceEntry> {
    entries(host().output_devices())
}

/// Finds a device by full id (`alsa:pipewire`), bare id (`pipewire`) or
/// display name; `None` selects the host default.
fn find_device(name: Option<&str>, input: bool) -> Result<cpal::Device> {
    let host = host();
    if let Some(name) = name {
        let matches = |d: &cpal::Device| {
            let id = d.id().ok();
            id.as_ref()
                .is_some_and(|id| id.to_string() == name || id.id() == name)
                || d.to_string() == name
        };
        let found = if input {
            host.input_devices()
        } else {
            host.output_devices()
        }
        .ok()
        .and_then(|mut it| it.find(matches));
        return found.ok_or_else(|| anyhow!("device not found: {name}"));
    }
    if input {
        host.default_input_device()
    } else {
        host.default_output_device()
    }
    .ok_or_else(|| {
        anyhow!(
            "no default {} device",
            if input { "input" } else { "output" }
        )
    })
}

/// A running conversion. Dropping it stops the streams and workers.
pub struct Session {
    _input: cpal::Stream,
    _output: cpal::Stream,
    stop: Arc<AtomicBool>,
    flush_gen: Arc<AtomicU64>,
    flush_now: Arc<AtomicBool>,
    tts_tx: Sender<TtsJob>,
    /// Safe mode: held utterances the user dropped (their prepared audio
    /// is thrown away, or not made).
    discarded: Arc<Mutex<HashSet<u64>>>,
    monitor_flush: Arc<AtomicBool>,
    /// The monitor output (`MonitorConfig`), when on and opened.
    pub monitor: Option<crate::monitor::Monitor>,
    pub input_name: String,
    pub output_name: String,
    pub input_rate: u32,
    pub output_rate: u32,
}

struct TtsJob {
    id: u64,
    text: String,
    generation: u64,
    /// For recognized speech: when the VAD handed the utterance over (the
    /// end of speech plus `silence_ms`) and how long recognition took.
    heard: Option<(Instant, Duration)>,
    kind: JobKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    /// Synthesize and play.
    Speak,
    /// Safe mode: synthesize now, play on `Play` (the user's confirmation).
    Prepare,
    /// Play what `Prepare` made for the id.
    Play,
}

/// Audio made in advance for a held utterance: the pieces as
/// (spoken text, voice, samples), and how long synthesis took.
struct Prepared {
    pieces: Vec<(String, Option<String>, Vec<f32>)>,
    synth: Duration,
}

/// "無音待ち 0.60 + 認識 1.10 + 合成 0.80 = 2.50 秒": the delay from the
/// end of speech to the start of playback, by stage. `silence_ms` is the
/// wait between the end of speech and the hand-over to recognition.
fn timing_text(silence_ms: u32, heard: Option<(Instant, Duration)>, synth: Duration) -> String {
    match heard {
        Some((at, recognize)) => {
            let wait = silence_ms as f32 / 1000.0;
            let total = wait + at.elapsed().as_secs_f32();
            format!(
                "無音待ち {wait:.2} + 認識 {:.2} + 合成 {:.2} = {total:.2} 秒",
                recognize.as_secs_f32(),
                synth.as_secs_f32()
            )
        }
        None => format!("合成 {:.2} 秒", synth.as_secs_f32()),
    }
}

/// The talk key, shared by the UI and the VAD thread.
#[derive(Debug, Default)]
pub struct Talk {
    /// Held: push-to-talk records.
    pub held: AtomicBool,
    /// Drop what the current press records (it was a tap that confirmed a
    /// sentence in safe mode, not speech). Cleared when that press's
    /// utterance ends.
    pub cancel: AtomicBool,
}

/// A new id for an utterance (recognized or typed).
fn next_utterance_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Session {
    pub fn start(
        cfg: Arc<Mutex<Config>>,
        meters: Arc<Meters>,
        muted: Arc<AtomicBool>,
        talk: Arc<Talk>,
        events: Sender<Event>,
    ) -> Result<Self> {
        let (in_name, out_name) = {
            let c = cfg.lock().unwrap();
            (c.input_device.clone(), c.output_device.clone())
        };
        let in_dev = find_device(in_name.as_deref(), true)?;
        let out_dev = find_device(out_name.as_deref(), false)?;
        let in_cfg = in_dev
            .default_input_config()
            .context("cannot query input config")?;
        let out_cfg = out_dev
            .default_output_config()
            .context("cannot query output config")?;
        let input_rate = in_cfg.config().sample_rate;
        let output_rate = out_cfg.config().sample_rate;

        let stop = Arc::new(AtomicBool::new(false));
        let flush_gen = Arc::new(AtomicU64::new(0));
        let flush_now = Arc::new(AtomicBool::new(false));

        // 4 s of mic audio, 60 s of synthesized speech.
        let (in_prod, in_cons) = HeapRb::<f32>::new(input_rate as usize * 4).split();
        let (out_prod, out_cons) = HeapRb::<f32>::new(output_rate as usize * 60).split();

        let input = build_input(&in_dev, in_cfg, in_prod, meters.clone(), events.clone())?;
        let output = build_output(
            &out_dev,
            out_cfg,
            out_cons,
            meters.clone(),
            flush_now.clone(),
            events.clone(),
        )?;
        input.play().context("cannot start input stream")?;
        output.play().context("cannot start output stream")?;

        let (stt_tx, stt_rx) = mpsc::channel::<Vec<f32>>();
        let (tts_tx, tts_rx) = mpsc::channel::<TtsJob>();
        let discarded = Arc::new(Mutex::new(HashSet::new()));

        let monitor_cfg = cfg.lock().unwrap().monitor.clone();
        let monitor_flush = Arc::new(AtomicBool::new(false));
        meters
            .monitor_gain
            .store((monitor_cfg.volume as f32).to_bits(), Ordering::Relaxed);
        let (monitor, monitor_prod) = if monitor_cfg.enabled {
            let (prod, cons) = HeapRb::<f32>::new(output_rate as usize * 60).split();
            match crate::monitor::Monitor::start(
                &monitor_cfg.target,
                output_rate,
                cons,
                meters.monitor_gain.clone(),
                monitor_flush.clone(),
                events.clone(),
            ) {
                Ok(m) => (Some(m), Some(prod)),
                Err(e) => {
                    let _ = events.send(Event::Log(
                        Level::Error,
                        format!("モニター出力を開けません: {e:#}"),
                    ));
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        spawn_vad(
            in_cons,
            input_rate,
            cfg.clone(),
            meters.clone(),
            stop.clone(),
            Some(talk),
            stt_tx,
        );
        spawn_stt(
            stt_rx,
            cfg.clone(),
            meters.clone(),
            muted,
            flush_gen.clone(),
            tts_tx.clone(),
            events.clone(),
        );
        spawn_tts(
            tts_rx,
            out_prod,
            monitor_prod,
            output_rate,
            cfg,
            meters,
            stop.clone(),
            flush_gen.clone(),
            discarded.clone(),
            events,
        );

        Ok(Self {
            _input: input,
            _output: output,
            stop,
            flush_gen,
            flush_now,
            tts_tx,
            discarded,
            monitor_flush,
            monitor,
            input_name: device_id(&in_dev),
            output_name: device_id(&out_dev),
            input_rate,
            output_rate,
        })
    }

    /// Queues text for synthesis, bypassing recognition. Returns the id
    /// used in the `Translated` / `Spoken` events.
    pub fn speak(&self, text: String) -> u64 {
        let id = next_utterance_id();
        let generation = self.flush_gen.load(Ordering::SeqCst);
        let _ = self.tts_tx.send(TtsJob {
            id,
            text,
            generation,
            heard: None,
            kind: JobKind::Speak,
        });
        id
    }

    /// Safe mode: plays a held utterance that the user confirmed (its
    /// audio was made in advance, or is still being made).
    pub fn play_prepared(&self, id: u64) {
        let generation = self.flush_gen.load(Ordering::SeqCst);
        let _ = self.tts_tx.send(TtsJob {
            id,
            text: String::new(),
            generation,
            heard: None,
            kind: JobKind::Play,
        });
    }

    /// Safe mode: drops a held utterance and the audio made for it.
    pub fn discard_prepared(&self, id: u64) {
        self.discarded.lock().unwrap().insert(id);
    }

    /// Stops playback and drops everything queued for synthesis.
    pub fn flush(&self) {
        self.flush_gen.fetch_add(1, Ordering::SeqCst);
        self.flush_now.store(true, Ordering::SeqCst);
        self.monitor_flush.store(true, Ordering::SeqCst);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.flush_gen.fetch_add(1, Ordering::SeqCst);
    }
}

fn build_input(
    dev: &cpal::Device,
    supported: cpal::SupportedStreamConfig,
    prod: ringbuf::HeapProd<f32>,
    meters: Arc<Meters>,
    events: Sender<Event>,
) -> Result<cpal::Stream> {
    let format = supported.sample_format();
    let config = supported.config();
    match format {
        SampleFormat::F32 => input_stream::<f32>(dev, config, prod, meters, events),
        SampleFormat::I16 => input_stream::<i16>(dev, config, prod, meters, events),
        SampleFormat::U16 => input_stream::<u16>(dev, config, prod, meters, events),
        SampleFormat::I32 => input_stream::<i32>(dev, config, prod, meters, events),
        other => bail!("unsupported input sample format: {other}"),
    }
}

fn input_stream<T>(
    dev: &cpal::Device,
    config: cpal::StreamConfig,
    mut prod: ringbuf::HeapProd<f32>,
    meters: Arc<Meters>,
    events: Sender<Event>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let mut mono: Vec<f32> = Vec::with_capacity(16384);
    let stream = dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            mono.clear();
            let mut peak = 0.0f32;
            for frame in data.chunks(channels) {
                let s = frame.iter().map(|&v| f32::from_sample(v)).sum::<f32>() / channels as f32;
                peak = peak.max(s.abs());
                mono.push(s);
            }
            Meters::store_max(&meters.in_peak, peak);
            prod.push_slice(&mono);
        },
        move |err| {
            let _ = events.send(Event::StreamError(format!("input: {err}")));
        },
        None,
    )?;
    Ok(stream)
}

fn build_output(
    dev: &cpal::Device,
    supported: cpal::SupportedStreamConfig,
    cons: ringbuf::HeapCons<f32>,
    meters: Arc<Meters>,
    flush_now: Arc<AtomicBool>,
    events: Sender<Event>,
) -> Result<cpal::Stream> {
    let format = supported.sample_format();
    let config = supported.config();
    match format {
        SampleFormat::F32 => output_stream::<f32>(dev, config, cons, meters, flush_now, events),
        SampleFormat::I16 => output_stream::<i16>(dev, config, cons, meters, flush_now, events),
        SampleFormat::U16 => output_stream::<u16>(dev, config, cons, meters, flush_now, events),
        SampleFormat::I32 => output_stream::<i32>(dev, config, cons, meters, flush_now, events),
        other => bail!("unsupported output sample format: {other}"),
    }
}

fn output_stream<T>(
    dev: &cpal::Device,
    config: cpal::StreamConfig,
    mut cons: ringbuf::HeapCons<f32>,
    meters: Arc<Meters>,
    flush_now: Arc<AtomicBool>,
    events: Sender<Event>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels.max(1) as usize;
    let rate = config.sample_rate;
    let mut mono: Vec<f32> = vec![0.0; 16384];
    let stream = dev.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| {
            if flush_now.swap(false, Ordering::SeqCst) {
                cons.clear();
            }
            let frames = data.len() / channels;
            if mono.len() < frames {
                mono.resize(frames, 0.0);
            }
            let got = cons.pop_slice(&mut mono[..frames]);
            mono[got..frames].fill(0.0);
            meters.playing.store(got > 0, Ordering::Relaxed);
            // Never block the audio thread: skip when the UI holds it.
            if let Ok(mut recent) = meters.recent_out.try_lock() {
                recent.push(&mono[..frames], rate);
            }
            let mut peak = 0.0f32;
            for (frame, &s) in data.chunks_mut(channels).zip(&mono[..frames]) {
                peak = peak.max(s.abs());
                frame.fill(T::from_sample(s));
            }
            Meters::store_max(&meters.out_peak, peak);
        },
        move |err| {
            let _ = events.send(Event::StreamError(format!("output: {err}")));
        },
        None,
    )?;
    Ok(stream)
}

/// Samples at or above this are taken as clipped.
const CLIP_LEVEL: f32 = 0.99;

/// Cuts the input into utterances: by level, or while `talk` (the talk
/// key) is held when `vad.push_to_talk` is on and there is a key.
pub(crate) fn spawn_vad(
    mut cons: ringbuf::HeapCons<f32>,
    rate: u32,
    cfg: Arc<Mutex<Config>>,
    meters: Arc<Meters>,
    stop: Arc<AtomicBool>,
    talk: Option<Arc<Talk>>,
    stt_tx: Sender<Vec<f32>>,
) {
    thread::spawn(move || {
        let mut vad = Vad::new(rate);
        let mut ptt = PushToTalk::new(rate);
        let mut frame = vec![0.0f32; vad.frame_len()];
        while !stop.load(Ordering::Relaxed) {
            if cons.occupied_len() < frame.len() {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            cons.pop_slice(&mut frame);
            let vad_cfg = cfg.lock().unwrap().vad.clone();
            meters.push_recent(&frame, rate);

            if frame.iter().any(|s| s.abs() >= CLIP_LEVEL) {
                meters.clipped_frames.fetch_add(1, Ordering::Relaxed);
            }
            let held = talk
                .as_ref()
                .filter(|_| vad_cfg.push_to_talk)
                .map(|t| t.held.load(Ordering::Relaxed));
            let utterance = match held {
                Some(held) => {
                    let max_len = (vad_cfg.max_utterance_s * rate as f64) as usize;
                    ptt.push_frame(&frame, held, max_len)
                }
                None => vad.push_frame(&frame, &vad_cfg),
            };
            Meters::store_max(&meters.vad_rms, 10f32.powf(dsp::rms_db(&frame) / 20.0));
            // No threshold line on the meter while the key decides.
            let threshold = if held.is_some() { 0 } else { (vad.threshold_db() as f32).to_bits() };
            meters.vad_threshold.store(threshold, Ordering::Relaxed);
            let ptt_done = held.is_some() && !ptt.in_speech();
            let cancelled = ptt_done && talk.as_ref().is_some_and(|t| t.cancel.swap(false, Ordering::SeqCst));
            if let Some(utterance) = utterance.filter(|_| !cancelled) {
                meters.pending.fetch_add(1, Ordering::Relaxed);
                let resampled = dsp::resample(&utterance, rate, engines::WHISPER_SAMPLE_RATE);
                if stt_tx.send(resampled).is_err() {
                    break;
                }
            }
            let active = if held.is_some() { ptt.in_speech() } else { vad.in_speech() };
            meters.vad_active.store(active, Ordering::Relaxed);
        }
        meters.vad_active.store(false, Ordering::Relaxed);
        meters.vad_threshold.store(0, Ordering::Relaxed);
    });
}

fn spawn_stt(
    rx: Receiver<Vec<f32>>,
    cfg: Arc<Mutex<Config>>,
    meters: Arc<Meters>,
    muted: Arc<AtomicBool>,
    flush_gen: Arc<AtomicU64>,
    tts_tx: Sender<TtsJob>,
    events: Sender<Event>,
) {
    thread::spawn(move || {
        let mut whisper = None;
        let mut check_failed = false;
        for samples in rx {
            let heard_at = Instant::now();
            let snapshot = cfg.lock().unwrap().clone();
            if !voice_found(&snapshot, &samples, &events, &mut check_failed) {
                meters.pending.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            if let Some(dir) = std::env::var_os("VVCHANGER_DUMP_DIR") {
                // Debug aid: keep the audio that is sent to whisper.
                let name = format!("utterance-{}.wav", chrono::Local::now().format("%H%M%S%3f"));
                if let Ok(wav) = dsp::encode_wav_i16(&samples, engines::WHISPER_SAMPLE_RATE) {
                    let _ = std::fs::write(std::path::Path::new(&dir).join(name), wav);
                }
            }
            if whisper.is_none() {
                let log = |msg: String| {
                    let _ = events.send(Event::Log(Level::Info, msg));
                };
                whisper = engines::whisper(&snapshot, &log)
                    .map_err(|e| {
                        let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                    })
                    .ok();
            }
            let result = match whisper.as_ref() {
                Some(w) => w.transcribe(
                    &samples,
                    &snapshot.language,
                    snapshot.whisper_threads,
                    snapshot.whisper_short_window,
                ),
                None => {
                    meters.pending.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
            };
            meters.pending.fetch_sub(1, Ordering::Relaxed);
            let recognize = heard_at.elapsed();
            let text = match result {
                Ok(t) => t,
                Err(e) => {
                    let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                    continue;
                }
            };
            if snapshot.is_ignored(&text) {
                continue;
            }
            let id = next_utterance_id();
            let muted = muted.load(Ordering::Relaxed);
            let held = snapshot.safe_mode && !muted;
            if !muted {
                // Before `Recognized`: the UI's `Play` must come after it.
                let generation = flush_gen.load(Ordering::SeqCst);
                if tts_tx
                    .send(TtsJob {
                        id,
                        text: text.clone(),
                        generation,
                        heard: Some((heard_at, recognize)),
                        kind: if held { JobKind::Prepare } else { JobKind::Speak },
                    })
                    .is_err()
                {
                    break;
                }
            }
            let _ = events.send(Event::Recognized { id, text, held });
        }
    });
}

/// Writes samples into the output ring, waiting for room, and the same
/// samples at the same pace into the monitor ring (never waiting: what
/// does not fit is dropped). Returns false when told to stop first.
fn push_samples(
    prod: &mut ringbuf::HeapProd<f32>,
    monitor: &mut Option<ringbuf::HeapProd<f32>>,
    samples: &[f32],
    cancelled: &dyn Fn() -> bool,
) -> bool {
    let mut rest = samples;
    while !rest.is_empty() {
        if cancelled() {
            return false;
        }
        let n = prod.push_slice(rest);
        if let Some(m) = monitor.as_mut() {
            m.push_slice(&rest[..n]);
        }
        rest = &rest[n..];
        if !rest.is_empty() {
            thread::sleep(Duration::from_millis(20));
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn spawn_tts(
    rx: Receiver<TtsJob>,
    mut prod: ringbuf::HeapProd<f32>,
    mut monitor: Option<ringbuf::HeapProd<f32>>,
    rate: u32,
    cfg: Arc<Mutex<Config>>,
    meters: Arc<Meters>,
    stop: Arc<AtomicBool>,
    flush_gen: Arc<AtomicU64>,
    discarded: Arc<Mutex<HashSet<u64>>>,
    events: Sender<Event>,
) {
    thread::spawn(move || {
        let mut prepared: HashMap<u64, Prepared> = HashMap::new();
        for job in rx {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            {
                let gone = discarded.lock().unwrap();
                prepared.retain(|id, _| !gone.contains(id));
            }
            let is_discarded = || discarded.lock().unwrap().contains(&job.id);
            let stale = || flush_gen.load(Ordering::SeqCst) != job.generation;
            let cancelled = || stop.load(Ordering::Relaxed) || stale();
            match job.kind {
                JobKind::Prepare => {
                    // Not stopped by a flush: playback has not started.
                    if is_discarded() {
                        continue;
                    }
                    let snapshot = cfg.lock().unwrap().clone();
                    meters.pending.fetch_add(1, Ordering::Relaxed);
                    let synth_start = Instant::now();
                    let mut pieces = Vec::new();
                    let mut keep = |text: &str, voice: Option<String>, samples: Vec<f32>| {
                        pieces.push((text.to_string(), voice, samples));
                        !stop.load(Ordering::Relaxed) && !is_discarded()
                    };
                    let result =
                        synthesize_job(&snapshot, job.id, &job.text, rate, &events, &mut keep);
                    meters.pending.fetch_sub(1, Ordering::Relaxed);
                    match result {
                        Ok(()) if !is_discarded() => {
                            prepared.insert(
                                job.id,
                                Prepared {
                                    pieces,
                                    synth: synth_start.elapsed(),
                                },
                            );
                            let _ = events.send(Event::Prepared { id: job.id });
                        }
                        Ok(()) => {}
                        Err(e) => {
                            let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                        }
                    }
                }
                JobKind::Play => {
                    if stale() {
                        continue;
                    }
                    let Some(p) = prepared.remove(&job.id) else {
                        continue;
                    };
                    for (i, (text, voice, samples)) in p.pieces.into_iter().enumerate() {
                        if i == 0 {
                            let _ = events.send(Event::Spoken {
                                id: job.id,
                                text,
                                voice,
                                timing: format!(
                                    "確認待ちの間に合成 {:.2} 秒",
                                    p.synth.as_secs_f32()
                                ),
                            });
                        }
                        if !push_samples(&mut prod, &mut monitor, &samples, &cancelled) {
                            break;
                        }
                    }
                }
                JobKind::Speak => {
                    if stale() {
                        continue;
                    }
                    let snapshot = cfg.lock().unwrap().clone();
                    meters.pending.fetch_add(1, Ordering::Relaxed);
                    let synth_start = Instant::now();
                    let mut started = false;
                    // Queues one piece of audio; the first one announces playback.
                    let mut play = |text: &str, voice: Option<String>, samples: Vec<f32>| -> bool {
                        if cancelled() {
                            return false;
                        }
                        if !started {
                            started = true;
                            let _ = events.send(Event::Spoken {
                                id: job.id,
                                text: text.to_string(),
                                voice,
                                timing: timing_text(
                                    if snapshot.vad.push_to_talk {
                                        dsp::TALK_TAIL_MS
                                    } else {
                                        snapshot.vad.silence_ms
                                    },
                                    job.heard,
                                    synth_start.elapsed(),
                                ),
                            });
                        }
                        push_samples(&mut prod, &mut monitor, &samples, &cancelled)
                    };
                    let result =
                        synthesize_job(&snapshot, job.id, &job.text, rate, &events, &mut play);
                    meters.pending.fetch_sub(1, Ordering::Relaxed);
                    if let Err(e) = result {
                        let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                    }
                }
            }
        }
    });
}

/// Queues a piece of synthesized audio: (spoken text, name of a
/// non-VOICEVOX voice, samples). Returns false to stop synthesizing.
type Player<'a> = dyn FnMut(&str, Option<String>, Vec<f32>) -> bool + 'a;

/// Synthesizes one utterance: with VOICEVOX, or, when translation is on,
/// translated and spoken with the foreign-language voice. Each piece of
/// audio goes to `play` as soon as it is ready.
fn synthesize_job(
    cfg: &Config,
    id: u64,
    text: &str,
    rate: u32,
    events: &Sender<Event>,
    play: &mut Player<'_>,
) -> Result<()> {
    let tc = &cfg.translate;
    if !tc.enabled || tc.target == cfg.language {
        match cfg.tts_engine {
            crate::config::TtsEngine::Formant => {
                let samples = crate::formant::synthesize(cfg, text, rate)?;
                let voice = format!("内蔵 {}", crate::formant::voice_label(&cfg.formant.voice));
                play(text, Some(voice), samples);
                return Ok(());
            }
            crate::config::TtsEngine::Irodori => {
                let voice = crate::irodori::voice_label(&cfg.irodori);
                return crate::irodori::synthesize_chunks(cfg, text, rate, &mut |samples| {
                    play(text, Some(voice.clone()), samples)
                });
            }
            crate::config::TtsEngine::Voicevox => {}
        }
    }
    if !tc.enabled || tc.target == cfg.language {
        // In pieces: playback starts after the first few moras.
        return engines::synthesize_chunks(cfg, text, cfg.style_id, rate, &mut |samples| {
            play(text, None, samples)
        });
    }
    if tc.target != "en" {
        bail!(
            "translate.target = {}: only English (en) can be spoken for now",
            tc.target
        );
    }
    let log = |msg: String| {
        let _ = events.send(Event::Log(Level::Info, msg));
    };
    let translated =
        translate::translator(cfg, &log)?.translate(text, &cfg.language, &tc.target)?;
    if translated.is_empty() {
        return Ok(());
    }
    let _ = events.send(Event::Translated {
        id,
        text: translated.clone(),
    });
    let samples = foreign_tts::synthesize(cfg, &translated, rate)?;
    play(&translated, Some(foreign_tts::speaker_label(cfg)), samples);
    Ok(())
}

/// Loads the translation model and the foreign-language voice in the
/// background.
pub fn spawn_translate_init(cfg: Arc<Mutex<Config>>, events: Sender<Event>) {
    thread::spawn(move || {
        let snapshot = cfg.lock().unwrap().clone();
        let log = |msg: String| {
            let _ = events.send(Event::Log(Level::Info, msg));
        };
        let result = translate::translator(&snapshot, &log).and_then(|t| {
            log(format!("翻訳: {}", t.label()));
            let k = foreign_tts::kokoro(&snapshot)?;
            log(format!("外国語の音声合成: {}", k.label()));
            Ok(())
        });
        if let Err(e) = &result {
            let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
        }
        let _ = events.send(Event::TranslatorReady(result.is_ok()));
    });
}

/// Synthesizes a single mora with the selected voice: the first synthesis
/// with a voice loads its model and takes about a second longer.
fn warm_up_voice(cfg: &Config) {
    match cfg.tts_engine {
        crate::config::TtsEngine::Voicevox => {
            let _ = engines::synthesize(cfg, "あ", cfg.style_id, 24000);
        }
        // Opens VOICEVOX CORE (for Open JTalk) if it is not open yet.
        crate::config::TtsEngine::Formant => {
            let _ = crate::formant::synthesize(cfg, "あ", 24000);
        }
        // Loads (and on first use downloads) the model.
        crate::config::TtsEngine::Irodori => {
            let _ = crate::irodori::synthesize(cfg, "あ", 24000);
        }
    }
}

/// Prepares the selected voice in the background (after switching voices).
pub fn spawn_voice_warmup(cfg: Arc<Mutex<Config>>) {
    thread::spawn(move || {
        let snapshot = cfg.lock().unwrap().clone();
        warm_up_voice(&snapshot);
    });
}

/// Loads Irodori-TTS in the background (downloading the model on first
/// use) when it is the selected engine, logging progress.
pub fn spawn_irodori_init(cfg: Arc<Mutex<Config>>, events: Sender<Event>) {
    thread::spawn(move || {
        let snapshot = cfg.lock().unwrap().clone();
        if snapshot.tts_engine != crate::config::TtsEngine::Irodori {
            return;
        }
        let log = |msg: String| {
            let _ = events.send(Event::Log(Level::Info, msg));
        };
        let result = crate::irodori::irodori(&snapshot, &log).and_then(|i| {
            let started = std::time::Instant::now();
            crate::irodori::synthesize(&snapshot, "あ", 48000)?;
            log(format!("音声合成: {} (準備 {:.1?})", i.label(), started.elapsed()));
            Ok(())
        });
        if let Err(e) = result {
            let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
        }
    });
}

/// Loads VOICEVOX CORE (and lists its voices) in the background.
pub fn spawn_voicevox_init(cfg: Arc<Mutex<Config>>, events: Sender<Event>) {
    thread::spawn(move || {
        let snapshot = cfg.lock().unwrap().clone();
        match engines::styles(&snapshot) {
            Ok(styles) => {
                let label = engines::voicevox_label(&snapshot);
                let _ = events.send(Event::Log(Level::Info, format!("音声合成: {label}")));
                let _ = events.send(Event::Styles(styles));
                let _ = events.send(Event::VoicevoxReady(true));
                warm_up_voice(&snapshot);
            }
            Err(e) => {
                let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                let _ = events.send(Event::VoicevoxReady(false));
            }
        }
    });
}

/// Loads (and if needed downloads) the whisper model in the background.
/// Whether an utterance holds a voice (Silero VAD), so that noise does not
/// reach whisper. When the check cannot run, it warns once and lets the
/// utterance through.
pub(crate) fn voice_found(
    cfg: &Config,
    samples_16k: &[f32],
    events: &Sender<Event>,
    failed: &mut bool,
) -> bool {
    if !cfg.vad.ai_check {
        return true;
    }
    let log = |msg: String| {
        let _ = events.send(Event::Log(Level::Info, msg));
    };
    match engines::speech_seconds(samples_16k, &log) {
        Ok(s) if s < engines::MIN_SPEECH_S => {
            // To the log file only: noise is dropped all the time.
            eprintln!(
                "{} [VAD] 声が含まれないので捨てました ({:.1} 秒中 {s:.2} 秒)",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                samples_16k.len() as f32 / engines::WHISPER_SAMPLE_RATE as f32
            );
            false
        }
        Ok(_) => true,
        Err(e) => {
            if !std::mem::replace(failed, true) {
                let _ = events.send(Event::Log(
                    Level::Warn,
                    format!("AI 発話判定を使えません(雑音も認識に回します): {e:#}"),
                ));
            }
            true
        }
    }
}

pub fn spawn_whisper_init(cfg: Arc<Mutex<Config>>, events: Sender<Event>) {
    thread::spawn(move || {
        let snapshot = cfg.lock().unwrap().clone();
        let log = |msg: String| {
            let _ = events.send(Event::Log(Level::Info, msg));
        };
        if snapshot.vad.ai_check
            && let Err(e) = engines::load_speech_check(&log)
        {
            let _ = events.send(Event::Log(
                Level::Warn,
                format!("AI 発話判定を使えません: {e:#}"),
            ));
        }
        match engines::whisper(&snapshot, &log) {
            Ok(w) => {
                log(format!("音声認識: {}", w.label()));
                let _ = events.send(Event::WhisperReady(true));
            }
            Err(e) => {
                let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                let _ = events.send(Event::WhisperReady(false));
            }
        }
    });
}
