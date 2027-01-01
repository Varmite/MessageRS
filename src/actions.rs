//! What can be done with messages: reacting, answering, editing, forwarding, saving, selecting and deleting.
use crate::ffmpeg;
use crate::profile::Act;
use crate::settings::Page;
use crate::store::{self, Chat, Msg, Receipt};
use crate::theme::c;
use crate::wa::{Row, editable};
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
    Settings(Page),
    /// About this person or group.
    Profile(String),
    /// Who got, read and played a message of this account.
    Info {
        id: String,
        people: Vec<Receipt>,
    },
    /// Asks for how long.
    Pin(String),
    Delete(Vec<String>),
    DeleteStatus(String),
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

/// What is known about one person and a message, as one line.
fn note(r: &Receipt) -> String {
    let times = [("Delivered", r.delivered), ("Read", r.read), ("Played", r.played)];
    let times: Vec<_> = times.iter().filter(|(_, at)| *at > 0).map(|(what, at)| format!("{what} {}", when(*at))).collect();
    times.join("  ·  ")
}

/// Short, so that three of them fit next to each other.
fn when(at: i64) -> String {
    let (date, time) = crate::local(at);
    if crate::day_label(date) == "Today" { time } else { format!("{} {time}", date.strftime("%d/%m")) }
}

/// One entry of a menu.
pub fn item(ui: &mut egui::Ui, icon: &str, text: &str) -> bool {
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
        let (mut answer, mut edit, mut info, mut pin, mut dialog, mut save, mut select) = (false, false, false, false, None, false, false);
        let pinned = self.pins.0.iter().any(|p| p.id == id);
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
                    edit = editable(m, jiff::Timestamp::now().as_second()) && item(ui, icons::PENCIL_SIMPLE, "Edit");
                    if item(ui, icons::ARROW_BEND_UP_RIGHT, "Forward") {
                        dialog = Some(false);
                    }
                    pin = item(ui, if pinned { icons::PUSH_PIN_SLASH } else { icons::PUSH_PIN }, if pinned { "Unpin" } else { "Pin" });
                }
                let words = row.media.as_ref().map_or(&m.text, |media| &media.caption);
                if m.status < store::CALL && !words.is_empty() && item(ui, icons::COPY, "Copy text") {
                    ui.ctx().copy_text(words.clone());
                    done = true;
                }
                save = row.media.is_some() && item(ui, icons::DOWNLOAD_SIMPLE, "Save as");
                info = m.from_me && delivered(m) && item(ui, icons::INFO, "Info");
                select = item(ui, icons::CHECK_SQUARE, "Select");
                if item(ui, icons::TRASH, "Delete") {
                    dialog = Some(true);
                }
            });
        let (m, words) = (m.clone(), row.media.as_ref().map_or(&m.text, |media| &media.caption).clone());
        if answer || edit {
            self.stop_editing();
            self.answering = answer.then(|| m.clone());
            self.focus_composer = true;
        }
        if edit {
            let draft = self.drafts.insert(jid.to_owned(), words).unwrap_or_default();
            self.editing = Some((m.clone(), draft));
        }
        if info {
            self.start_info(jid, &id);
        }
        if pin && pinned {
            self.error = self.wa.pin(jid, &m, 0).err().map(|e| e.to_string());
        } else if pin {
            self.dialog = Some(Dialog::Pin(id.clone()));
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
        if !open || done || answer || edit || info || pin || save || select || emoji.is_some() || dialog.is_some() {
            self.menu = None;
        } else if let Some(menu) = &mut self.menu {
            menu.emoji = more;
        }
    }

    fn start_info(&mut self, jid: &str, id: &str) {
        if store::is_group(jid) {
            // Names and photos of members who never wrote anything come with it.
            self.wa.load_profile(jid);
        }
        match self.store.receipts(jid, id) {
            Ok(people) => self.dialog = Some(Dialog::Info { id: id.to_owned(), people }),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Returns whether to close it, and whose profile to open.
    fn info_page(&self, ui: &mut egui::Ui, jid: &str, id: &str, people: &[Receipt]) -> (bool, Option<Act>) {
        let Some(m) = self.rows.iter().map(|r| &r.msg).find(|m| m.id == id) else { return (true, None) };
        let (group, own) = (store::is_group(jid), self.wa.own().as_deref() == Some(jid));
        let silent = people.iter().all(|r| r.delivered + r.read + r.played == 0);
        let mut people = people.to_vec();
        let nobody = |jid: &str, name: &str| Receipt { jid: jid.into(), name: name.into(), delivered: 0, read: 0, played: 0 };
        let title = if own { "yourself".into() } else { self.store.title(jid).unwrap_or_else(|_| store::fallback_name(jid)) };
        if people.is_empty() && group {
            // Older messages have no list of their own, so it shows who is in the group now.
            people.extend(self.wa.profile(jid).members.iter().filter(|p| p.name != "You").map(|p| nobody(&p.jid, &p.name)));
        } else if people.is_empty() && !own {
            people.push(nobody(jid, &title));
        }
        ui.set_width(464.0);
        ui.label(RichText::new("Message info").font(bold(18.0)));
        ui.add_space(8.0);
        let (date, time) = crate::local(m.ts);
        ui.label(RichText::new(format!("Sent {} at {time}", crate::day_label(date).trim().replace("Today", "today").replace("Yesterday", "yesterday"))));
        let to = if group && !people.is_empty() {
            format!("To {title}, {}", if people.len() == 1 { "1 person".into() } else { format!("{} people", people.len()) })
        } else {
            format!("To {title}")
        };
        ui.add(egui::Label::new(RichText::new(to).color(c().muted)).truncate());
        let mut act = None;
        // A chat with one person says what the ticks say, even when the time is not known.
        let known = if group { store::SENT } else { m.status };
        let reached = |r: &Receipt| match r {
            r if r.played > 0 => store::PLAYED,
            r if r.read > 0 => store::READ,
            r if r.delivered > 0 => store::DELIVERED,
            _ => store::SENT,
        };
        let high = (ui.ctx().content_rect().height() - 260.0).max(150.0);
        egui::ScrollArea::vertical().max_height(high).min_scrolled_height(high).auto_shrink([false, true]).show(ui, |ui| {
            let parts = [(store::PLAYED, "Played by"), (store::READ, "Read by"), (store::DELIVERED, "Delivered to"), (store::SENT, "Sent to")];
            for (step, heading) in parts {
                let part: Vec<&Receipt> = people.iter().filter(|r| reached(r).max(known) == step).collect();
                if part.is_empty() {
                    continue;
                }
                ui.add_space(16.0);
                ui.label(RichText::new(if part.len() > 1 { format!("{heading} {}", part.len()) } else { heading.into() }).font(bold(14.0)));
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                for r in part {
                    if self.person_row(ui, &r.jid, &r.name, false, || note(r)) {
                        act = Some(Act::Person(r.jid.clone()));
                    }
                }
            }
            if silent && !own && m.status > store::SENT {
                ui.add_space(12.0);
                let text = "MessageRS has no times for this message. Your phone may still show them.";
                ui.add(egui::Label::new(RichText::new(text).size(13.0).color(c().muted)).wrap());
            }
        });
        ui.add_space(16.0);
        let close = ui.vertical_centered(|ui| ui.add(egui::Button::new("Close").min_size(vec2(ui.available_width(), 38.0))).clicked()).inner;
        (close, act)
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
        let (mut result, mut close, mut next, mut act) = (None, false, None, None);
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
            Dialog::Settings(page) => close = self.settings_page(ui, page, &mut next),
            Dialog::Profile(jid) => (close, act) = self.profile_page(ui, jid),
            Dialog::Info { id, people } => (close, act) = self.info_page(ui, &jid, id, people),
            Dialog::Pin(id) => {
                ui.set_width(330.0);
                ui.label(RichText::new("Pin this message").font(bold(18.0)));
                ui.add_space(6.0);
                let full = self.pins.0.len() == 3;
                let note = if full {
                    "Everyone in the chat sees it at the top. It takes the place of the oldest of the three pinned messages."
                } else {
                    "Everyone in the chat sees it at the top. How long should it stay there?"
                };
                ui.label(RichText::new(note).color(c().muted));
                ui.add_space(16.0);
                let wide = vec2(ui.available_width(), 38.0);
                ui.vertical_centered(|ui| {
                    for (days, label) in [(1, "24 hours"), (7, "7 days"), (30, "30 days")] {
                        if ui.add(egui::Button::new(label).min_size(wide)).clicked() {
                            result = self.msgs(std::slice::from_ref(id)).first().map(|m| self.wa.pin(&jid, m, days)).or(Some(Ok(())));
                        }
                    }
                    ui.add_space(8.0);
                    close = ui.add(egui::Button::new("Cancel").frame_when_inactive(false).min_size(wide)).clicked();
                });
            }
            Dialog::DeleteStatus(id) => close = self.delete_status_dialog(ui, id),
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
        if let Some(Dialog::Profile(jid)) = next {
            return self.view_profile(&jid);
        }
        match act {
            Some(Act::Chat(jid)) => return self.select(jid),
            Some(Act::Person(jid)) => return self.view_profile(&jid),
            Some(Act::Photo(jid)) => return self.photo_page = Some(jid),
            Some(Act::Call(jid, video)) => {
                self.error = self.wa.start_call(&jid, video).err().map(|e| e.to_string());
                return;
            }
            None => {}
        }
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
    pub fn install_ffmpeg(&self, ui: &mut egui::Ui, state: &ffmpeg::State) {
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
