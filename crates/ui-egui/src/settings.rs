//! Settings the UI keeps and the shell persists.

use serde::{Deserialize, Serialize};

use crate::theme::{self, ThemeChoice};

/// The tool the toolbar has selected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    /// Picks strokes to move, resize or delete.
    #[default]
    Select,
    /// Freehand drawing.
    Pen,
    /// Straight line.
    Line,
    /// Connector line with an arrowhead between two objects.
    Arrow,
    /// Rectangle.
    Rect,
    /// Ellipse.
    Ellipse,
    /// A text frame you type into.
    Text,
    /// A todo list backed by the items table.
    Todo,
    /// A bullet list backed by the items table.
    Items,
    /// A journal — a dated list of notes backed by the notes table.
    Journal,
    /// A mind-map node — a rounded-rect label; Insert adds a child.
    MindMap,
    /// A digital clock — local time with seconds and the date.
    Clock,
    /// A month calendar — pick a day to list its due items.
    Calendar,
    /// An upcoming list — items due today, later, or up to two
    /// days ago.
    Upcoming,
    /// A stopwatch — Start/Stop with an elapsed-time readout.
    Timer,
    /// A countdown — a settable duration ticking down to zero.
    Countdown,
    /// A pomodoro — alternating work/break countdowns.
    Pomodoro,
    /// Multi-pick objects; all selected get the narrowest one's width.
    MinWidth,
    /// Multi-pick objects; all selected get the widest one's width.
    #[serde(alias = "samewidth")]
    MaxWidth,
    /// Multi-pick objects; all selected get the shortest one's height.
    MinHeight,
    /// Multi-pick objects; all selected get the tallest one's height.
    #[serde(alias = "sameheight")]
    MaxHeight,
    /// Multi-pick objects; all align to the leftmost's left edge.
    AlignLeft,
    /// Multi-pick objects; all align to the topmost's top edge.
    AlignTop,
    /// Multi-pick objects; all align to the rightmost's right edge.
    AlignRight,
    /// Multi-pick objects; all align to the bottommost's bottom edge.
    AlignBottom,
    /// Multi-pick objects; line them up side by side with a gap.
    ArrangeH,
    /// Multi-pick objects; stack them one below the other with a gap.
    ArrangeV,
    /// Multi-pick objects; resize and lay them out in a tidy grid.
    ArrangeGrid,
    /// Multi-pick objects; keep their size, centered in a tidy grid.
    ArrangeCenter,
    /// Scale every picked object up a step, then re-grid the set.
    GrowAll,
    /// Scale every picked object down a step, then re-grid the set.
    ShrinkAll,
    /// Removes whole strokes it touches.
    Eraser,
}

/// Everything saved between runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Light, dark, or the system's.
    pub theme: ThemeChoice,
    /// The selected tool.
    pub tool: Tool,
    /// Index into [`theme::PALETTE`].
    pub color: usize,
    /// Stroke width in points.
    pub width: f32,
    /// Whether the floating align/normalize toolbar is open.
    pub align_bar: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::default(),
            tool: Tool::default(),
            color: 0,
            width: theme::WIDTHS.first().copied().unwrap_or(2.0),
            align_bar: false,
        }
    }
}

impl Settings {
    /// Repairs an older or hand-edited settings file in memory.
    pub fn migrate(&mut self) {
        if self.color >= theme::PALETTE.len() {
            self.color = 0;
        }
        if !(self.width > 0.0 && self.width.is_finite()) {
            self.width = theme::WIDTHS.first().copied().unwrap_or(2.0);
        }
    }
}
