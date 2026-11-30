//! Fixed integer typography scale (see `docs/ui-standard.md`).
//!
//! Six steps anchored at `INTERFACE_FONT_SIZE = 13.0`:
//! - `xs` (11px): OS badge initial, micro badges.
//! - `sm` (12px): status bar, tabs, card titles, search bar, menus, table headers, uppercase section headers.
//! - `body` (13px): default UI text (sidebar host names, inputs, buttons, descriptions, file rows).
//! - `emphasis` (14px): settings/toggle row titles, dock panel titles.
//! - `title` (16px): all modal dialog titles.
//! - `page_title` (20px): settings page titles.
//!
//! Terminal and code editor font sizes are configured independently in terminal settings.

use std::ops::RangeInclusive;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Pixels, Rems, px, rems};

/// Base UI font size in logical pixels.
pub const INTERFACE_FONT_SIZE: f32 = 13.0;

const STEPS: RangeInclusive<f32> = 12.0..=20.0;

/// The 6-step UI typography scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypeScale {
    /// Micro badges and OS tile initials (11px).
    pub xs: Pixels,
    /// Tabs, card titles, status bar, menus, search bar, shortcut hints, table headers (12px).
    pub sm: Pixels,
    /// Global UI body default: host names, inputs, buttons, descriptions, file rows (13px).
    pub body: Pixels,
    /// Settings/toggle row titles, dock panel emphasis (14px).
    pub emphasis: Pixels,
    /// Modal dialog titles (16px).
    pub title: Pixels,
    /// Settings page titles (20px).
    pub page_title: Pixels,
}

impl TypeScale {
    /// Computes the scale from a base body size clamped into 12–20px.
    pub fn from_base(base: f32) -> Self {
        let base = if base.is_finite() {
            base.round().clamp(*STEPS.start(), *STEPS.end())
        } else {
            INTERFACE_FONT_SIZE
        };
        Self {
            xs: px(base - 2.),
            sm: px(base - 1.),
            body: px(base),
            emphasis: px(base + 1.),
            title: px(base + 3.),
            page_title: px((base * 1.5).round()),
        }
    }

    /// Active scale derived from `gpui-component`'s theme font size.
    pub fn current(cx: &App) -> Self {
        Self::from_base(f32::from(cx.theme().font_size))
    }
}

/// Body text size as `1rem` (matches `TypeScale::body` set on `Root`).
pub fn ui_text() -> Rems {
    rems(1.)
}

#[cfg(test)]
mod tests {
    use gpui_kit::px;

    use super::{INTERFACE_FONT_SIZE, TypeScale};

    #[test]
    fn default_step_matches_standard() {
        let scale = TypeScale::from_base(INTERFACE_FONT_SIZE);
        assert_eq!(scale.xs, px(11.));
        assert_eq!(scale.sm, px(12.));
        assert_eq!(scale.body, px(13.));
        assert_eq!(scale.emphasis, px(14.));
        assert_eq!(scale.title, px(16.));
        assert_eq!(scale.page_title, px(20.));
    }

    #[test]
    fn bases_outside_the_steps_are_brought_back() {
        assert_eq!(TypeScale::from_base(24.), TypeScale::from_base(20.));
        assert_eq!(TypeScale::from_base(9.), TypeScale::from_base(12.));
        assert_eq!(TypeScale::from_base(13.4), TypeScale::from_base(13.));
    }
}
