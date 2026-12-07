//! The look: hard square corners, 1 px hairlines instead of shadows, and named
//! colours. Build new UI from `widgets.rs`; never hard-code a colour.

use egui::{Color32, CornerRadius, Stroke, Theme, Visuals};

/// Named colours, the design's tokens.
#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    /// Window and panel fill.
    pub bg: Color32,
    /// Body text.
    pub fg: Color32,
    /// 1 px separators and outlines, in place of shadows.
    pub hairline: Color32,
    /// The loud control fill.
    pub accent: Color32,
    /// Text on `accent`.
    pub accent_fg: Color32,
}

impl Tokens {
    pub const LIGHT: Self = Self {
        bg: Color32::WHITE,
        fg: Color32::from_gray(28),
        hairline: Color32::from_gray(208),
        accent: Color32::from_rgb(37, 99, 235),
        accent_fg: Color32::WHITE,
    };
    pub const DARK: Self = Self {
        bg: Color32::from_gray(24),
        fg: Color32::from_gray(232),
        hairline: Color32::from_gray(62),
        accent: Color32::from_rgb(96, 165, 250),
        accent_fg: Color32::from_gray(14),
    };
}

/// Dark or light, or the system's choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

/// Sets the context's style from `choice` and returns the tokens widgets draw
/// with this frame.
pub fn apply(ctx: &egui::Context, choice: ThemeChoice) -> Tokens {
    let dark = match choice {
        ThemeChoice::System => ctx.system_theme() != Some(Theme::Light),
        ThemeChoice::Light => false,
        ThemeChoice::Dark => true,
    };
    let tokens = if dark { Tokens::DARK } else { Tokens::LIGHT };
    let mut visuals = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    // Square corners and hairlines, not rounded shadows.
    visuals.widgets.noninteractive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.inactive.corner_radius = CornerRadius::ZERO;
    visuals.widgets.hovered.corner_radius = CornerRadius::ZERO;
    visuals.widgets.active.corner_radius = CornerRadius::ZERO;
    visuals.widgets.open.corner_radius = CornerRadius::ZERO;
    visuals.window_corner_radius = CornerRadius::ZERO;
    visuals.menu_corner_radius = CornerRadius::ZERO;
    visuals.panel_fill = tokens.bg;
    visuals.window_fill = tokens.bg;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0f32, tokens.fg);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0f32, tokens.hairline);
    ctx.set_visuals(visuals);
    tokens
}

/// The stroke colours offered by the toolbar.
pub const PALETTE: &[[u8; 3]] = &[
    [0x1E, 0x1E, 0x1E], // ink
    [0xE0, 0x31, 0x31], // red
    [0x2F, 0x9E, 0x44], // green
    [0x19, 0x71, 0xC2], // blue
    [0xF0, 0x8C, 0x00], // orange
    [0x9C, 0x36, 0xB5], // violet
];

/// The stroke widths offered by the toolbar.
pub const WIDTHS: &[f32] = &[2.0, 4.0, 8.0];
