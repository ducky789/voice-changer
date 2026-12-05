mod app;
mod audio;
mod config;
mod dsp;
mod engines;
mod foreign_tts;
mod formant;
mod irodori;
mod listen;
mod monitor;
mod translate;
mod ui;
mod vvcore;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use ratatui::crossterm::event::{
    self, DisableFocusChange, EnableFocusChange, Event, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};

use crate::app::App;
use crate::config::Config;

/// TUI voice changer: speech recognition (whisper.cpp) -> VOICEVOX re-synthesis.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    /// Print input and output devices and exit.
    #[arg(long)]
    list_devices: bool,
    /// Input device name (overrides the config file).
    #[arg(long)]
    input: Option<String>,
    /// Output device name (overrides the config file).
    #[arg(long)]
    output: Option<String>,
    /// whisper model name (e.g. kotoba-whisper-v2.0-q5_0, small) or .bin path.
    #[arg(long)]
    whisper_model: Option<String>,
    /// VOICEVOX style id.
    #[arg(long)]
    style: Option<u32>,
    /// Start converting immediately.
    #[arg(long)]
    start: bool,
    /// VOICEVOX CORE directory.
    #[arg(long)]
    voicevox_core: Option<PathBuf>,
    /// Open JTalk dictionary directory.
    #[arg(long)]
    open_jtalk_dict: Option<PathBuf>,
    /// Synthesize TEXT with the configured voice and exit (no TUI).
    #[arg(long, value_name = "TEXT")]
    say: Option<String>,
    /// With --say: the engine to speak with (default: tts_engine).
    #[arg(long, value_enum, value_name = "ENGINE")]
    tts_engine: Option<config::TtsEngine>,
    /// With --say: write the result to a WAV file.
    #[arg(long, value_name = "PATH")]
    wav: Option<PathBuf>,
    /// Synthesize English TEXT with the foreign-language voice (Kokoro)
    /// and exit (no TUI). Use --wav to save it.
    #[arg(long, value_name = "TEXT", conflicts_with = "say")]
    say_en: Option<String>,
    /// Transcribe a WAV file with whisper and exit (no TUI).
    #[arg(long, value_name = "WAV", conflicts_with = "say")]
    transcribe: Option<PathBuf>,
    /// Translate TEXT with the local LLM and exit (no TUI).
    #[arg(long, value_name = "TEXT", conflicts_with_all = ["say", "transcribe"])]
    translate: Option<String>,
    /// With --translate: source language (default: the configured language).
    #[arg(long, value_name = "LANG", requires = "translate")]
    from: Option<String>,
    /// With --translate: target language (default: translate.target).
    #[arg(long, value_name = "LANG", requires = "translate")]
    to: Option<String>,
    /// Translate every line of FILE (`from<TAB>to<TAB>text`) and print
    /// `ms<TAB>from<TAB>to<TAB>text<TAB>translation` per line (no TUI).
    #[arg(long, value_name = "FILE", conflicts_with_all = ["say", "transcribe", "translate"])]
    translate_bench: Option<PathBuf>,
    /// Synthesize every line of FILE with VOICEVOX and the built-in
    /// formant synthesizer and compare their speed (no TUI).
    #[arg(long, value_name = "FILE", conflicts_with_all = ["say", "transcribe", "translate"])]
    tts_bench: Option<PathBuf>,
    /// Translation model name or .gguf path.
    #[arg(long, value_name = "NAME|PATH")]
    translate_model: Option<String>,
    /// Config file path.
    #[arg(long)]
    config: Option<PathBuf>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.list_devices {
        println!("Input devices (id, name):");
        for d in audio::input_devices() {
            println!("  {:<40} {}", d.id, d.label);
        }
        println!("Output devices (id, name):");
        for d in audio::output_devices() {
            println!("  {:<40} {}", d.id, d.label);
        }
        return Ok(());
    }

    let config_path = cli.config.clone().unwrap_or_else(Config::default_path);
    let mut config = Config::load(&config_path)?;
    if cli.input.is_some() {
        config.input_device = cli.input;
    }
    if cli.output.is_some() {
        config.output_device = cli.output;
    }
    if let Some(m) = cli.whisper_model {
        config.whisper_model = m;
    }
    if let Some(id) = cli.style {
        config.style_id = id;
    }
    if cli.voicevox_core.is_some() {
        config.voicevox_core_dir = cli.voicevox_core;
    }
    if cli.open_jtalk_dict.is_some() {
        config.open_jtalk_dict = cli.open_jtalk_dict;
    }
    if let Some(e) = cli.tts_engine {
        config.tts_engine = e;
    }
    if let Some(m) = cli.translate_model {
        config.translate.model = m;
    }

    // Route whisper.cpp / ggml logging away from the terminal.
    whisper_rs::install_logging_hooks();

    if let Some(text) = cli.say {
        return say(&config, &text, cli.wav.as_deref());
    }
    if let Some(text) = cli.say_en {
        return say_en(&config, &text, cli.wav.as_deref());
    }
    if let Some(path) = cli.transcribe {
        return transcribe(&config, &path);
    }
    if let Some(text) = cli.translate {
        let from = cli.from.unwrap_or_else(|| config.language.clone());
        let to = cli.to.unwrap_or_else(|| config.translate.target.clone());
        return translate_cli(&config, &text, &from, &to);
    }

    if let Some(path) = cli.tts_bench {
        return tts_bench(&config, &path);
    }
    if let Some(path) = cli.translate_bench {
        return translate_bench(&config, &path);
    }

    silence_alsa_errors();
    // Libraries (VOICEVOX CORE, ALSA) print to stderr, which would corrupt
    // the TUI: send it to a log file while the TUI is up.
    let log_path = log_path();
    let saved_stderr = redirect_stderr(&log_path);

    let mut app = App::new(config, config_path);
    if cli.start {
        app.start();
    }

    let mut terminal = ratatui::init();
    // Key releases (kitty keyboard protocol) for push-to-talk, and focus
    // changes so that a release missed in another window does not keep
    // the microphone open.
    let enhanced = matches!(
        ratatui::crossterm::terminal::supports_keyboard_enhancement(),
        Ok(true)
    );
    let _ = ratatui::crossterm::execute!(std::io::stdout(), EnableFocusChange);
    if enhanced {
        let _ = ratatui::crossterm::execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        );
    }
    app.set_key_releases(enhanced);
    let restore_keys = move || {
        if enhanced {
            let _ = ratatui::crossterm::execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
        }
        let _ = ratatui::crossterm::execute!(std::io::stdout(), DisableFocusChange);
    };
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_keys();
        ratatui::restore();
        if let Some(fd) = saved_stderr {
            restore_stderr(fd);
        }
        default_hook(info);
    }));
    let result = run(&mut terminal, &mut app);
    restore_keys();
    ratatui::restore();
    if let Some(fd) = saved_stderr {
        restore_stderr(fd);
    }

    app.stop();
    if let Err(e) = app.config().save(&app.config_path) {
        eprintln!("failed to save config: {e:#}");
    }
    result
}

/// Non-interactive synthesis for testing a backend.
fn say(config: &Config, text: &str, wav: Option<&std::path::Path>) -> Result<()> {
    const RATE: u32 = 24000;
    if config.tts_engine != config::TtsEngine::Voicevox {
        return say_rule_based(config, text, wav);
    }
    let started = std::time::Instant::now();
    let styles = engines::styles(config)?;
    let label = styles
        .iter()
        .find(|s| s.id == config.style_id)
        .map(|s| s.label())
        .unwrap_or_else(|| format!("style {}", config.style_id));
    eprintln!(
        "{}: {} voices, init {:.2?}",
        engines::voicevox_label(config),
        styles.len(),
        started.elapsed()
    );
    // Warm up (the first synthesis of a voice loads it), then synthesize
    // in pieces as the TUI does.
    engines::synthesize(config, "あ", config.style_id, RATE)?;
    let started = std::time::Instant::now();
    let mut samples = Vec::new();
    let mut first = None;
    engines::synthesize_chunks(config, text, config.style_id, RATE, &mut |chunk| {
        first.get_or_insert(started.elapsed());
        samples.extend(chunk);
        true
    })?;
    eprintln!(
        "{label}: {:.2}s of audio in {:.2?} (first piece after {:.2?})",
        samples.len() as f32 / RATE as f32,
        started.elapsed(),
        first.unwrap_or_default()
    );
    if let Some(path) = wav {
        std::fs::write(path, dsp::encode_wav_i16(&samples, RATE)?)?;
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

/// `--say` with the built-in formant synthesizer or Irodori-TTS.
fn say_rule_based(config: &Config, text: &str, wav: Option<&std::path::Path>) -> Result<()> {
    const RATE: u32 = 24000;
    let synth = |t: &str| match config.tts_engine {
        config::TtsEngine::Irodori => irodori::synthesize(config, t, RATE),
        _ => formant::synthesize(config, t, RATE),
    };
    let started = std::time::Instant::now();
    if config.tts_engine == config::TtsEngine::Irodori {
        irodori::irodori(config, &|msg| eprintln!("{msg}"))?;
    }
    synth("あ")?;
    eprintln!(
        "{:?}: ready in {:.2?}",
        config.tts_engine,
        started.elapsed()
    );
    let started = std::time::Instant::now();
    let mut first = None;
    let samples = if config.tts_engine == config::TtsEngine::Irodori {
        // In sentences, as the TUI does.
        let mut samples = Vec::new();
        irodori::synthesize_chunks(config, text, RATE, &mut |chunk| {
            first.get_or_insert(started.elapsed());
            samples.extend(chunk);
            true
        })?;
        samples
    } else {
        synth(text)?
    };
    eprintln!(
        "{:.2}s of audio in {:.2?} (first piece after {:.2?})",
        samples.len() as f32 / RATE as f32,
        started.elapsed(),
        first.unwrap_or_else(|| started.elapsed())
    );
    if let Some(path) = wav {
        std::fs::write(path, dsp::encode_wav_i16(&samples, RATE)?)?;
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

/// Non-interactive foreign-language synthesis for testing Kokoro.
fn say_en(config: &Config, text: &str, wav: Option<&std::path::Path>) -> Result<()> {
    const RATE: u32 = 24000;
    let started = std::time::Instant::now();
    let k = foreign_tts::kokoro(config)?;
    eprintln!("{}: ready in {:.2?}", k.label(), started.elapsed());
    let voice = foreign_tts::speaker_label(config);
    let started = std::time::Instant::now();
    let samples = foreign_tts::synthesize(config, text, RATE)?;
    eprintln!(
        "{voice}: {:.2}s of audio in {:.2?}",
        samples.len() as f32 / RATE as f32,
        started.elapsed()
    );
    if let Some(path) = wav {
        std::fs::write(path, dsp::encode_wav_i16(&samples, RATE)?)?;
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

/// Non-interactive recognition for testing whisper.
fn transcribe(config: &Config, path: &std::path::Path) -> Result<()> {
    let (samples, rate) = dsp::decode_wav_mono(&std::fs::read(path)?)?;
    let samples = dsp::resample(&samples, rate, engines::WHISPER_SAMPLE_RATE);
    if config.vad.ai_check {
        let speech = engines::speech_seconds(&samples, &|msg| eprintln!("{msg}"))?;
        eprintln!("Silero VAD: {speech:.2}s of speech");
        if speech < engines::MIN_SPEECH_S {
            eprintln!("no voice: vvc would not send this to whisper");
        }
    }
    let started = std::time::Instant::now();
    let whisper = engines::whisper(config, &|msg| eprintln!("{msg}"))?;
    eprintln!("{}: ready in {:.2?}", whisper.label(), started.elapsed());
    let started = std::time::Instant::now();
    let text = whisper.transcribe(
        &samples,
        &config.language,
        config.whisper_threads,
        config.whisper_short_window,
    )?;
    eprintln!(
        "{:.2}s of audio in {:.2?}",
        samples.len() as f32 / engines::WHISPER_SAMPLE_RATE as f32,
        started.elapsed()
    );
    println!("{text}");
    Ok(())
}

/// Non-interactive translation for testing the LLM.
fn translate_cli(config: &Config, text: &str, from: &str, to: &str) -> Result<()> {
    let started = std::time::Instant::now();
    let t = translate::translator(config, &|msg| eprintln!("{msg}"))?;
    eprintln!("{}: ready in {:.2?}", t.label(), started.elapsed());
    let started = std::time::Instant::now();
    let out = t.translate(text, from, to)?;
    eprintln!("{from} -> {to} in {:.2?}", started.elapsed());
    println!("{out}");
    Ok(())
}

fn tts_bench(config: &Config, path: &std::path::Path) -> Result<()> {
    const RATE: u32 = 24000;
    let lines: Vec<String> = std::fs::read_to_string(path)?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    let secs = |d: Duration| d.as_secs_f64();
    // Warm up both (library loading, voice models, dictionary).
    engines::synthesize(config, "あ", config.style_id, RATE)?;
    formant::synthesize(config, "あ", RATE)?;
    println!("text\tvv_first_s\tvv_total_s\tvv_audio_s\tfm_total_s\tfm_audio_s");
    for text in &lines {
        let started = std::time::Instant::now();
        let mut first = None;
        let mut n = 0usize;
        engines::synthesize_chunks(config, text, config.style_id, RATE, &mut |c| {
            first.get_or_insert(started.elapsed());
            n += c.len();
            true
        })?;
        let vv_total = started.elapsed();
        let started = std::time::Instant::now();
        let fm = formant::synthesize(config, text, RATE)?;
        let fm_total = started.elapsed();
        println!(
            "{text}\t{:.3}\t{:.3}\t{:.2}\t{:.4}\t{:.2}",
            secs(first.unwrap_or_default()),
            secs(vv_total),
            n as f64 / f64::from(RATE),
            secs(fm_total),
            fm.len() as f64 / f64::from(RATE),
        );
    }
    Ok(())
}

fn translate_bench(config: &Config, path: &std::path::Path) -> Result<()> {
    let lines = std::fs::read_to_string(path)?;
    let started = std::time::Instant::now();
    let t = translate::translator(config, &|msg| eprintln!("{msg}"))?;
    eprintln!("{}: ready in {:.2?}", t.label(), started.elapsed());
    let mut total = Duration::ZERO;
    let mut n = 0;
    for line in lines.lines().filter(|l| !l.trim().is_empty()) {
        let mut cols = line.splitn(3, '\t');
        let (Some(from), Some(to), Some(text)) = (cols.next(), cols.next(), cols.next()) else {
            anyhow::bail!("expected `from<TAB>to<TAB>text`: {line}");
        };
        let started = std::time::Instant::now();
        let out = t.translate(text, from, to)?;
        let took = started.elapsed();
        total += took;
        n += 1;
        println!(
            "{}\t{from}\t{to}\t{text}\t{}",
            took.as_millis(),
            out.replace(['\t', '\n'], " ")
        );
    }
    if n > 0 {
        eprintln!("{n} lines, mean {:.2?}", total / n);
    }
    Ok(())
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    while !app.quit {
        app.tick();
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(Duration::from_millis(33))? {
            match event::read()? {
                Event::Key(key) => app.on_key_event(key),
                Event::FocusLost => app.release_talk(),
                _ => {}
            }
        }
    }
    Ok(())
}

fn log_path() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("vvchanger")
        .join("vvchanger.log")
}

/// Points fd 2 at `path` and returns a duplicate of the original stderr.
fn redirect_stderr(path: &std::path::Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    std::fs::create_dir_all(path.parent()?).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    // SAFETY: plain fd operations on valid descriptors.
    unsafe {
        let saved = libc::dup(2);
        if saved < 0 {
            return None;
        }
        if libc::dup2(file.as_raw_fd(), 2) < 0 {
            libc::close(saved);
            return None;
        }
        Some(saved)
    }
}

fn restore_stderr(saved: i32) {
    // SAFETY: `saved` came from dup() in redirect_stderr.
    unsafe {
        libc::dup2(saved, 2);
    }
}

/// ALSA prints probe errors for unusable PCMs straight to stderr, which
/// corrupts the TUI. Install a no-op error handler.
fn silence_alsa_errors() {
    #[cfg(target_os = "linux")]
    unsafe {
        unsafe extern "C" {
            fn snd_lib_error_set_handler(handler: Option<unsafe extern "C" fn()>) -> i32;
        }
        unsafe extern "C" fn noop() {}
        snd_lib_error_set_handler(Some(noop));
    }
}
