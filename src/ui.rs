//! Rendering.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CanvasLine, Points};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::app::{App, Confirm, Focus, PARAMS, TEXT_PARAMS};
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
        Focus::Wave => draw_spectrum(f, app, page),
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

    let waiting = app.waiting().is_some();
    let keys = if app.editing_param.is_some() {
        " Enter:決定  Esc:取り消し"
    } else if app.editing {
        " Enter:読み上げ  Esc:入力終了"
    } else if waiting {
        " safeモード  Space短押し:読み上げる  Space長押し:録り直す(破棄)  p:開始/停止 c:safeモード ?:ヘルプ q:終了"
    } else if app.in_menu {
        " p:開始/停止 Space:押して話す ↑↓:メニュー Enter/→:開く 1-5:ページ i:文字入力 t:翻訳 e:字幕 x:再生中止 m:ミュート ?:ヘルプ q:終了"
    } else if app.focus == Focus::Params {
        " p:開始/停止 Space:押して話す ↑↓:選択 ←→:調整 d:既定値 Esc/Tab:メニューへ i:文字入力 t:翻訳 e:字幕 ?:ヘルプ q:終了"
    } else {
        " p:開始/停止 Space:押して話す ↑↓:選択 Enter:決定 Esc/←:メニューへ i:文字入力 t:翻訳 e:字幕 ?:ヘルプ q:終了"
    };
    f.render_widget(Paragraph::new(keys).dark_gray(), help);

    if app.show_help {
        draw_help(f);
    }
}

fn block(title: &str, focused: bool) -> Block<'static> {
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

/// Terminal column of band `i` of `n` in a canvas `width` columns wide.
fn band_column(i: usize, n: usize, width: usize) -> usize {
    i * width / n.max(1)
}

/// Frequency labels under the spectrum.
fn spectrum_labels(bands: &[(f32, f32)], width: usize) -> String {
    let mut line = vec![' '; width];
    for (hz, text) in [
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1000.0, "1k"),
        (2000.0, "2k"),
        (4000.0, "4k"),
        (7000.0, "7kHz"),
    ] {
        let Some(i) = bands.iter().position(|&(lo, hi)| lo <= hz && hz < hi) else {
            continue;
        };
        let x = band_column(i, bands.len(), width);
        for (k, c) in text.chars().enumerate() {
            if let Some(slot) = line.get_mut(x + k) {
                *slot = c;
            }
        }
    }
    line.into_iter().collect()
}

/// Height zones of the spectrum: green, then yellow, then red on top.
const SPECTRUM_ZONES: [(f64, f64, Color); 3] = [
    (0.0, 0.6, Color::Green),
    (0.6, 0.85, Color::Yellow),
    (0.85, 1.0, Color::Red),
];

fn draw_spectrum(f: &mut Frame, app: &App, area: Rect) {
    let ordering = std::sync::atomic::Ordering::Relaxed;
    let playing = app.meters.playing.load(ordering);
    let in_state = if !app.running() {
        "停止中"
    } else if app.meters.vad_active.load(ordering) {
        "● 発話中"
    } else {
        "待機"
    };
    let out_state = if !app.running() {
        "停止中"
    } else if playing {
        "● 再生中"
    } else {
        "無音"
    };
    let [top, bottom] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
    let focused = page_focused(app, Focus::Wave);
    draw_spectrum_panel(
        f,
        app,
        top,
        &format!("入力(マイク)の音の分布 {in_state}"),
        &app.spectrum,
        focused,
    );
    draw_spectrum_panel(
        f,
        app,
        bottom,
        &format!("出力(読み上げる声)の音の分布 {out_state}"),
        &app.spectrum_out,
        false,
    );
}

/// One spectrum (`sp`) in braille dots with frequency labels.
fn draw_spectrum_panel(
    f: &mut Frame,
    app: &App,
    area: Rect,
    title: &str,
    sp: &crate::app::SpectrumView,
    focused: bool,
) {
    let outer = block(title, focused);
    let inner = outer.inner(area);
    f.render_widget(outer, area);
    if !app.running() {
        f.render_widget(
            Paragraph::new("p で変換を開始すると、音の周波数分布がここに表示されます")
                .dark_gray(),
            inner,
        );
        return;
    }
    let [bars, labels] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let n = sp.bars.len() as f64;
    // Braille dots: 2 x 4 per cell, one band per dot column on a wide
    // terminal.
    let canvas = Canvas::default()
        .marker(Marker::Braille)
        .x_bounds([0.0, (n - 1.0).max(1.0)])
        .y_bounds([0.0, 1.0])
        .paint(|ctx| {
            for (i, (&v, &peak)) in sp.bars.iter().zip(&sp.peaks).enumerate() {
                let x = i as f64;
                for (lo, hi, color) in SPECTRUM_ZONES {
                    if v > lo {
                        ctx.draw(&CanvasLine::new(x, lo, x, v.min(hi), color));
                    }
                }
                if peak > 0.02 {
                    ctx.draw(&Points {
                        coords: &[(x, peak)],
                        color: Color::White,
                    });
                }
            }
        });
    f.render_widget(canvas, bars);
    f.render_widget(
        Paragraph::new(spectrum_labels(&sp.bands, labels.width as usize)).dark_gray(),
        labels,
    );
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
        .chain(TEXT_PARAMS.iter().map(|p| {
            let pad = 12usize.saturating_sub(Line::raw(p.label).width());
            let value = (p.get)(&cfg);
            let value = if value.is_empty() {
                Span::styled(format!(" {}", p.empty), Style::new().dark_gray())
            } else {
                Span::raw(format!(" {value}"))
            };
            ListItem::new(Line::from(vec![
                Span::raw(format!("{}{}", p.label, " ".repeat(pad))),
                value,
            ]))
        }))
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
    let safe = if app.config().safe_mode {
        " [safeモード]"
    } else {
        ""
    };
    let title = format!("認識した発言{safe} {state}");
    let width = area.width.saturating_sub(2).max(1) as usize;
    let height = area.height.saturating_sub(2) as usize;
    let lines = if app.transcript.is_empty() {
        vec![Line::styled(
            "話した内容がここに表示されます(p で変換を開始し、Space を押している間に話す)",
            Style::new().dark_gray(),
        )]
    } else {
        let blocks = app
            .transcript
            .iter()
            .map(|t| {
                let tag = if t.typed { "[入力] " } else { "" };
                let text_style = match t.state {
                    Confirm::Waiting => Style::new().bold().yellow(),
                    Confirm::Dropped => Style::new().dark_gray().crossed_out(),
                    _ => Style::new().bold(),
                };
                let mut first = vec![
                    Span::styled(format!("{} ", t.time), Style::new().dark_gray()),
                    Span::styled(tag, Style::new().cyan()),
                    Span::styled(t.text.clone(), text_style),
                ];
                if t.spoken {
                    first.push(Span::styled(" ♪", Style::new().green()));
                }
                if t.state == Confirm::Waiting {
                    first.push(if t.prepared {
                        Span::styled(" ✓合成済み", Style::new().green())
                    } else {
                        Span::styled(" 合成中…", Style::new().dark_gray())
                    });
                }
                match t.state {
                    Confirm::Waiting if app.waiting().is_some_and(|w| w.id == t.id) => first
                        .push(Span::styled(
                            "  ← Space短押し:読み上げ / 長押し:録り直す",
                            Style::new().black().on_yellow(),
                        )),
                    Confirm::Waiting => {
                        first.push(Span::styled("  (確認待ち)", Style::new().yellow()))
                    }
                    Confirm::Dropped => {
                        first.push(Span::styled(" 破棄", Style::new().dark_gray()))
                    }
                    _ => {}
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
    let title = match &app.editing_param {
        Some((i, _)) => format!("{} の編集", TEXT_PARAMS[*i].label),
        None => "文字入力 (i)".into(),
    };
    let b = block(&title, app.editing);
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
        Line::from("p            変換の開始 / 停止"),
        Line::from("Space        押している間に話す (設定の「話し方」)"),
        Line::from("↑↓ / j k     メニュー・リストの移動"),
        Line::from("Enter / →    メニューのページを開く"),
        Line::from("Esc / Tab    メニューに戻る"),
        Line::from("1〜5         ページへ直接移動 (1 = 音の分布)"),
        Line::from("Enter        デバイス・ボイスを選ぶ"),
        Line::from("←→ / h l     設定値を変える (Shift で 10 倍)"),
        Line::from("Del / d      設定値を既定に戻す"),
        Line::from("i / /        文字入力モード (Enter で読み上げ)"),
        Line::from("x            再生中止 (キューも空にする)"),
        Line::from("m            ミュート (認識のみ)"),
        Line::from("o            モニター: 合成した声を自分にも聞かせる"),
        Line::from("c            safeモード: 認識した文を確認してから読む"),
        Line::from("Space        safeモード: 短く押すと読み上げ、長押しで録り直し"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_line_up_with_bands() {
        let bands = crate::dsp::log_bands(80.0, 8000.0, 256);
        let line = spectrum_labels(&bands, 120);
        let i = bands
            .iter()
            .position(|&(lo, hi)| lo <= 1000.0 && 1000.0 < hi)
            .unwrap();
        let x = band_column(i, bands.len(), 120);
        assert_eq!(&line[x..x + 2], "1k");
        assert_eq!(band_column(255, 256, 120), 119);
    }
}
