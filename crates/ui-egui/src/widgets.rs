//! Shared controls with the design baked in. New UI starts here; it never
//! hard-codes a colour.

use egui::{RichText, Stroke, Ui};

use crate::theme::Tokens;

/// The loud button: accent fill, square corners (the visuals already carry the
/// radius), hairline outline.
pub fn primary_button(ui: &mut Ui, tokens: &Tokens, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).color(tokens.accent_fg).strong())
            .fill(tokens.accent)
            .stroke(Stroke::new(1.0f32, tokens.hairline)),
    )
}
