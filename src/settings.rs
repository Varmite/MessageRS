//! What the user can change, and the page to do it on.
use crate::sound::{self, Slot};
use crate::theme::{self, c};
use crate::update::{self, State};
use crate::{App, actions::Dialog, bold, ffmpeg, icon_button, icons, tabs};
use eframe::egui::{self, Align, Color32, Layout, RichText, Sense, Stroke, Vec2, vec2};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use whatsapp_rust::serde_json::{self, Value, json};

/// The size of everything, in percent.
const ZOOMS: [(u64, &str); 5] = [(90, "90%"), (100, "100%"), (110, "110%"), (125, "125%"), (150, "150%")];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    System,
    Light,
    Dark,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub mode: Mode,
    /// Which of [`theme::ACCENTS`].
    pub accent: usize,
    pub zoom: u64,
    pub notify: bool,
    /// Whether notifications show what was written.
    pub preview: bool,
    /// Sounds, as [`sound::load`] takes them.
    pub message: String,
    pub ring: String,
    pub end: String,
    /// Whether closing the window leaves the app running in the tray.
    pub tray: bool,
    /// Width and height of the window when it is not maximized.
    pub window: [f32; 2],
    pub maximized: bool,
}

impl Settings {
    const DEFAULT: Self = Self {
        mode: Mode::System,
        accent: 0,
        zoom: 100,
        notify: true,
        preview: true,
        message: String::new(),
        ring: String::new(),
        end: String::new(),
        tray: true,
        window: [1100.0, 740.0],
        maximized: false,
    };

    fn new() -> Self {
        let [message, ring, end] = [Slot::Message, Slot::Ring, Slot::End].map(|slot| slot.default());
        Self { message, ring, end, ..Self::DEFAULT }
    }

    /// Anything missing or unknown keeps its default.
    fn read(json: &Value) -> Self {
        let new = Self::new();
        let text = |key: &str, default: String| json[key].as_str().map_or(default, str::to_owned);
        Self {
            mode: match json["mode"].as_str() {
                Some("light") => Mode::Light,
                Some("dark") => Mode::Dark,
                _ => Mode::System,
            },
            accent: theme::ACCENTS.iter().position(|name| json["accent"] == *name).unwrap_or(0),
            zoom: json["zoom"].as_u64().filter(|z| ZOOMS.iter().any(|(zoom, _)| zoom == z)).unwrap_or(new.zoom),
            notify: json["notify"].as_bool().unwrap_or(new.notify),
            preview: json["preview"].as_bool().unwrap_or(new.preview),
            message: text("message", new.message),
            ring: text("ring", new.ring),
            end: text("end", new.end),
            tray: json["tray"].as_bool().unwrap_or(new.tray),
            window: [0, 1].map(|i| json["window"][i].as_f64().filter(|side| (100.0..=20_000.0).contains(side)).map_or(new.window[i], |side| side as f32)),
            maximized: json["maximized"].as_bool().unwrap_or(false),
        }
    }

    fn json(&self) -> Value {
        let mode = match self.mode {
            Mode::System => "system",
            Mode::Light => "light",
            Mode::Dark => "dark",
        };
        json!({
            "mode": mode, "accent": theme::ACCENTS[self.accent], "zoom": self.zoom, "notify": self.notify, "preview": self.preview,
            "message": self.message, "ring": self.ring, "end": self.end,
            "tray": self.tray, "window": self.window, "maximized": self.maximized,
        })
    }

    pub fn sound(&mut self, slot: Slot) -> &mut String {
        match slot {
            Slot::Message => &mut self.message,
            Slot::Ring => &mut self.ring,
            Slot::End => &mut self.end,
        }
    }

    pub fn apply(&self, ctx: &egui::Context) {
        theme::set_accent(self.accent);
        theme::install(ctx);
        ctx.set_theme(match self.mode {
            Mode::System => egui::ThemePreference::System,
            Mode::Light => egui::ThemePreference::Light,
            Mode::Dark => egui::ThemePreference::Dark,
        });
        ctx.set_zoom_factor(self.zoom as f32 / 100.0);
        ctx.request_repaint();
    }
}

/// Sounds and notifications start on other threads, so everyone can read these.
static CURRENT: RwLock<(Settings, Option<PathBuf>)> = RwLock::new((Settings::DEFAULT, None));

pub fn get() -> Settings {
    CURRENT.read().unwrap().0.clone()
}

/// Reads the settings from `dir`, where changes are saved too.
pub fn open(dir: &Path) {
    let path = dir.join("settings.json");
    let json = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    *CURRENT.write().unwrap() = (Settings::read(&json), Some(path));
}

fn change(ctx: &egui::Context, f: impl FnOnce(&mut Settings)) {
    save(f);
    get().apply(ctx);
}

pub fn save(f: impl FnOnce(&mut Settings)) {
    let mut current = CURRENT.write().unwrap();
    f(&mut current.0);
    if let Some(path) = &current.1
        && let Err(e) = std::fs::write(path, current.0.json().to_string())
    {
        eprintln!("could not save the settings: {e}");
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    Look,
    Alerts,
    App,
}

fn name(page: Page) -> &'static str {
    match page {
        Page::Look => "Look",
        Page::Alerts => "Notifications and sounds",
        Page::App => "App",
    }
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.add_space(16.0);
    ui.label(RichText::new(text).font(bold(14.0)));
    ui.add_space(4.0);
}

impl App {
    /// Returns whether to close it.
    pub fn settings_page(&mut self, ui: &mut egui::Ui, page: &mut Page, next: &mut Option<Dialog>) -> bool {
        ui.set_width(400.0);
        ui.label(RichText::new("Settings").font(bold(20.0)));
        ui.add_space(12.0);
        tabs(ui, page, &[Page::Look, Page::Alerts, Page::App].map(|page| (page, name(page))));
        // As high as the largest page, so that the window stays put, but always inside the app.
        let high = (ui.ctx().content_rect().height() - 230.0).clamp(140.0, 440.0);
        egui::ScrollArea::vertical().id_salt(name(*page)).max_height(high).auto_shrink(false).show(ui, |ui| match page {
            Page::Look => look(ui),
            Page::Alerts => self.alerts(ui),
            Page::App => self.app_page(ui, next),
        });
        ui.add_space(18.0);
        ui.vertical_centered(|ui| ui.add(egui::Button::new("Close").min_size(vec2(ui.available_width(), 38.0))).clicked()).inner
    }

    fn alerts(&self, ui: &mut egui::Ui) {
        let mut now = get();
        let before = now.clone();
        heading(ui, "New messages");
        ui.spacing_mut().icon_width = 20.0;
        ui.spacing_mut().icon_width_inner = 12.0;
        ui.checkbox(&mut now.notify, "Notify me about new messages");
        ui.add_enabled(now.notify, egui::Checkbox::new(&mut now.preview, "Show what was written"));
        for (slot, name) in [(Slot::Message, "Message sound"), (Slot::Ring, "Ringtone"), (Slot::End, "Call ended sound")] {
            heading(ui, name);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let chosen = now.sound(slot);
                    if icon_button(ui, icons::PLAY, &format!("Play {}", name.to_lowercase()), !chosen.is_empty()).clicked() {
                        self.wa.try_sound(chosen.clone());
                    }
                    let width = ui.available_width();
                    egui::ComboBox::from_id_salt(name).selected_text(sound::label(chosen)).width(width).height(320.0).truncate().show_ui(ui, |ui| {
                        ui.selectable_value(chosen, String::new(), "No sound");
                        for (group, sounds) in [("MessageRS", slot.own()), ("Windows", slot.windows())] {
                            if !sounds.is_empty() {
                                ui.add_space(6.0);
                                ui.label(RichText::new(group).size(12.0).color(c().muted));
                            }
                            for id in sounds {
                                let label = sound::label(&id);
                                ui.selectable_value(chosen, id, label);
                            }
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new("Your own").size(12.0).color(c().muted));
                        if chosen.starts_with(sound::FILE) {
                            let _ = ui.selectable_label(true, sound::label(chosen));
                        }
                        if ui.selectable_label(false, "Choose a file…").clicked() {
                            self.pick_sound(ui.ctx(), slot);
                        }
                    });
                });
            });
        }
        if now != before {
            for slot in [Slot::Message, Slot::Ring, Slot::End] {
                // Hearing it is the point of choosing it.
                if *now.sound(slot) != *before.clone().sound(slot) {
                    self.wa.try_sound(now.sound(slot).clone());
                }
            }
            change(ui.ctx(), |s| *s = now);
        }
    }

    fn pick_sound(&self, ctx: &egui::Context, slot: Slot) {
        let (wa, ctx) = (self.wa.clone(), ctx.clone());
        std::thread::spawn(move || {
            let sounds = ["wav", "mp3", "ogg", "opus", "m4a", "aac", "flac", "wma"];
            let Some(file) = rfd::FileDialog::new().set_title("Choose a sound").add_filter("Sounds", &sounds).pick_file() else { return };
            let id = format!("{}{}", sound::FILE, file.display());
            match sound::load(&id) {
                Ok(_) => {
                    change(&ctx, |s| *s.sound(slot) = id.clone());
                    wa.try_sound(id);
                }
                Err(e) => wa.say(format!("That sound cannot be used. {e}")),
            }
        });
    }

    fn app_page(&mut self, ui: &mut egui::Ui, next: &mut Option<Dialog>) {
        ui.add_space(16.0);
        ui.label(format!("MessageRS {}", update::VERSION));
        let state = self.updates.state();
        let (note, color) = match &state {
            State::Checking => ("Checking for updates…".into(), c().muted),
            State::Current => ("You have the newest version.".into(), c().muted),
            State::Newer(release) => (format!("Version {} is available.", release.version), c().accent),
            State::Downloading(percent) => (format!("Downloading the update, {percent}%"), c().muted),
            State::Ready => ("The update is ready. MessageRS closes and opens again by itself.".into(), c().accent),
            State::Failed(e) => (e.clone(), c().error),
        };
        ui.label(RichText::new(note).size(13.0).color(color));
        ui.add_space(12.0);
        ui.vertical_centered(|ui| {
            let wide = vec2(ui.available_width(), 38.0);
            let main = |text: &str| egui::Button::new(RichText::new(text).color(c().on_fill)).fill(c().fill).min_size(wide);
            match &state {
                State::Newer(release) if ui.add(main("Update now")).clicked() => self.updates.download(release.clone()),
                State::Ready if ui.add(main("Restart to update")).clicked() => self.updates.restart(),
                _ => {}
            }
            let check = egui::Button::new("Check for updates").min_size(wide);
            if ui.add_enabled(!matches!(state, State::Checking | State::Downloading(_) | State::Ready), check).clicked() {
                self.updates.check();
            }
            if let Some(own) = self.wa.own()
                && ui.add(egui::Button::new("View my profile").min_size(wide)).clicked()
            {
                *next = Some(Dialog::Profile(own));
            }
        });
        if cfg!(windows) {
            heading(ui, "Closing the window");
            let mut tray = get().tray;
            ui.spacing_mut().icon_width = 20.0;
            ui.spacing_mut().icon_width_inner = 12.0;
            if ui.checkbox(&mut tray, "Keep running in the tray").changed() {
                change(ui.ctx(), |s| s.tray = tray);
            }
            let note =
                if tray { "Messages and calls still arrive. To quit, right-click the icon next to the clock." } else { "Closing the window quits MessageRS." };
            ui.label(RichText::new(note).size(13.0).color(c().muted));
        }
        let ffmpeg = self.ffmpeg.state();
        if ffmpeg != ffmpeg::State::Installed {
            ui.add_space(16.0);
            ui.label(RichText::new("Videos, voice notes and your camera need FFmpeg.").size(13.0).color(c().muted));
            ui.add_space(6.0);
            self.install_ffmpeg(ui, &ffmpeg);
        }
    }
}

fn look(ui: &mut egui::Ui) {
    let mut now = get();
    let before = now.clone();
    heading(ui, "Mode");
    tabs(ui, &mut now.mode, &[(Mode::System, "Same as Windows"), (Mode::Light, "Light"), (Mode::Dark, "Dark")]);
    heading(ui, "Color");
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        for (i, name) in theme::ACCENTS.iter().enumerate() {
            let (rect, response) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::click());
            let on = now.accent == i;
            response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, *name));
            ui.painter().circle_filled(rect.center(), 13.0, theme::fill_of(i));
            if on || response.hovered() || response.has_focus() {
                ui.painter().circle_stroke(rect.center(), 17.0, Stroke::new(2.0, if on { c().text } else { c().edge }));
            }
            if response.on_hover_text(*name).clicked() {
                now.accent = i;
            }
        }
    });
    heading(ui, "Size");
    tabs(ui, &mut now.zoom, &ZOOMS);
    heading(ui, "Preview");
    egui::Frame::new().fill(c().bg).stroke(Stroke::new(1.0, c().line)).corner_radius(12).inner_margin(12).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let bubble = |ui: &mut egui::Ui, text: &str, fill: Color32| {
            egui::Frame::new().fill(fill).corner_radius(14).inner_margin(egui::Margin::symmetric(13, 9)).show(ui, |ui| ui.label(text));
        };
        bubble(ui, "How does this look?", c().panel);
        ui.with_layout(Layout::top_down(Align::Max), |ui| bubble(ui, "Just right", c().mine));
    });
    if now != before {
        change(ui.ctx(), |s| *s = now);
    }
}

impl crate::wa::Wa {
    /// Plays a sound once, or says why it cannot.
    fn try_sound(self: &std::sync::Arc<Self>, id: String) {
        let this = self.clone();
        std::thread::spawn(move || {
            if let Err(e) = sound::preview(&id) {
                this.say(format!("Could not play that sound. {e}"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_restart_and_damage() {
        let mut changed = Settings::new();
        (changed.window, changed.maximized, changed.tray) = ([1500.5, 900.0], true, false);
        (changed.mode, changed.accent, changed.zoom, changed.preview) = (Mode::Light, 2, 125, false);
        *changed.sound(Slot::Ring) = String::new();
        assert_eq!(Settings::read(&changed.json()), changed);
        for bad in [Value::Null, json!([1]), json!({ "accent": "plaid", "zoom": 9000, "mode": 3, "ring": 4, "window": [-5, "x"] })] {
            assert_eq!(Settings::read(&bad), Settings::new());
        }
    }
}
