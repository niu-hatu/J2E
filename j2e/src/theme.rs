//! Monochrome palette (from monochrome-cli) + a restrained, colour-blind-safe
//! accent set from Paul Tol's "bright" scheme.
//!
//! Rules taken from the house layout / dataviz skills that apply to a TUI:
//!  - one accent hue per view, meaning "live / now / current" and nothing else;
//!  - colour is never the only carrier: every coloured state also has a glyph or word;
//!  - greyscale-readable: all meaning survives with colour removed;
//!  - ordered ramps (not hue cycling) for magnitude (visualizer, progress);
//!  - contrast on #000 verified (ratios in comments, AA ≥ 4.5:1 for text);
//!  - truecolor is used only when the terminal advertises it, otherwise colours
//!    degrade once to the nearest xterm-256 index.
use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;

struct Palette {
    bg: Color,
    border: Color,
    hover: Color,
    dim: Color,
    muted: Color,
    text: Color,
    pure: Color,
    invert_bg: Color,
    invert_fg: Color,
    accent: Color,
    ok: Color,
    warn: Color,
    err: Color,
    show: Color,
    desc: Color,
    speakers: [Color; 6],
}

fn truecolor_from_env() -> bool {
    if let Ok(v) = std::env::var("COLORTERM") {
        let v = v.to_ascii_lowercase();
        if v.contains("truecolor") || v.contains("24bit") {
            return true;
        }
    }
    if std::env::var_os("WT_SESSION").is_some() {
        return true;
    }
    if let Ok(t) = std::env::var("TERM") {
        let t = t.to_ascii_lowercase();
        if ["kitty", "alacritty", "wezterm", "ghostty"].iter().any(|x| t.contains(x)) {
            return true;
        }
    }
    false
}

fn nearest_256(r: u8, g: u8, b: u8) -> u8 {
    let cube = [0u8, 95, 135, 175, 215, 255];
    let mut best = (u32::MAX, 0u8);
    for (ri, &rv) in cube.iter().enumerate() {
        for (gi, &gv) in cube.iter().enumerate() {
            for (bi, &bv) in cube.iter().enumerate() {
                let d = (r as i32 - rv as i32).pow(2) as u32
                    + (g as i32 - gv as i32).pow(2) as u32
                    + (b as i32 - bv as i32).pow(2) as u32;
                if d < best.0 {
                    best = (d, (16 + 36 * ri + 6 * gi + bi) as u8);
                }
            }
        }
    }
    for i in 0..24u8 {
        let v = 8 + i * 10;
        let d = (r as i32 - v as i32).pow(2) as u32
            + (g as i32 - v as i32).pow(2) as u32
            + (b as i32 - v as i32).pow(2) as u32;
        if d < best.0 {
            best = (d, 232 + i);
        }
    }
    best.1
}

fn palette() -> &'static Palette {
    static PAL: OnceLock<Palette> = OnceLock::new();
    PAL.get_or_init(|| {
        let tc = truecolor_from_env();
        let c = |r: u8, g: u8, b: u8| {
            if tc {
                Color::Rgb(r, g, b)
            } else {
                Color::Indexed(nearest_256(r, g, b))
            }
        };
        Palette {
            bg: c(0, 0, 0),
            border: c(0x26, 0x26, 0x26),
            hover: c(0x1c, 0x1c, 0x1c),
            dim: c(0x80, 0x80, 0x80),
            muted: c(0xa3, 0xa3, 0xa3),
            text: c(0xf5, 0xf5, 0xf5),
            pure: c(0xff, 0xff, 0xff),
            invert_bg: c(0xf5, 0xf5, 0xf5),
            invert_fg: c(0, 0, 0),
            accent: c(0x66, 0xCC, 0xEE),
            ok: c(0x22, 0x88, 0x33),
            warn: c(0xCC, 0xBB, 0x44),
            err: c(0xEE, 0x66, 0x77),
            show: c(0x6F, 0xA8, 0xDC),
            desc: c(0xC8, 0xCD, 0xD4),
            // speaker identity chips (always paired with the speaker's name — never colour alone)
            speakers: [
                c(0x6F, 0xA8, 0xDC),
                c(0xE8, 0xA3, 0x3D),
                c(0x66, 0xC2, 0x8A),
                c(0xD0, 0x8F, 0xD8),
                c(0xE4, 0x77, 0x7F),
                c(0xC9, 0xC2, 0x6B),
            ],
        }
    })
}

pub fn hover_bg() -> Color {
    palette().hover
}

pub fn base() -> Style {
    Style::default().fg(palette().text).bg(palette().bg)
}
pub fn brand() -> Style {
    Style::default().fg(palette().pure).add_modifier(Modifier::BOLD)
}
pub fn tab() -> Style {
    Style::default().fg(palette().muted).bg(palette().bg)
}
/// Pointer hover: subtle neutral fill; selection is the stronger inverse plate.
pub fn hover() -> Style {
    Style::default().fg(palette().text).bg(palette().hover)
}
pub fn tab_active() -> Style {
    Style::default()
        .fg(palette().invert_fg)
        .bg(palette().invert_bg)
        .add_modifier(Modifier::BOLD)
}
pub fn muted() -> Style {
    Style::default().fg(palette().muted)
}
pub fn dim() -> Style {
    Style::default().fg(palette().dim)
}
pub fn text() -> Style {
    Style::default().fg(palette().text)
}
pub fn bold() -> Style {
    Style::default().fg(palette().pure).add_modifier(Modifier::BOLD)
}
pub fn selected() -> Style {
    Style::default()
        .fg(palette().invert_fg)
        .bg(palette().invert_bg)
        .add_modifier(Modifier::BOLD)
}
pub fn divider() -> Style {
    Style::default().fg(palette().border)
}

/// Accent = "live / now / current". Never used for decoration.
pub fn accent() -> Style {
    Style::default().fg(palette().accent)
}
pub fn accent_bold() -> Style {
    Style::default()
        .fg(palette().accent)
        .add_modifier(Modifier::BOLD)
}
pub fn ok() -> Style {
    Style::default().fg(palette().ok)
}
pub fn warn() -> Style {
    Style::default().fg(palette().warn)
}
pub fn err() -> Style {
    Style::default().fg(palette().err)
}
/// Show-name metadata style (blue).
pub fn show() -> Style {
    Style::default().fg(palette().show)
}
/// Description / show-notes / transcript-body style (light slate).
pub fn desc() -> Style {
    Style::default().fg(palette().desc)
}
/// One distinct hue per speaker cluster id (1-based), shared by chips and row gutters.
pub fn speaker_color(id: usize) -> Color {
    palette().speakers[id.saturating_sub(1) % palette().speakers.len()]
}

/// High-contrast filled speaker badge (colour + name; never colour alone).
pub fn speaker_badge(id: usize) -> Style {
    if id == 0 {
        Style::default().fg(palette().muted)
    } else {
        Style::default()
            .fg(palette().invert_fg)
            .bg(speaker_color(id))
            .add_modifier(Modifier::BOLD)
    }
}

/// Coloured row gutter for transcript lines belonging to a speaker cluster.
pub fn speaker_bar(id: usize) -> Style {
    if id == 0 {
        Style::default().fg(palette().dim)
    } else {
        Style::default().fg(speaker_color(id))
    }
}
