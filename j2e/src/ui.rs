//! TUI renderer: monochrome palette + Tol bright accents, 4 tabs (Live · History · Devices · Settings).
//!
//! Colour roles (same as Chromophore): cyan = live / now / current only; blue = metadata
//! (language badge, model names); light slate = transcript / translation body; white = committed
//! source text; green / yellow / red = status wording + symbol (never colour alone).
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{App, HitTarget, StatusKind, Tab, TAB_LABELS, TAB_LABELS_SHORT};

/// Below this many columns the chrome (short tab labels) and the Live transcript give up the two
/// aligned columns and read as one full-width column: 80x24 gets usable English, 120x32 stays paired.
const NARROW_W: usize = 100;

fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.width() <= max {
        return s.to_string();
    }
    let limit = max.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > limit {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(theme::base()), area);
    app.clear_hits();
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(4),
    ])
    .areas(area);

    draw_header(frame, app, header);
    match app.tab {
        Tab::Live => draw_live(frame, app, body),
        Tab::History => draw_history(frame, app, body),
        Tab::Devices => draw_devices(frame, app, body),
        Tab::Settings => draw_settings(frame, app, body),
    }
    draw_footer(frame, app, footer);
    if app.show_help {
        draw_help(frame, area);
    }
    if app.filter_typing {
        draw_filter(frame, app, area);
    }
    if app.show_help || app.filter_typing {
        app.clear_hits();
    }
    if ascii_fallback() {
        apply_ascii_glyphs(frame);
    }
}

/// Plain-ASCII glyph mode for terminals without Unicode symbols:
/// `J2E_ASCII=1`, or TERM in {linux, dumb} (same idea as Chromophore).
fn ascii_fallback() -> bool {
    if std::env::var("J2E_ASCII").as_deref() == Ok("1") {
        return true;
    }
    matches!(std::env::var("TERM").as_deref(), Ok("linux") | Ok("dumb"))
}

fn apply_ascii_glyphs(frame: &mut Frame) {
    for cell in &mut frame.buffer_mut().content {
        let repl = match cell.symbol() {
            "●" => "o",
            "○" => "o",
            "▸" => ">",
            "◂" => "<",
            "→" => ">",
            "≡" => "=",
            "▌" => "|",
            "✓" => "+",
            "✗" => "x",
            "…" => ".",
            "─" => "-",
            "━" => "=",
            "│" => "|",
            "▁" | "▂" | "▃" | "▄" | "▅" | "▆" | "▇" => ".",
            "★" => "*",
            "·" => ".",
            "あ" => "a",
            "×" => "x",
            _ => continue,
        };
        cell.set_symbol(repl);
    }
}

use crate::theme;

fn draw_filter(frame: &mut Frame, app: &App, area: Rect) {
    let w = 74.min(area.width.saturating_sub(4));
    let h = 5.min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    frame.render_widget(Clear, popup);
    let text = app.hist_filter.clone().unwrap_or_default();
    let lines = vec![
        Line::from(Span::styled(" Filter history (Enter apply · Esc clear):", theme::muted())),
        Line::from(""),
        Line::from(Span::styled(format!(" > {}█", text), theme::bold())),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(Span::styled(" SEARCH ", theme::bold()));
    frame.render_widget(Paragraph::new(lines).style(theme::base()).block(block), popup);
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let narrow = (area.width as usize) < NARROW_W;
    let labels: &[&str] = if narrow { &TAB_LABELS_SHORT } else { &TAB_LABELS };
    let mut spans: Vec<Span<'static>> = vec![
        Span::styled(" あ", theme::brand()),
        Span::styled("→", theme::accent_bold()),
        Span::styled("A ", theme::brand()),
        Span::styled("J2E", theme::brand()),
        Span::styled(" LIVE CAPTIONS ", theme::dim()),
    ];
    let mut x = area.x + spans.iter().map(|s| s.content.width() as u16).sum::<u16>();
    for (i, label) in labels.iter().enumerate() {
        let tab = Tab::from_idx(i);
        let text = format!(" {} {} ", i + 1, label);
        let w = text.width() as u16;
        let style = if app.tab as usize == i {
            theme::tab_active()
        } else if app.hovered(HitTarget::Tab(tab)) {
            theme::hover()
        } else {
            theme::tab()
        };
        app.push_hit(x, area.y, w, 1, HitTarget::Tab(tab));
        x = x.saturating_add(w);
        spans.push(Span::styled(text, style));
    }

    // right side: listening state + language badge + level meter
    let mut right: Vec<Span<'static>> = Vec::new();
    if app.listening {
        right.push(Span::styled("● LISTEN ", theme::accent_bold()));
        let s = app.elapsed_s();
        right.push(Span::styled(
            format!("{:02}:{:02} ", s / 60, s % 60),
            theme::muted(),
        ));
    } else {
        right.push(Span::styled("○ IDLE ", theme::dim()));
    }
    if !app.cur_lang.is_empty() {
        right.push(Span::styled(format!(" {} ", app.cur_lang.to_uppercase()), theme::show()));
    }
    let n = app.level_bars();
    let mut meter = String::new();
    for i in 0..8 {
        meter.push(if i < n { '▁' } else { ' ' });
    }
    let mut meter2 = String::from(" ");
    for i in 0..8 {
        meter2.push(if i < n { '▂' } else { '·' });
    }
    right.push(Span::styled(format!(" {}", truncate(&meter2, 9)), theme::accent()));

    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    let rused: usize = right.iter().map(|s| s.content.width()).sum();
    let fill = (area.width as usize).saturating_sub(used + rused);
    spans.push(Span::styled(" ".repeat(fill), theme::base()));
    spans.extend(right);
    frame.render_widget(Paragraph::new(Line::from(spans)).style(theme::base()), area);
}

fn section_line(title: &str, hint: &str, width: usize) -> Line<'static> {
    let used = title.width() + hint.width() + 2;
    let fill = width.saturating_sub(used);
    Line::from(vec![
        Span::styled(format!(" {}", title), theme::bold()),
        Span::styled(" ".repeat(fill.max(1)), theme::base()),
        Span::styled(format!("{} ", hint), theme::dim()),
    ])
}

fn draw_live(frame: &mut Frame, app: &App, area: Rect) {
    let show_strip = app.listening || !app.live_src.is_empty();
    let narrow = (area.width as usize) < NARROW_W;
    let [head, hint, cols, stable, strip] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(if show_strip { 3 } else { 0 }),
    ])
    .areas(area);

    let mut right = if app.listening {
        format!("{}  ·  {} lines", "loopback", app.vis_lines().len())
    } else {
        String::from("idle")
    };
    if !app.follow {
        // the view is paused: say so and how many captions landed below it
        right.push_str(&format!("  ·  paused · {} new", app.new_since_pause));
    }
    let right = truncate(&right, (area.width as usize).saturating_sub(18));
    frame.render_widget(
        Paragraph::new(section_line("① Transcript", &right, area.width as usize)),
        head,
    );
    let hint_txt = if narrow {
        if app.listening {
            " English full width · s: spoken source · ticker = live draft · Space stop"
        } else {
            " Press Space to start listening to system audio (WASAPI loopback)"
        }
    } else if app.listening {
        " Left: spoken text · Right: English translation · settled lines stay; bottom 3 rows are the live ticker · Space stop"
    } else {
        " Press Space to start listening to system audio (WASAPI loopback)"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint_txt, theme::dim()))),
        hint,
    );

    let w = area.width as usize;
    // narrow: one full-width column (English first, source as fallback); wide: two aligned columns
    let (lw, rw) = if narrow {
        (w, 0)
    } else {
        let lw = ((w.saturating_sub(3)) / 2).max(12);
        (lw, w.saturating_sub(lw + 3).max(8))
    };
    // column headings — the narrow one carries the visible `s` source shortcut
    let head_line = if narrow {
        if app.src_view {
            Line::from(vec![
                Span::styled(" source", theme::bold()),
                Span::styled("  ·  s: english", theme::dim()),
            ])
        } else {
            Line::from(vec![
                Span::styled(" english", theme::bold()),
                Span::styled("  ·  s: source", theme::dim()),
            ])
        }
    } else {
        Line::from(vec![
            Span::styled(format!(" {:<width$}", "source", width = lw - 1), theme::bold()),
            Span::styled(" │ ", theme::divider()),
            Span::styled(" english", theme::bold()),
        ])
    };
    frame.render_widget(Paragraph::new(head_line), cols);

    // ---- stable area: committed messages in two aligned columns ----
    let view = stable.height as usize;
    app.view_rows.set(view);
    if app.vis_lines().is_empty() {
        app.max_scroll.set(0);
        empty_state(
            frame,
            stable,
            if app.listening { "Waiting for speech…" } else { "Not listening" },
            if app.listening {
                "Play speech from the meeting or app — settled lines will build up here"
            } else {
                "Press Space to start (loopback) · ? for help"
            },
        );
    } else {
        // cached wrapped rows: an unchanged redraw rewraps nothing
        let cache = app.live_rows(lw, rw);
        let total = cache.rows.len();
        let max_scroll = total.saturating_sub(view);
        app.max_scroll.set(max_scroll);
        let scroll = if app.follow { max_scroll } else { app.scroll.min(max_scroll) };
        let visible: Vec<Line> = cache
            .rows
            .iter()
            .skip(scroll)
            .take(view.max(1))
            .cloned()
            .collect();
        drop(cache);
        frame.render_widget(Paragraph::new(visible).style(theme::base()), stable);
    }

    // ---- fixed 3-row live ticker: only this strip changes while speech is open ----
    if show_strip {
        let sw = strip.width as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut div = String::from("─ LIVE ");
        if app.last_speaker > 0 {
            div.push_str(&format!("· {} ", crate::speaker::speaker_name(app.last_speaker)));
        }
        div.push('─');
        let used = div.width();
        if used < sw {
            div.push_str(&"─".repeat(sw - used));
        }
        lines.push(Line::from(Span::styled(div, theme::dim())));
        let src_txt = if app.live_src.is_empty() {
            if app.listening { " listening…".to_string() } else { String::new() }
        } else {
            format!(" {}", app.live_src)
        };
        lines.push(Line::from(vec![
            Span::styled("▸", theme::accent()),
            Span::styled(truncate(&src_txt, sw.saturating_sub(1)), theme::desc()),
        ]));
        let mut tr_line: Vec<Span<'static>> = vec![Span::styled("→", theme::accent())];
        let txt = if app.cur_lang == "en" {
            " (English source)".to_string()
        } else if !app.trans_on {
            " (translation off)".to_string()
        } else if app.mt_down || app.live_err {
            " (translation unavailable)".to_string()
        } else if app.live_en.is_empty() {
            " …".to_string()
        } else {
            format!(" {}", app.live_en)
        };
        tr_line.push(Span::styled(truncate(&txt, sw.saturating_sub(1)), theme::desc()));
        lines.push(Line::from(tr_line));
        frame.render_widget(Paragraph::new(lines).style(theme::base()), strip);
    }
}

/// Wrap `spans` to `width` display columns.

fn draw_history(frame: &mut Frame, app: &App, area: Rect) {
    let [head, filter_row, table_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(area);

    let right = match &app.hist_filter {
        Some(f) if !f.is_empty() => format!("filter: {f} · {} hit(s)", app.history.len()),
        _ => format!("{} saved lines", app.history.len()),
    };
    frame.render_widget(
        Paragraph::new(section_line("② History", &right, area.width as usize)),
        head,
    );
    if app.filter_typing {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" ★ {}", app.hist_filter.clone().unwrap_or_default()),
                theme::bold(),
            ))),
            filter_row,
        );
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " saved source + translation · / filter · y copy · E export",
                theme::dim(),
            ))),
            filter_row,
        );
    }

    if app.history.is_empty() {
        empty_state(
            frame,
            table_area,
            "No history yet",
            "Start listening with Space and finished sentences are saved here",
        );
        return;
    }
    let h = table_area.height.saturating_sub(2) as usize; // header + border
    let sel = app.hist_sel;
    let start = sel.saturating_sub(h.saturating_sub(1));
    let rows: Vec<Row> = app
        .history
        .iter()
        .enumerate()
        .skip(start)
        .take(h)
        .map(|(i, r)| {
            let selected = i == sel;
            let hover = !selected && app.hovered(HitTarget::HistRow(i));
            let row_style = if selected {
                theme::selected()
            } else if hover {
                theme::base().bg(theme::hover_bg())
            } else {
                theme::base()
            };
            let sty = |s: ratatui::style::Style| {
                if selected {
                    theme::selected()
                } else if hover {
                    s.bg(theme::hover_bg())
                } else {
                    s
                }
            };
            let t = crate::store::clock_hms(r.ts_ms);
            let who: String = if r.speaker == 0 {
                "—".to_string()
            } else {
                crate::speaker::speaker_name(r.speaker).to_string()
            };
            let y = table_area.y + 2 + (i - start) as u16;
            if y < table_area.y.saturating_add(table_area.height) {
                app.push_hit(table_area.x, y, table_area.width, 1, HitTarget::HistRow(i));
            }
            Row::new(vec![
                Cell::from(Span::styled(t, sty(theme::dim()))),
                Cell::from(Span::styled(who, sty(theme::speaker(r.speaker)))),
                Cell::from(Span::styled(r.lang.to_uppercase(), sty(theme::dim()))),
                Cell::from(Span::styled(r.src.clone(), sty(theme::text()))),
                Cell::from(Span::styled(
                    if r.en == r.src { String::new() } else { r.en.clone() },
                    sty(theme::desc()),
                )),
            ])
            .style(row_style)
        })
        .collect();
    let widths = [
        Constraint::Length(8),
        Constraint::Length(11),
        Constraint::Length(2),
        Constraint::Percentage(36),
        Constraint::Percentage(47),
    ];
    let table = Table::new(rows, widths)
        .header(
            Row::new(vec!["time", "speaker", "lg", "source", "english"]).style(theme::bold()),
        )
        .block(Block::default().borders(Borders::TOP).border_style(theme::divider()));
    frame.render_widget(table, table_area);
}

fn draw_devices(frame: &mut Frame, app: &App, area: Rect) {
    let lines = vec![
        section_line("① Capture", "loopback", area.width as usize),
        Line::from(vec![
            Span::styled("   Mode: ", theme::muted()),
            Span::styled("WASAPI loopback — system playback audio", theme::text()),
        ]),
        Line::from(vec![
            Span::styled("   Device: ", theme::muted()),
            Span::styled("default output endpoint", theme::text()),
        ]),
        Line::from(vec![
            Span::styled("   Format: ", theme::muted()),
            Span::styled(app.dev_info.clone(), theme::desc()),
        ]),
        Line::from(vec![
            Span::styled("   State: ", theme::muted()),
            if app.listening {
                Span::styled("● capturing", theme::accent_bold())
            } else {
                Span::styled("○ idle", theme::muted())
            },
        ]),
        Line::from(Span::styled(
            "   Microphone input is not wired up yet — loopback captures remote participants only",
            theme::dim(),
        )),
        Line::from(""),
        section_line("② Recognition", "tinyasr", area.width as usize),
        Line::from(vec![
            Span::styled("   Models: ", theme::muted()),
            Span::styled("ja.tzf · en-es-it-pt.tzf (int4 Zipformer)", theme::text()),
        ]),
        Line::from(vec![
            Span::styled("   Language ID: ", theme::muted()),
            Span::styled(
                "tinylid · checks recent speech throughout Auto capture · switches without rewriting saved lines",
                theme::text(),
            ),
        ]),
        Line::from(vec![
            Span::styled("   Langs: ", theme::muted()),
            Span::styled(if app.langs_info.is_empty() { "—".into() } else { app.langs_info.clone() }, theme::desc()),
        ]),
        Line::from(vec![
            Span::styled("   Speakers: ", theme::muted()),
            Span::styled("CAM++ ONNX embedding → clusters named after Pokémon (Pikachu, Bulbasaur, …)", theme::text()),
        ]),
        Line::from(""),
        section_line("③ Translation", "ONNX Runtime", area.width as usize),
        Line::from(vec![
            Span::styled("   Model: ", theme::muted()),
            Span::styled("ZeroPoint-MT-ja-en-0.06B · int8 ONNX · 72.8 MB", theme::text()),
        ]),
        Line::from(vec![
            Span::styled("   Decode: ", theme::muted()),
            Span::styled(
                format!("beam {} for finished lines · greedy for the live line (b toggles 4↔1)", app.beam),
                theme::text(),
            ),
        ]),
        Line::from(vec![
            Span::styled("   State: ", theme::muted()),
            if app.mt_ready {
                Span::styled("ready", theme::ok())
            } else {
                Span::styled("loading / not ready", theme::warn())
            },
        ]),
        Line::from(Span::styled(
            "   onnxruntime.dll: local copy (%LOCALAPPDATA%\\J2E\\bin or beside the exe)",
            theme::dim(),
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines).style(theme::base()).wrap(Wrap { trim: false }).scroll((0, 0)),
        area,
    );
}

fn draw_settings(frame: &mut Frame, app: &App, area: Rect) {
    let rows = settings_rows(app);
    let mut lines = vec![section_line("Settings", "j/k row · Enter / ←→ change", area.width as usize)];
    for (i, (label, value, editable)) in rows.iter().enumerate() {
        let sel = i == app.settings_sel;
        let hover = *editable && !sel && app.hovered(HitTarget::Setting(i));
        let style = if sel && *editable {
            theme::selected()
        } else if sel {
            theme::hover()
        } else if hover {
            theme::hover()
        } else {
            theme::base()
        };
        let val_style = if sel && *editable {
            style
        } else if *editable {
            if hover { theme::accent().bg(theme::hover_bg()) } else { theme::accent() }
        } else {
            theme::desc()
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} {:02} ", if i == app.settings_sel { "▸" } else { " " }, i + 1),
                if i == app.settings_sel { style } else if hover { theme::muted().bg(theme::hover_bg()) } else { theme::dim() },
            ),
            Span::styled(
                format!("{:<26}", truncate(label, 26)),
                if sel && *editable {
                    style
                } else if hover {
                    theme::text().bg(theme::hover_bg())
                } else {
                    theme::text()
                },
            ),
            Span::styled(format!(" {:<34}", truncate(value, 34)), val_style),
            Span::styled(
                if *editable { " ◂ ▸" } else { " info" },
                if *editable {
                    if hover { theme::muted().bg(theme::hover_bg()) } else { theme::muted() }
                } else {
                    theme::dim()
                },
            ),
        ]));
        if *editable && i + 1 < area.height as usize {
            app.push_hit(area.x + 2, area.y + 1 + i as u16, area.width.saturating_sub(4), 1, HitTarget::Setting(i));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Changes save to state.db immediately · Translation affects newly finished lines",
        theme::dim(),
    )));
    frame.render_widget(Paragraph::new(lines).style(theme::base()).wrap(Wrap { trim: false }), area);
}

fn settings_rows(app: &App) -> Vec<(String, String, bool)> {
    vec![
        (
            "Translate ja→en".into(),
            if app.trans_on { "ON".into() } else { "OFF".into() },
            true,
        ),
        ("Language mode".into(), app.lang_mode.label().to_uppercase(), true),
        (
            "Beam width".into(),
            format!("{} (4 = quality · 1 = fastest)", app.beam),
            true,
        ),
        ("ASR model".into(), "tinyasr ja + en (int4 Zipformer)".into(), false),
        ("MT model".into(), "ZeroPoint-MT-ja-en-0.06B int8".into(), false),
        ("Speakers".into(), "CAM++ embedding · Pokémon names (Pikachu, …)".into(), false),
        ("Threads".into(), format!("{} (auto)", app.threads), false),
        ("Data folder".into(), "exe folder (portable) or %LOCALAPPDATA%\\J2E".into(), false),
    ]
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let w = area.width as usize;
    let mut lines = vec![Line::from(Span::styled("─".repeat(w), theme::divider()))];

    // status line: wording + colour, never colour alone
    let (sym, style) = match app.status_kind {
        StatusKind::Ok => ("✓ ", theme::ok()),
        StatusKind::Warn => ("! ", theme::warn()),
        StatusKind::Err => ("✗ ", theme::err()),
        StatusKind::Info => ("· ", theme::muted()),
    };
    let toggle = "? keys";
    let toggle_w = toggle.width();
    let left_avail = w.saturating_sub(toggle_w + 2);
    let left_text = format!(" {}{}", sym, truncate(&app.status, left_avail.saturating_sub(2)));
    let gap = w.saturating_sub(left_text.width() + toggle_w);
    let toggle_style = if app.hovered(HitTarget::HelpToggle) {
        theme::hover().add_modifier(ratatui::style::Modifier::UNDERLINED)
    } else {
        theme::muted().add_modifier(ratatui::style::Modifier::UNDERLINED)
    };
    if area.height >= 2 {
        let tx = area.x + w.saturating_sub(toggle_w) as u16;
        app.push_hit(tx, area.y + 1, toggle_w as u16, 1, HitTarget::HelpToggle);
    }
    lines.push(Line::from(vec![
        Span::styled(left_text, style),
        Span::styled(" ".repeat(gap), theme::base()),
        Span::styled(toggle, toggle_style),
    ]));

    // context hint
    let hint = match app.tab {
        Tab::Live => "Space listen/stop · t translate · l language · b beam · s source · j/k scroll · y copy · E export · c clear · ? help",
        Tab::History => "/ filter · j/k select · y copy · E export · 1-4 tabs",
        Tab::Devices => "loopback capture info · r notice · 1-4 tabs",
        Tab::Settings => "j/k row · Enter/←/→ change · 1-4 tabs",
    };
    lines.push(Line::from(Span::styled(
        format!(" {}", truncate(hint, w.saturating_sub(2))),
        theme::dim(),
    )));

    // info line: listening state · elapsed · language · counters · model flags
    let mut info: Vec<Span<'static>> = Vec::new();
    info.push(if app.listening {
        Span::styled(" ● capturing", theme::accent_bold())
    } else {
        Span::styled(" ○ idle", theme::dim())
    });
    let s = app.elapsed_s();
    info.push(Span::styled(format!("  {:02}:{:02}", s / 60, s % 60), theme::muted()));
    if !app.cur_lang.is_empty() {
        info.push(Span::styled(
            format!("  lang {}", app.cur_lang.to_uppercase()),
            theme::show(),
        ));
        // a hedged probe is a hint beside the active language, never the active language itself
        if !app.lang_sure && !app.lang_guess.is_empty() && app.lang_guess != app.cur_lang {
            info.push(Span::styled(
                format!(" (lid? {})", app.lang_guess.to_uppercase()),
                theme::dim(),
            ));
        }
    }
    info.push(Span::styled(
        format!("  lines {}", app.vis_lines().len()),
        theme::muted(),
    ));
    info.push(Span::styled(
        format!("  trans {}", if app.trans_on { "ON" } else { "OFF" }),
        if app.trans_on { theme::ok() } else { theme::warn() },
    ));
    info.push(Span::styled(format!("  beam {}", app.beam), theme::muted()));
    info.push(Span::styled(
        if app.models_ready { "  ASR ✓" } else { "  ASR …" },
        if app.models_ready { theme::muted() } else { theme::warn() },
    ));
    info.push(Span::styled(
        if app.mt_ready { " MT ✓" } else { " MT …" },
        if app.mt_ready { theme::muted() } else { theme::warn() },
    ));
    lines.push(Line::from(info));
    frame.render_widget(Paragraph::new(lines).style(theme::base()), area);
}

fn empty_state(frame: &mut Frame, area: Rect, msg: &str, hint: &str) {
    let block = Layout::vertical([
        Constraint::Percentage(40),
        Constraint::Length(2),
        Constraint::Min(1),
    ])
    .split(area);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(format!(" {} ", msg), theme::muted())))
            .alignment(Alignment::Center),
        block[1],
    );
    let b2 = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)]).split(block[1]);
    let _ = b2;
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint.to_string(), theme::dim())))
            .alignment(Alignment::Center),
        block[2],
    );
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let w = 96.min(area.width.saturating_sub(4));
    let keys: [(&str, &str); 18] = [
        ("Space", "start / stop listening (WASAPI loopback)"),
        ("1-4 / Tab", "switch tab (Live · History · Devices · Settings)"),
        ("t", "toggle ja→en translation"),
        ("l", "live language mode: Auto → JA → EN"),
        ("b", "beam width 4 ↔ 1 (translation quality / speed)"),
        ("j/k · PgUp/PgDn · g/G", "scroll transcript / move selection"),
        ("y", "copy transcript or selected history line"),
        ("E", "export transcript / history to a text file"),
        ("c", "clear the on-screen transcript (Live)"),
        ("/", "filter history (History)"),
        ("Enter ←/→", "change a setting (Settings)"),
        ("r", "device notice (Devices)"),
        ("q / Ctrl+C", "quit"),
        ("s", "narrow Live: show the spoken source instead of the English"),
        ("Pipeline", "loopback → tinyasr (ja/en) → ZeroPoint-MT ja→en → SQLite"),
        ("Latency", "tinyasr's final text becomes a line at once; the live ticker shows the open draft"),
        ("Speakers", "CAM++ ONNX embedding → Pokémon names, up to 6 clusters"),
        ("?", "close this help"),
    ];
    let half = keys.len().div_ceil(2);
    let h = (half as u16 + 5).min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    frame.render_widget(Clear, popup);
    let inner_w = w.saturating_sub(2) as usize;
    let col_w = inner_w.saturating_sub(1) / 2;
    let key_w = 16usize.min(col_w / 2);
    let desc_w = col_w.saturating_sub(key_w + 1).max(4);
    let mut lines = vec![
        Line::from(Span::styled(" Keys  ·  ? or Esc closes", theme::bold())),
        Line::from(""),
    ];
    for i in 0..half {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for col in 0..2 {
            let idx = i + col * half;
            if let Some((k, d)) = keys.get(idx) {
                spans.push(Span::styled(
                    format!("{:<width$}", truncate(k, key_w), width = key_w + 1),
                    if k.is_empty() { theme::dim() } else { theme::accent() },
                ));
                let desc = truncate(d, desc_w);
                spans.push(Span::styled(
                    format!("{:<width$}", desc, width = desc_w),
                    theme::muted(),
                ));
            } else {
                spans.push(Span::styled(" ".repeat(col_w), theme::base()));
            }
            if col == 0 {
                spans.push(Span::styled("│", theme::divider()));
            }
        }
        lines.push(Line::from(spans));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(Span::styled(" HELP ", theme::bold()));
    frame.render_widget(
        Paragraph::new(lines).style(theme::base()).block(block),
        popup,
    );
}
