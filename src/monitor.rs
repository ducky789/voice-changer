//! Monitor output: the synthesized voice also played on a second output
//! (usually the user's headphones), so the user hears what the call hears
//! when the main output goes to a virtual microphone.
//!
//! This is a native PipeWire playback stream with its own node and
//! application name, so the session manager routes it apart from the main
//! (ALSA) output stream.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::{Result, anyhow};
use pipewire as pw;
use pw::{properties::properties, spa};
use ringbuf::traits::Consumer;

use crate::audio::{Event, Level};

/// Frames written per cycle when PipeWire does not say how many it wants.
const FALLBACK_FRAMES: usize = 1024;

/// A running monitor stream. Dropping it closes the stream.
pub struct Monitor {
    quit: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Monitor {
    /// Plays `cons` (mono f32 at `rate`) on `target`: a PipeWire sink node
    /// name, or empty for the default output. `gain` holds the volume as
    /// f32 bits; `flush` drops what is queued.
    pub fn start(
        target: &str,
        rate: u32,
        cons: ringbuf::HeapCons<f32>,
        gain: Arc<AtomicU32>,
        flush: Arc<AtomicBool>,
        events: Sender<Event>,
    ) -> Result<Self> {
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let target = target.trim().to_string();
        let thread = thread::Builder::new()
            .name("pipewire-monitor".into())
            .spawn(move || {
                if let Err(e) = run(&target, rate, cons, gain, flush, events, quit_rx, &ready_tx)
                {
                    let _ = ready_tx.send(Err(format!("{e:#}")));
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                quit: quit_tx,
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(anyhow!("PipeWire: {e}")),
            Err(_) => Err(anyhow!("PipeWire monitor thread exited")),
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    target: &str,
    rate: u32,
    mut cons: ringbuf::HeapCons<f32>,
    gain: Arc<AtomicU32>,
    flush: Arc<AtomicBool>,
    events: Sender<Event>,
    quit: pw::channel::Receiver<()>,
    ready: &Sender<Result<(), String>>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_NAME => "vvc-monitor",
        *pw::keys::NODE_DESCRIPTION => "vvc monitor",
        *pw::keys::APP_NAME => "vvc monitor",
        *pw::keys::MEDIA_NAME => "vvc monitor",
        *pw::keys::NODE_LATENCY => format!("{FALLBACK_FRAMES}/{rate}"),
    };
    if !target.is_empty() {
        props.insert(*pw::keys::TARGET_OBJECT, target);
    }
    let stream = pw::stream::StreamBox::new(&core, "vvc-monitor", props)?;

    let error_events = events.clone();
    let mut mono = vec![0.0f32; FALLBACK_FRAMES * 8];
    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _, new| {
            if let pw::stream::StreamState::Error(e) = new {
                let _ = error_events.send(Event::Log(Level::Error, format!("モニター: {e}")));
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let n_frames = {
                let Some(bytes) = data.data() else {
                    return;
                };
                let room = bytes.len() / 4;
                let n = if requested > 0 { requested } else { FALLBACK_FRAMES };
                let n = n.min(room);
                if flush.swap(false, Ordering::SeqCst) {
                    cons.clear();
                }
                if mono.len() < n {
                    mono.resize(n, 0.0);
                }
                let got = cons.pop_slice(&mut mono[..n]);
                mono[got..n].fill(0.0);
                let g = f32::from_bits(gain.load(Ordering::Relaxed));
                for (out, &s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&mono[..n]) {
                    *out = (s * g).to_le_bytes();
                }
                n
            };
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = 4;
            *chunk.size_mut() = (n_frames * 4) as _;
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(rate);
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
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    let ml = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |()| ml.quit());
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::HeapRb;
    use ringbuf::traits::{Producer, Split};

    /// Plays a second of 440 Hz on `$VVC_MONITOR_TEST_TARGET` (needs a
    /// running PipeWire): `cargo test monitor_plays -- --ignored`.
    #[test]
    #[ignore]
    fn monitor_plays() {
        let target = std::env::var("VVC_MONITOR_TEST_TARGET").unwrap_or_default();
        let rate = 48_000;
        let (mut prod, cons) = HeapRb::<f32>::new(rate as usize * 2).split();
        let tone: Vec<f32> = (0..rate)
            .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin())
            .collect();
        prod.push_slice(&tone);
        let (events, _rx) = mpsc::channel();
        let gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let m = Monitor::start(&target, rate, cons, gain, Arc::default(), events).unwrap();
        thread::sleep(std::time::Duration::from_millis(1500));
        drop(m);
    }
}
