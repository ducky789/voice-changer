//! Small non-AI signal processing helpers: VAD, resampling and WAV coding.

use std::collections::VecDeque;
use std::io::Cursor;

use anyhow::{Context, Result, bail};

use crate::config::VadConfig;

pub const FRAME_MS: u32 = 20;
const PREROLL_MS: u32 = 300;
/// Consecutive loud frames needed to start an utterance (rejects clicks
/// and noise that briefly pokes above the threshold).
const START_FRAMES: u32 = 3;
/// Recent frame levels used to estimate the noise floor.
const NOISE_WINDOW_MS: u32 = 5000;
/// The noise floor is this quantile of the recent frame levels: speech
/// always has short pauses, so the quietest tenth is background noise even
/// while the user talks.
const NOISE_QUANTILE: f64 = 0.1;
/// Frames to observe before the first utterance may start with the
/// automatic threshold (so noise at start-up is not taken for speech).
const NOISE_WARMUP_FRAMES: usize = 10;

pub fn rms_db(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return -120.0;
    }
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    let rms = (sum / frame.len() as f32).sqrt();
    20.0 * rms.max(1e-6).log10()
}

pub fn peak_db(peak: f32) -> f32 {
    20.0 * peak.max(1e-6).log10()
}

/// Energy based utterance segmenter. Feed it fixed size frames of
/// `FRAME_MS` milliseconds; it returns a finished utterance when one ends.
pub struct Vad {
    sample_rate: u32,
    preroll: VecDeque<f32>,
    preroll_cap: usize,
    buf: Vec<f32>,
    in_speech: bool,
    loud_run: u32,
    speech_frames: u32,
    silence_frames: u32,
    /// Levels (dB) of the recent frames, for the noise floor.
    levels: VecDeque<f32>,
    levels_cap: usize,
    threshold_db: f64,
}

impl Vad {
    pub fn new(sample_rate: u32) -> Self {
        let preroll_cap = (sample_rate * PREROLL_MS / 1000) as usize;
        Self {
            sample_rate,
            preroll: VecDeque::with_capacity(preroll_cap + 1024),
            preroll_cap,
            buf: Vec::new(),
            in_speech: false,
            loud_run: 0,
            speech_frames: 0,
            silence_frames: 0,
            levels: VecDeque::new(),
            levels_cap: (NOISE_WINDOW_MS / FRAME_MS) as usize,
            threshold_db: VadConfig::default().threshold_db,
        }
    }

    /// The threshold used for the last frame: `cfg.threshold_db`, or with
    /// `cfg.auto_threshold` the noise floor plus `cfg.noise_margin_db` when
    /// that is higher.
    pub fn threshold_db(&self) -> f64 {
        self.threshold_db
    }

    /// Estimated background noise level, once enough frames were seen.
    pub fn noise_db(&self) -> Option<f64> {
        if self.levels.len() < NOISE_WARMUP_FRAMES {
            return None;
        }
        let mut sorted: Vec<f32> = self.levels.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        let i = ((sorted.len() - 1) as f64 * NOISE_QUANTILE).round() as usize;
        Some(sorted[i] as f64)
    }

    pub fn frame_len(&self) -> usize {
        (self.sample_rate * FRAME_MS / 1000) as usize
    }

    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    pub fn push_frame(&mut self, frame: &[f32], cfg: &VadConfig) -> Option<Vec<f32>> {
        let level = rms_db(frame);
        if self.levels.len() == self.levels_cap {
            self.levels.pop_front();
        }
        self.levels.push_back(level);
        let noise = self.noise_db();
        self.threshold_db = match noise {
            Some(n) if cfg.auto_threshold => cfg.threshold_db.max(n + cfg.noise_margin_db),
            _ => cfg.threshold_db,
        };
        let warming_up = cfg.auto_threshold && noise.is_none();
        let loud = level as f64 > self.threshold_db && !(warming_up && !self.in_speech);
        if !self.in_speech {
            self.preroll.extend(frame.iter().copied());
            let excess = self.preroll.len().saturating_sub(self.preroll_cap);
            self.preroll.drain(..excess);
            self.loud_run = if loud { self.loud_run + 1 } else { 0 };
            if self.loud_run >= START_FRAMES {
                self.in_speech = true;
                self.buf.clear();
                self.buf.extend(self.preroll.drain(..));
                self.speech_frames = self.loud_run;
                self.silence_frames = 0;
                self.loud_run = 0;
            }
            return None;
        }

        self.buf.extend_from_slice(frame);
        if loud {
            self.speech_frames += 1;
            self.silence_frames = 0;
        } else {
            self.silence_frames += 1;
        }

        let max_len = (cfg.max_utterance_s * self.sample_rate as f64) as usize;
        let ended = self.silence_frames * FRAME_MS >= cfg.silence_ms;
        if !ended && self.buf.len() < max_len {
            return None;
        }

        let long_enough = self.speech_frames * FRAME_MS >= cfg.min_speech_ms;
        let utterance = std::mem::take(&mut self.buf);
        self.in_speech = false;
        self.speech_frames = 0;
        self.silence_frames = 0;
        long_enough.then_some(utterance)
    }
}

/// Audio kept after the talk key is released: speech often ends a moment
/// after the key goes up.
pub const TALK_TAIL_MS: u32 = 80;
/// A shorter press is taken for a slip and dropped.
const TALK_MIN_MS: u32 = 150;

/// Push-to-talk segmenter: an utterance is what comes in while the talk key
/// is held, with the moment before the press and `TALK_TAIL_MS` after the
/// release. Feed it the same frames as [`Vad`].
pub struct PushToTalk {
    sample_rate: u32,
    preroll: VecDeque<f32>,
    preroll_cap: usize,
    buf: Vec<f32>,
    active: bool,
    /// Samples still to take after the release.
    tail_left: usize,
    /// Samples taken while the key was held.
    held_len: usize,
}

impl PushToTalk {
    pub fn new(sample_rate: u32) -> Self {
        // Less than the VAD's: the press marks the start.
        let preroll_cap = (sample_rate * 150 / 1000) as usize;
        Self {
            sample_rate,
            preroll: VecDeque::with_capacity(preroll_cap + 1024),
            preroll_cap,
            buf: Vec::new(),
            active: false,
            tail_left: 0,
            held_len: 0,
        }
    }

    /// Whether an utterance is being taken (the key is held or its tail
    /// is still coming in).
    pub fn in_speech(&self) -> bool {
        self.active
    }

    /// Returns an utterance once the key is released (and its tail taken),
    /// or every `max_len` samples while it stays held.
    pub fn push_frame(&mut self, frame: &[f32], held: bool, max_len: usize) -> Option<Vec<f32>> {
        let ms = |n: u32| (self.sample_rate * n / 1000) as usize;
        if !self.active && !held {
            self.preroll.extend(frame.iter().copied());
            let excess = self.preroll.len().saturating_sub(self.preroll_cap);
            self.preroll.drain(..excess);
            return None;
        }
        if !self.active {
            self.active = true;
            self.held_len = 0;
            self.buf.clear();
            self.buf.extend(self.preroll.drain(..));
        }
        self.buf.extend_from_slice(frame);
        if held {
            self.held_len += frame.len();
            self.tail_left = ms(TALK_TAIL_MS);
            if self.buf.len() >= max_len.max(1) {
                return Some(std::mem::take(&mut self.buf));
            }
            return None;
        }
        self.tail_left = self.tail_left.saturating_sub(frame.len());
        if self.tail_left > 0 {
            return None;
        }
        self.active = false;
        let utterance = std::mem::take(&mut self.buf);
        (self.held_len >= ms(TALK_MIN_MS)).then_some(utterance)
    }
}

/// Levels of the input in frequency bands: what the spectrum view shows.
pub struct SpectrumAnalyzer {
    fft: std::sync::Arc<dyn rustfft::Fft<f32>>,
    window: Vec<f32>,
    buf: Vec<rustfft::num_complex::Complex<f32>>,
}

/// FFT size of the spectrum view (85 ms at 48 kHz, 11.7 Hz per bin).
pub const SPECTRUM_FFT: usize = 4096;

impl Default for SpectrumAnalyzer {
    fn default() -> Self {
        let n = SPECTRUM_FFT;
        let fft = rustfft::FftPlanner::new().plan_fft_forward(n);
        // Hann window.
        let window = (0..n)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos())
            .collect();
        Self {
            fft,
            window,
            buf: vec![Default::default(); n],
        }
    }
}

/// `count` band edges spaced evenly on a log scale from `lo` to `hi` Hz.
pub fn log_bands(lo: f32, hi: f32, count: usize) -> Vec<(f32, f32)> {
    let ratio = (hi / lo).powf(1.0 / count as f32);
    (0..count)
        .map(|i| (lo * ratio.powi(i as i32), lo * ratio.powi(i as i32 + 1)))
        .collect()
}

impl SpectrumAnalyzer {
    /// Level (dBFS of a sine with the same energy) in each band of the
    /// last `SPECTRUM_FFT` samples. `None` with fewer samples than that.
    pub fn band_levels(
        &mut self,
        samples: &[f32],
        rate: u32,
        bands: &[(f32, f32)],
    ) -> Option<Vec<f32>> {
        let n = SPECTRUM_FFT;
        let samples = samples.get(samples.len().checked_sub(n)?..)?;
        for ((b, &s), &w) in self.buf.iter_mut().zip(samples).zip(&self.window) {
            *b = rustfft::num_complex::Complex::new(s * w, 0.0);
        }
        self.fft.process(&mut self.buf);
        let bin_hz = rate as f32 / n as f32;
        // A full scale sine gives |X| = n / 4 with the Hann window.
        let scale = 4.0 / n as f32;
        let power = |k: usize| (self.buf[k].norm() * scale).powi(2);
        Some(
            bands
                .iter()
                .map(|&(lo, hi)| {
                    let (a, b) = ((lo / bin_hz).ceil() as usize, (hi / bin_hz).ceil() as usize);
                    let b = b.min(n / 2);
                    let p = if a < b {
                        (a..b).map(power).fold(0.0, f32::max)
                    } else {
                        // Band narrower than a bin: interpolate between
                        // the two bins around its center.
                        let pos = ((lo + hi) / 2.0 / bin_hz).min((n / 2 - 1) as f32);
                        let (k, t) = (pos.floor() as usize, pos.fract());
                        power(k) * (1.0 - t) + power(k + 1) * t
                    };
                    10.0 * p.max(1e-12).log10()
                })
                .collect(),
        )
    }
}

/// RBJ biquad low-pass filter.
pub(crate) struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub(crate) fn lowpass(sample_rate: f32, cutoff: f32, q: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * cutoff / sample_rate;
        let alpha = w0.sin() / (2.0 * q);
        let cos = w0.cos();
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cos) / 2.0 / a0,
            b1: (1.0 - cos) / a0,
            b2: (1.0 - cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub(crate) fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Resamples a whole mono buffer. Applies a 4th order anti-alias low-pass
/// before decimating, then linear interpolation.
pub fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let filtered: Vec<f32> = if to < from {
        let cutoff = to as f32 * 0.45;
        let mut f1 = Biquad::lowpass(from as f32, cutoff, 0.541);
        let mut f2 = Biquad::lowpass(from as f32, cutoff, 1.307);
        input.iter().map(|&x| f2.process(f1.process(x))).collect()
    } else {
        input.to_vec()
    };
    let ratio = from as f64 / to as f64;
    let out_len = ((input.len() as f64) / ratio).floor() as usize;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let idx = pos.floor() as usize;
            let frac = (pos - idx as f64) as f32;
            let a = filtered[idx];
            let b = *filtered.get(idx + 1).unwrap_or(&a);
            a + (b - a) * frac
        })
        .collect()
}

pub fn encode_wav_i16(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)?;
        for &s in samples {
            writer.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
        }
        writer.finalize()?;
    }
    Ok(cursor.into_inner())
}

/// How [`squeeze_silence`] treats silence. Lengths in seconds.
pub struct Squeeze {
    /// A 10 ms frame is silent when this many dB below the loudest frame.
    pub below_db: f32,
    /// Silence kept before the first sound.
    pub lead: f32,
    /// Longest silence kept between sounds.
    pub gap: f32,
    /// Silence kept after the last sound.
    pub tail: f32,
}

/// Cuts silent stretches down to `s.lead` / `s.gap` / `s.tail`, keeping
/// the part next to each sound so that it does not start or end abruptly.
/// Returns the input unchanged when it is all silence.
pub fn squeeze_silence(x: &[f32], rate: u32, s: &Squeeze) -> Vec<f32> {
    let frame = (rate as usize / 100).max(1);
    let db: Vec<f32> = x.chunks(frame).map(rms_db).collect();
    let loudest = db.iter().copied().fold(f32::MIN, f32::max);
    let silent: Vec<bool> = db.iter().map(|&d| d < loudest - s.below_db).collect();
    if silent.iter().all(|&q| q) {
        return x.to_vec();
    }
    let frames = |secs: f32| (secs * 100.0).round() as usize;
    let mut out = Vec::with_capacity(x.len());
    let mut i = 0;
    while i < silent.len() {
        let mut j = i;
        while j < silent.len() && silent[j] == silent[i] {
            j += 1;
        }
        let (start, end) = (i * frame, (j * frame).min(x.len()));
        if !silent[i] {
            out.extend_from_slice(&x[start..end]);
        } else if i == 0 {
            // Keep the end of the leading silence.
            out.extend_from_slice(&x[end.saturating_sub(frames(s.lead) * frame).max(start)..end]);
        } else if j == silent.len() {
            out.extend_from_slice(&x[start..(start + frames(s.tail) * frame).min(end)]);
        } else {
            let keep = frames(s.gap) * frame;
            if end - start <= keep {
                out.extend_from_slice(&x[start..end]);
            } else {
                out.extend_from_slice(&x[start..start + keep / 2]);
                out.extend_from_slice(&x[end - (keep - keep / 2)..end]);
            }
        }
        i = j;
    }
    out
}

/// Decodes a WAV file to mono f32 samples. Returns `(samples, sample_rate)`.
pub fn decode_wav_mono(bytes: &[u8]) -> Result<(Vec<f32>, u32)> {
    let mut reader = hound::WavReader::new(Cursor::new(bytes)).context("invalid WAV data")?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;
    let interleaved: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 16) => reader
            .samples::<i16>()
            .map(|s| s.map(|v| v as f32 / 32768.0))
            .collect::<Result<_, _>>()?,
        (hound::SampleFormat::Int, 24 | 32) => {
            let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / scale))
                .collect::<Result<_, _>>()?
        }
        (hound::SampleFormat::Float, 32) => reader.samples::<f32>().collect::<Result<_, _>>()?,
        (fmt, bits) => bail!("unsupported WAV format: {fmt:?} {bits} bit"),
    };
    let mono = interleaved
        .chunks(channels)
        .map(|c| c.iter().sum::<f32>() / channels as f32)
        .collect();
    Ok((mono, spec.sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_to_talk_takes_what_is_held() {
        let sr = 1000;
        let mut p = PushToTalk::new(sr);
        let frame = vec![0.1f32; 20];
        let mut feed = |held: bool, n: usize| {
            (0..n).filter_map(|_| p.push_frame(&frame, held, 10_000)).collect::<Vec<_>>()
        };
        assert!(feed(false, 20).is_empty());
        assert!(feed(true, 25).is_empty());
        // 150 ms before the press, 500 ms held, 80 ms after the release.
        let got = feed(false, 10);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].len(), 150 + 500 + 80);
        // A slip of the finger is dropped.
        assert!(feed(true, 2).is_empty());
        assert!(feed(false, 10).is_empty());
    }

    #[test]
    fn silence_squeezed() {
        let sr = 1000;
        let sound = |ms: usize| vec![0.5f32; ms];
        let quiet = |ms: usize| vec![0.0001f32; ms];
        let x = [quiet(500), sound(200), quiet(1000), sound(200), quiet(100), sound(100), quiet(800)].concat();
        let s = Squeeze {
            below_db: 30.0,
            lead: 0.05,
            gap: 0.2,
            tail: 0.1,
        };
        let y = squeeze_silence(&x, sr, &s);
        // 50 + 200 + 200 (gap cut) + 200 + 100 (short gap kept) + 100 + 100.
        assert_eq!(y.len(), 950);
        assert_eq!(squeeze_silence(&quiet(300), sr, &s).len(), 300);
    }

    fn tone(sr: u32, ms: u32, amp: f32) -> Vec<f32> {
        let n = (sr * ms / 1000) as usize;
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / sr as f32).sin())
            .collect()
    }

    fn feed(vad: &mut Vad, signal: &[f32], cfg: &VadConfig) -> Vec<Vec<f32>> {
        let n = vad.frame_len();
        signal
            .chunks(n)
            .filter(|c| c.len() == n)
            .filter_map(|c| vad.push_frame(c, cfg))
            .collect()
    }

    fn manual() -> VadConfig {
        VadConfig {
            auto_threshold: false,
            ..Default::default()
        }
    }

    /// Deterministic white noise with RMS `rms`.
    fn noise(sr: u32, ms: u32, rms: f32, seed: &mut u32) -> Vec<f32> {
        let n = (sr * ms / 1000) as usize;
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                // Uniform in [-1, 1) has RMS 1/sqrt(3).
                rms * 3f32.sqrt() * ((*seed >> 8) as f32 / (1 << 23) as f32 - 1.0)
            })
            .collect()
    }

    fn add(a: &mut [f32], b: &[f32]) {
        a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
    }

    /// Speech-like bursts: 300 ms on, 100 ms off.
    fn speech(sr: u32, ms: u32, amp: f32) -> Vec<f32> {
        let mut s = Vec::new();
        while s.len() < (sr * ms / 1000) as usize {
            s.extend(tone(sr, 300, amp));
            s.extend(vec![0.0; (sr / 10) as usize]);
        }
        s
    }

    #[test]
    fn auto_threshold_follows_loud_noise() {
        // -34 dB of background noise: above the -40 dB minimum, so a fixed
        // threshold would never see the end of an utterance.
        let sr = 16000;
        let cfg = VadConfig::default();
        let rms = 10f32.powf(-34.0 / 20.0);
        let mut seed = 1;
        let mut signal = noise(sr, 3000, rms, &mut seed);
        let mut talk = speech(sr, 2000, 0.3);
        add(&mut talk, &noise(sr, 2000, rms, &mut seed));
        signal.extend(talk);
        signal.extend(noise(sr, 2000, rms, &mut seed));

        let mut vad = Vad::new(sr);
        let out = feed(&mut vad, &signal, &cfg);
        assert_eq!(out.len(), 1, "one utterance, no noise-only ones");
        let secs = out[0].len() as f32 / sr as f32;
        assert!((2.4..3.2).contains(&secs), "{secs}");
        assert!(!vad.in_speech());
        let noise = vad.noise_db().unwrap();
        assert!((-36.0..-32.0).contains(&noise), "{noise}");
        assert!((vad.threshold_db() - (noise + cfg.noise_margin_db)).abs() < 1e-6);

        // The same input with the fixed threshold never ends an utterance
        // except by the length limit.
        let mut vad = Vad::new(sr);
        let out = feed(&mut vad, &signal, &manual());
        assert!(out.is_empty() || vad.in_speech());
    }

    #[test]
    fn auto_threshold_keeps_the_minimum_in_quiet_rooms() {
        let sr = 16000;
        let cfg = VadConfig::default();
        let mut vad = Vad::new(sr);
        let mut seed = 7;
        let mut signal = noise(sr, 1000, 10f32.powf(-70.0 / 20.0), &mut seed);
        signal.extend(tone(sr, 1000, 0.05));
        signal.extend(vec![0.0; sr as usize]);
        assert_eq!(feed(&mut vad, &signal, &cfg).len(), 1);
        assert_eq!(vad.threshold_db(), cfg.threshold_db);
    }

    #[test]
    fn spectrum_finds_a_tone() {
        let sr = 48000;
        let bands = log_bands(80.0, 8000.0, 40);
        let mut a = SpectrumAnalyzer::default();
        // 1.5 kHz (exactly on a bin) at -6 dBFS.
        let tone: Vec<f32> = (0..SPECTRUM_FFT)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 1500.0 * i as f32 / sr as f32).sin())
            .collect();
        let levels = a.band_levels(&tone, sr, &bands).unwrap();
        let loudest = (0..levels.len())
            .max_by(|&i, &j| levels[i].total_cmp(&levels[j]))
            .unwrap();
        let (lo, hi) = bands[loudest];
        assert!(lo <= 1500.0 && 1500.0 < hi, "{lo}..{hi}");
        assert!((levels[loudest] + 6.0).abs() < 1.5, "{}", levels[loudest]);
        assert!(levels[0] < -60.0, "{}", levels[0]);
        assert!(a.band_levels(&tone[..100], sr, &bands).is_none());
    }

    #[test]
    fn vad_detects_one_utterance() {
        let sr = 16000;
        let cfg = manual();
        let mut vad = Vad::new(sr);
        let mut signal = vec![0.0; (sr / 2) as usize];
        signal.extend(tone(sr, 1000, 0.3));
        signal.extend(vec![0.0; sr as usize]);
        let out = feed(&mut vad, &signal, &cfg);
        assert_eq!(out.len(), 1);
        // 1s of speech + 300ms pre-roll + 300ms trailing silence.
        let secs = out[0].len() as f32 / sr as f32;
        assert!((1.5..1.7).contains(&secs), "{secs}");
    }

    #[test]
    fn vad_drops_short_clicks() {
        let sr = 16000;
        let cfg = manual();
        let mut vad = Vad::new(sr);
        let mut signal = tone(sr, 60, 0.5);
        signal.extend(vec![0.0; sr as usize]);
        assert!(feed(&mut vad, &signal, &cfg).is_empty());
    }

    #[test]
    fn vad_splits_long_speech() {
        let sr = 16000;
        let cfg = VadConfig {
            max_utterance_s: 3.0,
            ..manual()
        };
        let mut vad = Vad::new(sr);
        let out = feed(&mut vad, &tone(sr, 7000, 0.3), &cfg);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn vad_ignores_isolated_noise_frames() {
        let sr = 16000;
        let cfg = manual();
        let mut vad = Vad::new(sr);
        // 20 ms bursts every 60 ms never form 3 consecutive loud frames.
        let mut signal = Vec::new();
        for _ in 0..50 {
            signal.extend(tone(sr, 20, 0.3));
            signal.extend(vec![0.0; (sr * 40 / 1000) as usize]);
        }
        assert!(feed(&mut vad, &signal, &cfg).is_empty());
        assert!(!vad.in_speech());
    }

    #[test]
    fn vad_ignores_quiet_noise() {
        let sr = 16000;
        let cfg = manual();
        let mut vad = Vad::new(sr);
        assert!(feed(&mut vad, &tone(sr, 2000, 0.001), &cfg).is_empty());
    }

    #[test]
    fn resample_length_and_tone() {
        let input = tone(48000, 1000, 0.5);
        let out = resample(&input, 48000, 16000);
        assert_eq!(out.len(), 16000);
        // Steady state amplitude of a 220 Hz tone is preserved.
        let peak = out[4000..].iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!((0.45..0.55).contains(&peak), "{peak}");
    }

    #[test]
    fn wav_roundtrip() {
        let input = tone(24000, 100, 0.5);
        let bytes = encode_wav_i16(&input, 24000).unwrap();
        let (out, sr) = decode_wav_mono(&bytes).unwrap();
        assert_eq!(sr, 24000);
        assert_eq!(out.len(), input.len());
        assert!(input.iter().zip(&out).all(|(a, b)| (a - b).abs() < 1e-3));
    }
}
