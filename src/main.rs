#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod av;
mod badge;
mod call;
mod call_view;
mod ffmpeg;
mod media;
mod notify;
mod player;
mod profile;
mod settings;
mod sound;
mod squircle;
mod status;
mod store;
mod theme;
mod tray;
mod update;
mod viewer;
mod wa;

use eframe::egui::{self, Align, Align2, Color32, FontId, Key, Layout, Margin, RichText, Sense, Vec2, pos2, vec2};
use egui_phosphor::regular as icons;
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use media::{Format, Kind, Media, Textures};
use player::{Player, Recorder, Source};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use store::{Chat, Msg, Store};
use theme::c;
use wa::{Fetch, Outgoing, Presence, Row, Status, Wa};
use whatsapp_rust::types::presence::ChatActivity;

const ROW: f32 = 70.0;
/// Few enough to open a chat within one frame of the screen.
const PAGE: usize = 80;
const OLDER: usize = 200;
/// While many changes arrive, such as after linking, the lists are read again only this often.
const CALM: Duration = Duration::from_millis(120);
/// The other side forgets that this one is typing after a while, so say it again.
const TYPING_AGAIN: Duration = Duration::from_secs(8);
/// Without a key for this long, nobody is typing.
const TYPING_PAUSE: Duration = Duration::from_secs(5);

/// A chat and the files picked for it.
type Picked = (String, Vec<PathBuf>);
/// Room between the cards that make up the window.
const GAP: i8 = 12;
/// Lifts bubbles and cards just off the page.
fn soft() -> egui::Shadow {
    egui::Shadow { offset: [0, 1], blur: 5, spread: 0, color: Color32::from_black_alpha(c().shadow) }
}

type Error = Box<dyn std::error::Error + Send + Sync>;

struct App {
    wa: Arc<Wa>,
    store: Store,
    seen: u64,
    chats: Vec<Chat>,
    search: String,
    filter: Filter,
    open: Option<String>,
    rows: Vec<Row>,
    limit: usize,
    /// The width of the chat, and how high each message is at that width. Those off screen are not laid out again.
    heights: (f32, HashMap<String, f32>),
    /// Scrolls to this message in the next frame.
    go_to: Option<String>,
    /// The message the next one will answer.
    /// What is pinned in the open chat, and which of it the bar shows.
    pins: (Vec<store::Pin>, usize),
    answering: Option<Msg>,
    /// The message being edited, and the draft that waits meanwhile.
    editing: Option<(Msg, String)>,
    /// While not empty, a click selects a message.
    selected: Vec<String>,
    /// Everyone with a status, whether their list shows in place of the chats, and the one on screen.
    people: Vec<status::Person>,
    statuses: bool,
    story: Option<status::Show>,
    /// While a new status is being written, the number of its background.
    posting: Option<usize>,
    menu: Option<actions::Menu>,
    dialog: Option<actions::Dialog>,
    /// The size of the window to open with next time, and whether it is maximized.
    window: ([f32; 2], bool),
    /// Whether the chat of the open profile is muted.
    muted: bool,
    /// What is being changed about the open profile.
    profile_edit: Option<profile::Edit>,
    /// Whose profile photo fills the window.
    photo_page: Option<String>,
    /// The photo or video shown in full.
    viewer: Option<String>,
    /// What plays right now, by message or file.
    player: Option<(String, Player)>,
    scrub: Option<viewer::Scrub>,
    recorder: Option<Recorder>,
    /// Which of the files about to be sent is shown large.
    shown: usize,
    /// Whether photos and videos go out in high quality.
    hd: bool,
    /// The chat being typed in, when that was last sent, and the last key.
    typing: Option<(String, Instant, Instant)>,
    notice: Option<(String, Instant)>,
    reloaded: Instant,
    updates: update::Updates,
    ffmpeg: ffmpeg::Ffmpeg,
    /// Exists once the offer to install FFmpeg was closed.
    offered: std::path::PathBuf,
    drafts: HashMap<String, String>,
    /// Files waiting to be sent, by chat.
    attached: HashMap<String, Vec<viewer::Attachment>>,
    /// Answers of the file dialog, which runs on its own thread.
    picked: (mpsc::Sender<Picked>, mpsc::Receiver<Picked>),
    paste_keys: viewer::PasteKeys,
    textures: Textures,
    stage: call_view::Stage,
    qr: Option<(String, egui::TextureHandle)>,
    focus_composer: bool,
    /// Search inside the open chat, while its box is showing.
    find: Option<String>,
    error: Option<String>,
    /// The setting this follows, and the icon while there is one.
    tray: (bool, Option<tray::Tray>),
    /// The change up to which unread messages were counted, and the number on the icons.
    badge: (u64, Option<i64>),
    /// Held for the life of the process: two copies would corrupt the encryption session.
    _lock: std::fs::File,
}

/// Which chats the list shows.
#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Unread,
    Groups,
}

/// A floating surface on the page.
fn card() -> egui::Frame {
    let shadow = egui::Shadow { offset: [0, 3], blur: 12, spread: 0, color: Color32::from_black_alpha(c().shadow) };
    egui::Frame::new().fill(c().panel).stroke(egui::Stroke::new(1.0, c().line)).corner_radius(16).shadow(shadow)
}

fn data_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).or_else(|| Some(std::env::home_dir()?.join(".local/share")));
    Some(base?.join("MessageRS"))
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self, Error> {
        let dir = data_dir().ok_or("No folder for app data")?;
        std::fs::create_dir_all(&dir)?;
        let lock = std::fs::File::create(dir.join("lock"))?;
        if lock.try_lock().is_err() {
            tray::show_running(&dir);
            return Err("MessageRS is already running".into());
        }
        tray::listen(&dir, &cc.egui_ctx);
        cc.egui_ctx.add_plugin(squircle::Squircles);
        style(&cc.egui_ctx);
        settings::get().apply(&cc.egui_ctx);
        notify::register(&dir);
        let wa = Wa::start(dir.clone(), cc.egui_ctx.clone())?;
        let updates = update::Updates::new(wa.runtime(), cc.egui_ctx.clone(), &dir);
        let ffmpeg = ffmpeg::Ffmpeg::new(cc.egui_ctx.clone());
        let offered = dir.join("ffmpeg-offered");
        let offer = ffmpeg.state() == ffmpeg::State::Missing && !offered.exists();
        Ok(Self {
            textures: Textures::new(cc.egui_ctx.clone(), wa.runtime()),
            wa,
            stage: Default::default(),
            store: Store::open(&dir.join("messages.db"))?,
            seen: 0,
            chats: vec![],
            search: String::new(),
            filter: Filter::All,
            open: None,
            rows: vec![],
            limit: PAGE,
            heights: Default::default(),
            go_to: None,
            pins: (vec![], 0),
            answering: None,
            editing: None,
            selected: vec![],
            people: vec![],
            statuses: false,
            story: None,
            posting: None,
            menu: None,
            dialog: offer.then_some(actions::Dialog::Ffmpeg),
            muted: false,
            profile_edit: None,
            photo_page: None,
            window: (settings::get().window, settings::get().maximized),
            viewer: None,
            player: None,
            scrub: None,
            recorder: None,
            shown: 0,
            hd: true,
            typing: None,
            notice: None,
            reloaded: Instant::now(),
            updates,
            ffmpeg,
            offered,
            drafts: HashMap::new(),
            attached: HashMap::new(),
            picked: mpsc::channel(),
            paste_keys: Default::default(),
            qr: None,
            focus_composer: false,
            find: None,
            error: None,
            tray: (false, None),
            badge: (0, None),
            _lock: lock,
        })
    }

    fn reload(&mut self) -> Result<(), Error> {
        // Learning a contact's phone number can move the open chat to a new key.
        if let Some(open) = &mut self.open {
            let now = self.store.canonical(open)?;
            if now != *open {
                if let Some(draft) = self.drafts.remove(open) {
                    self.drafts.insert(now.clone(), draft);
                }
                if let Some(files) = self.attached.remove(open) {
                    self.attached.insert(now.clone(), files);
                }
                *open = now;
            }
        }
        self.chats = self.store.chats(self.search.trim())?;
        // The open chat stays listed when reading it empties its count.
        self.chats.retain(|c| match self.filter {
            Filter::All => true,
            Filter::Unread => c.unread > 0 || self.open.as_ref() == Some(&c.jid),
            Filter::Groups => store::is_group(&c.jid),
        });
        self.reload_messages()?;
        self.reload_statuses()?;
        if let (Some(actions::Dialog::Info { id, people }), Some(open)) = (&mut self.dialog, &self.open) {
            *people = self.store.receipts(open, id)?;
        }
        self.textures.tidy();
        self.reloaded = Instant::now();
        Ok(())
    }

    fn reload_messages(&mut self) -> Result<(), Error> {
        let msgs = match &self.open {
            Some(open) => self.store.messages(open, self.limit, self.find.as_deref().unwrap_or_default().trim())?,
            None => vec![],
        };
        self.pins.0 = match &self.open {
            Some(open) => self.store.pins(open, Timestamp::now().as_second())?,
            None => vec![],
        };
        self.rows = match &self.open {
            Some(open) => msgs.into_iter().map(|m| self.wa.row(open, m)).collect(),
            None => vec![],
        };
        Ok(())
    }

    fn photo(&self, jid: &str) -> Option<egui::TextureHandle> {
        self.wa.avatar(jid).and_then(|path| self.textures.file(&path))
    }

    fn select(&mut self, jid: String) {
        if self.recorder.is_some() {
            self.error = Some("Send or delete your voice message first.".into());
            return;
        }
        self.stop_typing();
        self.stop_posting();
        self.wa.watch_person(&jid);
        self.stop_editing();
        self.open = Some(jid);
        self.limit = PAGE;
        self.focus_composer = true;
        self.find = None;
        self.error = None;
        self.answering = None;
        self.pins.1 = 0;
        self.selected.clear();
        self.menu = None;
        self.dialog = None;
        self.player = None;
        self.shown = 0;
        // Read now, not in the next frame, which would show the old messages under the new name.
        if let Err(e) = self.reload_messages() {
            self.error = Some(format!("Could not read messages: {e}"));
        }
    }

    fn stop_typing(&mut self) {
        if let Some((chat, ..)) = self.typing.take() {
            self.wa.show_activity(&chat, ChatActivity::Idle);
        }
    }

    /// Lets the other side know about the draft. `typed` is whether it changed just now.
    fn show_typing(&mut self, ctx: &egui::Context, jid: &str, typed: bool) {
        let empty = self.drafts.get(jid).is_none_or(|d| d.trim().is_empty());
        let now = Instant::now();
        if typed && !empty {
            let sent = self.typing.as_ref().map(|(_, sent, _)| *sent).filter(|sent| sent.elapsed() < TYPING_AGAIN);
            if sent.is_none() {
                self.wa.show_activity(jid, ChatActivity::Typing);
            }
            self.typing = Some((jid.to_owned(), sent.unwrap_or(now), now));
        }
        if let Some((_, _, key)) = &self.typing {
            if empty || key.elapsed() > TYPING_PAUSE {
                self.stop_typing();
            } else {
                ctx.request_repaint_after(TYPING_PAUSE);
            }
        }
    }

    fn note_window(&mut self, ctx: &egui::Context) {
        let (size, maximized, minimized) = ctx.input(|i| {
            let window = i.viewport();
            (window.inner_rect.map(|r| r.size()), window.maximized == Some(true), window.minimized == Some(true))
        });
        if minimized {
            return;
        }
        self.window.1 = maximized;
        if let Some(size) = size.filter(|size| !maximized && size.min_elem() > 0.0) {
            // The window opens before the zoom applies.
            self.window.0 = (size * ctx.zoom_factor()).into();
        }
    }

    fn link_screen(&mut self, ui: &mut egui::Ui, status: &Status) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() - 650.0).max(0.0) / 2.0);
            card().inner_margin(32).show(ui, |ui| {
                ui.set_width(400.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Link this computer").font(bold(28.0)));
                    ui.add_space(12.0);
                    for step in
                        ["1. Open WhatsApp on your phone", "2. Go to Settings, then Linked devices", "3. Tap Link a device and point the camera at this code"]
                    {
                        ui.label(RichText::new(step).size(15.0).color(c().muted));
                    }
                    ui.add_space(20.0);
                    match status {
                        Status::Qr(code) => {
                            if self.qr.as_ref().is_none_or(|(shown, _)| shown != code) {
                                self.qr = qr_image(code).map(|image| (code.clone(), ui.ctx().load_texture("qr", image, egui::TextureOptions::NEAREST)));
                            }
                            match &self.qr {
                                Some((_, texture)) => {
                                    ui.add(egui::Image::new(texture).fit_to_exact_size(Vec2::splat(320.0)).alt_text("Linking QR code"));
                                }
                                None => {
                                    ui.colored_label(c().error, "This code could not be drawn.");
                                }
                            }
                        }
                        Status::QrExpired => {
                            ui.add_space(120.0);
                            ui.label("The code expired.");
                            ui.add_space(8.0);
                            if ui.button("Show a new code").clicked() {
                                self.wa.new_qr();
                            }
                        }
                        Status::Error(e) => {
                            ui.add_space(120.0);
                            ui.colored_label(c().error, e);
                            ui.label("Trying again…");
                        }
                        _ => {
                            ui.add_space(120.0);
                            ui.spinner();
                        }
                    }
                    ui.add_space(20.0);
                    ui.label(RichText::new("MessageRS is an unofficial client and is not affiliated with WhatsApp.").small().color(c().muted));
                });
            });
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, status: &Status) {
        let search_id = egui::Id::unique("search");
        ui.horizontal(|ui| {
            ui.label(RichText::new(if self.statuses { "Status" } else { "Chats" }).font(bold(22.0)));
            let note = match status {
                Status::Online => "",
                Status::Syncing => "Syncing…",
                Status::Offline => "Offline, reconnecting…",
                _ => "Connecting…",
            };
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(ui, icons::NOTE_PENCIL, "New chat", true).clicked() {
                    self.statuses = false;
                    ui.memory_mut(|m| m.request_focus(search_id));
                }
                if icon_button(ui, icons::GEAR, "Settings", true).clicked() {
                    self.dialog = Some(actions::Dialog::Settings(settings::Page::Look));
                }
                let (icon, label) = if self.statuses { (icons::CHATS, "Chats") } else { (icons::CIRCLE_DASHED, "Status") };
                let button = icon_button(ui, icon, label, true);
                if !self.statuses && self.people.iter().any(status::Person::fresh) {
                    ui.painter().circle(button.rect.right_top() + vec2(-5.0, 5.0), 5.0, c().fill, egui::Stroke::new(2.0, c().panel));
                }
                if button.clicked() {
                    self.statuses = !self.statuses;
                    self.stop_posting();
                    self.wa.end_statuses();
                    if let Err(e) = self.reload_statuses() {
                        self.wa.say(format!("Could not read statuses: {e}"));
                    }
                }
                ui.add(egui::Label::new(RichText::new(note).small().color(c().muted)).truncate());
            });
        });
        ui.add_space(12.0);
        let update = match self.updates.state() {
            update::State::Newer(release) => Some(format!("Update to version {}", release.version)),
            update::State::Downloading(percent) => Some(format!("Downloading update, {percent}%")),
            update::State::Ready => Some("Restart to update".into()),
            _ => None,
        };
        if let Some(text) = update {
            let text = RichText::new(format!("{}   {text}", icons::DOWNLOAD_SIMPLE)).color(c().on_fill);
            if ui.add(egui::Button::new(text).fill(c().fill).min_size(vec2(ui.available_width(), 38.0))).clicked() {
                // Settings show how it goes.
                self.dialog = Some(actions::Dialog::Settings(settings::Page::App));
                match self.updates.state() {
                    update::State::Newer(release) => self.updates.download(release),
                    update::State::Ready => self.updates.restart(),
                    _ => {}
                }
            }
            ui.add_space(12.0);
        }
        if self.statuses {
            return self.status_list(ui);
        }
        let search = egui::TextEdit::singleline(&mut self.search)
            .id(search_id)
            .hint_text("Search, or type a phone number")
            .margin(Margin { left: 14, right: 38, top: 10, bottom: 10 })
            .desired_width(f32::INFINITY);
        let search = ui.add(search);
        if search.changed() {
            self.seen = 0;
        }
        let box_ = search.rect;
        ui.painter().text(pos2(box_.right() - 20.0, box_.center().y), Align2::CENTER_CENTER, icons::MAGNIFYING_GLASS, FontId::proportional(16.0), c().muted);
        ui.add_space(14.0);
        if tabs(ui, &mut self.filter, &[(Filter::All, "All"), (Filter::Unread, "Unread"), (Filter::Groups, "Groups")]) {
            self.seen = 0;
        }
        ui.add_space(12.0);
        ui.painter().hline(ui.max_rect().x_range(), ui.cursor().top(), egui::Stroke::new(1.0, c().line));
        ui.add_space(12.0);
        if let Some(number) = phone_number(&self.search)
            && ui.button(format!("Message +{number}")).clicked()
        {
            self.select(format!("{number}@s.whatsapp.net"));
            self.search.clear();
        }
        if self.chats.is_empty() {
            let note = match self.filter {
                Filter::All if self.search.is_empty() => "Chats appear here as your phone sends them.",
                Filter::Unread if self.search.is_empty() => "You are all caught up.",
                Filter::Groups if self.search.is_empty() => "No groups yet.",
                _ => "No matches",
            };
            ui.label(RichText::new(note).color(c().muted));
        }
        let (mut clicked, mut pin) = (None, None);
        let typing = self.wa.typing();
        if !typing.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_secs(1)); // to notice when it ends
        }
        ui.spacing_mut().item_spacing.y = 4.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, ROW, self.chats.len(), |ui, rows| {
            for chat in &self.chats[rows] {
                let typing = typing.get(&chat.jid).map(String::as_str);
                let row = chat_row(ui, chat, self.photo(&chat.jid), self.open.as_ref() == Some(&chat.jid), typing);
                if row.clicked() {
                    clicked = Some(chat.jid.clone());
                }
                // Contacts without a chat are only listed while searching.
                if chat.ts > 0 || chat.pinned {
                    row.context_menu(|ui| {
                        ui.set_width(180.0);
                        let (icon, label) = if chat.pinned { (icons::PUSH_PIN_SLASH, "Unpin chat") } else { (icons::PUSH_PIN, "Pin chat") };
                        if actions::item(ui, icon, label) {
                            pin = Some((chat.jid.clone(), !chat.pinned));
                            ui.close();
                        }
                    });
                }
            }
        });
        if let Some((jid, on)) = pin
            && let Err(e) = self.wa.pin_chat(&jid, on)
        {
            self.wa.say(e.to_string());
        }
        if let Some(jid) = clicked {
            self.select(jid);
        }
    }

    fn conversation(&mut self, ui: &mut egui::Ui, jid: &str) {
        let title = self.chats.iter().find(|c| c.jid == jid).map_or_else(|| store::fallback_name(jid), |c| c.name.clone());
        egui::Panel::top("header")
            .show_separator_line(false)
            .frame(card().outer_margin(Margin { left: 0, right: GAP, top: GAP, bottom: 0 }).inner_margin(Margin::symmetric(16, 12)))
            .show(ui, |ui| {
                if !self.selected.is_empty() {
                    return self.selection_bar(ui);
                }
                let mut profile = false;
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                    avatar(ui, rect.center(), 21.0, &title, jid, self.photo(jid));
                    ui.add_space(6.0);
                    let names = ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new(&title).font(bold(16.0)));
                        let (note, color) = match self.wa.typing().remove(jid) {
                            Some(typing) => (typing, c().accent),
                            None => match self.wa.presence(jid) {
                                Some(Presence::Online) => ("online".into(), c().accent),
                                Some(Presence::Seen(at)) => (last_seen(at), c().muted),
                                _ => (store::fallback_name(jid), c().muted),
                            },
                        };
                        ui.label(RichText::new(note).size(12.5).color(color));
                    });
                    let person = ui.interact(rect.union(names.response.rect), ui.scope_id().with("profile"), Sense::click());
                    person.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "View profile"));
                    if person.has_focus() {
                        ui.painter().rect_stroke(person.rect.expand(3.0), 10.0, egui::Stroke::new(1.5, c().accent), egui::StrokeKind::Outside);
                    }
                    profile = person.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("View profile").clicked();
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, icons::MAGNIFYING_GLASS, "Search this chat", true).clicked() {
                            self.find = if self.find.is_some() { None } else { Some(String::new()) };
                            self.seen = 0;
                        }
                        ui.add(egui::Separator::default().vertical().shrink(8.0));
                        let ready = self.wa.status() == Status::Online && self.wa.call().is_none();
                        if let Some(video) = call_view::call_buttons(ui, store::is_group(jid), ready) {
                            self.error = self.wa.start_call(jid, video).err().map(|e| e.to_string());
                        }
                    });
                });
                if profile {
                    self.view_profile(jid);
                }
                if let Some(pin) = self.pins.0.get(self.pins.1).or(self.pins.0.first()).cloned() {
                    ui.add_space(8.0);
                    let at = self.pins.0.iter().position(|p| *p == pin).unwrap_or(0);
                    if pin_bar(ui, &pin, at, self.pins.0.len()) {
                        self.show_message(jid, pin.id, "The pinned message is not on this computer.");
                        self.pins.1 = (at + 1) % self.pins.0.len();
                    }
                }
                if let Some(find) = &mut self.find {
                    ui.add_space(10.0);
                    let edit =
                        ui.add(egui::TextEdit::singleline(find).hint_text("Search this chat").margin(Margin::symmetric(14, 9)).desired_width(f32::INFINITY));
                    if edit.changed() {
                        self.limit = PAGE;
                        self.seen = 0;
                    }
                    if find.is_empty() && !edit.has_focus() {
                        edit.request_focus();
                    }
                }
            });
        egui::Panel::bottom("composer")
            .show_separator_line(false)
            .frame(card().outer_margin(Margin { left: 0, right: GAP, top: 0, bottom: GAP }).inner_margin(Margin::symmetric(12, 10)))
            .show(ui, |ui| {
                if let Some(e) = &self.error {
                    ui.colored_label(c().error, e);
                    ui.add_space(6.0);
                }
                for (chat, files) in self.picked.1.try_iter().collect::<Vec<_>>() {
                    self.attach(ui.ctx(), &chat, files);
                }
                if self.recorder.is_some() {
                    return self.recording(ui, jid);
                }
                if let Some(m) = &self.answering
                    && answer_strip(ui, m, if m.from_me { "You" } else { &m.sender_name }, "Do not reply")
                {
                    self.answering = None;
                }
                if let Some((m, _)) = &self.editing
                    && answer_strip(ui, m, "Edit message", "Stop editing")
                {
                    self.stop_editing();
                    self.focus_composer = true;
                }
                let files = self.attached.entry(jid.to_owned()).or_default();
                let draft = self.drafts.entry(jid.to_owned()).or_default();
                let before = draft.clone();
                let action = composer(ui, draft, std::mem::take(&mut self.focus_composer), !files.is_empty() && self.editing.is_none());
                let typed = *draft != before;
                if let (Some(Compose::Send), Some((m, _))) = (&action, &self.editing) {
                    match self.wa.edit(jid, m, draft.trim()) {
                        Ok(()) => {
                            self.stop_editing();
                            self.error = None;
                        }
                        Err(e) => self.error = Some(e.to_string()),
                    }
                    self.focus_composer = true;
                } else if action == Some(Compose::Send) {
                    let format = |file: &viewer::Attachment| Format { hd: self.hd, trim: file.trim };
                    let sent = if files.is_empty() {
                        self.wa.send_text(jid, draft.trim(), self.answering.as_ref())
                    } else {
                        let out = files.iter().map(|f| Outgoing::File(f.path.clone(), format(f))).collect();
                        self.wa.send_files(jid, out, draft.trim(), self.answering.as_ref())
                    };
                    match sent {
                        Ok(()) => {
                            files.clear();
                            draft.clear();
                            self.player = None;
                            self.answering = None;
                            self.error = None;
                        }
                        Err(e) => self.error = Some(e.to_string()),
                    }
                    self.focus_composer = true;
                }
                if matches!(action, Some(Compose::Attach | Compose::Record)) {
                    self.stop_editing();
                }
                match action {
                    Some(Compose::Attach) => self.pick_files(ui.ctx(), jid),
                    Some(Compose::Record) if self.wa.call().is_some() => self.error = Some("End the call before you record.".into()),
                    Some(Compose::Record) => {
                        self.player = None;
                        self.recorder = Some(Recorder::start(ui.ctx()));
                        self.stop_typing();
                        self.wa.show_activity(jid, ChatActivity::RecordingAudio);
                    }
                    _ => {}
                }
                self.show_typing(ui.ctx(), jid, typed);
            });
        if self.attached.get(jid).is_some_and(|files| !files.is_empty()) {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(c().bg)).show(ui, |ui| self.send_preview(ui, jid));
            return;
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(c().bg).inner_margin(Margin { left: 8, right: 20, top: 0, bottom: 0 })).show(ui, |ui| {
            self.messages(ui, jid);
        });
        self.message_menu(ui, jid);
    }

    /// Scrolls to a message, which can be further back than what is loaded.
    fn show_message(&mut self, jid: &str, id: String, missing: &str) {
        match self.store.depth(jid, &id) {
            Ok(Some(back)) => {
                self.limit = self.limit.max(back + 20);
                self.seen = 0;
                self.go_to = Some(id);
            }
            _ => self.error = Some(missing.into()),
        }
    }

    /// Puts back the draft that an edit took the place of.
    fn stop_editing(&mut self) {
        if let (Some((_, draft)), Some(chat)) = (self.editing.take(), &self.open) {
            self.drafts.insert(chat.clone(), draft);
        }
    }

    fn messages(&mut self, ui: &mut egui::Ui, jid: &str) {
        let width = ui.available_width();
        if self.heights.0 != width {
            self.heights = (width, HashMap::new());
        }
        let mut heights = std::mem::take(&mut self.heights.1);
        let go_to = self.go_to.take();
        let mut clicked = None;
        egui::ScrollArea::vertical().id_salt(jid).auto_shrink(false).stick_to_bottom(true).show(ui, |ui| {
            const GAP: f32 = 6.0;
            /// How large the photos beside messages in groups are.
            const PHOTO: f32 = 32.0;
            ui.spacing_mut().item_spacing.y = GAP;
            ui.add_space(16.0);
            if self.rows.len() == self.limit {
                ui.vertical_centered(|ui| {
                    if ui.button("Show older messages").clicked() {
                        self.limit += OLDER;
                        self.seen = 0;
                    }
                });
            }
            let mut day = None;
            for (i, row) in self.rows.iter().enumerate() {
                let m = &row.msg;
                let (date, time) = local(m.ts);
                let new_day = day.replace(date) != Some(date);
                let top = ui.cursor().top();
                if let Some(height) = heights.get(&m.id) {
                    let place = egui::Rect::from_min_size(ui.cursor().min, vec2(width, *height));
                    if go_to.as_ref() == Some(&m.id) {
                        ui.scroll_to_rect(place, Some(Align::Center));
                    }
                    if !ui.is_rect_visible(place) {
                        ui.allocate_space(place.size());
                        continue;
                    }
                }
                let before = i.checked_sub(1).map(|i| &self.rows[i].msg);
                if new_day {
                    ui.add_space(12.0);
                    ui.vertical_centered(|ui| {
                        let label = ui.painter().layout_no_wrap(day_label(date), bold(12.0), c().muted);
                        let (rect, _) = ui.allocate_exact_size(label.size() + vec2(26.0, 10.0), Sense::hover());
                        ui.painter().rect_filled(rect, rect.height() / 2.0, c().panel);
                        ui.painter().rect_stroke(rect, rect.height() / 2.0, egui::Stroke::new(1.0, c().line), egui::StrokeKind::Inside);
                        ui.put(rect, egui::Label::new(label).selectable(false));
                    });
                    ui.add_space(12.0);
                } else if before.is_some_and(|b| (b.from_me, &b.sender) != (m.from_me, &m.sender)) {
                    ui.add_space(10.0);
                }
                let show_sender = store::is_group(jid) && !m.from_me && before.is_none_or(|b| b.sender != m.sender);
                let view = View {
                    wa: &self.wa,
                    textures: &self.textures,
                    player: self.player.as_ref().filter(|(id, _)| *id == m.id).map(|(_, p)| p),
                    selected: (!self.selected.is_empty()).then(|| self.selected.contains(&m.id)),
                };
                let selecting = view.selected.is_some();
                // Everyone's messages line up, whether or not a photo is beside them.
                let mut place = ui.available_rect_before_wrap();
                place.min.x += if store::is_group(jid) && !m.from_me { PHOTO + 8.0 } else { 0.0 };
                let left = egui::UiBuilder::new().max_rect(place).layout(Layout::top_down(Align::Min));
                if let Some(click) = ui.scope_builder(left, |ui| bubble(ui, row, &time, show_sender, &view)).inner {
                    clicked = Some((i, click));
                }
                if show_sender {
                    let photo = egui::Rect::from_min_size(pos2(place.left() - PHOTO - 8.0, place.top()), Vec2::splat(PHOTO));
                    avatar(ui, photo.center(), PHOTO / 2.0, &m.sender_name, &m.person, self.photo(&m.person));
                    let person = ui.interact(photo, ui.scope_id().with((&m.id, "photo")), if selecting { Sense::hover() } else { Sense::click() });
                    person.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !selecting, format!("View profile of {}", m.sender_name)));
                    if person.has_focus() {
                        ui.painter().circle_stroke(photo.center(), PHOTO / 2.0 + 2.0, egui::Stroke::new(1.5, c().accent));
                    }
                    if person.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("View profile").clicked() {
                        clicked = Some((i, Click::Sender));
                    }
                }
                let together = album(&self.rows, i);
                if together.len() > 1 && together.end == i + 1 {
                    let side = if m.from_me { Align::Max } else { Align::Min };
                    let left = egui::UiBuilder::new().max_rect(egui::Rect::everything_right_of(place.left()).intersect(ui.available_rect_before_wrap()));
                    ui.scope_builder(left.layout(Layout::top_down(side)), |ui| {
                        if ui.button(RichText::new(format!("{}  Save all {}", icons::DOWNLOAD_SIMPLE, together.len())).size(12.5)).clicked() {
                            clicked = Some((i, Click::SaveAll(together)));
                        }
                    });
                }
                heights.insert(m.id.clone(), ui.cursor().top() - top - GAP);
            }
            for job in self.wa.jobs(jid) {
                if job_row(ui, &job) {
                    self.wa.drop_job(job.id);
                }
            }
            // Not while searching, where the newest messages may be missing.
            let typers = if self.find.is_none() { self.wa.typers(jid) } else { vec![] };
            // Each new bubble grows out of nothing, and pushes the others up smoothly.
            let shown = ui.ctx().animate_bool_with_time(egui::Id::unique(("typing", jid)), !typers.is_empty(), 0.2);
            for (person, activity) in typers.iter().take(3) {
                let mut place = ui.available_rect_before_wrap();
                if store::is_group(jid) {
                    place.min.x += PHOTO + 8.0;
                    let center = pos2(place.left() - PHOTO / 2.0 - 8.0, place.top() + PHOTO / 2.0);
                    let name = self.store.name(person).unwrap_or_default();
                    avatar(ui, center, PHOTO / 2.0 * shown, &name, person, self.photo(person));
                }
                typing_bubble(ui, place.min, *activity, shown);
            }
            ui.add_space(16.0);
        });
        self.heights.1 = heights;
        let Some((i, click)) = clicked else { return };
        let id = self.rows[i].msg.id.clone();
        match click {
            Click::Retry => self.error = self.wa.retry(jid, &self.rows[i].msg).err().map(|e| e.to_string()),
            Click::Menu(at) => self.menu = Some(actions::Menu { id, at, emoji: false }),
            Click::Sender => {
                let sender = self.rows[i].msg.sender.clone();
                self.view_profile(&sender);
            }
            Click::React(emoji) => self.react(jid, &id, &emoji),
            Click::SaveAll(range) => self.save(range.map(|i| self.rows[i].msg.id.clone()).collect()),
            Click::Select => match self.selected.iter().position(|s| *s == id) {
                Some(at) => drop(self.selected.remove(at)),
                None => self.selected.push(id),
            },
            Click::Quote(id) => self.show_message(jid, id, "The message this answers is not on this computer."),
            Click::Open => self.open_media(ui.ctx(), i),
            Click::Seek(part) => {
                self.open_media(ui.ctx(), i);
                if let Some((_, player)) = &mut self.player {
                    player.jump(player.source.end * f64::from(part), false);
                }
            }
        }
    }

    /// Plays or stops a voice note, shows a photo or video, or downloads what is missing.
    fn open_media(&mut self, ctx: &egui::Context, i: usize) {
        let row = &self.rows[i];
        let Some(media) = &row.media else { return };
        let path = self.wa.media_path(media);
        if !self.wa.has(&path) {
            return self.wa.fetch(media, row.msg.media.as_deref().unwrap_or_default());
        }
        let id = row.msg.id.clone();
        match media.kind {
            Kind::Sticker => {}
            Kind::Image | Kind::Video => self.view(ctx, &id),
            Kind::Sound => match &mut self.player {
                Some((playing, player)) if *playing == id => player.toggle(),
                _ => {
                    let source = Source { path, video: false, hdr: false, start: 0.0, end: f64::from(media.seconds.max(1)) };
                    self.player = Some((id, Player::open(ctx, source, 0.0, false)));
                }
            },
        }
    }

    /// The composer while the microphone records.
    fn recording(&mut self, ui: &mut egui::Ui, jid: &str) {
        let Some(recorder) = &self.recorder else { return };
        let (mut stop, mut send) = (false, false);
        ui.horizontal(|ui| {
            stop = icon_button(ui, icons::TRASH, "Delete recording", true).clicked();
            ui.add_space(6.0);
            if let Some(e) = recorder.error() {
                ui.colored_label(c().error, e);
                return;
            }
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 5.0, c().error);
            let seconds = recorder.seconds() as u64;
            ui.label(RichText::new(format!("{}:{:02}", seconds / 60, seconds % 60)).font(bold(15.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let icon = RichText::new(icons::PAPER_PLANE_RIGHT).size(18.0).color(c().on_fill);
                send = round_button(ui, icon, c().fill, "Send voice message", recorder.seconds() >= 0.5).clicked();
                ui.add_space(6.0);
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::hover());
                for (i, level) in recorder.levels((rect.width() / 5.0) as usize).into_iter().enumerate() {
                    let half = (level * 17.0).max(1.5);
                    let x = rect.left() + i as f32 * 5.0 + 2.0;
                    ui.painter().vline(x, rect.center().y - half..=rect.center().y + half, egui::Stroke::new(3.0, c().accent));
                }
            });
        });
        if send {
            match self.wa.send_files(jid, vec![Outgoing::Voice(recorder.samples())], "", self.answering.as_ref()) {
                Ok(()) => {
                    self.answering = None;
                    stop = true;
                }
                // The recording stays, to try again.
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        if stop {
            self.recorder = None;
            self.error = None;
            self.focus_composer = true;
            self.wa.show_activity(jid, ChatActivity::Idle);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        theme::follow(ui.ctx());
        self.note_window(ui.ctx());
        let status = self.wa.status();
        let revision = self.wa.revision();
        if self.seen != revision && self.seen != 0 && self.reloaded.elapsed() < CALM {
            ui.ctx().request_repaint_after(CALM);
        } else if self.seen != revision {
            self.seen = revision;
            if let Err(e) = self.reload() {
                self.error = Some(format!("Could not read messages: {e}"));
            }
            // Selecting a chat or typing in the search box during this frame asks for another pass.
            ui.ctx().request_repaint();
        }
        for path in self.wa.take_new_avatars() {
            self.textures.forget(|key| *key.strip_prefix("large ").unwrap_or(key) == *path.to_string_lossy());
        }
        let linking = matches!(status, Status::Qr(_) | Status::QrExpired);
        if linking
            || (self.chats.is_empty()
                && self.search.is_empty()
                && self.filter == Filter::All
                && !matches!(status, Status::Online | Status::Syncing | Status::Offline))
        {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(c().bg).inner_margin(24)).show(ui, |ui| self.link_screen(ui, &status));
            if matches!(self.dialog, Some(actions::Dialog::Ffmpeg)) {
                self.dialogs(ui);
            }
            return;
        }
        let wanted = self.wa.wanted.lock().unwrap().take();
        if wanted.is_some() {
            (self.story, self.photo_page, self.statuses) = (None, None, false);
            self.stop_posting();
        }
        if let Some(jid) = wanted.filter(|jid| self.open.as_ref() != Some(jid)) {
            self.close_viewer();
            self.select(jid);
        }
        self.drop_files(ui);
        self.paste_files(ui.ctx());
        self.dialogs(ui);
        self.notice(ui);
        if self.wa.call().is_some_and(|call| matches!(call.phase, call::Phase::Incoming)) {
            // The call card must be seen and its ringing heard.
            if self.viewer.is_some() {
                self.close_viewer();
            }
            (self.story, self.photo_page) = (None, None);
            self.player = None;
        }
        if let Some(jid) = self.photo_page.clone() {
            return self.profile_photo_page(ui, &jid);
        }
        if self.story.is_some() {
            return self.status_page(ui);
        }
        if let Some(id) = self.viewer.clone() {
            return self.viewer_page(ui, &id);
        }
        if self.dialog.is_none() && self.menu.is_none() && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.selected.clear();
            self.answering = None;
            self.stop_editing();
        }
        ui.painter().rect_filled(ui.max_rect(), 0.0, c().bg);
        egui::Panel::left("chats")
            .show_separator_line(false)
            .default_size(354.0)
            .frame(card().outer_margin(GAP).inner_margin(Margin::symmetric(12, 14)))
            .show(ui, |ui| self.sidebar(ui, &status));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(c().bg)).show(ui, |ui| {
            if let Status::Error(e) = &status {
                egui::Panel::top("error").show_separator_line(false).show(ui, |ui| ui.colored_label(c().error, e));
            }
            if let Some(call) = self.wa.call() {
                self.call_card(ui, &call);
            }
            match self.open.clone() {
                _ if self.posting.is_some() => self.status_composer(ui),
                Some(jid) => self.conversation(ui, &jid),
                None => {
                    ui.centered_and_justified(|ui| ui.label(RichText::new("Pick a chat to start").size(17.0).color(c().muted)));
                }
            }
        });
        if let Some(open) = &self.open
            && status == Status::Online
            && self.posting.is_none()
            && ui.input(|i| i.focused)
            && self.chats.iter().any(|c| c.jid == *open && c.unread > 0)
            && let Err(e) = self.wa.mark_read(open)
        {
            self.error = Some(e.to_string());
        }
    }

    /// Runs before every frame, and also while the window is hidden.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // `i.focused` is from the last drawn frame, and nothing is drawn while minimized.
        let viewing = notify::Viewing {
            focused: ctx.input(|i| i.raw.focused) && !tray::hidden(),
            chat: self.open.clone().filter(|_| self.story.is_none() && self.posting.is_none()),
        };
        self.wa.announce_presence(viewing.focused);
        *self.wa.viewing.lock().unwrap() = viewing;
        if tray::quit_chosen() {
            // The window closes one frame after it was told to.
            ctx.request_repaint();
        }
        let settings = settings::get();
        if settings.tray != self.tray.0 {
            self.tray = (settings.tray, if settings.tray { tray::icon(ctx) } else { None });
            self.badge = (0, None);
        }
        let revision = self.wa.revision();
        if self.badge.0 != revision {
            self.badge.0 = revision;
            if let Ok(unread) = self.store.all_unread()
                && self.badge.1.replace(unread) != Some(unread)
            {
                tray::badge(frame, self.tray.1.as_ref(), unread);
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.tray.1.is_some() && !tray::quitting() {
            // Nothing may keep listening or playing once the window is gone.
            self.wa.hang_up();
            self.recorder = None;
            self.close_viewer();
            self.story = None;
            self.stop_posting();
            self.stop_typing();
            // Windows may shut down before the app is ever quit.
            settings::save(|s| (s.window, s.maximized) = self.window);
            tray::hide(ctx);
        }
        let ringing = self.wa.call().is_some_and(|call| matches!(call.phase, call::Phase::Incoming));
        if tray::hidden() && ringing && !settings.notify {
            // No notification offers to answer.
            tray::show(ctx);
        }
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        settings::save(|s| (s.window, s.maximized) = self.window);
        self.wa.shutdown();
    }
}

/// For names, headings and the main action.
fn bold(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("bold".into()))
}

fn style(ctx: &egui::Context) {
    theme::install(ctx);
    ctx.all_styles_mut(|s| {
        s.spacing.button_padding = vec2(14.0, 8.0);
        s.text_styles.insert(egui::TextStyle::Body, FontId::proportional(14.5));
        s.text_styles.insert(egui::TextStyle::Button, FontId::proportional(14.5));
        s.text_styles.insert(egui::TextStyle::Small, FontId::proportional(11.5));
    });
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    let family = fonts.families.entry(egui::FontFamily::Proportional).or_default();
    // Windows' own color emoji, ahead of egui's monochrome set. Without it that set still works.
    let windir = std::env::var_os("WINDIR").unwrap_or("C:\\Windows".into());
    let font = std::fs::File::open(std::path::Path::new(&windir).join("Fonts/seguiemj.ttf"));
    // SAFETY: Windows keeps its fonts open itself, and only replaces them while restarting.
    if let Ok(font) = font.and_then(|file| unsafe { memmap2::Mmap::map(&file) }) {
        // Shared with Windows rather than copied, and needed for as long as the app runs.
        fonts.font_data.insert("emoji".into(), Arc::new(egui::FontData::from_static(Box::leak(Box::new(font)))));
        family.insert(0, "emoji".into());
    }
    // Our copies of Inter leave out its emoji and private-use characters, which would replace the color emoji and the icons.
    // Noto Sans follows for the rarer letters that Inter lacks.
    let bundled: [(&str, &[u8]); 3] = [
        ("noto", include_bytes!("../assets/NotoSans-Regular.ttf")),
        ("inter", include_bytes!("../assets/Inter-Regular.ttf")),
        ("semibold", include_bytes!("../assets/Inter-SemiBold.ttf")),
    ];
    for (name, bytes) in bundled {
        fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    family.insert(0, "noto".into());
    let mut heavy = family.clone();
    family.insert(0, "inter".into());
    heavy.insert(0, "semibold".into());
    fonts.families.insert(egui::FontFamily::Name("bold".into()), heavy);
    ctx.set_fonts(fonts);
}

/// Black modules on white with the four-module border that scanners need.
fn qr_image(code: &str) -> Option<egui::ColorImage> {
    let qr = qrcode::QrCode::new(code).ok()?;
    let (width, dark) = (qr.width(), qr.to_colors());
    let size = width + 8;
    let mut image = egui::ColorImage::filled([size, size], Color32::WHITE);
    for (i, _) in dark.iter().enumerate().filter(|(_, c)| **c == qrcode::Color::Dark) {
        image[(i % width + 4, i / width + 4)] = Color32::BLACK;
    }
    Some(image)
}

/// A search that is clearly an international phone number, as bare digits.
fn phone_number(search: &str) -> Option<String> {
    if search.chars().any(|c| !c.is_ascii_digit() && !"+ -()".contains(c)) {
        return None;
    }
    let digits: String = search.chars().filter(char::is_ascii_digit).collect();
    (7..=15).contains(&digits.len()).then_some(digits)
}

fn local(ts: i64) -> (Date, String) {
    let t = Timestamp::from_second(ts).unwrap_or_default().to_zoned_datetime(TimeZone::system());
    (t.date(), t.strftime("%H:%M").to_string())
}

fn local_time(ts: i64, format: &str) -> String {
    Timestamp::from_second(ts).unwrap_or_default().to_zoned_datetime(TimeZone::system()).strftime(format).to_string()
}

fn last_seen(at: i64) -> String {
    let (date, time) = local(at);
    let day = day_label(date);
    let day = if matches!(day.as_str(), "Today" | "Yesterday") { day.to_lowercase() } else { day.trim().to_owned() };
    format!("last seen {day} at {time}")
}

fn day_label(date: Date) -> String {
    let today = Timestamp::now().to_zoned_datetime(TimeZone::system()).date();
    if date == today {
        "Today".into()
    } else if today.yesterday().is_ok_and(|y| y == date) {
        "Yesterday".into()
    } else {
        date.strftime("%e %B %Y").to_string()
    }
}

fn avatar(ui: &egui::Ui, center: egui::Pos2, radius: f32, name: &str, jid: &str, photo: Option<egui::TextureHandle>) {
    if let Some(photo) = photo {
        cover(ui, &photo, egui::Rect::from_center_size(center, Vec2::splat(radius * 2.0)), radius);
        return;
    }
    let hue = jid.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into())) % 360;
    let color = egui::epaint::Hsva::new(hue as f32 / 360.0, 0.6, 0.2, 1.0);
    let initial = name.chars().find(|c| c.is_alphanumeric()).map_or("#".into(), |c| c.to_uppercase().to_string());
    ui.painter().circle_filled(center, radius, color);
    ui.painter().text(center, Align2::CENTER_CENTER, initial, FontId::proportional(radius * 0.95), Color32::WHITE);
}

/// A round icon button with its meaning as tooltip and screen reader name.
fn icon_button(ui: &mut egui::Ui, icon: &str, label: &str, enabled: bool) -> egui::Response {
    round_button(ui, RichText::new(icon).size(18.0), c().raised, label, enabled)
}

fn round_button(ui: &mut egui::Ui, icon: RichText, fill: Color32, label: &str, enabled: bool) -> egui::Response {
    let response = ui.scope(|ui| {
        ui.spacing_mut().button_padding = Vec2::splat(4.0);
        ui.spacing_mut().interact_size.y = 38.0; // the composer's taller rows would make it an oval
        let widgets = &mut ui.visuals_mut().widgets;
        for w in [&mut widgets.inactive, &mut widgets.hovered] {
            w.bg_stroke.color = w.bg_stroke.color.gamma_multiply(0.5);
        }
        ui.add_enabled(enabled, egui::Button::new(icon).fill(fill).corner_radius(19).min_size(Vec2::splat(38.0)))
    });
    let response = response.inner.on_hover_text(label).on_disabled_hover_text(label);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response
}

/// A round button that stands out while `on`.
fn tone_button(ui: &mut egui::Ui, icon: &str, label: &str, enabled: bool, on: bool) -> egui::Response {
    let (color, fill) = if on { (c().on_fill, c().fill) } else { (c().text, c().raised) };
    round_button(ui, RichText::new(icon).size(18.0).color(color), fill, label, enabled)
}

/// Returns whether another tab was picked.
fn tabs<T: Copy + PartialEq>(ui: &mut egui::Ui, picked: &mut T, options: &[(T, &str)]) -> bool {
    let before = *picked;
    egui::Frame::new().fill(c().field).stroke(egui::Stroke::new(1.0, c().line)).corner_radius(19).inner_margin(3).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for &(tab, name) in options {
                let on = *picked == tab;
                let text = RichText::new(name).font(bold(13.5)).color(if on { c().accent } else { c().text });
                let button = egui::Button::new(text).corner_radius(16).min_size(vec2(0.0, 32.0)).stroke(egui::Stroke::NONE);
                let button = ui.add(if on { button.fill(c().mine) } else { button.fill(Color32::TRANSPARENT) });
                button.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, name));
                if button.clicked() {
                    *picked = tab;
                }
            }
        });
    });
    before != *picked
}

/// Icon, color and meaning of a delivery status.
fn tick(status: i64, plain: Color32) -> (&'static str, Color32, &'static str) {
    match status {
        store::PENDING => (icons::CLOCK, plain, "Sending"),
        store::FAILED => (icons::WARNING_CIRCLE, c().error, "Not sent"),
        store::SENT => (icons::CHECK, plain, "Sent"),
        store::DELIVERED => (icons::CHECKS, plain, "Delivered"),
        _ => (icons::CHECKS, c().read, "Read"),
    }
}

fn chat_row(ui: &mut egui::Ui, chat: &Chat, photo: Option<egui::TextureHandle>, selected: bool, typing: Option<&str>) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
    let mut label = if chat.unread > 0 { format!("{}, {} unread", chat.name, chat.unread) } else { chat.name.clone() };
    if chat.pinned {
        label += ", pinned";
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &label));
    if selected || response.hovered() || response.has_focus() {
        let fill = if selected { c().raised } else { c().raised.gamma_multiply(0.5) };
        ui.painter().rect_filled(rect, 12.0, fill);
        if selected {
            let bar = egui::Rect::from_min_max(rect.min + vec2(0.0, 16.0), pos2(rect.left() + 3.0, rect.bottom() - 16.0));
            ui.painter().rect_filled(bar, 1.5, c().accent);
        }
    }
    avatar(ui, pos2(rect.left() + 36.0, rect.center().y), 22.0, &chat.name, &chat.jid, photo);
    let (left, right) = (rect.left() + 70.0, rect.right() - 14.0);
    let line = |text: &str, font, color, width: f32| {
        let mut job = egui::text::LayoutJob::simple_singleline(text.replace('\n', " "), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        ui.painter().layout_job(job)
    };
    // Placed by center, so that lines of different sizes share one.
    let put = |x: f32, y: f32, galley: Arc<egui::Galley>| {
        ui.painter().galley(pos2(x, rect.top() + y - galley.size().y / 2.0), galley, c().text);
    };
    let when = match local(chat.ts) {
        _ if chat.ts == 0 => String::new(),
        (date, time) if day_label(date) == "Today" => time,
        (date, _) => date.strftime("%d/%m/%y").to_string(),
    };
    let when = line(&when, FontId::proportional(12.0), if chat.unread > 0 { c().accent } else { c().muted }, 80.0);
    let when_width = when.size().x;
    put(right - when_width, 24.0, when);
    put(left, 24.0, line(&chat.name, bold(15.0), c().text, right - left - when_width - 8.0));
    let mut start = left;
    if let Some(status) = chat.status.filter(|_| typing.is_none()) {
        let (icon, color, _) = tick(status, c().muted);
        put(left, 47.0, line(icon, FontId::proportional(15.0), color, 20.0));
        start += 19.0;
    }
    put(
        start,
        47.0,
        line(
            typing.unwrap_or(&chat.preview),
            FontId::proportional(13.5),
            if typing.is_some() { c().accent } else { c().muted },
            right - start - if chat.pinned { 54.0 } else { 34.0 },
        ),
    );
    let mut end = right;
    if chat.unread > 0 {
        let badge = line(&chat.unread.to_string(), bold(11.0), c().on_fill, 40.0);
        let size = vec2((badge.size().x + 10.0).max(18.0), 18.0);
        let pill = egui::Rect::from_min_size(pos2(right - size.x, rect.top() + 38.0), size);
        ui.painter().rect_filled(pill, 9.0, c().fill);
        ui.painter().galley(pill.center() - badge.size() / 2.0, badge, c().on_fill);
        end = pill.left() - 6.0;
    }
    if chat.pinned {
        put(end - 15.0, 47.0, line(icons::PUSH_PIN, FontId::proportional(15.0), c().muted, 20.0));
    }
    response
}

/// Fills `rect` with the picture, cutting off what does not fit.
fn cover(ui: &egui::Ui, texture: &egui::TextureHandle, rect: egui::Rect, corner: f32) {
    let size = texture.resolution_vec2();
    let shown = rect.size() / (rect.width() / size.x).max(rect.height() / size.y) / size;
    let uv = egui::Rect::from_center_size(pos2(0.5, 0.5), shown);
    egui::Image::new((texture.id(), rect.size())).uv(uv).corner_radius(corner).paint_at(ui, rect);
}

/// The message being answered, above the text box. Returns whether to answer nothing after all.
/// The pinned message above a chat. Returns whether to go there.
fn pin_bar(ui: &mut egui::Ui, pin: &store::Pin, at: usize, count: usize) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::click());
    let title = if count > 1 { format!("Pinned message {} of {count}", at + 1) } else { "Pinned message".into() };
    let text = format!("{}: {}", pin.by, pin.text.replace('\n', " "));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{title}. {text}")));
    ui.painter().rect_filled(rect, 10.0, if response.hovered() { c().hovered } else { c().raised });
    if response.has_focus() {
        ui.painter().rect_stroke(rect, 10.0, egui::Stroke::new(1.5, c().accent), egui::StrokeKind::Inside);
    }
    ui.painter().text(pos2(rect.left() + 20.0, rect.center().y), Align2::CENTER_CENTER, icons::PUSH_PIN, FontId::proportional(17.0), c().muted);
    let words = egui::Rect::from_min_max(rect.min + vec2(40.0, 5.0), rect.max - vec2(12.0, 5.0));
    let mut words = ui.new_child(egui::UiBuilder::new().max_rect(words).layout(Layout::top_down(Align::Min)));
    words.spacing_mut().item_spacing.y = 2.0;
    words.add(egui::Label::new(RichText::new(title).font(bold(12.5)).color(c().accent)).selectable(false));
    words.add(egui::Label::new(RichText::new(text).size(13.0).color(c().muted)).truncate().selectable(false));
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn answer_strip(ui: &mut egui::Ui, m: &Msg, title: &str, cancel: &str) -> bool {
    let mut stop = false;
    egui::Frame::new().fill(c().raised).corner_radius(10).inner_margin(Margin { left: 14, right: 8, top: 7, bottom: 7 }).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                stop = icon_button(ui, icons::X, cancel, true).clicked();
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(title).font(bold(12.5)).color(c().accent));
                    ui.add(egui::Label::new(RichText::new(m.text.replace('\n', " ")).size(13.0).color(c().muted)).truncate());
                });
            });
        });
    });
    ui.add_space(8.0);
    stop
}

/// The photos and videos sent in one go around message `i`.
fn album(rows: &[Row], i: usize) -> std::ops::Range<usize> {
    let part = |row: &Row| row.media.as_ref().is_some_and(|m| matches!(m.kind, Kind::Image | Kind::Video));
    if !part(&rows[i]) {
        return i..i + 1;
    }
    let joined = |a: &Row, b: &Row| part(a) && part(b) && (a.msg.from_me, &a.msg.sender) == (b.msg.from_me, &b.msg.sender) && b.msg.ts - a.msg.ts <= 60;
    let (mut start, mut end) = (i, i + 1);
    while start > 0 && joined(&rows[start - 1], &rows[start]) {
        start -= 1;
    }
    while end < rows.len() && joined(&rows[end - 1], &rows[end]) {
        end += 1;
    }
    start..end
}

/// Returns whether to cancel the conversion, or to dismiss its error.
fn job_row(ui: &mut egui::Ui, job: &wa::Job) -> bool {
    let mut drop = false;
    ui.with_layout(Layout::top_down(Align::Max), |ui| {
        egui::Frame::new()
            .fill(c().panel)
            .stroke(egui::Stroke::new(1.0, c().line))
            .shadow(soft())
            .corner_radius(14)
            .inner_margin(Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_max_width(320.0);
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.add(egui::Label::new(RichText::new(&job.name).font(bold(13.0))).truncate());
                if let Some(e) = &job.error {
                    ui.colored_label(c().error, e);
                    drop = ui.button("Dismiss").clicked();
                } else {
                    ui.add(egui::ProgressBar::new(job.progress).fill(c().mine).text(format!("Converting {:.0}%", job.progress * 100.0)));
                    drop = ui.button("Cancel").clicked();
                }
            });
    });
    drop
}

#[derive(PartialEq, Debug)]
enum Compose {
    Send,
    Attach,
    Record,
}

/// Enter sends, Shift+Enter starts a new line.
fn composer(ui: &mut egui::Ui, draft: &mut String, focus: bool, has_files: bool) -> Option<Compose> {
    let (mut send, mut attach, mut record) = (false, false, false);
    let id = egui::Id::unique("message");
    // One line of text, its margins and the border.
    let one_line = ui.text_style_height(&egui::TextStyle::Body) + 20.0;
    // Centers the icons on that line.
    ui.spacing_mut().interact_size.y = one_line + 4.0;
    ui.horizontal(|ui| {
        let smiley = icon_button(ui, icons::SMILEY, "Emoji", true);
        attach = icon_button(ui, icons::PAPERCLIP, "Send photos and videos", true).clicked();
        egui::Popup::from_toggle_button_response(&smiley).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            if let Some(emoji) = emoji_picker(ui) {
                insert_at_cursor(ui.ctx(), id, draft, emoji);
            }
        });
        ui.add_space(4.0);
        // Leaves room for the send button and the field's own margins.
        let width = ui.available_width() - 90.0;
        let focused = ui.memory(|m| m.has_focus(id));
        let edge = if focused { egui::Stroke::new(1.5, c().accent) } else { egui::Stroke::new(1.0, c().edge) };
        let field = egui::Frame::new().fill(c().field).stroke(edge).corner_radius(12).inner_margin(Margin::symmetric(14, 1));
        field.show(ui, |ui| {
            egui::ScrollArea::vertical().max_height(140.0).min_scrolled_height(one_line).max_width(width).show(ui, |ui| {
                let end = egui::text::CCursor::new(draft.chars().count());
                let edit = egui::TextEdit::multiline(draft)
                    .id(id)
                    .hint_text(if has_files { "Add a caption" } else { "Write a message" })
                    .desired_rows(1)
                    .frame(egui::Frame::NONE.inner_margin(Margin::symmetric(0, 9)))
                    .return_key(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, Key::Enter))
                    .desired_width(width);
                if focus {
                    // A text that was just put here is continued at its end.
                    let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
                    state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
                    egui::TextEdit::store_state(ui.ctx(), id, state);
                }
                let edit = ui.add(edit);
                if focus {
                    edit.request_focus();
                }
                send = edit.has_focus() && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
            })
        });
        ui.add_space(4.0);
        if has_files || !draft.trim().is_empty() {
            let icon = RichText::new(icons::PAPER_PLANE_RIGHT).size(18.0).color(c().on_fill);
            send |= round_button(ui, icon, c().fill, "Send", true).clicked();
        } else {
            record = icon_button(ui, icons::MICROPHONE, "Record a voice message", true).clicked();
        }
    });
    if record {
        return Some(Compose::Record);
    }
    if attach { Some(Compose::Attach) } else { (send && (has_files || !draft.trim().is_empty())).then_some(Compose::Send) }
}

fn insert_at_cursor(ctx: &egui::Context, id: egui::Id, draft: &mut String, emoji: &str) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let end = draft.chars().count();
    let at = state.cursor.char_range().map_or(end, |r| usize::from(r.primary.index).min(end));
    let byte = draft.char_indices().nth(at).map_or(draft.len(), |(i, _)| i);
    draft.insert_str(byte, emoji);
    let after = egui::text::CCursor::new(at + emoji.chars().count());
    state.cursor.set_char_range(Some(egui::text::CCursorRange::one(after)));
    egui::TextEdit::store_state(ctx, id, state);
}

/// Every Unicode emoji, by name. Returns the one clicked.
fn emoji_picker(ui: &mut egui::Ui) -> Option<&'static str> {
    const COLUMNS: usize = 9;
    let id = ui.scope_id().with("query");
    let mut query: String = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    ui.set_width(COLUMNS as f32 * 38.0 + 8.0);
    ui.add(egui::TextEdit::singleline(&mut query).hint_text("Search emoji").margin(Margin::symmetric(10, 7)).desired_width(f32::INFINITY));
    let needle = query.trim().to_lowercase();
    let mut found: Vec<_> = emojis::iter().filter(|e| e.name().to_lowercase().contains(&needle)).collect();
    // Windows' font trails the newest Unicode release, and a missing one would show as an empty box.
    ui.fonts_mut(|f| found.retain(|e| e.as_str().chars().next().is_some_and(|c| f.has_glyph(&FontId::proportional(22.0), c))));
    if found.is_empty() {
        ui.label(RichText::new("No matches").color(c().muted));
    }
    let mut picked = None;
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    ui.spacing_mut().button_padding = Vec2::ZERO;
    egui::ScrollArea::vertical().max_height(280.0).show_rows(ui, 38.0, found.len().div_ceil(COLUMNS), |ui, rows| {
        for row in rows {
            ui.horizontal(|ui| {
                for emoji in found.iter().skip(row * COLUMNS).take(COLUMNS) {
                    let button = egui::Button::new(RichText::new(emoji.as_str()).size(22.0)).frame_when_inactive(false).min_size(Vec2::splat(38.0));
                    let button = ui.add(button).on_hover_text(emoji.name());
                    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, emoji.name()));
                    if button.clicked() {
                        picked = Some(emoji.as_str());
                    }
                }
            });
        }
    });
    ui.data_mut(|d| d.insert_temp(id, query));
    picked
}

enum Click {
    Open,
    Retry,
    Menu(egui::Pos2),
    React(String),
    /// Look at who wrote it.
    Sender,
    /// Go to the message this one answers.
    Quote(String),
    Select,
    /// Play a voice note from this part of it, 0 to 1.
    Seek(f32),
    SaveAll(std::ops::Range<usize>),
}

/// What a message needs to draw itself.
struct View<'a> {
    wa: &'a Arc<Wa>,
    textures: &'a Textures,
    /// Set while this message is the one playing.
    player: Option<&'a Player>,
    /// `None` unless messages are being selected.
    selected: Option<bool>,
}

fn media_size(media: &Media, max: f32) -> Vec2 {
    match media.kind {
        Kind::Sticker => Vec2::splat(150.0),
        Kind::Sound => vec2(max.min(280.0), 42.0),
        Kind::Image | Kind::Video => {
            // Sizes come from the sender, so they may be missing or absurd.
            let [w, h] = media.size.map(|s| if s == 0 { 1.0 } else { s as f32 });
            let side = max.min(320.0);
            (vec2(w, h) * side / w.max(h)).max(Vec2::splat(130.0))
        }
    }
}

impl View<'_> {
    fn paint(&self, ui: &mut egui::Ui, rect: egui::Rect, media: &Media, m: &Msg) -> Option<Click> {
        if !ui.is_rect_visible(rect) {
            return None;
        }
        let path = self.wa.media_path(media);
        let ready = self.wa.has(&path);
        let fetch = self.wa.fetch_state(media);
        // Videos can be large, so they wait for a click.
        if !ready && fetch.is_none() && media.kind != Kind::Video {
            self.wa.fetch(media, m.media.as_deref().unwrap_or_default());
        }
        if media.kind == Kind::Sound {
            return self.voice(ui, rect, media, m, ready, fetch);
        }
        let video = media.kind == Kind::Video;
        let still = if video { media::poster(&path) } else { path };
        let texture = self
            .wa
            .has(&still)
            .then(|| self.textures.file(&still))
            .flatten()
            .or_else(|| if media.thumb.is_empty() { None } else { self.textures.bytes(&format!("thumb {}", media.file), || media.thumb.clone()) });
        if media.kind != Kind::Sticker {
            ui.painter().rect_filled(rect, 9.0, c().raised);
        }
        if let Some(texture) = &texture {
            cover(ui, texture, rect, 9.0);
        }
        let center = rect.center();
        let badge = |icon: &str| {
            ui.painter().circle_filled(center, 24.0, Color32::from_black_alpha(150));
            ui.painter().text(center, Align2::CENTER_CENTER, icon, FontId::proportional(24.0), Color32::WHITE);
        };
        let hint = match fetch {
            Some(Fetch::Running) => {
                ui.painter().circle_filled(center, 24.0, Color32::from_black_alpha(150));
                ui.put(egui::Rect::from_center_size(center, Vec2::splat(28.0)), egui::Spinner::new().size(28.0).color(Color32::WHITE));
                "Downloading"
            }
            Some(Fetch::Failed) => {
                badge(icons::ARROW_CLOCKWISE);
                "Could not download this. Click to try again."
            }
            None if !ready && video => {
                badge(icons::DOWNLOAD_SIMPLE);
                "Download video"
            }
            None if !ready => "Download picture",
            None if video => {
                badge(icons::PLAY);
                "Play video"
            }
            None if media.kind == Kind::Sticker => "Sticker",
            None => "Open picture",
        };
        if video {
            let time = format!("{}:{:02}", media.seconds / 60, media.seconds % 60);
            let text = ui.painter().layout_no_wrap(time, FontId::proportional(11.0), Color32::WHITE);
            let pill = egui::Rect::from_min_size(rect.left_bottom() + vec2(6.0, -6.0 - text.size().y - 4.0), text.size() + vec2(12.0, 4.0));
            ui.painter().rect_filled(pill, 6.0, Color32::from_black_alpha(150));
            ui.painter().galley(pill.min + vec2(6.0, 2.0), text, Color32::WHITE);
        }
        let response = ui.interact(rect, ui.scope_id().with(&m.id), Sense::click()).on_hover_text(hint).on_hover_cursor(egui::CursorIcon::PointingHand);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, hint));
        if response.has_focus() {
            ui.painter().rect_stroke(rect, 4.0, egui::Stroke::new(2.0, c().accent), egui::StrokeKind::Inside);
        }
        response.clicked().then_some(Click::Open)
    }

    /// A button, the loudness over time to click into, and the time.
    fn voice(&self, ui: &mut egui::Ui, rect: egui::Rect, media: &Media, m: &Msg, ready: bool, fetch: Option<Fetch>) -> Option<Click> {
        let mut click = None;
        let playing = self.player.is_some_and(Player::playing);
        let (icon, label) = match fetch {
            Some(Fetch::Running) => (icons::CLOCK, "Downloading"),
            Some(Fetch::Failed) => (icons::ARROW_CLOCKWISE, "Could not download this. Click to try again."),
            None if !ready => (icons::DOWNLOAD_SIMPLE, "Download voice message"),
            None if playing => (icons::PAUSE, "Pause voice message"),
            None => (icons::PLAY, "Play voice message"),
        };
        let button = egui::Rect::from_center_size(rect.left_center() + vec2(20.0, 0.0), Vec2::splat(38.0));
        let fill = if m.from_me { c().panel } else { c().raised };
        let pressed = ui.scope_builder(egui::UiBuilder::new().max_rect(button).id_salt(&m.id).layout(Layout::left_to_right(Align::Center)), |ui| {
            round_button(ui, RichText::new(icon).size(18.0), fill, label, true)
        });
        if pressed.inner.clicked() {
            click = Some(Click::Open);
        }
        let (mut part, mut seconds) = (0.0, f64::from(media.seconds));
        if let Some(player) = self.player {
            part = (player.at() / player.source.end) as f32;
            if part > 0.0 && !player.over() {
                seconds = player.at();
            } else {
                part = 0.0;
            }
            player.keep_drawing();
            if let Some(e) = player.error() {
                pressed.inner.on_hover_text(e);
            }
        }
        let track = egui::Rect::from_min_max(rect.min + vec2(50.0, 2.0), rect.max - vec2(2.0, 16.0));
        let bars = if media.waveform.is_empty() { &[8; 64][..] } else { &media.waveform };
        let step = track.width() / bars.len() as f32;
        for (i, level) in bars.iter().enumerate() {
            let half = (f32::from((*level).min(100)) / 100.0 * track.height() / 2.0).max(1.0);
            let color = if (i as f32) < part * bars.len() as f32 { c().accent } else { c().muted.gamma_multiply(0.7) };
            ui.painter().vline(track.left() + (i as f32 + 0.5) * step, track.center().y - half..=track.center().y + half, egui::Stroke::new(step * 0.6, color));
        }
        let time = format!("{}:{:02}", seconds as u64 / 60, seconds as u64 % 60);
        let faint = if m.from_me { c().on_mine } else { c().muted };
        ui.painter().text(track.left_bottom() + vec2(0.0, 2.0), Align2::LEFT_TOP, time, FontId::proportional(11.0), faint);
        let seek = ui.interact(track, ui.scope_id().with((&m.id, "seek")), Sense::click());
        if ready && let Some(pos) = seek.interact_pointer_pos().filter(|_| seek.clicked()) {
            click = Some(Click::Seek((pos.x - track.left()) / track.width()));
        }
        click
    }
}

/// Each emoji once, with how many chose it, whether this side did, and all names.
fn tally(reactions: &[store::Reaction]) -> Vec<(&str, usize, bool, String)> {
    let mut out: Vec<(&str, usize, bool, String)> = vec![];
    for r in reactions {
        match out.iter_mut().find(|(emoji, ..)| *emoji == r.emoji) {
            Some((_, count, mine, names)) => {
                *count += 1;
                *mine |= r.from_me;
                *names = format!("{names}, {}", r.name);
            }
            None => out.push((&r.emoji, 1, r.from_me, r.name.clone())),
        }
    }
    out
}

fn typing_bubble(ui: &mut egui::Ui, at: egui::Pos2, activity: ChatActivity, shown: f32) {
    let recording = activity == ChatActivity::RecordingAudio;
    let full = vec2(if recording { 88.0 } else { 64.0 }, 38.0);
    let (row, response) = ui.allocate_exact_size(vec2(ui.available_width(), full.y * shown), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, if recording { "Recording a voice message" } else { "Typing" }));
    if !ui.is_rect_visible(row) {
        return;
    }
    let rect = egui::Rect::from_min_size(at, full * shown);
    ui.painter().rect(rect, 14.0 * shown, c().panel, egui::Stroke::new(1.0, c().line), egui::StrokeKind::Inside);
    if recording {
        ui.painter().text(
            rect.left_center() + vec2(22.0, 0.0) * shown,
            Align2::CENTER_CENTER,
            icons::MICROPHONE,
            FontId::proportional(17.0 * shown),
            c().accent,
        );
    }
    let time = ui.input(|i| i.time) as f32;
    for i in 0..3 {
        // One after the other, each dot rises and brightens, and then all rest for a moment.
        let phase = (time / 1.3 - i as f32 * 0.13).rem_euclid(1.0);
        let up = if phase < 0.45 { (phase / 0.45 * std::f32::consts::PI).sin() } else { 0.0 };
        let center = rect.right_center() + vec2(-42.0 + 10.0 * i as f32, 2.5 - 5.0 * up) * shown;
        ui.painter().circle_filled(center, 3.5 * shown, c().muted.gamma_multiply(0.45 + 0.55 * up));
    }
    ui.ctx().request_repaint_after(Duration::from_millis(16));
}

fn bubble(ui: &mut egui::Ui, row: &Row, time: &str, show_sender: bool, view: &View) -> Option<Click> {
    const PAD: Vec2 = vec2(13.0, 9.0);
    let m = &row.msg;
    let mut clicked = None;
    let side = if m.from_me { Align::Max } else { Align::Min };
    let whole = ui.with_layout(Layout::top_down(side), |ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        let mut max = (ui.available_width() * 0.75).min(560.0) - 2.0 * PAD.x;
        let shown = row.media.as_ref().map(|media| media_size(media, max));
        if let Some(size) = shown {
            max = size.x.max(200.0);
        }
        let faint = if m.from_me { c().on_mine } else { c().muted };
        // The label in `text` is for the chat list. Beside its picture, only the caption matters.
        let words = row.media.as_ref().map_or(&m.text, |media| &media.caption);
        let text = if m.status == store::DELETED {
            ui.painter().layout(format!("{}  {words}", icons::PROHIBIT), FontId::proportional(14.0), faint, max)
        } else if row.media.is_none() && store::VIEW_ONCE.contains(&m.text.as_str()) {
            let hint = if m.from_me { "" } else { ". Open it on your phone." };
            ui.painter().layout(format!("{}  {words}{hint}", icons::NUMBER_CIRCLE_ONE), FontId::proportional(14.0), faint, max)
        } else {
            ui.painter().layout(words.clone(), FontId::proportional(15.0), c().text, max)
        };
        let time = &if m.edited { format!("Edited  {time}") } else { time.to_owned() };
        let mut footer = egui::text::LayoutJob::simple_singleline(time.clone(), FontId::proportional(11.0), faint);
        let (icon, color, meaning) = if m.from_me && m.status < store::CALL { tick(m.status, faint) } else { ("", faint, "") };
        footer.append(icon, 3.0, egui::TextFormat::simple(FontId::proportional(13.0), color));
        let footer = ui.painter().layout_job(footer);
        let sender = show_sender.then(|| ui.painter().layout(m.sender_name.clone(), bold(12.5), c().accent, max));
        let forwarded =
            row.forwarded.then(|| ui.painter().layout_no_wrap(format!("{}  Forwarded", icons::ARROW_BEND_UP_RIGHT), FontId::proportional(11.5), faint));
        let quote = row.quote.as_ref().map(|q| {
            let line = |text: &str, font, color| {
                let mut job = egui::text::LayoutJob::simple_singleline(text.replace('\n', " "), font, color);
                job.wrap = egui::text::TextWrapping::truncate_at_width(max - 20.0);
                ui.painter().layout_job(job)
            };
            (line(&q.name, bold(12.5), c().accent), line(&q.text, FontId::proportional(13.0), faint))
        });
        let quote_size = quote.as_ref().map(|(name, text)| vec2(name.size().x.max(text.size().x) + 20.0, name.size().y + text.size().y + 14.0));
        let text_height = if words.is_empty() { 0.0 } else { text.size().y };
        let sender_end = sender.as_ref().map_or(0.0, |s| s.size().y + 4.0);
        let forwarded_end = sender_end + forwarded.as_ref().map_or(0.0, |f| f.size().y + 4.0);
        let head = forwarded_end + quote_size.map_or(0.0, |q| q.y + 7.0);
        let voice = row.media.as_ref().is_some_and(|media| media.kind == Kind::Sound);
        let top = head + shown.map_or(0.0, |s| s.y + if voice { 0.0 } else { 7.0 });
        // The time sits beside the last line where there is room, else below it.
        let beside = text.rows.last().map_or(0.0, |r| r.rect().width()) + 14.0 + footer.size().x;
        let below = if beside <= max && !words.is_empty() {
            3.0
        } else if voice {
            0.0 // room is left beside the length
        } else {
            footer.size().y + 2.0
        };
        let width = [
            text.size().x,
            footer.size().x,
            sender.as_ref().map_or(0.0, |s| s.size().x),
            forwarded.as_ref().map_or(0.0, |f| f.size().x),
            quote_size.map_or(0.0, |q| q.x),
            if beside <= max { beside } else { 0.0 },
            shown.map_or(0.0, |s| s.x),
        ];
        let width = width.into_iter().fold(0.0, f32::max);
        let (rect, _) = ui.allocate_exact_size(vec2(width, top + text_height + below) + 2.0 * PAD, Sense::hover());
        ui.painter().add(soft().as_shape(rect, 14));
        ui.painter().rect_filled(rect, 14.0, if m.from_me { c().mine } else { c().panel });
        if !m.from_me {
            ui.painter().rect_stroke(rect, 14.0, egui::Stroke::new(1.0, c().line), egui::StrokeKind::Inside);
        }
        let start = rect.min + PAD;
        if let Some(sender) = sender {
            let name_size = sender.size();
            let name = egui::Label::new(sender).selectable(false).sense(Sense::click());
            let name = ui.put(egui::Rect::from_min_size(start, name_size), name).on_hover_cursor(egui::CursorIcon::PointingHand);
            if name.on_hover_text("View profile").clicked() {
                clicked = Some(Click::Sender);
            }
        }
        if let Some(forwarded) = forwarded {
            ui.painter().galley(start + vec2(0.0, sender_end), forwarded, faint);
        }
        if let (Some((name, text)), Some(size), Some(quote)) = (quote, quote_size, &row.quote) {
            let place = egui::Rect::from_min_size(start + vec2(0.0, forwarded_end), vec2(width, size.y));
            let response = ui.interact(place, ui.scope_id().with((&m.id, "quote")), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Answers {}: {}", quote.name, quote.text)));
            ui.painter().rect_filled(place, 8.0, c().text.gamma_multiply(if response.hovered() || response.has_focus() { 0.13 } else { 0.08 }));
            let below = name.size().y + 2.0;
            ui.painter().galley(place.min + vec2(10.0, 6.0), name, c().text);
            ui.painter().galley(place.min + vec2(10.0, 6.0 + below), text, c().text);
            if response.clicked() {
                clicked = Some(Click::Quote(quote.id.clone()));
            }
        }
        if let (Some(media), Some(size)) = (&row.media, shown) {
            clicked = view.paint(ui, egui::Rect::from_min_size(start + vec2(0.0, head), size), media, m).or(clicked.take());
        }
        if !words.is_empty() {
            ui.put(egui::Rect::from_min_size(start + vec2(0.0, top), text.size()), egui::Label::new(text));
        }
        let corner = rect.max - vec2(11.0, 7.0);
        let footer = ui.put(egui::Rect::from_min_size(corner - footer.size(), footer.size()), egui::Label::new(footer).selectable(false));
        footer.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, format!("{time} {meaning}")));
        if !meaning.is_empty() {
            footer.on_hover_text(meaning);
        }
        // Always there for the keyboard and screen readers, but only drawn when wanted.
        let beside = if m.from_me { rect.left() - 20.0 } else { rect.right() + 20.0 };
        let dots = egui::Rect::from_center_size(pos2(beside, rect.top() + 17.0), Vec2::splat(28.0));
        let options = ui.interact(dots, ui.scope_id().with((&m.id, "options")), Sense::click());
        options.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Message options"));
        let row_rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), rect.y_range());
        if view.selected.is_none() && (options.has_focus() || ui.rect_contains_pointer(row_rect)) {
            let color = if options.hovered() || options.has_focus() { c().raised } else { c().panel };
            ui.painter().circle(dots.center(), 14.0, color, egui::Stroke::new(1.0, c().line));
            ui.painter().text(dots.center(), Align2::CENTER_CENTER, icons::DOTS_THREE, FontId::proportional(18.0), c().text);
        }
        if options.clicked() {
            clicked = Some(Click::Menu(dots.left_bottom() + vec2(0.0, 4.0)));
        } else if ui.rect_contains_pointer(rect) && ui.input(|i| i.pointer.secondary_clicked()) {
            clicked = ui.input(|i| i.pointer.interact_pos()).map(Click::Menu);
        }
        if !m.reactions.is_empty() {
            let pills = |ui: &mut egui::Ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().button_padding = vec2(8.0, 2.0);
                ui.spacing_mut().interact_size.y = 24.0;
                for (emoji, count, mine, names) in tally(&m.reactions) {
                    let text = if count > 1 { format!("{emoji} {count}") } else { emoji.to_owned() };
                    let edge = if mine { c().accent } else { c().line };
                    let pill = egui::Button::new(RichText::new(text).size(13.0)).fill(c().panel).stroke(egui::Stroke::new(1.0, edge)).corner_radius(12);
                    let pill = ui.add(pill).on_hover_text(&names);
                    pill.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, mine, format!("{emoji} from {names}")));
                    if pill.clicked() {
                        clicked = Some(Click::React(emoji.to_owned()));
                    }
                }
            };
            let line = vec2(ui.available_width(), 24.0);
            let layout = if m.from_me { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) };
            ui.allocate_ui_with_layout(line, layout, pills);
        }
        if m.from_me && m.status == store::FAILED {
            // Small and red, so that it does not pass for another message.
            let text = RichText::new("Try again").size(11.5).color(c().error);
            let small = ui.scope(|ui| {
                ui.spacing_mut().button_padding = vec2(9.0, 3.0);
                ui.spacing_mut().interact_size.y = 0.0;
                ui.add(egui::Button::new(text).fill(Color32::TRANSPARENT).stroke(egui::Stroke::new(1.0, c().error.gamma_multiply(0.6))).corner_radius(11))
            });
            if small.inner.clicked() {
                clicked = Some(Click::Retry);
            }
        }
    });
    if let Some(on) = view.selected {
        // Lies over everything in the message, so that a click anywhere selects it.
        let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), whole.response.rect.expand(3.0).y_range());
        let response = ui.interact(rect, ui.scope_id().with((&m.id, "select")), Sense::click());
        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, format!("Select: {}", m.text)));
        if on || response.hovered() || response.has_focus() {
            ui.painter().rect_filled(rect, 10.0, c().accent.gamma_multiply(if on { 0.18 } else { 0.07 }));
        }
        let mark = pos2(if m.from_me { rect.left() + 18.0 } else { rect.right() - 18.0 }, rect.center().y);
        let (icon, color) = if on { (icons::CHECK_CIRCLE, c().accent) } else { (icons::CIRCLE, c().muted) };
        ui.painter().text(mark, Align2::CENTER_CENTER, icon, FontId::proportional(22.0), color);
        clicked = response.clicked().then_some(Click::Select);
    }
    clicked
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drawing {
    /// DirectX 12 on a graphics card.
    Modern,
    /// OpenGL, for cards too old for that.
    Old,
    /// DirectX 12 without a card, such as in a virtual machine. Slow, but always there.
    Software,
}

/// The defaults suit games: they load every graphics system there is and reserve about 200 MB.
fn graphics(drawing: Drawing) -> eframe::WgpuConfiguration {
    use eframe::wgpu::{self, DeviceType};
    let mut options = eframe::WgpuConfiguration::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_setup {
        if cfg!(windows) {
            setup.instance_descriptor.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
        }
        let usual = setup.device_descriptor.clone();
        setup.device_descriptor = Arc::new(move |adapter| wgpu::DeviceDescriptor { memory_hints: wgpu::MemoryHints::MemoryUsage, ..usual(adapter) });
        if drawing == Drawing::Modern {
            setup.native_adapter_selector = Some(Arc::new(|cards, surface| {
                let rank = |card: &&wgpu::Adapter| match card.get_info().device_type {
                    DeviceType::DiscreteGpu => 0,
                    DeviceType::IntegratedGpu => 1,
                    _ => 2,
                };
                let fits = |card: &&wgpu::Adapter| card.get_info().device_type != DeviceType::Cpu && surface.is_none_or(|s| card.is_surface_supported(s));
                cards.iter().filter(fits).min_by_key(rank).cloned().ok_or_else(|| "no graphics card for this".into())
            }));
        }
    }
    options
}

fn run(drawing: Drawing) -> eframe::Result {
    // On Windows, `tray::badge` gives the window its icons, and eframe would put its own over them.
    let png = include_bytes!("../assets/icon.png");
    let icon = if cfg!(windows) { Default::default() } else { eframe::icon_data::from_png_bytes(png).expect("the bundled icon is valid") };
    let settings = settings::get();
    let viewport = egui::ViewportBuilder::default().with_inner_size(settings.window).with_maximized(settings.maximized);
    let options = eframe::NativeOptions {
        viewport: viewport.with_min_inner_size([720.0, 480.0]).with_icon(icon),
        renderer: if drawing == Drawing::Old { eframe::Renderer::Glow } else { eframe::Renderer::Wgpu },
        wgpu_options: graphics(drawing),
        ..Default::default()
    };
    eframe::run_native("MessageRS", options, Box::new(|cc| Ok(Box::new(App::new(cc)?))))
}

/// Starts over once it is large.
fn log_file(dir: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("log.txt");
    let large = std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 << 20);
    std::fs::OpenOptions::new().create(true).write(true).append(!large).truncate(large).open(path)
}

fn main() -> eframe::Result {
    let mut log = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,whatsapp_rust=info,whatsapp_rust::pdo=debug"));
    // The installed app has no console, and without this nobody could tell what went wrong.
    if !cfg!(debug_assertions)
        && let Some(file) = data_dir().and_then(|dir| log_file(&dir).ok())
    {
        log.target(env_logger::Target::Pipe(Box::new(file)));
    }
    log.init();
    if let Some(dir) = data_dir() {
        settings::open(&dir);
    }
    let mut result = Ok(());
    for drawing in [Drawing::Modern, Drawing::Old, Drawing::Software] {
        result = run(drawing);
        match &result {
            // These come before the app itself starts, so the next way can be tried.
            Err(eframe::Error::Wgpu(e)) => eprintln!("cannot draw with {drawing:?}: {e}"),
            Err(eframe::Error::Glutin(_) | eframe::Error::NoGlutinConfigs(..) | eframe::Error::OpenGL(_)) => eprintln!("cannot draw with OpenGL"),
            _ => break,
        }
    }
    result?;
    update::finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turned_picture_keeps_its_corners_in_order() {
        // After a clockwise quarter turn, what was at the bottom left is at the top left.
        assert_eq!(call::turned(1)[0], pos2(0.0, 1.0));
        assert_eq!(call::turned(2)[0], pos2(1.0, 1.0));
        assert_eq!(call::turned(4), call::turned(0));
    }

    #[test]
    fn phone_numbers() {
        assert_eq!(phone_number("+1 (555) 000-1111").as_deref(), Some("15550001111"));
        assert_eq!(phone_number("12345"), None);
        assert_eq!(phone_number("anna 5550001111"), None);
    }

    #[test]
    fn qr_has_a_quiet_zone() {
        let image = qr_image("test").unwrap();
        assert_eq!(image[(3, 3)], Color32::WHITE);
        assert_eq!(image[(4, 4)], Color32::BLACK);
    }

    #[test]
    fn enter_sends_and_shift_enter_adds_a_line() {
        let ctx = egui::Context::default();
        style(&ctx);
        let mut draft = String::new();
        let mut frame = |mut events: Vec<egui::Event>, modifiers| {
            events.insert(0, egui::Event::ModifiersChanged(modifiers));
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 300.0))),
                focused: true,
                events,
                ..Default::default()
            };
            let mut send = false;
            ctx.run_ui(input, |ui| send |= composer(ui, &mut draft, true, false) == Some(Compose::Send)).textures_delta.clear();
            (send, draft.clone())
        };
        let enter = |modifiers| egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers };
        let (none, shift) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
        frame(vec![], none);
        assert!(!frame(vec![enter(none)], none).0, "an empty draft must not send");
        for c in ["h", "e", "y"] {
            frame(vec![egui::Event::Text(c.into())], none);
        }
        assert_eq!(frame(vec![enter(shift)], shift), (false, "hey\n".into()));
        assert_eq!(frame(vec![egui::Event::Text("you".into())], none), (false, "hey\nyou".into()));
        assert_eq!(frame(vec![enter(none)], none), (true, "hey\nyou".into()));
    }

    #[test]
    fn typing_continues_after_a_text_to_edit() {
        let ctx = egui::Context::default();
        style(&ctx);
        let mut draft = "teh".to_owned();
        for (focus, events) in [(true, vec![]), (false, vec![egui::Event::Text("!".into())])] {
            let input = egui::RawInput { focused: true, events, ..Default::default() };
            ctx.run_ui(input, |ui| _ = composer(ui, &mut draft, focus, false)).textures_delta.clear();
        }
        assert_eq!(draft, "teh!");
    }

    #[test]
    fn emoji_goes_in_at_the_cursor() {
        let (ctx, id) = (egui::Context::default(), egui::Id::unique("message"));
        let mut draft = "né!".to_owned();
        insert_at_cursor(&ctx, id, &mut draft, "👍🏽");
        assert_eq!(draft, "né!👍🏽");
        let mut state = egui::TextEdit::load_state(&ctx, id).unwrap();
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(2))));
        egui::TextEdit::store_state(&ctx, id, state);
        insert_at_cursor(&ctx, id, &mut draft, "🎉");
        insert_at_cursor(&ctx, id, &mut draft, "🙂");
        assert_eq!(draft, "né🎉🙂!👍🏽");
    }
}
