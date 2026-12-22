use ratatui::style::{Color, Modifier, Style};

/// Catppuccin Mocha palette (https://catppuccin.com/palette)
#[allow(dead_code)]
pub struct Mocha;

#[allow(dead_code)]
impl Mocha {
    pub const ROSEWATER: Color = Color::Rgb(245, 224, 220);
    pub const FLAMINGO: Color = Color::Rgb(242, 205, 205);
    pub const PINK: Color = Color::Rgb(245, 194, 231);
    pub const MAUVE: Color = Color::Rgb(203, 166, 247);
    pub const RED: Color = Color::Rgb(243, 139, 168);
    pub const MAROON: Color = Color::Rgb(235, 160, 172);
    pub const PEACH: Color = Color::Rgb(250, 179, 135);
    pub const YELLOW: Color = Color::Rgb(249, 226, 175);
    pub const GREEN: Color = Color::Rgb(166, 227, 161);
    pub const TEAL: Color = Color::Rgb(148, 226, 213);
    pub const SKY: Color = Color::Rgb(137, 220, 235);
    pub const SAPPHIRE: Color = Color::Rgb(116, 199, 236);
    pub const BLUE: Color = Color::Rgb(137, 180, 250);
    pub const LAVENDER: Color = Color::Rgb(180, 190, 254);

    pub const TEXT: Color = Color::Rgb(205, 214, 244);
    pub const SUBTEXT1: Color = Color::Rgb(186, 194, 222);
    pub const SUBTEXT0: Color = Color::Rgb(166, 173, 200);
    pub const OVERLAY2: Color = Color::Rgb(147, 153, 178);
    pub const OVERLAY1: Color = Color::Rgb(127, 132, 156);
    pub const OVERLAY0: Color = Color::Rgb(108, 112, 134);
    pub const SURFACE2: Color = Color::Rgb(88, 91, 112);
    pub const SURFACE1: Color = Color::Rgb(69, 71, 90);
    pub const SURFACE0: Color = Color::Rgb(49, 50, 68);
    pub const BASE: Color = Color::Rgb(30, 30, 46);
    pub const MANTLE: Color = Color::Rgb(24, 24, 37);
    pub const CRUST: Color = Color::Rgb(17, 17, 27);
}

pub fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

pub fn bg(color: Color) -> Style {
    Style::default().bg(color)
}

pub fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

pub fn base() -> Style {
    fg(Mocha::TEXT).bg(Mocha::BASE)
}

pub fn surface() -> Style {
    fg(Mocha::TEXT).bg(Mocha::MANTLE)
}

pub fn border_focused() -> Style {
    fg(Mocha::MAUVE)
}

pub fn border_unfocused() -> Style {
    fg(Mocha::SURFACE2)
}

pub fn title_focused() -> Style {
    bold(Mocha::MAUVE)
}

pub fn title_unfocused() -> Style {
    fg(Mocha::SUBTEXT0)
}

pub fn selected_row() -> Style {
    bold(Mocha::TEXT).bg(Mocha::SURFACE0)
}

pub fn muted() -> Style {
    fg(Mocha::OVERLAY1)
}

pub fn subtext() -> Style {
    fg(Mocha::SUBTEXT0)
}

pub fn key_hint() -> Style {
    pill(Mocha::LAVENDER)
}

pub fn pill(bg: Color) -> Style {
    bold(Mocha::CRUST).bg(bg)
}

pub fn tag_chip() -> Style {
    fg(Mocha::TEAL).bg(Mocha::SURFACE0)
}

pub fn error_style() -> Style {
    bold(Mocha::RED)
}

pub fn success_style() -> Style {
    bold(Mocha::GREEN)
}

pub fn warning_style() -> Style {
    bold(Mocha::PEACH)
}
