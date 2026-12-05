//! Live subtitles of what plays in the earphones: PipeWire capture of the
//! output (sink monitor) -> VAD -> whisper with language detection ->
//! translation into the configured language when it is another language.
//!
//! cpal (ALSA) cannot open a sink's monitor, so this side talks to PipeWire
//! directly. PipeWire converts the stream to 16 kHz mono f32 for us.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Result, anyhow};
use pipewire as pw;
use pw::{properties::properties, spa};
use ringbuf::HeapRb;
use ringbuf::traits::{Producer, Split};

use crate::audio::{Event, Level, Meters};
use crate::config::Config;
use crate::{engines, translate};

/// The capture rate requested from PipeWire (whisper's rate).
const RATE: u32 = engines::WHISPER_SAMPLE_RATE;

/// A running listener. Dropping it stops capture and the workers.
pub struct Listener {
    quit: pw::channel::Sender<()>,
    stop: Arc<AtomicBool>,
    pw_thread: Option<JoinHandle<()>>,
    pub meters: Arc<Meters>,
    pub source: String,
}

impl Listener {
    pub fn start(cfg: Arc<Mutex<Config>>, events: Sender<Event>) -> Result<Self> {
        let source = cfg.lock().unwrap().listen.source.trim().to_string();
        let meters = Arc::new(Meters::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (prod, cons) = HeapRb::<f32>::new(RATE as usize * 8).split();
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let pw_thread = {
            let (meters, events, source) = (meters.clone(), events.clone(), source.clone());
            thread::Builder::new()
                .name("pipewire-listen".into())
                .spawn(move || {
                    if let Err(e) = run_capture(&source, prod, meters, events, quit_rx, &ready_tx) {
                        let _ = ready_tx.send(Err(format!("{e:#}")));
                    }
                })?
        };
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(anyhow!("PipeWire: {e}")),
            Err(_) => return Err(anyhow!("PipeWire capture thread exited")),
        }

        // Load the models now rather than on the first utterance.
        {
            let (cfg, events) = (cfg.clone(), events.clone());
            thread::spawn(move || {
                let snapshot = cfg.lock().unwrap().clone();
                let log = |msg: String| {
                    let _ = events.send(Event::Log(Level::Info, msg));
                };
                let result =
                    engines::whisper_model(&snapshot, &snapshot.listen.whisper_model, &log)
                        .and_then(|w| {
                            log(format!("聞き取り: {}", w.label()));
                            let t = translate::translator(&snapshot, &log)?;
                            log(format!("翻訳: {}", t.label()));
                            Ok(())
                        });
                if let Err(e) = result {
                    let _ = events.send(Event::Log(Level::Error, format!("聞き取り: {e:#}")));
                }
            });
        }

        let (stt_tx, stt_rx) = mpsc::channel::<Vec<f32>>();
        crate::audio::spawn_vad(
            cons,
            RATE,
            cfg.clone(),
            meters.clone(),
            stop.clone(),
            // The earphone side has no talk key.
            None,
            stt_tx,
        );
        spawn_stt(stt_rx, cfg, meters.clone(), stop.clone(), events);

        Ok(Self {
            quit: quit_tx,
            stop,
            pw_thread: Some(pw_thread),
            meters,
            source: if source.is_empty() {
                "既定の出力".into()
            } else {
                source
            },
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.quit.send(());
        if let Some(t) = self.pw_thread.take() {
            let _ = t.join();
        }
    }
}

/// Stream properties for `source` (see `ListenConfig::source`).
fn stream_properties(source: &str) -> pw::properties::PropertiesBox {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_NAME => "vvc-listen",
        *pw::keys::NODE_DESCRIPTION => "vvc subtitles",
    };
    match source.strip_prefix("monitor:") {
        Some(sink) => {
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
            props.insert(*pw::keys::TARGET_OBJECT, sink);
        }
        None if source.is_empty() => {
            // The default sink's monitor: what plays in the earphones.
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
        }
        None => props.insert(*pw::keys::TARGET_OBJECT, source),
    }
    props
}

/// Runs the PipeWire main loop until `quit` receives a message.
fn run_capture(
    source: &str,
    mut prod: ringbuf::HeapProd<f32>,
    meters: Arc<Meters>,
    events: Sender<Event>,
    quit: pw::channel::Receiver<()>,
    ready: &Sender<Result<(), String>>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let stream = pw::stream::StreamBox::new(&core, "vvc-listen", stream_properties(source))?;

    let error_events = events.clone();
    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _, new| {
            if let pw::stream::StreamState::Error(e) = new {
                let _ = error_events.send(Event::Log(Level::Error, format!("聞き取り: {e}")));
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let Some(bytes) = data.data() else {
                return;
            };
            let bytes = &bytes[..size.min(bytes.len())];
            let mut peak = 0.0f32;
            let samples: Vec<f32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| {
                    let v = f32::from_le_bytes(*b);
                    peak = peak.max(v.abs());
                    v
                })
                .collect();
            meters.record_input_peak(peak);
            // Dropped when the workers fall behind: subtitles are best effort.
            prod.push_slice(&samples);
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(1);
    let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    info.set_position(position);
    let format = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        }),
    )
    .map_err(|e| anyhow!("cannot build the stream format: {e:?}"))?
    .0
    .into_inner();
    let mut params =
        [spa::pod::Pod::from_bytes(&format).ok_or_else(|| anyhow!("invalid stream format"))?];
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let ml = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |()| ml.quit());
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

/// One line of the subtitles.
#[derive(Debug, Clone)]
pub struct Subtitle {
    /// Detected language code.
    pub lang: String,
    pub text: String,
    /// Set when `lang` differs from the configured language.
    pub translation: Option<String>,
}

fn spawn_stt(
    rx: Receiver<Vec<f32>>,
    cfg: Arc<Mutex<Config>>,
    meters: Arc<Meters>,
    stop: Arc<AtomicBool>,
    events: Sender<Event>,
) {
    thread::spawn(move || {
        let log = |level, msg: String| {
            let _ = events.send(Event::Log(level, msg));
        };
        let mut check_failed = false;
        for samples in rx {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let snapshot = cfg.lock().unwrap().clone();
            if !crate::audio::voice_found(&snapshot, &samples, &events, &mut check_failed) {
                meters.pending.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let result = recognize(&snapshot, &samples, &|m| log(Level::Info, m));
            meters.pending.fetch_sub(1, Ordering::Relaxed);
            match result {
                Ok(Some(sub)) => {
                    let _ = events.send(Event::Subtitle(sub));
                }
                Ok(None) => {}
                Err(e) => log(Level::Error, format!("聞き取り: {e:#}")),
            }
        }
    });
}

/// Recognizes one utterance and translates it when it is not in the
/// configured language.
fn recognize(cfg: &Config, samples: &[f32], progress: &dyn Fn(String)) -> Result<Option<Subtitle>> {
    let whisper = engines::whisper_model(cfg, &cfg.listen.whisper_model, progress)?;
    let (text, lang) = whisper.transcribe_detect(samples, cfg.whisper_threads)?;
    if cfg.is_ignored(&text) {
        return Ok(None);
    }
    let translation = if needs_translation(&lang, &cfg.language) {
        let t = translate::translator(cfg, progress)?;
        Some(t.translate(&text, &lang, &cfg.language)?).filter(|t| !t.is_empty())
    } else {
        None
    };
    Ok(Some(Subtitle {
        lang,
        text,
        translation,
    }))
}

fn needs_translation(detected: &str, language: &str) -> bool {
    !detected.is_empty() && detected != language
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_only_for_other_languages() {
        assert!(needs_translation("en", "ja"));
        assert!(!needs_translation("ja", "ja"));
        assert!(!needs_translation("", "ja"));
    }
}
