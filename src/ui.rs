//! Rendering.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::app::{App, Focus, PARAMS};
use crate::audio::{DeviceEntry, Level};

const METER_MIN_DB: f32 = -70.0;

pub fn draw(f: &mut Frame, app: &App) {
    let show_subs = app.listener.is_some() || !app.subtitles.is_empty();
    let [header, body, meter, said, subs, logs, input, help] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(12),
        Constraint::Length(3),
        Constraint::Length(7),
        Constraint::Length(if show_subs { 10 } else { 0 }),
        Constraint::Length(6),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_header(f, app, header);

    let [menu, page] =
        Layout::horizontal([Constraint::Length(18), Constraint::Min(20)]).areas(body);
    draw_menu(f, app, menu);

    let (chosen_in, chosen_out, style_id) = {
        let c = app.config();
        (c.input_device.clone(), c.output_device.clone(), c.style_id)
    };
    match app.focus {
        Focus::Wave => draw_wave(f, app, page),
        Focus::Input => draw_devices(
            f,
            app,
            page,
            Focus::Input,
            &app.inputs,
            chosen_in.as_deref(),
        ),
        Focus::Output => draw_devices(
            f,
            app,
            page,
            Focus::Output,
            &app.outputs,
            chosen_out.as_deref(),
        ),
        Focus::Voice => draw_voices(f, app, page, style_id),
        Focus::Params => draw_params(f, app, page),
    }
    draw_meter(f, app, meter);
    draw_transcript(f, app, said);
    if show_subs {
        draw_subtitles(f, app, subs);
    }
    draw_logs(f, app, logs);
    draw_input(f, app, input);

    let keys = if app.editing {
        " Enter:読み上げ  Esc:入力終了"
    } else if app.in_menu {
        " Space:開始/停止 ↑↓:メニュー Enter/→:開く 1-5:ページ i:文字入力 t:翻訳 e:字幕 x:再生中止 m:ミュート ?:ヘルプ q:終了"
    } else if app.focus == Focus::Params {
        " Space:開始/停止 ↑↓:選択 ←→:調整 d:既定値 Esc/Tab:メニューへ i:文字入力 t:翻訳 e:字幕 ?:ヘルプ q:終了"
    } else {
        " Space:開始/停止 ↑↓:選択 Enter:決定 Esc/←:メニューへ i:文字入力 t:翻訳 e:字幕 ?:ヘルプ q:終了"
    };
    f.render_widget(Paragraph::new(keys).dark_gray(), help);

    if app.show_help {
        draw_help(f);
    }
}

fn block(title: &str, focused: bool) -> Block<'_> {
    let b = Block::bordered()
        .title(format!(" {title} "))
        .border_type(BorderType::Rounded);
    if focused {
        b.border_style(Style::new().cyan())
            .title_style(Style::new().cyan().bold())
    } else {
        b
    }
}

/// Engine status: `✓` ready, `✗` failed, `…` loading.
fn engine_owned(name: String, ok: Option<bool>) -> Span<'static> {
    match ok {
        Some(true) => Span::styled(format!(" {name} ✓ "), Style::new().green()),
        Some(false) => Span::styled(format!(" {name} ✗ "), Style::new().red().bold()),
        None => Span::styled(format!(" {name} … "), Style::new().dark_gray()),
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let state = if app.running() {
        Span::styled(" ● 変換中 ", Style::new().black().on_green().bold())
    } else {
        Span::styled(" ■ 停止中 ", Style::new().black().on_gray().bold())
    };
    let engine = |name: &'static str, ok: Option<bool>| engine_owned(name.into(), ok);
    let pending = app
        .meters
        .pending
        .load(std::sync::atomic::Ordering::Relaxed);
    let mut spans = vec![
        Span::styled(" vvc ", Style::new().bold()),
        state,
        engine("VOICEVOX", app.voicevox_ok),
        engine("whisper", app.whisper_ok),
    ];
    let (translating, target, foreign_voice) = {
        let c = app.config();
        (
            c.translate.enabled,
            c.translate.target.clone(),
            crate::foreign_tts::speaker_label(&c),
        )
    };
    if translating {
        spans.push(engine_owned(format!("翻訳→{target}"), app.translate_ok));
        spans.push(Span::raw(format!(" ボイス: {foreign_voice} ")));
    } else {
        spans.push(Span::raw(format!(" ボイス: {} ", app.style_label())));
    }
    if app.muted.load(std::sync::atomic::Ordering::Relaxed) {
        spans.push(Span::styled(" ミュート ", Style::new().black().on_yellow()));
    }
    if pending > 0 {
        spans.push(Span::styled(
            format!(" 処理中 {pending} "),
            Style::new().yellow(),
        ));
    }
    f.render_widget(Line::from(spans), area);
}

/// Whether the page `focus` has the keyboard.
fn page_focused(app: &App, focus: Focus) -> bool {
    app.focus == focus && !app.in_menu
}

fn draw_menu(f: &mut Frame, app: &App, area: Rect) {
    let items: Vec<ListItem> = Focus::ORDER
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let num = Span::styled(format!("{} ", i + 1), Style::new().dark_gray());
            ListItem::new(Line::from(vec![num, Span::raw(p.label())]))
        })
        .collect();
    let selected = Focus::ORDER.iter().position(|&p| p == app.focus);
    let style = if app.in_menu {
        highlight()
    } else {
        Style::new().cyan().bold()
    };
    let list = List::new(items)
        .block(block("メニュー", app.in_menu))
        .highlight_style(style)
        .highlight_symbol("▶");
    f.render_stateful_widget(
        list,
        area,
        &mut ListState::default().with_selected(selected),
    );
}

/// Maps an amplitude to -1..1 on a log scale, so that quiet speech is
/// still visible: `WAVE_FLOOR_DB` and below are 0, full scale is 1.
fn wave_scale(a: f32) -> f64 {
    let db = 20.0 * a.abs().max(1e-6).log10();
    let v = ((db - WAVE_FLOOR_DB) / -WAVE_FLOOR_DB).clamp(0.0, 1.0) as f64;
    v.copysign(a as f64)
}

const WAVE_FLOOR_DB: f32 = -60.0;

fn draw_wave(f: &mut Frame, app: &App, area: Rect) {
    let running = app.running();
    let frames: Vec<crate::audio::WaveFrame> = {
        let wave = app.meters.wave.lock().unwrap();
        // Two braille dots per column: one frame (20 ms) per dot.
        let n = (area.width.saturating_sub(2) as usize * 2).min(wave.len());
        wave.iter().skip(wave.len() - n).copied().collect()
    };
    let title = format!(
        "入力の波形(直近 {:.1} 秒、対数表示)",
        frames.len() as f32 * 0.02
    );
    if !running || frames.is_empty() {
        let text = if running {
            "マイクの音を待っています…"
        } else {
            "Space で変換を開始すると、マイクの波形がここに表示されます"
        };
        f.render_widget(
            Paragraph::new(text)
                .dark_gray()
                .block(block(&title, page_focused(app, Focus::Wave))),
            area,
        );
        return;
    }
    let [top, bottom] =
        Layout::vertical([Constraint::Percentage(62), Constraint::Percentage(38)]).areas(area);
    let n = frames.len() as f64;

    let waveform = Canvas::default()
        .block(block(&title, false))
        .marker(Marker::Braille)
        .x_bounds([0.0, n.max(1.0)])
        .y_bounds([-1.0, 1.0])
        .paint(|ctx| {
            for (i, w) in frames.iter().enumerate() {
                let color = if w.ignored {
                    Color::DarkGray
                } else if w.speech {
                    Color::Green
                } else {
                    Color::Gray
                };
                let x = i as f64;
                ctx.draw(&CanvasLine::new(
                    x,
                    wave_scale(w.min),
                    x,
                    wave_scale(w.max),
                    color,
                ));
            }
        });
    f.render_widget(waveform, top);

    let last = frames.last().unwrap();
    let level_title = format!(
        "音量 {:.0} dB / しきい値 {:.0} dB(緑: 発話中、灰: 読み上げ中は無視)",
        last.db, last.threshold
    );
    let level = Canvas::default()
        .block(block(&level_title, false))
        .marker(Marker::Braille)
        .x_bounds([0.0, n.max(1.0)])
        .y_bounds([METER_MIN_DB as f64, 0.0])
        .paint(|ctx| {
            for (i, pair) in frames.windows(2).enumerate() {
                let (a, b) = (pair[0], pair[1]);
                let x = i as f64;
                ctx.draw(&CanvasLine::new(
                    x,
                    a.threshold as f64,
                    x + 1.0,
                    b.threshold as f64,
                    Color::Yellow,
                ));
                let color = if b.speech { Color::Green } else { Color::Cyan };
                ctx.draw(&CanvasLine::new(
                    x,
                    a.db.max(METER_MIN_DB) as f64,
                    x + 1.0,
                    b.db.max(METER_MIN_DB) as f64,
                    color,
                ));
            }
        });
    f.render_widget(level, bottom);
}

fn list_state(selected: usize) -> ListState {
    ListState::default().with_selected(Some(selected))
}

fn highlight() -> Style {
    Style::new().add_modifier(Modifier::REVERSED)
}

fn draw_devices(
    f: &mut Frame,
    app: &App,
    area: Rect,
    focus: Focus,
    devices: &[DeviceEntry],
    chosen: Option<&str>,
) {
    let chosen_row = crate::app::device_row(devices, chosen);
    // The id comes first: ALSA exposes many devices with identical names.
    let mut rows = vec![(String::from("(既定のデバイス)"), String::new())];
    rows.extend(devices.iter().map(|d| {
        let short = d.id.split_once(':').map(|(_, id)| id).unwrap_or(&d.id);
        (short.to_string(), d.label.clone())
    }));
    let items: Vec<ListItem> = rows
        .into_iter()
        .enumerate()
        .map(|(i, (id, label))| {
            let mark = if i == chosen_row {
                Span::styled("✓ ", Style::new().green())
            } else {
                Span::raw("  ")
            };
            let label = if label.is_empty() {
                Span::raw("")
            } else {
                Span::styled(format!("  {label}"), Style::new().dark_gray())
            };
            ListItem::new(Line::from(vec![mark, Span::raw(id), label]))
        })
        .collect();
    let idx = match focus {
        Focus::Input => 0,
        _ => 1,
    };
    let list = List::new(items)
        .block(block(focus.label(), page_focused(app, focus)))
        .highlight_style(highlight())
        .highlight_symbol("▶");
    f.render_stateful_widget(list, area, &mut list_state(app.cursor[idx]));
}

fn draw_voices(f: &mut Frame, app: &App, area: Rect, style_id: u32) {
    let focused = page_focused(app, Focus::Voice);
    if app.styles.is_empty() {
        let text = match app.voicevox_ok {
            Some(false) => "VOICEVOX CORE を読み込めませんでした。ログを確認してください",
            _ => "VOICEVOX CORE を読み込んでいます…",
        };
        let msg = Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .dark_gray()
            .block(block("ボイス", focused));
        f.render_widget(msg, area);
        return;
    }
    let items: Vec<ListItem> = app
        .styles
        .iter()
        .map(|s| {
            let mark = if s.id == style_id {
                Span::styled("✓ ", Style::new().green())
            } else {
                Span::raw("  ")
            };
            ListItem::new(Line::from(vec![mark, Span::raw(s.label())]))
        })
        .collect();
    let list = List::new(items)
        .block(block("ボイス", focused))
        .highlight_style(highlight())
        .highlight_symbol("▶");
    f.render_stateful_widget(list, area, &mut list_state(app.cursor[2]));
}

fn draw_params(f: &mut Frame, app: &App, area: Rect) {
    let cfg = app.config().clone();
    let items: Vec<ListItem> = PARAMS
        .iter()
        .map(|p| {
            let v = (p.get)(&cfg);
            let pad = 12usize.saturating_sub(Line::raw(p.label).width());
            let label = format!("{}{}", p.label, " ".repeat(pad));
            let changed = (v - p.default).abs() > 1e-9;
            let value = Span::styled(
                format!("{:>9}", (p.fmt)(v)),
                if changed {
                    Style::new().yellow()
                } else {
                    Style::new()
                },
            );
            ListItem::new(Line::from(vec![Span::raw(label), value]))
        })
        .collect();
    let list = List::new(items)
        .block(block("設定", page_focused(app, Focus::Params)))
        .highlight_style(highlight())
        .highlight_symbol("▶");
    f.render_stateful_widget(list, area, &mut list_state(app.cursor[3]));
}

fn bar(db: f32, width: usize, threshold: Option<f32>) -> Vec<Span<'static>> {
    let pos =
        |d: f32| (((d - METER_MIN_DB) / -METER_MIN_DB).clamp(0.0, 1.0) * width as f32) as usize;
    let filled = pos(db);
    let marker = threshold.map(pos);
    (0..width)
        .map(|i| {
            if Some(i) == marker {
                return Span::styled("│", Style::new().white().bold());
            }
            if i < filled {
                let color = if i * 10 > width * 9 {
                    Color::Red
                } else if i * 10 > width * 7 {
                    Color::Yellow
                } else {
                    Color::Green
                };
                Span::styled("█", Style::new().fg(color))
            } else {
                Span::styled("░", Style::new().dark_gray())
            }
        })
        .collect()
}

fn draw_meter(f: &mut Frame, app: &App, area: Rect) {
    let vad = &app.config().vad;
    let live = app.meters.vad_threshold();
    let threshold = live.unwrap_or(vad.threshold_db as f32);
    let auto = vad.auto_threshold;
    let inner = block("レベル", false).inner(area);
    f.render_widget(block("レベル", false), area);
    let [mic, out] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(inner);

    let vad = app
        .meters
        .vad_active
        .load(std::sync::atomic::Ordering::Relaxed);
    let tail = if vad {
        Span::styled(" 発話中 ", Style::new().black().on_green())
    } else {
        Span::styled(" 待機 ", Style::new().dark_gray())
    };
    let w = (mic.width as usize)
        .saturating_sub(if auto { 42 } else { 22 })
        .max(4);
    let mut spans = vec![Span::raw("マイク ")];
    spans.extend(bar(app.in_db, w, Some(threshold)));
    spans.push(Span::raw(format!(" {:>4.0}dB", app.in_db.max(-99.0))));
    spans.push(tail);
    if auto && live.is_some() {
        spans.push(Span::styled(
            format!("しきい値 {threshold:.0}dB(自動)"),
            Style::new().dark_gray(),
        ));
    }
    f.render_widget(Line::from(spans), mic);

    let w = (out.width as usize).saturating_sub(14).max(4);
    let mut spans = vec![Span::raw(" 出力 ")];
    spans.extend(bar(app.out_db, w, None));
    spans.push(Span::raw(format!(" {:>4.0}dB", app.out_db.max(-99.0))));
    f.render_widget(Line::from(spans), out);
}

/// Lines of `blocks` (oldest first) that fit `height` rows of `width`
/// columns, keeping the newest.
fn newest_fitting(
    blocks: Vec<Vec<Line<'static>>>,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let mut used = 0;
    let mut kept: Vec<Vec<Line>> = Vec::new();
    for block in blocks.into_iter().rev() {
        let rows: usize = block.iter().map(|l| l.width().div_ceil(width).max(1)).sum();
        if used + rows > height && !kept.is_empty() {
            break;
        }
        used += rows;
        kept.push(block);
    }
    kept.into_iter().rev().flatten().collect()
}

fn draw_transcript(f: &mut Frame, app: &App, area: Rect) {
    let ordering = std::sync::atomic::Ordering::Relaxed;
    let state = if !app.running() {
        "停止中".to_string()
    } else {
        let mut s = if app.meters.vad_active.load(ordering) {
            "● 発話中".to_string()
        } else {
            "待機".to_string()
        };
        let pending = app.meters.pending.load(ordering);
        if pending > 0 {
            s.push_str(&format!(" 処理中 {pending}"));
        }
        s
    };
    let title = format!("認識した発言 {state}");
    let width = area.width.saturating_sub(2).max(1) as usize;
    let height = area.height.saturating_sub(2) as usize;
    let lines = if app.transcript.is_empty() {
        vec![Line::styled(
            "話した内容がここに表示されます(Space で変換を開始)",
            Style::new().dark_gray(),
        )]
    } else {
        let blocks = app
            .transcript
            .iter()
            .map(|t| {
                let tag = if t.typed { "[入力] " } else { "" };
                let mut first = vec![
                    Span::styled(format!("{} ", t.time), Style::new().dark_gray()),
                    Span::styled(tag, Style::new().cyan()),
                    Span::styled(t.text.clone(), Style::new().bold()),
                ];
                if t.spoken {
                    first.push(Span::styled(" ♪", Style::new().green()));
                }
                let mut block = vec![Line::from(first)];
                if let Some(tr) = &t.translation {
                    block.push(Line::from(vec![
                        Span::raw("         → "),
                        Span::styled(tr.clone(), Style::new().yellow()),
                    ]));
                }
                block
            })
            .collect();
        newest_fitting(blocks, width, height)
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block(&title, false)),
        area,
    );
}

fn draw_subtitles(f: &mut Frame, app: &App, area: Rect) {
    let title = match &app.listener {
        Some(l) => {
            let ordering = std::sync::atomic::Ordering::Relaxed;
            let state = if l.meters.vad_active.load(ordering) {
                "発話中"
            } else {
                "待機"
            };
            let pending = l.meters.pending.load(ordering);
            let pending = if pending > 0 {
                format!(" 処理中 {pending}")
            } else {
                String::new()
            };
            format!("字幕 (e) ● {} {state}{pending}", l.source)
        }
        None => "字幕 (e) 停止中".into(),
    };
    let width = area.width.saturating_sub(2).max(1) as usize;
    let height = area.height.saturating_sub(2) as usize;
    // Newest at the bottom. One takes one row, two with a translation
    // (more when wrapped).
    let mut blocks: Vec<Vec<Line>> = Vec::new();
    for s in app.subtitles.iter() {
        let mut block = vec![Line::from(vec![
            Span::styled(format!("{} ", s.time), Style::new().dark_gray()),
            Span::styled(format!("[{}] ", s.sub.lang), Style::new().cyan()),
            Span::raw(s.sub.text.clone()),
        ])];
        if let Some(t) = &s.sub.translation {
            block.push(Line::from(vec![
                Span::raw("         → "),
                Span::styled(t.clone(), Style::new().yellow().bold()),
            ]));
        }
        blocks.push(block);
    }
    let lines = newest_fitting(blocks, width, height);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block(&title, false)),
        area,
    );
}

fn draw_logs(f: &mut Frame, app: &App, area: Rect) {
    let height = area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = app
        .logs
        .iter()
        .rev()
        .take(height)
        .rev()
        .map(|l| {
            let tag_style = match (l.level, l.tag) {
                (Level::Error, _) => Style::new().red().bold(),
                (Level::Warn, _) => Style::new().yellow(),
                (_, "認識") => Style::new().cyan(),
                (_, "再生") => Style::new().green(),
                (_, "入力") => Style::new().magenta(),
                _ => Style::new().dark_gray(),
            };
            Line::from(vec![
                Span::styled(format!("{} ", l.time), Style::new().dark_gray()),
                Span::styled(format!("{:<4}", l.tag), tag_style),
                Span::raw(" "),
                Span::raw(l.text.clone()),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block("ログ", false)), area);
}

fn draw_input(f: &mut Frame, app: &App, area: Rect) {
    let b = block("文字入力 (i)", app.editing);
    let text = if app.editing || !app.input_text.is_empty() {
        Line::from(vec![Span::raw("> "), Span::raw(app.input_text.clone())])
    } else {
        Line::from(Span::styled(
            "i を押すと文字を入力して読み上げられます",
            Style::new().dark_gray(),
        ))
    };
    let inner = b.inner(area);
    f.render_widget(Paragraph::new(text).block(b), area);
    if app.editing {
        let w = 2 + ratatui::text::Line::raw(app.input_text.as_str()).width() as u16;
        f.set_cursor_position((inner.x + w.min(inner.width.saturating_sub(1)), inner.y));
    }
}

fn draw_help(f: &mut Frame) {
    let text = vec![
        Line::from("Space        変換の開始 / 停止"),
        Line::from("↑↓ / j k     メニュー・リストの移動"),
        Line::from("Enter / →    メニューのページを開く"),
        Line::from("Esc / Tab    メニューに戻る"),
        Line::from("1〜5         ページへ直接移動 (1 = 波形)"),
        Line::from("Enter        デバイス・ボイスを選ぶ"),
        Line::from("←→ / h l     設定値を変える (Shift で 10 倍)"),
        Line::from("Del / d      設定値を既定に戻す"),
        Line::from("i / /        文字入力モード (Enter で読み上げ)"),
        Line::from("x            再生中止 (キューも空にする)"),
        Line::from("m            ミュート (認識のみ)"),
        Line::from("t            翻訳して話す (英語の声で読み上げ) のオン / オフ"),
        Line::from("e            字幕: イヤホンの音を文字にして翻訳する"),
        Line::from("r            デバイス一覧を読み直す (失敗した読み込みも再試行)"),
        Line::from("s            設定を保存"),
        Line::from("q / Ctrl+C   終了 (設定は自動保存)"),
        Line::from(""),
        Line::from(Span::styled(
            "何かキーを押すと閉じます",
            Style::new().dark_gray(),
        )),
    ];
    let area = f.area();
    let w = 52.min(area.width);
    let h = (text.len() as u16 + 2).min(area.height);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    f.render_widget(Clear, rect);
    f.render_widget(Paragraph::new(text).block(block("ヘルプ", true)), rect);
}
