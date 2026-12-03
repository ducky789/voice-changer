//! Audio device handling and the conversion session
//! (mic -> VAD -> whisper -> VOICEVOX -> output device).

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
use crate::dsp::{self, Vad};
use crate::engines::{self, Whisper};

/// How long the mic stays deaf after playback ends in half-duplex mode.
const HALF_DUPLEX_TAIL: Duration = Duration::from_millis(300);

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
    Recognized(String),
    Spoken(String),
    Engines { voicevox: bool, whisper: bool },
    Styles(Vec<crate::engines::Style>),
    StreamError(String),
}

/// Lock-free values shared between the audio callbacks, workers and the UI.
#[derive(Default)]
pub struct Meters {
    in_peak: AtomicU32,
    out_peak: AtomicU32,
    pub vad_active: AtomicBool,
    pub playing: AtomicBool,
    /// Utterances waiting for recognition or synthesis.
    pub pending: AtomicUsize,
}

impl Meters {
    fn store_max(cell: &AtomicU32, value: f32) {
        let _ = cell.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            (value > f32::from_bits(old)).then_some(value.to_bits())
        });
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
    pub input_name: String,
    pub output_name: String,
    pub input_rate: u32,
    pub output_rate: u32,
}

struct TtsJob {
    text: String,
    generation: u64,
}

impl Session {
    pub fn start(
        cfg: Arc<Mutex<Config>>,
        meters: Arc<Meters>,
        muted: Arc<AtomicBool>,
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

        spawn_vad(
            in_cons,
            input_rate,
            cfg.clone(),
            meters.clone(),
            stop.clone(),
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
            output_rate,
            cfg,
            meters,
            stop.clone(),
            flush_gen.clone(),
            events,
        );

        Ok(Self {
            _input: input,
            _output: output,
            stop,
            flush_gen,
            flush_now,
            tts_tx,
            input_name: device_id(&in_dev),
            output_name: device_id(&out_dev),
            input_rate,
            output_rate,
        })
    }

    /// Queues text for synthesis, bypassing recognition.
    pub fn speak(&self, text: String) {
        let generation = self.flush_gen.load(Ordering::SeqCst);
        let _ = self.tts_tx.send(TtsJob { text, generation });
    }

    /// Stops playback and drops everything queued for synthesis.
    pub fn flush(&self) {
        self.flush_gen.fetch_add(1, Ordering::SeqCst);
        self.flush_now.store(true, Ordering::SeqCst);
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

fn spawn_vad(
    mut cons: ringbuf::HeapCons<f32>,
    rate: u32,
    cfg: Arc<Mutex<Config>>,
    meters: Arc<Meters>,
    stop: Arc<AtomicBool>,
    stt_tx: Sender<Vec<f32>>,
) {
    thread::spawn(move || {
        let mut vad = Vad::new(rate);
        let mut frame = vec![0.0f32; vad.frame_len()];
        let mut last_playing = Instant::now() - HALF_DUPLEX_TAIL;
        while !stop.load(Ordering::Relaxed) {
            if cons.occupied_len() < frame.len() {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            cons.pop_slice(&mut frame);
            let vad_cfg = cfg.lock().unwrap().vad.clone();

            if meters.playing.load(Ordering::Relaxed) {
                last_playing = Instant::now();
            }
            if vad_cfg.half_duplex && last_playing.elapsed() < HALF_DUPLEX_TAIL {
                vad.reset();
                meters.vad_active.store(false, Ordering::Relaxed);
                continue;
            }

            if let Some(utterance) = vad.push_frame(&frame, &vad_cfg) {
                meters.pending.fetch_add(1, Ordering::Relaxed);
                let resampled = dsp::resample(&utterance, rate, Whisper::SAMPLE_RATE);
                if stt_tx.send(resampled).is_err() {
                    break;
                }
            }
            meters.vad_active.store(vad.in_speech(), Ordering::Relaxed);
        }
        meters.vad_active.store(false, Ordering::Relaxed);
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
        for samples in rx {
            let (url, language) = {
                let c = cfg.lock().unwrap();
                (c.whisper_url.clone(), c.language.clone())
            };
            if let Some(dir) = std::env::var_os("VVCHANGER_DUMP_DIR") {
                // Debug aid: keep the audio that is sent to whisper.
                let name = format!("utterance-{}.wav", chrono::Local::now().format("%H%M%S%3f"));
                if let Ok(wav) = dsp::encode_wav_i16(&samples, Whisper::SAMPLE_RATE) {
                    let _ = std::fs::write(std::path::Path::new(&dir).join(name), wav);
                }
            }
            let result = Whisper::new(&url).transcribe(&samples, &language);
            meters.pending.fetch_sub(1, Ordering::Relaxed);
            let text = match result {
                Ok(t) => t,
                Err(e) => {
                    let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                    continue;
                }
            };
            if cfg.lock().unwrap().is_ignored(&text) {
                continue;
            }
            let _ = events.send(Event::Recognized(text.clone()));
            if !muted.load(Ordering::Relaxed) {
                let generation = flush_gen.load(Ordering::SeqCst);
                if tts_tx.send(TtsJob { text, generation }).is_err() {
                    break;
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_tts(
    rx: Receiver<TtsJob>,
    mut prod: ringbuf::HeapProd<f32>,
    rate: u32,
    cfg: Arc<Mutex<Config>>,
    meters: Arc<Meters>,
    stop: Arc<AtomicBool>,
    flush_gen: Arc<AtomicU64>,
    events: Sender<Event>,
) {
    thread::spawn(move || {
        for job in rx {
            let stale = || flush_gen.load(Ordering::SeqCst) != job.generation;
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if stale() {
                continue;
            }
            let snapshot = cfg.lock().unwrap().clone();
            meters.pending.fetch_add(1, Ordering::Relaxed);
            let result = engines::synthesize(&snapshot, &job.text, snapshot.style_id, rate);
            meters.pending.fetch_sub(1, Ordering::Relaxed);
            let samples = match result {
                Ok(s) => s,
                Err(e) => {
                    let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                    continue;
                }
            };
            if stale() {
                continue;
            }
            let _ = events.send(Event::Spoken(job.text.clone()));
            let mut rest = &samples[..];
            while !rest.is_empty() {
                if stop.load(Ordering::Relaxed) || stale() {
                    break;
                }
                let n = prod.push_slice(rest);
                rest = &rest[n..];
                if !rest.is_empty() {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    });
}

/// Periodically checks both engines and fetches the style list once
/// VOICEVOX becomes reachable. Runs for the whole program lifetime.
pub fn spawn_health(cfg: Arc<Mutex<Config>>, events: Sender<Event>, refresh: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut had_styles = false;
        let mut embedded_reported = false;
        loop {
            let snapshot = cfg.lock().unwrap().clone();
            let embedded = match snapshot.embedded_core() {
                Ok(paths) => paths.is_some(),
                Err(e) => {
                    if !embedded_reported {
                        let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                        embedded_reported = true;
                    }
                    true
                }
            };
            let wants_refresh = refresh.swap(false, Ordering::SeqCst);
            let mut voicevox = embedded || engines::ping(&snapshot.voicevox_url, "version");
            if voicevox && (!had_styles || wants_refresh) {
                // For the embedded backend this initializes VOICEVOX CORE.
                match engines::styles(&snapshot) {
                    Ok(styles) => {
                        if !had_styles {
                            let label = engines::backend_label(&snapshot);
                            let _ =
                                events.send(Event::Log(Level::Info, format!("音声合成: {label}")));
                        }
                        had_styles = true;
                        let _ = events.send(Event::Styles(styles));
                    }
                    Err(e) => {
                        if !(embedded && embedded_reported) {
                            let _ = events.send(Event::Log(Level::Error, format!("{e:#}")));
                        }
                        embedded_reported |= embedded;
                    }
                }
            }
            if embedded {
                voicevox = had_styles;
            }
            let whisper = engines::ping(&snapshot.whisper_url, "");
            if events.send(Event::Engines { voicevox, whisper }).is_err() {
                break;
            }
            for _ in 0..30 {
                thread::sleep(Duration::from_millis(100));
                if refresh.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    });
}
