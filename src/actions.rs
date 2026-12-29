//! What can be done with messages: reacting, answering, forwarding, saving, selecting and deleting.
use crate::ffmpeg;
use crate::store::{self, Chat, Msg};
use crate::theme::c;
use crate::update::{self, State};
use crate::wa::Row;
use crate::{App, bold, card, chat_row, emoji_picker, icon_button, icons};
use eframe::egui::{self, Align, Color32, Layout, Margin, Pos2, RichText, Stroke, Vec2, vec2};

/// The reactions WhatsApp offers first.
const QUICK: [&str; 6] = ["👍", "❤️", "😂", "😮", "😢", "🙏"];
/// WhatsApp stops deleting for everyone after two and a half days.
const DELETE_WINDOW: i64 = 60 * 3600;
/// WhatsApp forwards to this many chats at once.
const MOST_CHATS: usize = 5;

/// The menu of one message.
pub struct Menu {
    pub id: String,
    pub at: Pos2,
    /// Shows every emoji instead of the actions.
    pub emoji: bool,
}

pub enum Dialog {
    /// Offers to install FFmpeg.
    Ffmpeg,
    Settings,
    Delete(Vec<String>),
    Forward {
        ids: Vec<String>,
        search: String,
        chats: Vec<Chat>,
        chosen: Vec<String>,
    },
}

/// Whether the server has the message, so that others can refer to it.
fn delivered(m: &Msg) -> bool {
    (store::SENT..=store::READ).contains(&m.status) && m.text != store::WAITING
}

/// Whether these can still be deleted for everyone, at the time `now`.
fn for_everyone(msgs: &[Msg], now: i64) -> bool {
    !msgs.is_empty() && msgs.iter().all(|m| m.from_me && delivered(m) && now - m.ts < DELETE_WINDOW)
}

fn item(ui: &mut egui::Ui, icon: &str, text: &str) -> bool {
    let button = egui::Button::new(RichText::new(format!("{icon}   {text}")).size(14.0)).frame_when_inactive(false).corner_radius(8);
    let button = ui.add(button.min_size(vec2(ui.available_width(), 34.0)));
    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, text));
    button.clicked()
}

impl App {
    fn msgs(&self, ids: &[String]) -> Vec<Msg> {
        self.rows.iter().filter(|r| ids.contains(&r.msg.id)).map(|r| r.msg.clone()).collect()
    }

    pub fn react(&mut self, jid: &str, id: &str, emoji: &str) {
        let Some(row) = self.rows.iter().find(|r| r.msg.id == id) else { return };
        // The same one again takes it back.
        let again = row.msg.reactions.iter().any(|r| r.from_me && r.emoji == emoji);
        self.error = self.wa.react(jid, &row.msg, if again { "" } else { emoji }).err().map(|e| e.to_string());
    }

    pub fn message_menu(&mut self, ui: &mut egui::Ui, jid: &str) {
        let Some(menu) = &self.menu else { return };
        let Some(row) = self.rows.iter().find(|r| r.msg.id == menu.id) else {
            self.menu = None;
            return;
        };
        let (id, m) = (menu.id.clone(), &row.msg);
        let (mut open, mut done, mut more) = (true, false, menu.emoji);
        let mut emoji = None;
        let (mut answer, mut dialog, mut save, mut select) = (false, None, false, false);
        egui::Popup::new(egui::Id::unique("message menu"), ui.ctx().clone(), menu.at, ui.layer_id())
            .kind(egui::PopupKind::Menu)
            .open_bool(&mut open)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                if menu.emoji {
                    emoji = emoji_picker(ui).map(str::to_owned);
                    return;
                }
                ui.set_width(252.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                if delivered(m) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        ui.spacing_mut().button_padding = Vec2::ZERO;
                        for choice in QUICK {
                            let mine = m.reactions.iter().any(|r| r.from_me && r.emoji == choice);
                            let button = egui::Button::new(RichText::new(choice).size(20.0)).corner_radius(17).min_size(Vec2::splat(34.0));
                            let button = ui.add(if mine { button.fill(c().mine) } else { button.frame_when_inactive(false) });
                            let name = emojis::get(choice).map_or(choice, |e| e.name());
                            button.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, mine, format!("React with {name}")));
                            if button.clicked() {
                                emoji = Some(choice.to_owned());
                            }
                        }
                        more = icon_button(ui, icons::PLUS, "More reactions", true).clicked();
                    });
                    ui.add_space(4.0);
                    ui.separator();
                    answer = item(ui, icons::ARROW_BEND_UP_LEFT, "Reply");
                    if item(ui, icons::ARROW_BEND_UP_RIGHT, "Forward") {
                        dialog = Some(false);
                    }
                }
                let words = row.media.as_ref().map_or(&m.text, |media| &media.caption);
                if m.status < store::CALL && !words.is_empty() && item(ui, icons::COPY, "Copy text") {
                    ui.ctx().copy_text(words.clone());
                    done = true;
                }
                save = row.media.is_some() && item(ui, icons::DOWNLOAD_SIMPLE, "Save as");
                select = item(ui, icons::CHECK_SQUARE, "Select");
                if item(ui, icons::TRASH, "Delete") {
                    dialog = Some(true);
                }
            });
        if answer {
            self.answering = Some(m.clone());
            self.focus_composer = true;
        }
        if save {
            self.save(vec![id.clone()]);
        }
        if let Some(emoji) = &emoji {
            self.react(jid, &id, emoji);
        }
        if select {
            self.selected = vec![id.clone()];
        }
        match dialog {
            Some(true) => self.dialog = Some(Dialog::Delete(vec![id])),
            Some(false) => self.start_forward(vec![id]),
            None => {}
        }
        if !open || done || answer || save || select || emoji.is_some() || dialog.is_some() {
            self.menu = None;
        } else if let Some(menu) = &mut self.menu {
            menu.emoji = more;
        }
    }

    fn start_forward(&mut self, ids: Vec<String>) {
        match self.store.chats("") {
            Ok(chats) => self.dialog = Some(Dialog::Forward { ids, search: String::new(), chats, chosen: vec![] }),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Stands in for the chat's header while messages are selected.
    pub fn selection_bar(&mut self, ui: &mut egui::Ui) {
        // Messages can disappear while selected.
        self.selected.retain(|id| self.rows.iter().any(|r| r.msg.id == *id));
        let chosen: Vec<&Row> = self.rows.iter().filter(|r| self.selected.contains(&r.msg.id)).collect();
        let files = chosen.iter().filter(|r| r.media.is_some()).count();
        let sendable = !chosen.is_empty() && chosen.iter().all(|r| delivered(&r.msg));
        let (mut save, mut forward, mut delete, mut stop) = (false, false, false, false);
        ui.horizontal(|ui| {
            ui.set_min_height(44.0);
            stop = icon_button(ui, icons::X, "Stop selecting", true).clicked();
            ui.add_space(6.0);
            ui.label(RichText::new(format!("{} selected", chosen.len())).font(bold(16.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                delete = icon_button(ui, icons::TRASH, "Delete", !chosen.is_empty()).clicked();
                forward = icon_button(ui, icons::ARROW_BEND_UP_RIGHT, "Forward", sendable).clicked();
                let label = if files > 1 { format!("Save all {files}") } else { "Save as".into() };
                save = ui.add_enabled(files > 0, egui::Button::new(label).corner_radius(19)).clicked();
            });
        });
        let ids = self.selected.clone();
        if save {
            self.save(ids);
        } else if forward {
            self.start_forward(ids);
        } else if delete {
            self.dialog = Some(Dialog::Delete(ids));
        } else if stop {
            self.selected.clear();
        }
    }

    pub fn dialogs(&mut self, ui: &egui::Ui) {
        let Some(mut dialog) = self.dialog.take() else { return };
        // Settings open without a chat. The others start from a message in one.
        let jid = self.open.clone().unwrap_or_default();
        let modal = egui::Modal::new(egui::Id::unique("dialog")).frame(card().inner_margin(22));
        let (mut result, mut close) = (None, false);
        let shown = modal.show(ui.ctx(), |ui| match &mut dialog {
            Dialog::Ffmpeg => {
                ui.set_width(330.0);
                let state = self.ffmpeg.state();
                let done = state == ffmpeg::State::Installed;
                ui.label(RichText::new(if done { "FFmpeg is installed" } else { "Install FFmpeg" }).font(bold(18.0)));
                ui.add_space(6.0);
                let note = if done {
                    "Videos, voice notes and your camera are ready to use."
                } else {
                    "MessageRS needs this free program for videos, voice notes and your camera. The download is about 120 MB."
                };
                ui.label(RichText::new(note).color(c().muted));
                ui.add_space(16.0);
                if !done {
                    self.install_ffmpeg(ui, &state);
                }
                ui.vertical_centered(|ui| {
                    let label = match state {
                        ffmpeg::State::Installed => "Done",
                        ffmpeg::State::Installing => "Continue in background",
                        _ => "Not now",
                    };
                    close = ui.add(egui::Button::new(label).min_size(vec2(ui.available_width(), 38.0))).clicked();
                });
            }
            Dialog::Settings => {
                ui.set_width(330.0);
                ui.label(RichText::new("Settings").font(bold(18.0)));
                ui.add_space(12.0);
                ui.label(format!("MessageRS {}", update::VERSION));
                let state = self.updates.state();
                let (note, color) = match &state {
                    State::Checking => ("Checking for updates…".into(), c().muted),
                    State::Current => ("You have the newest version.".into(), c().muted),
                    State::Newer(version) => (format!("Version {version} is available."), c().accent),
                    State::Failed(e) => (e.clone(), c().error),
                };
                ui.label(RichText::new(note).size(13.0).color(color));
                ui.add_space(16.0);
                let ffmpeg = self.ffmpeg.state();
                if ffmpeg != ffmpeg::State::Installed {
                    ui.label(RichText::new("Videos, voice notes and your camera need FFmpeg.").size(13.0).color(c().muted));
                    ui.add_space(6.0);
                    self.install_ffmpeg(ui, &ffmpeg);
                    ui.add_space(12.0);
                }
                ui.vertical_centered(|ui| {
                    let wide = vec2(ui.available_width(), 38.0);
                    if let State::Newer(version) = &state {
                        let button = egui::Button::new(RichText::new("Download update").color(c().on_fill)).fill(c().fill);
                        if ui.add(button.min_size(wide)).clicked() {
                            self.updates.download(version);
                        }
                    }
                    let check = egui::Button::new("Check for updates").min_size(wide);
                    if ui.add_enabled(state != State::Checking, check).clicked() {
                        self.updates.check();
                    }
                    close = ui.add(egui::Button::new("Close").min_size(wide)).clicked();
                });
            }
            Dialog::Delete(ids) => {
                let msgs = self.msgs(ids);
                let now = jiff::Timestamp::now().as_second();
                ui.set_width(330.0);
                ui.label(
                    RichText::new(if msgs.len() == 1 { "Delete this message?".into() } else { format!("Delete {} messages?", msgs.len()) }).font(bold(18.0)),
                );
                ui.add_space(6.0);
                let everyone = for_everyone(&msgs, now);
                let note = if everyone {
                    "You can remove it from everyone's phone, or only from your own devices."
                } else {
                    "It is removed from your own devices only."
                };
                ui.label(RichText::new(note).color(c().muted));
                ui.add_space(16.0);
                let wide = vec2(ui.available_width(), 38.0);
                let red = |text: &str| {
                    egui::Button::new(RichText::new(text).color(c().error)).stroke(Stroke::new(1.0, c().error.gamma_multiply(0.6))).fill(Color32::TRANSPARENT)
                };
                ui.vertical_centered(|ui| {
                    if everyone && ui.add(red("Delete for everyone").min_size(wide)).clicked() {
                        result = Some(self.wa.delete_for_everyone(&jid, msgs.clone()));
                    }
                    if ui.add(red("Delete for me").min_size(wide)).clicked() {
                        result = Some(self.wa.delete_for_me(&jid, msgs));
                    }
                    close = ui.add(egui::Button::new("Cancel").min_size(wide)).clicked();
                });
            }
            Dialog::Forward { ids, search, chats, chosen } => {
                ui.set_width(360.0);
                ui.label(RichText::new("Forward to").font(bold(18.0)));
                ui.add_space(8.0);
                let edit = egui::TextEdit::singleline(search).hint_text("Search chats").margin(Margin::symmetric(14, 9)).desired_width(f32::INFINITY);
                if ui.add(edit).changed()
                    && let Ok(found) = self.store.chats(search.trim())
                {
                    *chats = found;
                }
                ui.add_space(8.0);
                egui::ScrollArea::vertical().max_height(330.0).auto_shrink([false, true]).show_rows(ui, crate::ROW, chats.len(), |ui, rows| {
                    for chat in &chats[rows] {
                        let on = chosen.contains(&chat.jid);
                        if chat_row(ui, chat, self.photo(&chat.jid), on, None).clicked() {
                            if on {
                                chosen.retain(|jid| *jid != chat.jid);
                            } else if chosen.len() < MOST_CHATS {
                                chosen.push(chat.jid.clone());
                            }
                        }
                    }
                });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} of {MOST_CHATS} chats", chosen.len())).size(12.5).color(c().muted));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let send = egui::Button::new(RichText::new("Forward").color(c().on_fill)).fill(c().fill);
                        if ui.add_enabled(!chosen.is_empty(), send).clicked() {
                            result = Some(self.wa.forward(&self.msgs(ids), chosen));
                        }
                        close = ui.button("Cancel").clicked();
                    });
                });
            }
        });
        if let Some(result) = result {
            self.error = result.err().map(|e| e.to_string());
            self.selected.clear();
        } else if !close && !shown.should_close() {
            self.dialog = Some(dialog);
        } else if matches!(dialog, Dialog::Ffmpeg)
            && let Err(e) = std::fs::write(&self.offered, "")
        {
            eprintln!("could not note that FFmpeg was offered: {e}");
        }
    }

    /// The install button, or how the installation is going.
    fn install_ffmpeg(&self, ui: &mut egui::Ui, state: &ffmpeg::State) {
        if let ffmpeg::State::Failed(e) = state {
            ui.label(RichText::new(e).size(13.0).color(c().error));
            ui.add_space(8.0);
        }
        if *state == ffmpeg::State::Installing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Installing. This can take a few minutes.");
            });
            ui.add_space(8.0);
            return;
        }
        let label = if *state == ffmpeg::State::Missing { "Install FFmpeg" } else { "Try again" };
        let button = egui::Button::new(RichText::new(label).color(c().on_fill)).fill(c().fill);
        ui.vertical_centered(|ui| {
            if ui.add(button.min_size(vec2(ui.available_width(), 38.0))).clicked() {
                self.ffmpeg.install();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_for_everyone_needs_own_recent_sent_messages() {
        let m = |from_me, status, ts| Msg { from_me, status, ts, ..Default::default() };
        let now = 1_000_000;
        assert!(for_everyone(&[m(true, store::SENT, now), m(true, store::READ, now - 3600)], now));
        for bad in
            [m(false, store::SENT, now), m(true, store::FAILED, now), m(true, store::PENDING, now), m(true, store::DELETED, now), m(true, store::SENT, 0)]
        {
            assert!(!for_everyone(&[m(true, store::SENT, now), bad], now));
        }
        assert!(!for_everyone(&[], now));
    }
}
