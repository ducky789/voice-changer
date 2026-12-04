//! Built-in Japanese speech synthesizer: a small rule-based formant
//! synthesizer written from scratch, in the spirit of the light, robotic
//! "ゆっくり"-style voices (it shares no code or data with any of them).
//!
//! - Front end: Open JTalk inside VOICEVOX CORE turns the text into accent
//!   phrases (moras as consonant + vowel, accent nucleus, pauses), without
//!   loading a voice model.
//! - Prosody: durations from per-phoneme rules; F0 from the Tokyo accent
//!   pattern of each phrase (low-high-...-drop at the nucleus), with
//!   declination over a breath group, final lowering and a question rise.
//! - Signal: a glottal pulse (or a buzz for the robot voice) and noise
//!   through a cascade of four formant resonators, plus a parallel
//!   frication branch. Parameters are set per 1 ms frame and smoothed so
//!   that formants glide between consonant loci and vowels.

use anyhow::{Result, anyhow};
use serde_json::Value;

use crate::config::{Config, VoiceParams};
use crate::dsp;

/// The voices, with labels.
pub const VOICES: &[(&str, &str)] = &[
    ("y1", "ゆっくり風"),
    ("f1", "女性1"),
    ("f2", "女性2(高め)"),
    ("m1", "男性1"),
    ("m2", "男性2(低め)"),
    ("c1", "子ども"),
    ("r1", "ロボット"),
];

pub fn voice_label(voice: &str) -> String {
    VOICES
        .iter()
        .find(|(v, _)| *v == voice)
        .map_or_else(|| voice.to_string(), |(_, l)| (*l).to_string())
}

/// Internal sample rate.
const RATE: u32 = 22050;
/// Samples per parameter frame (about 1 ms).
const FRAME: usize = 22;
const FRAME_S: f32 = FRAME as f32 / RATE as f32;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    /// Rosenberg-style glottal flow derivative.
    Glottal,
    /// Sawtooth: buzzy and flat.
    Buzz,
}

#[derive(Debug, Clone, Copy)]
struct Voice {
    /// Base F0 (Hz) of a low mora.
    f0: f32,
    /// Formant frequency scale (vocal tract length).
    formant_scale: f32,
    /// Accent range in semitones.
    range_st: f32,
    source: Source,
    /// Aspiration mixed into voicing (0..1).
    breath: f32,
    /// One-pole low-pass coefficient on the source (spectral tilt).
    tilt: f32,
    /// Random period-to-period F0 variation (fraction).
    jitter: f32,
    /// Speaking rate factor (1 = the rule durations).
    tempo: f32,
    /// Band limit of the output (Hz), like a narrowband synthesizer.
    band_hz: Option<f32>,
    /// Scale of the frication and burst noise.
    fric_gain: f32,
}

fn voice(name: &str) -> Voice {
    let base = Voice {
        f0: 200.0,
        formant_scale: 1.15,
        range_st: 5.0,
        source: Source::Glottal,
        breath: 0.04,
        tilt: 0.2,
        jitter: 0.004,
        tempo: 1.0,
        band_hz: None,
        fric_gain: 1.0,
    };
    match name {
        "f2" => Voice {
            f0: 245.0,
            formant_scale: 1.2,
            range_st: 6.0,
            ..base
        },
        "m1" => Voice {
            f0: 115.0,
            formant_scale: 1.0,
            range_st: 4.5,
            tilt: 0.3,
            ..base
        },
        "m2" => Voice {
            f0: 92.0,
            formant_scale: 0.93,
            range_st: 4.0,
            tilt: 0.35,
            ..base
        },
        "c1" => Voice {
            f0: 290.0,
            formant_scale: 1.32,
            range_st: 6.0,
            breath: 0.06,
            ..base
        },
        "r1" => Voice {
            f0: 130.0,
            formant_scale: 1.05,
            range_st: 1.0,
            source: Source::Buzz,
            breath: 0.0,
            tilt: 0.45,
            jitter: 0.0,
            ..base
        },
        // Tuned to the coarse statistics of the classic "ゆっくり" female
        // voice: higher and a little wider pitch, faster, dark and band
        // limited to telephone quality, steady (no jitter).
        "y1" => Voice {
            f0: 232.0,
            formant_scale: 1.12,
            range_st: 6.0,
            breath: 0.0,
            tilt: 0.75,
            jitter: 0.0,
            tempo: 1.15,
            band_hz: Some(3600.0),
            fric_gain: 0.35,
            ..base
        },
        _ => base,
    }
}

// ---------------------------------------------------------------------
// Front end
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Mora {
    /// Open JTalk consonant ("k", "sh", "ky", ...).
    pub consonant: Option<String>,
    /// "a" "i" "u" "e" "o", devoiced "A" "I" "U" "E" "O", "N" or "cl".
    pub vowel: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Phrase {
    pub moras: Vec<Mora>,
    /// Accent nucleus (1-based mora; 0 = flat).
    pub accent: usize,
    /// A pause follows.
    pub pause: bool,
    pub question: bool,
}

/// Parses accent phrases as returned by `voicevox_open_jtalk_rc_analyze`.
pub fn phrases_from_json(v: &Value) -> Result<Vec<Phrase>> {
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow!("accent phrases are not an array"))?;
    arr.iter()
        .map(|p| {
            let moras = p["moras"]
                .as_array()
                .ok_or_else(|| anyhow!("accent phrase without moras"))?
                .iter()
                .map(|m| Mora {
                    consonant: m["consonant"].as_str().map(String::from),
                    vowel: m["vowel"].as_str().unwrap_or("a").to_string(),
                })
                .collect();
            Ok(Phrase {
                moras,
                accent: p["accent"].as_u64().unwrap_or(0) as usize,
                pause: !p["pause_mora"].is_null(),
                question: p["is_interrogative"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------
// Segments
// ---------------------------------------------------------------------

/// Synthesis parameters of one segment (held over its duration).
#[derive(Debug, Clone, Copy, Default)]
struct Params {
    /// Formant frequencies and bandwidths (Hz).
    f: [f32; 4],
    b: [f32; 4],
    /// Voicing amplitude into the cascade.
    av: f32,
    /// Aspiration amplitude into the cascade.
    ah: f32,
    /// Frication amplitude (parallel branch), its center and bandwidth.
    af: f32,
    ff: f32,
    bf: f32,
}

#[derive(Debug, Clone, Copy)]
struct Seg {
    dur: f32,
    p: Params,
    /// Index of the mora (for the pitch), or None for silence.
    mora: Option<usize>,
}

const VOWEL_B: [f32; 4] = [70.0, 90.0, 140.0, 220.0];

fn vowel_formants(v: char) -> [f32; 4] {
    match v {
        'a' => [780.0, 1250.0, 2600.0, 3500.0],
        'i' => [300.0, 2250.0, 2950.0, 3650.0],
        'u' => [340.0, 1400.0, 2350.0, 3400.0],
        'e' => [480.0, 1900.0, 2550.0, 3500.0],
        'o' => [480.0, 850.0, 2600.0, 3400.0],
        // ん: nasal murmur
        _ => [260.0, 1150.0, 2350.0, 3400.0],
    }
}

const LABIAL: [f32; 4] = [250.0, 850.0, 2200.0, 3300.0];
const ALVEOLAR: [f32; 4] = [250.0, 1700.0, 2600.0, 3400.0];
const PALATAL: [f32; 4] = [260.0, 2200.0, 2950.0, 3600.0];

/// Velar locus: F2 and F3 come together ("velar pinch"), higher before
/// front vowels.
fn velar(next: [f32; 4]) -> [f32; 4] {
    let f2 = (next[1] * 1.05 + 250.0).clamp(1300.0, 2400.0);
    [250.0, f2, f2 + 350.0, next[3]]
}

fn params(f: [f32; 4]) -> Params {
    Params {
        f,
        b: VOWEL_B,
        ..Params::default()
    }
}

fn closure(dur: f32, voiced: bool, locus: [f32; 4]) -> (f32, Params) {
    let mut p = params(locus);
    if voiced {
        // Voice bar: low first formant, damped upper formants.
        p.f[0] = 180.0;
        p.b = [100.0, 1000.0, 1000.0, 1000.0];
        p.av = 0.12;
    }
    (dur, p)
}

/// Release burst. Narrow noise bands carry little energy, so bursts are
/// driven harder than sustained frication.
fn burst(dur: f32, locus: [f32; 4], ff: f32, bf: f32, af: f32) -> (f32, Params) {
    (
        dur,
        Params {
            af: af * 2.5,
            ff,
            bf,
            ..params(locus)
        },
    )
}

fn aspiration(dur: f32, f: [f32; 4], ah: f32) -> (f32, Params) {
    (dur, Params { ah, ..params(f) })
}

fn frication(dur: f32, locus: [f32; 4], ff: f32, bf: f32, af: f32, av: f32) -> (f32, Params) {
    (
        dur,
        Params {
            af,
            ff,
            bf,
            av,
            ..params(locus)
        },
    )
}

fn nasal(dur: f32, locus: [f32; 4]) -> (f32, Params) {
    (
        dur,
        Params {
            f: [250.0, locus[1], locus[2], locus[3]],
            b: [80.0, 400.0, 600.0, 600.0],
            av: 0.5,
            ..Params::default()
        },
    )
}

fn glide(dur: f32, f: [f32; 4], av: f32) -> (f32, Params) {
    (dur, Params { av, ..params(f) })
}

/// The segments of consonant `c` before a vowel with formants `next`.
fn consonant(c: &str, next: [f32; 4]) -> Vec<(f32, Params)> {
    // Palatalized consonants: the plain one at a palatal locus, then a glide.
    if c.len() > 1 && c.ends_with('y') {
        let base = &c[..c.len() - 1];
        let mut segs = match base {
            "h" => vec![frication(0.06, PALATAL, 3800.0, 1500.0, 0.45, 0.0)],
            "n" => vec![nasal(0.05, PALATAL)],
            _ => consonant(base, PALATAL),
        };
        segs.push(glide(0.035, PALATAL, 0.85));
        return segs;
    }
    // しゃ しゅ しょ じゃ...: a palatal on-glide into the vowel (ちゃ reads
    // better without one).
    if matches!(c, "sh" | "j") && next[1] < 2000.0 {
        let mut segs = consonant(c, PALATAL);
        segs.push(glide(0.03, PALATAL, 0.85));
        return segs;
    }
    match c {
        "k" => vec![
            closure(0.045, false, velar(next)),
            burst(0.02, velar(next), velar(next)[1], 600.0, 1.0),
            aspiration(0.035, next, 0.35),
        ],
        "g" => vec![
            closure(0.04, true, velar(next)),
            burst(0.015, velar(next), velar(next)[1], 600.0, 0.8),
        ],
        "t" => vec![
            closure(0.04, false, ALVEOLAR),
            burst(0.007, ALVEOLAR, 4200.0, 1600.0, 0.6),
            aspiration(0.02, next, 0.3),
        ],
        "d" => vec![
            closure(0.04, true, ALVEOLAR),
            burst(0.01, ALVEOLAR, 4000.0, 1600.0, 0.7),
        ],
        "p" => vec![
            closure(0.05, false, LABIAL),
            burst(0.007, LABIAL, 1100.0, 2000.0, 0.45),
            aspiration(0.02, next, 0.3),
        ],
        "b" => vec![
            closure(0.04, true, LABIAL),
            burst(0.01, LABIAL, 1100.0, 2000.0, 0.6),
        ],
        "s" => vec![frication(0.085, ALVEOLAR, 5800.0, 1800.0, 0.8, 0.0)],
        "sh" => vec![frication(0.1, PALATAL, 3300.0, 2200.0, 1.0, 0.0)],
        "z" => vec![
            closure(0.03, true, ALVEOLAR),
            frication(0.06, ALVEOLAR, 5500.0, 1800.0, 0.6, 0.2),
        ],
        "j" => vec![
            closure(0.03, true, PALATAL),
            frication(0.065, PALATAL, 3300.0, 2200.0, 1.0, 0.2),
        ],
        "ts" => vec![
            closure(0.04, false, ALVEOLAR),
            frication(0.055, ALVEOLAR, 5800.0, 1800.0, 0.75, 0.0),
        ],
        "ch" => vec![
            closure(0.04, false, PALATAL),
            frication(0.07, PALATAL, 3300.0, 2200.0, 1.0, 0.0),
        ],
        "h" => vec![aspiration(0.06, next, 0.5)],
        "f" => vec![
            frication(0.06, LABIAL, 1500.0, 3000.0, 0.2, 0.0),
            aspiration(0.02, next, 0.3),
        ],
        "v" => vec![frication(0.05, LABIAL, 1500.0, 3000.0, 0.15, 0.6)],
        "n" => vec![nasal(0.07, ALVEOLAR)],
        "m" => vec![nasal(0.065, LABIAL)],
        // Flap: a short dip in amplitude with lowered F3.
        "r" => vec![(
            0.02,
            Params {
                f: [300.0, 1600.0, 2500.0, 3400.0],
                b: [90.0, 200.0, 300.0, 400.0],
                av: 0.25,
                ..Params::default()
            },
        )],
        "y" => vec![glide(0.045, PALATAL, 0.8)],
        "w" => vec![glide(0.045, [320.0, 750.0, 2400.0, 3300.0], 0.8)],
        _ => vec![closure(0.03, false, next)],
    }
}

const PAUSE_S: f32 = 0.22;
const LEAD_S: f32 = 0.04;
const TAIL_S: f32 = 0.1;

/// Phonetic segments for the phrases, with the moras' accent levels.
fn segments(phrases: &[Phrase], speed: f32) -> Vec<Seg> {
    let speed = speed.clamp(0.5, 3.0);
    let mut segs = vec![Seg {
        dur: LEAD_S,
        p: Params::default(),
        mora: None,
    }];
    let mut mora_idx = 0;
    for (pi, phrase) in phrases.iter().enumerate() {
        let last_phrase = pi + 1 == phrases.len();
        for (mi, m) in phrase.moras.iter().enumerate() {
            let final_mora = mi + 1 == phrase.moras.len() && (phrase.pause || last_phrase);
            let lengthen = if final_mora { 1.25 } else { 1.0 };
            let vc = m.vowel.chars().next().unwrap_or('a');
            let devoiced = vc.is_ascii_uppercase();
            let vf = vowel_formants(vc.to_ascii_lowercase());
            let mut cons_dur = 0.0;
            if let Some(c) = &m.consonant {
                for (dur, p) in consonant(c, vf) {
                    cons_dur += dur;
                    segs.push(Seg {
                        dur: dur / speed,
                        p,
                        mora: Some(mora_idx),
                    });
                }
            }
            let (dur, p) = match m.vowel.as_str() {
                "cl" => (0.09, Params::default()),
                "N" => (
                    0.1,
                    Params {
                        b: [90.0, 250.0, 350.0, 400.0],
                        av: 0.5,
                        ..params(vf)
                    },
                ),
                _ if devoiced => (
                    0.05,
                    Params {
                        ah: 0.3,
                        ..params(vf)
                    },
                ),
                _ => (
                    (0.135 - 0.6 * cons_dur).max(0.06),
                    Params {
                        av: 1.0,
                        ..params(vf)
                    },
                ),
            };
            segs.push(Seg {
                dur: dur * lengthen / speed,
                p,
                mora: Some(mora_idx),
            });
            mora_idx += 1;
        }
        if phrase.pause && !last_phrase {
            segs.push(Seg {
                dur: PAUSE_S / speed,
                p: Params::default(),
                mora: None,
            });
        }
    }
    segs.push(Seg {
        dur: TAIL_S,
        p: Params::default(),
        mora: None,
    });
    segs
}

/// Pitch of every mora in semitones above the voice's base F0.
fn mora_pitches(phrases: &[Phrase], range: f32) -> Vec<f32> {
    let mut out = Vec::new();
    let mut in_group = 0usize;
    for (pi, phrase) in phrases.iter().enumerate() {
        let n = phrase.moras.len();
        let decl = -(in_group as f32).min(4.0) * 0.8;
        for i in 0..n {
            let high = match phrase.accent {
                1 => i == 0,
                0 => i > 0,
                a => i > 0 && i < a,
            };
            let mut st = if high {
                range
            } else if i == 0 {
                range * 0.3
            } else {
                0.0
            };
            st += decl - 0.12 * i as f32;
            if pi + 1 == phrases.len() && i + 1 == n {
                st += if phrase.question {
                    range * 1.6 + 2.0
                } else {
                    -1.0
                };
            }
            out.push(st);
        }
        in_group = if phrase.pause { 0 } else { in_group + 1 };
    }
    out
}

// ---------------------------------------------------------------------
// Signal generation
// ---------------------------------------------------------------------

/// Two-pole resonator with unity gain at DC (Klatt).
#[derive(Default, Clone, Copy)]
struct Resonator {
    a: f32,
    b: f32,
    c: f32,
    y1: f32,
    y2: f32,
}

impl Resonator {
    fn set(&mut self, f: f32, bw: f32) {
        let t = 1.0 / RATE as f32;
        let f = f.min(RATE as f32 * 0.45);
        self.c = -(-2.0 * std::f32::consts::PI * bw * t).exp();
        self.b = 2.0
            * (-std::f32::consts::PI * bw * t).exp()
            * (2.0 * std::f32::consts::PI * f * t).cos();
        self.a = 1.0 - self.b - self.c;
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.a * x + self.b * self.y1 + self.c * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Band-pass biquad with 0 dB peak gain (for the frication branch).
#[derive(Default, Clone, Copy)]
struct BandPass {
    b0: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl BandPass {
    fn set(&mut self, f: f32, bw: f32) {
        let f = f.min(RATE as f32 * 0.45);
        let w = 2.0 * std::f32::consts::PI * f / RATE as f32;
        let q = (f / bw.max(1.0)).max(0.3);
        let alpha = w.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = alpha / a0;
        self.a1 = -2.0 * w.cos() / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x - self.b0 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// xorshift noise in -1..1.
struct Noise(u32);

impl Noise {
    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

/// Zero-phase one-pole smoothing with time constant `tau` frames.
fn smooth(xs: &mut [f32], tau: f32) {
    let k = (-1.0 / tau).exp();
    for i in 1..xs.len() {
        xs[i] = xs[i] * (1.0 - k) + xs[i - 1] * k;
    }
    for i in (0..xs.len().saturating_sub(1)).rev() {
        xs[i] = xs[i] * (1.0 - k) + xs[i + 1] * k;
    }
}

/// Per-frame parameter tracks.
struct Tracks {
    f: [Vec<f32>; 4],
    b: [Vec<f32>; 4],
    av: Vec<f32>,
    ah: Vec<f32>,
    af: Vec<f32>,
    ff: Vec<f32>,
    bf: Vec<f32>,
    f0: Vec<f32>,
}

fn tracks(segs: &[Seg], pitches: &[f32], v: &Voice, f0_base: f32) -> Tracks {
    let mut t = Tracks {
        f: Default::default(),
        b: Default::default(),
        av: Vec::new(),
        ah: Vec::new(),
        af: Vec::new(),
        ff: Vec::new(),
        bf: Vec::new(),
        f0: Vec::new(),
    };
    let mut last_st = pitches.first().copied().unwrap_or(0.0);
    // Carry the previous formants through silences so they don't glide
    // from zero.
    let mut last_f = vowel_formants('a');
    for s in segs {
        let n = ((s.dur / FRAME_S).round() as usize).max(1);
        let st = s
            .mora
            .and_then(|m| pitches.get(m).copied())
            .unwrap_or(last_st);
        last_st = st;
        let silent = s.p.av == 0.0 && s.p.ah == 0.0 && s.p.af == 0.0 && s.p.f[0] == 0.0;
        let f = if silent { last_f } else { s.p.f };
        let b = if silent { VOWEL_B } else { s.p.b };
        last_f = f;
        for _ in 0..n {
            for k in 0..4 {
                // The upper formants scale less (F4 is mostly fixed).
                let scale = if k == 3 {
                    1.0 + (v.formant_scale - 1.0) * 0.5
                } else {
                    v.formant_scale
                };
                t.f[k].push(f[k] * scale);
                t.b[k].push(b[k] * v.formant_scale.sqrt());
            }
            t.av.push(s.p.av);
            t.ah.push(s.p.ah);
            t.af.push(s.p.af);
            let fscale = 1.0 + (v.formant_scale - 1.0) * 0.5;
            let ff = if s.p.ff > 0.0 {
                s.p.ff * fscale
            } else {
                4000.0
            };
            // Keep the frication inside the band so that s and sh survive.
            t.ff.push(v.band_hz.map_or(ff, |b| ff.min(b * 0.85)));
            t.bf.push(if s.p.bf > 0.0 { s.p.bf } else { 2000.0 });
            t.f0.push(f0_base * 2f32.powf(st / 12.0));
        }
    }
    for k in 0..4 {
        smooth(&mut t.f[k], 12.0);
        smooth(&mut t.b[k], 4.0);
    }
    smooth(&mut t.av, 4.0);
    smooth(&mut t.ah, 3.0);
    smooth(&mut t.af, 2.0);
    smooth(&mut t.ff, 3.0);
    smooth(&mut t.bf, 3.0);
    smooth(&mut t.f0, 30.0);
    t
}

/// Renders the tracks to samples at `RATE`.
fn render(t: &Tracks, v: &Voice) -> Vec<f32> {
    let frames = t.av.len();
    let mut out = Vec::with_capacity(frames * FRAME);
    let mut cascade = [Resonator::default(); 4];
    let mut fric = [BandPass::default(); 2];
    let mut noise = Noise(0x9e37_79b9);
    let mut phase = 0.0f32;
    let mut prev_flow = 0.0f32;
    let mut period_f0 = t.f0.first().copied().unwrap_or(150.0);
    let mut tilt_y = 0.0f32;
    let mut hp = (0.0f32, 0.0f32);
    for i in 0..frames {
        for (k, r) in cascade.iter_mut().enumerate() {
            r.set(t.f[k][i], t.b[k][i]);
        }
        fric[0].set(t.ff[i], t.bf[i]);
        fric[1].set(t.ff[i], t.bf[i]);
        // Interpolate amplitudes within the frame to avoid zipper noise.
        let next = (i + 1).min(frames - 1);
        for j in 0..FRAME {
            let x = j as f32 / FRAME as f32;
            let lerp = |a: &Vec<f32>| a[i] + (a[next] - a[i]) * x;
            let (av, ah, af) = (lerp(&t.av), lerp(&t.ah), lerp(&t.af));
            let f0 = lerp(&t.f0);

            phase += period_f0 / RATE as f32;
            if phase >= 1.0 {
                phase -= 1.0;
                period_f0 = f0 * (1.0 + v.jitter * noise.next());
            }
            let src = match v.source {
                Source::Glottal => {
                    let (tp, te) = (0.4, 0.62);
                    let flow = if phase < tp {
                        0.5 * (1.0 - (std::f32::consts::PI * phase / tp).cos())
                    } else if phase < te {
                        (std::f32::consts::FRAC_PI_2 * (phase - tp) / (te - tp)).cos()
                    } else {
                        0.0
                    };
                    let d = (flow - prev_flow) / (7.85 * period_f0 / RATE as f32);
                    prev_flow = flow;
                    d
                }
                Source::Buzz => 1.0 - 2.0 * phase,
            };
            tilt_y = src * (1.0 - v.tilt) + tilt_y * v.tilt;
            let open = if phase < 0.62 { 1.0 } else { 0.3 };
            let n = noise.next();
            let excitation = av * (tilt_y + v.breath * open * n) + ah * n * 0.6;
            let mut y = excitation;
            for r in &mut cascade {
                y = r.process(y);
            }
            let fn_ = noise.next();
            let band = fric[0].process(fn_);
            let f = fric[1].process(band) * af * v.fric_gain;
            let s = y * 0.12 + f;
            // DC blocker.
            let o = s - hp.0 + 0.995 * hp.1;
            hp = (s, o);
            out.push(o);
        }
    }
    out
}

/// Synthesizes `phrases` with `voice` and returns samples at `RATE`.
pub fn synthesize_phrases(phrases: &[Phrase], voice_name: &str, params: &VoiceParams) -> Vec<f32> {
    if phrases.iter().all(|p| p.moras.is_empty()) {
        return Vec::new();
    }
    let v = voice(voice_name);
    let segs = segments(phrases, params.speed_scale as f32 * v.tempo);
    let pitches = mora_pitches(phrases, v.range_st * params.intonation_scale as f32);
    // pitch_scale (-0.15..0.15 in VOICEVOX) as up to ±6 semitones.
    let f0_base = v.f0 * 2f32.powf(params.pitch_scale as f32 * 40.0 / 12.0);
    let t = tracks(&segs, &pitches, &v, f0_base);
    let mut out = render(&t, &v);
    if let Some(band) = v.band_hz {
        let mut lp1 = dsp::Biquad::lowpass(RATE as f32, band, 0.541);
        let mut lp2 = dsp::Biquad::lowpass(RATE as f32, band, 1.307);
        out.iter_mut()
            .for_each(|s| *s = lp2.process(lp1.process(*s)));
    }
    let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak > 0.0 {
        let gain = 0.8 / peak * params.volume_scale as f32;
        out.iter_mut()
            .for_each(|s| *s = (*s * gain).clamp(-1.0, 1.0));
    }
    out
}

/// Synthesizes kanji-kana `text` with the configured voice and returns
/// mono samples at `sample_rate`.
pub fn synthesize(cfg: &Config, text: &str, sample_rate: u32) -> Result<Vec<f32>> {
    let phrases = phrases_from_json(&crate::engines::analyze(cfg, text)?)?;
    let samples = synthesize_phrases(&phrases, &cfg.formant.voice, &cfg.voice);
    Ok(dsp::resample(&samples, RATE, sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mora(c: Option<&str>, v: &str) -> Mora {
        Mora {
            consonant: c.map(String::from),
            vowel: v.into(),
        }
    }

    fn konnichiwa() -> Vec<Phrase> {
        vec![Phrase {
            moras: vec![
                mora(Some("k"), "o"),
                mora(None, "N"),
                mora(Some("n"), "i"),
                mora(Some("ch"), "i"),
                mora(Some("w"), "a"),
            ],
            accent: 0,
            pause: false,
            question: false,
        }]
    }

    #[test]
    fn parses_open_jtalk_phrases() {
        let json: Value = serde_json::from_str(
            r#"[{"moras":[{"text":"ハ","consonant":"h","consonant_length":0.0,"vowel":"a","vowel_length":0.0,"pitch":0.0},
                          {"text":"イ","consonant":null,"consonant_length":null,"vowel":"i","vowel_length":0.0,"pitch":0.0}],
                 "accent":1,"pause_mora":{"text":"、","consonant":null,"consonant_length":null,"vowel":"pau","vowel_length":0.0,"pitch":0.0},
                 "is_interrogative":false}]"#,
        )
        .unwrap();
        let p = phrases_from_json(&json).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].accent, 1);
        assert!(p[0].pause);
        assert_eq!(p[0].moras[0], mora(Some("h"), "a"));
        assert_eq!(p[0].moras[1], mora(None, "i"));
    }

    #[test]
    fn accent_patterns() {
        let phrase = |accent| Phrase {
            moras: vec![mora(None, "a"); 4],
            accent,
            pause: true,
            question: false,
        };
        let high = |p: &[f32]| p.iter().map(|&s| s > 2.0).collect::<Vec<_>>();
        // Flat: low then high (the final lowering keeps the last mora above 2).
        assert_eq!(
            high(&mora_pitches(&[phrase(0), phrase(0)], 5.0)[..4]),
            [false, true, true, true]
        );
        assert_eq!(
            high(&mora_pitches(&[phrase(1), phrase(0)], 5.0)[..4]),
            [true, false, false, false]
        );
        assert_eq!(
            high(&mora_pitches(&[phrase(3), phrase(0)], 5.0)[..4]),
            [false, true, true, false]
        );
    }

    #[test]
    fn question_rises() {
        let mut p = konnichiwa();
        let flat = mora_pitches(&p, 5.0);
        p[0].question = true;
        let q = mora_pitches(&p, 5.0);
        assert!(q[4] > flat[4] + 5.0);
    }

    #[test]
    fn renders_audible_speech_of_plausible_length() {
        let out = synthesize_phrases(&konnichiwa(), "f1", &VoiceParams::default());
        let secs = out.len() as f32 / RATE as f32;
        assert!((0.5..1.2).contains(&secs), "{secs}");
        assert!(out.iter().all(|s| s.is_finite()));
        let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((0.5..=1.0).contains(&peak), "{peak}");
        // Faster speech is shorter.
        let fast = synthesize_phrases(
            &konnichiwa(),
            "f1",
            &VoiceParams {
                speed_scale: 2.0,
                ..VoiceParams::default()
            },
        );
        assert!(fast.len() < out.len() * 2 / 3);
    }

    #[test]
    fn every_voice_renders() {
        for (v, _) in VOICES {
            let out = synthesize_phrases(&konnichiwa(), v, &VoiceParams::default());
            assert!(out.iter().all(|s| s.is_finite()), "{v}");
        }
        assert!(synthesize_phrases(&[], "f1", &VoiceParams::default()).is_empty());
    }
}
