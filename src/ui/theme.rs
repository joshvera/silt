//! Colors, from the Flexoki palette. On the map, color means one thing: how long a scratch folder has been idle.

use ratatui::style::{Color, Modifier, Style};

use crate::config::ThemeName;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Idle {
    InUse,
    Hours,
    HalfDay,
    Days,
    Stale,
}

impl Idle {
    pub const ALL: [Self; 5] = [Self::InUse, Self::Hours, Self::HalfDay, Self::Days, Self::Stale];

    pub fn of(in_use: bool, seconds: f64) -> Self {
        match seconds / 3600.0 {
            _ if in_use => Self::InUse,
            h if h < 6.0 => Self::Hours,
            h if h < 24.0 => Self::HalfDay,
            h if h < 72.0 => Self::Days,
            _ => Self::Stale,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::InUse => "in use",
            Self::Hours => "under 6h",
            Self::HalfDay => "6-24h",
            Self::Days => "1-3 days",
            Self::Stale => "over 3 days",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub ink: Color,
    pub muted: Color,
    pub track: Color,
    pub area_top: Color,
    pub area_base: Color,
    pub good: Color,
    pub warn: Color,
    pub critical: Color,
    /// Folders outside the scratch areas.
    pub plain: Color,
    idle: [Color; 5],
}

const fn hex(value: u32) -> Color {
    Color::Rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

const PAPER: Color = hex(0xFFFCF0);
const BLACK: Color = hex(0x100F0F);

const LIGHT: Theme = Theme {
    ink: BLACK,
    muted: hex(0x6F6E69),
    track: hex(0xE6E4D9),
    area_top: hex(0x4385BE),
    area_base: hex(0xC6DDE8),
    good: hex(0x66800B),
    warn: hex(0xBC5215),
    critical: hex(0xAF3029),
    plain: hex(0xDAD8CE),
    idle: [hex(0x92BFDB), hex(0xFFE7CE), hex(0xFCC192), hex(0xEC8B49), hex(0xBC5215)],
};

const DARK: Theme = Theme {
    ink: hex(0xCECDC3),
    muted: hex(0x878580),
    track: hex(0x343331),
    area_top: hex(0x4385BE),
    area_base: hex(0x133051),
    good: hex(0x879A39),
    warn: hex(0xDA702C),
    critical: hex(0xD14D41),
    plain: hex(0x343331),
    idle: [hex(0x205EA6), hex(0x40200D), hex(0x71320D), hex(0xBC5215), hex(0xEC8B49)],
};

impl Theme {
    pub fn named(name: ThemeName) -> Self {
        match name {
            ThemeName::Light => LIGHT,
            ThemeName::Dark => DARK,
        }
    }

    pub fn idle(&self, step: Idle) -> Color {
        self.idle[step as usize]
    }
}

pub fn mix(a: Color, b: Color, share: f64) -> Color {
    let (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) = (a, b) else { return a };
    let blend = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * share.clamp(0.0, 1.0)).round() as u8;
    Color::Rgb(blend(ar, br), blend(ag, bg), blend(ab, bb))
}

/// Text that stays readable on `color`.
pub fn on(color: Color) -> Color {
    match color {
        Color::Rgb(r, g, b) if f64::from(r) * 0.299 + f64::from(g) * 0.587 + f64::from(b) * 0.114 >= 125.0 => BLACK,
        _ => PAPER,
    }
}

pub fn bold(color: Color) -> Style {
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}
