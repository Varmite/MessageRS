//! The colors, for dark and light mode. The app follows the mode Windows is in.
use eframe::egui::{self, Color32, CornerRadius, Stroke};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Colors {
    pub bg: Color32,
    pub panel: Color32,
    pub raised: Color32,
    pub hovered: Color32,
    /// Text boxes: apart from everything around them, with a visible edge.
    pub field: Color32,
    pub edge: Color32,
    /// The bars between the parts of the window.
    pub line: Color32,
    /// This side's messages.
    pub mine: Color32,
    /// Small text on `mine`, where `muted` would be too faint to read.
    pub on_mine: Color32,
    /// Green text, thin lines and focus.
    pub accent: Color32,
    /// Green buttons and badges.
    pub fill: Color32,
    pub on_fill: Color32,
    /// Marked text.
    pub selected: Color32,
    /// Read ticks only.
    pub read: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub error: Color32,
    /// How dark shadows are.
    pub shadow: u8,
}

const DARK: Colors = Colors {
    bg: Color32::from_rgb(16, 18, 18),
    panel: Color32::from_rgb(34, 37, 37),
    raised: Color32::from_rgb(51, 55, 55),
    hovered: Color32::from_rgb(69, 75, 74),
    field: Color32::from_rgb(19, 21, 21),
    edge: Color32::from_rgb(98, 107, 105),
    line: Color32::from_rgb(57, 62, 61),
    mine: Color32::from_rgb(20, 80, 54),
    on_mine: Color32::from_rgb(198, 232, 214),
    accent: Color32::from_rgb(92, 210, 146),
    fill: Color32::from_rgb(28, 126, 80),
    on_fill: Color32::WHITE,
    selected: Color32::from_rgb(52, 104, 82),
    read: Color32::from_rgb(124, 196, 255),
    text: Color32::from_rgb(250, 252, 251),
    muted: Color32::from_rgb(180, 188, 185),
    error: Color32::from_rgb(255, 132, 132),
    shadow: 85,
};

const LIGHT: Colors = Colors {
    bg: Color32::from_rgb(236, 240, 238),
    panel: Color32::WHITE,
    raised: Color32::from_rgb(229, 234, 232),
    hovered: Color32::from_rgb(214, 221, 218),
    field: Color32::from_rgb(246, 248, 247),
    edge: Color32::from_rgb(128, 140, 135),
    line: Color32::from_rgb(210, 218, 214),
    mine: Color32::from_rgb(199, 243, 214),
    on_mine: Color32::from_rgb(56, 92, 72),
    accent: Color32::from_rgb(12, 112, 64),
    fill: Color32::from_rgb(92, 219, 138),
    on_fill: Color32::from_rgb(8, 40, 23),
    selected: Color32::from_rgb(170, 226, 192),
    read: Color32::from_rgb(0, 96, 194),
    text: Color32::from_rgb(22, 27, 25),
    muted: Color32::from_rgb(84, 93, 90),
    error: Color32::from_rgb(186, 30, 42),
    shadow: 28,
};

static IS_LIGHT: AtomicBool = AtomicBool::new(false);

/// The colors of the current mode.
pub fn c() -> &'static Colors {
    if IS_LIGHT.load(Ordering::Relaxed) { &LIGHT } else { &DARK }
}

/// Call at the start of each frame, since Windows can switch modes at any time.
pub fn follow(ctx: &egui::Context) {
    IS_LIGHT.store(ctx.theme() == egui::Theme::Light, Ordering::Relaxed);
}

pub fn install(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::System);
    for (theme, c) in [(egui::Theme::Dark, &DARK), (egui::Theme::Light, &LIGHT)] {
        ctx.style_mut_of(theme, |s| {
            let v = &mut s.visuals;
            v.panel_fill = c.panel;
            v.window_fill = c.panel;
            v.window_stroke = Stroke::new(1.0, c.line);
            v.text_edit_bg_color = Some(c.field);
            v.override_text_color = Some(c.text);
            v.weak_text_color = Some(c.muted);
            v.selection.bg_fill = c.selected;
            v.selection.stroke = Stroke::new(1.5, c.accent);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, c.line);
            v.widgets.inactive.weak_bg_fill = c.raised;
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, c.edge);
            v.widgets.hovered.weak_bg_fill = c.hovered;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, c.muted);
            for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] {
                w.corner_radius = CornerRadius::same(12);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contrast ratio defined by the web's accessibility guidelines.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let light = |c: Color32| {
            let part = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * part(c.r()) + 0.7152 * part(c.g()) + 0.0722 * part(c.b()) + 0.05
        };
        let (a, b) = (light(a), light(b));
        a.max(b) / a.min(b)
    }

    #[test]
    fn everything_is_readable_in_both_modes() {
        for (mode, c) in [("dark", &DARK), ("light", &LIGHT)] {
            let text = [
                ("text", c.text, vec![c.bg, c.panel, c.raised, c.hovered, c.field, c.mine, c.selected]),
                ("muted", c.muted, vec![c.bg, c.panel, c.raised, c.field]),
                ("accent", c.accent, vec![c.panel, c.mine]),
                ("error", c.error, vec![c.bg, c.panel]),
                ("on_mine", c.on_mine, vec![c.mine]),
                ("on_fill", c.on_fill, vec![c.fill]),
            ];
            // Icons and outlines need less than text.
            let marks = [("read", c.read, vec![c.mine, c.panel]), ("error", c.error, vec![c.mine]), ("edge", c.edge, vec![c.field])];
            for (least, pairs) in [(4.5, text.to_vec()), (3.0, marks.to_vec())] {
                for (name, color, grounds) in pairs {
                    for ground in grounds {
                        let ratio = contrast(color, ground);
                        assert!(ratio >= least, "{mode}: {name} on {ground:?} is {ratio:.1}");
                    }
                }
            }
        }
    }
}
