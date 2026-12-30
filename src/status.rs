//! Statuses: the photos, videos, sounds and texts that people share for a day.
use crate::media::{Kind, Media};
use crate::player::{Info, Player, Source};
use crate::store::{self, Msg, STATUS};
use crate::theme::c;
use crate::viewer::{BACK, show};
use crate::wa::{Error, Fetch, Outgoing, Status, Wa, whole};
use crate::{App, Compose, actions, avatar, bold, card, composer, cover, icon_button, icons, job_row, round_button, tick};
use eframe::egui::{self, Align, Align2, Color32, FontId, Key, Layout, Margin, Rect, RichText, Sense, Stroke, Vec2, pos2, vec2};
use std::sync::Arc;
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::proto_helpers::build_quote_context;
use whatsapp_rust::{StatusPrivacySetting, StatusSendOptions};

/// What WhatsApp sends for its heart button.
const LIKE: &str = "💚";
/// The longest video WhatsApp takes, in seconds.
const LONGEST: f64 = 90.0;
/// How long a photo stays, in seconds.
const STAY: f32 = 5.0;
/// The backgrounds to choose from for a text.
const PAPERS: [Color32; 6] = [
    Color32::from_rgb(24, 92, 62),
    Color32::from_rgb(32, 74, 112),
    Color32::from_rgb(98, 52, 88),
    Color32::from_rgb(138, 62, 34),
    Color32::from_rgb(104, 82, 24),
    Color32::from_rgb(58, 64, 68),
];

/// Who gets to see a status.
pub struct Audience {
    pub people: Vec<Jid>,
    pub privacy: StatusPrivacySetting,
    /// Whether the phone has told its privacy setting.
    pub known: bool,
}

/// Everything one person shared, oldest first.
pub struct Person {
    pub jid: String,
    pub name: String,
    pub own: bool,
    pub statuses: Vec<Msg>,
}

impl Person {
    pub fn fresh(&self) -> bool {
        !self.own && self.statuses.iter().any(|m| m.status < store::READ)
    }
}

/// By person: own first, then those with something new, then by time.
pub fn by_person(statuses: Vec<Msg>) -> Vec<Person> {
    let mut people: Vec<Person> = vec![];
    for m in statuses {
        let jid = if m.from_me { String::new() } else { m.person.clone() };
        match people.iter_mut().find(|p| p.jid == jid) {
            Some(person) => person.statuses.push(m),
            None => people.push(Person { jid, name: if m.from_me { "My status".into() } else { m.sender_name.clone() }, own: m.from_me, statuses: vec![m] }),
        }
    }
    people.sort_by_key(|p| (!p.own, !p.fresh(), std::cmp::Reverse(p.statuses.last().map(|m| m.ts))));
    people
}

/// The status on screen.
pub struct Show {
    person: String,
    msg: Msg,
    media: Option<Media>,
    words: String,
    paper: Color32,
    song: Option<String>,
    /// How long it was on screen, in seconds.
    seen: f32,
    paused: bool,
    reply: String,
}

impl Show {
    fn of(person: &str, msg: Msg) -> Self {
        let message = whole(&msg).unwrap_or_default();
        let media = Media::of(&message);
        let m = message.get_base_message();
        let argb = m.extended_text_message.as_option().and_then(|t| t.background_argb);
        let paper = argb.map_or(PAPERS[0], |argb| {
            let [_, r, g, b] = argb.to_be_bytes();
            Color32::from_rgb(r, g, b)
        });
        let notes = m.image_message.as_option().map(|i| &i.annotations).or_else(|| m.video_message.as_option().map(|v| &v.annotations));
        let song = notes.into_iter().flatten().find_map(|note| {
            let music = song_of(note)?;
            let parts: Vec<_> = [&music.title, &music.author].into_iter().flatten().filter(|t| !t.is_empty()).cloned().collect();
            (!parts.is_empty()).then(|| parts.join(" · "))
        });
        let words = media.as_ref().map_or_else(|| msg.text.clone(), |media| media.caption.clone());
        Self { person: person.to_owned(), msg, media, words, paper, song, seen: 0.0, paused: false, reply: String::new() }
    }

    /// Time to read a text, or to look at a photo.
    fn stay(&self) -> f32 {
        STAY + self.words.chars().count() as f32 / 18.0
    }

    fn plays(&self) -> bool {
        self.media.as_ref().is_some_and(|m| matches!(m.kind, Kind::Video | Kind::Sound))
    }
}

fn song_of(note: &wa::InteractiveAnnotation) -> Option<&wa::EmbeddedMusic> {
    use wa::embedded_content::Content;
    match note.embedded_content.as_option()?.content.as_ref()? {
        Content::EmbeddedMusic(music) => Some(music),
        _ => None,
    }
}

/// White or black, whichever can be read on this color.
fn ink(paper: Color32) -> Color32 {
    let light = 0.299 * f32::from(paper.r()) + 0.587 * f32::from(paper.g()) + 0.114 * f32::from(paper.b());
    if light > 160.0 { Color32::from_gray(20) } else { Color32::WHITE }
}

/// A text filling `rect`, as large as fits.
fn poster(ui: &egui::Ui, rect: Rect, text: &str, paper: Color32) {
    ui.painter().rect_filled(rect, 16.0, paper);
    let room = rect.shrink(28.0);
    let color = ink(paper);
    let mut size = 38.0;
    let galley = loop {
        let mut job = egui::text::LayoutJob::simple(text.to_owned(), FontId::proportional(size), color, room.width());
        job.halign = Align::Center;
        let galley = ui.painter().layout_job(job);
        if galley.size().y <= room.height() || size <= 14.0 {
            break galley;
        }
        size -= 4.0;
    };
    let top = (room.center().y - galley.size().y / 2.0).max(room.top());
    ui.painter().with_clip_rect(rect).galley(pos2(room.center().x, top), galley, color);
}

fn ago(ts: i64) -> String {
    let (date, time) = crate::local(ts);
    format!("{}, {time}", crate::day_label(date))
}

impl Wa {
    /// Who a new status goes to, following the phone's privacy setting.
    pub fn audience(&self) -> Result<Audience, Error> {
        use wa::sync_action_value::status_privacy_action::StatusDistributionMode as Mode;
        let client = self.client().ok_or("Not connected yet")?;
        let contacts = self.store.contacts()?;
        let setting = client.status().audience();
        let listed = setting.iter().flat_map(|s| &s.user_jid).map(|jid| self.store.canonical(jid)).collect::<Result<Vec<_>, _>>()?;
        let mode = setting.as_ref().map(|s| s.mode);
        let (people, privacy) = pick(
            contacts,
            listed,
            match mode {
                None => Some(Rule::All),
                Some(Some(mode)) if mode == Mode::CONTACTS => Some(Rule::All),
                Some(Some(mode)) if mode == Mode::DENY_LIST => Some(Rule::Except),
                Some(Some(mode)) if mode == Mode::ALLOW_LIST => Some(Rule::Only),
                _ => None,
            },
        )
        .ok_or("Your phone shares statuses with a list that MessageRS cannot read. Post this one from your phone.")?;
        if people.is_empty() {
            return Err("None of your contacts would see this. Save a contact first, or check your status privacy on your phone.".into());
        }
        let people = people.iter().filter_map(|jid| jid.parse().ok()).collect();
        Ok(Audience { people, privacy, known: mode.is_some() })
    }

    /// Lets the author know that a status was watched, following the account's privacy setting.
    fn note_watched(self: &Arc<Self>, m: &Msg) {
        if let Err(e) = self.store.watched(std::slice::from_ref(&m.id)) {
            eprintln!("could not note a watched status: {e}");
        }
        self.changed();
        let (Some(client), Ok(sender), id) = (self.client(), m.sender.parse::<Jid>(), m.id.clone()) else { return };
        self.rt.spawn(async move {
            if let Err(e) = client.mark_as_read(&Jid::status_broadcast(), Some(&sender), &[&id]).await {
                eprintln!("could not tell that a status was watched: {e}");
            }
        });
    }

    /// Answers a status in the chat with its author.
    fn answer_status(self: &Arc<Self>, m: &Msg, text: &str) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        self.queue(&client, &self.store.canonical(&m.sender)?, answer(m, text))
    }

    fn delete_status(self: &Arc<Self>, m: &Msg) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        let (this, m) = (self.clone(), m.clone());
        self.rt.spawn(async move {
            let done = async {
                // One that never left exists nowhere else.
                if m.status >= store::SENT {
                    let audience = this.audience()?;
                    let options = StatusSendOptions::default().with_privacy(audience.privacy);
                    client.status().revoke(m.id.parse()?, &audience.people, options).await?;
                }
                this.store.write(|tx| tx.revoke(STATUS, &m.id, store::Revoker::Me))?;
                Ok::<_, Error>(())
            };
            match done.await {
                Ok(()) => this.remove_files(std::slice::from_ref(&m)),
                Err(e) => this.say(format!("Could not delete your status: {e}")),
            }
            this.changed();
        });
        Ok(())
    }

    fn post_text(self: &Arc<Self>, text: &str, paper: Color32) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        self.queue(&client, STATUS, note(text, paper))
    }

    /// Deletes statuses whose day is over, with their files.
    pub fn end_statuses(&self) {
        match self.store.end_statuses(jiff::Timestamp::now().as_second()) {
            Ok(old) => self.remove_files(&old),
            Err(e) => eprintln!("could not remove old statuses: {e}"),
        }
    }
}

enum Rule {
    All,
    Except,
    Only,
}

fn pick(contacts: Vec<String>, listed: Vec<String>, rule: Option<Rule>) -> Option<(Vec<String>, StatusPrivacySetting)> {
    Some(match rule? {
        Rule::All => (contacts, StatusPrivacySetting::Contacts),
        Rule::Except => (contacts.into_iter().filter(|jid| !listed.contains(jid)).collect(), StatusPrivacySetting::DenyList),
        Rule::Only => (listed, StatusPrivacySetting::AllowList),
    })
}

fn note(text: &str, paper: Color32) -> wa::Message {
    let mut long = wa::message::ExtendedTextMessage::default();
    long.text = Some(text.to_owned());
    long.background_argb = Some(u32::from_be_bytes([255, paper.r(), paper.g(), paper.b()]));
    long.text_argb = Some(0xFFFF_FFFF);
    long.font = Some(wa::message::extended_text_message::FontType::SYSTEM);
    let mut message = wa::Message::default();
    message.extended_text_message = Some(long).into();
    message
}

fn answer(m: &Msg, text: &str) -> wa::Message {
    let mut long = wa::message::ExtendedTextMessage::default();
    long.text = Some(text.to_owned());
    let mut message = wa::Message::default();
    message.extended_text_message = Some(long).into();
    let mut context = build_quote_context(m.id.clone(), m.sender.clone(), &whole(m).unwrap_or_else(|| wa::Message::text(&m.text)));
    context.remote_jid = Some(STATUS.into());
    message.set_context_info(context);
    message
}

impl App {
    pub fn reload_statuses(&mut self) -> Result<(), Error> {
        self.people = by_person(self.store.statuses(jiff::Timestamp::now().as_second())?);
        Ok(())
    }

    /// The chat or status that files dropped or pasted now are for.
    pub fn target(&self) -> Option<String> {
        if self.posting.is_some() { Some(STATUS.into()) } else { self.open.clone() }
    }

    fn compose_status(&mut self) {
        if self.recorder.is_some() {
            return self.wa.say("Send or delete your voice message first.".into());
        }
        self.stop_typing();
        self.stop_editing();
        self.player = None;
        self.error = None;
        self.posting = Some(self.posting.unwrap_or(0));
        self.focus_composer = true;
    }

    /// Stands in for the list of chats.
    pub fn status_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        ui.painter().hline(ui.max_rect().x_range(), ui.cursor().top(), Stroke::new(1.0, c().line));
        ui.add_space(12.0);
        let (mut watch, mut compose) = (None, false);
        ui.spacing_mut().item_spacing.y = 4.0;
        let own = self.people.iter().find(|p| p.own);
        let note = match own.and_then(|p| p.statuses.last()) {
            Some(m) if m.status == store::PENDING => "Sending…".into(),
            Some(m) if m.status == store::FAILED => "Not sent. Click to try again.".into(),
            Some(m) => ago(m.ts),
            None => "Share something for a day".into(),
        };
        let me = self.wa.own().unwrap_or_default();
        if status_row(ui, "My status", &note, &me, self.photo(&me), own.map(|_| false)).clicked() {
            if own.is_some() { watch = Some(String::new()) } else { compose = true }
        }
        ui.add_space(6.0);
        let button = egui::Button::new(RichText::new(format!("{}   New status", icons::PLUS)).color(c().on_fill)).fill(c().fill);
        compose |= ui.vertical_centered(|ui| ui.add(button.min_size(vec2(ui.available_width(), 38.0))).clicked()).inner;
        ui.add_space(6.0);
        for job in self.wa.jobs(STATUS) {
            if job_row(ui, &job) {
                self.wa.drop_job(job.id);
            }
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let mut group = None;
            for person in self.people.iter().filter(|p| !p.own) {
                if group != Some(person.fresh()) {
                    group = Some(person.fresh());
                    ui.add_space(8.0);
                    ui.label(RichText::new(if person.fresh() { "New" } else { "Watched" }).size(12.5).color(c().muted));
                }
                let note = person.statuses.last().map(|m| ago(m.ts)).unwrap_or_default();
                if status_row(ui, &person.name, &note, &person.jid, self.photo(&person.jid), Some(person.fresh())).clicked() {
                    watch = Some(person.jid.clone());
                }
            }
            if group.is_none() {
                ui.add_space(8.0);
                ui.label(RichText::new("Statuses of your contacts appear here for a day.").color(c().muted));
            }
        });
        if compose {
            self.compose_status();
        } else if let Some(jid) = watch {
            self.watch_person_status(&jid);
        }
    }

    fn watch_person_status(&mut self, jid: &str) {
        let Some(person) = self.people.iter().find(|p| p.jid == jid) else { return };
        // Goes on where the last visit ended.
        let first = person.statuses.iter().find(|m| !m.from_me && m.status < store::READ).or(person.statuses.first());
        if let Some(m) = first.cloned() {
            self.show_status(jid, m);
        }
    }

    fn show_status(&mut self, person: &str, m: Msg) {
        self.player = None;
        if !m.from_me && m.status < store::READ {
            self.wa.note_watched(&m);
        }
        self.textures.forget(|key| key.starts_with("large "));
        self.story = Some(Show::of(person, m));
    }

    pub fn close_status(&mut self) {
        self.story = None;
        self.player = None;
        self.textures.forget(|key| key.starts_with("large "));
    }

    /// One status over the whole window. Goes on to the next by itself.
    pub fn status_page(&mut self, ui: &mut egui::Ui) {
        let Some(mut story) = self.story.take() else { return };
        // Taken back by its author, or its day is over.
        let Some((p, at)) = self.people.iter().enumerate().find_map(|(p, person)| {
            let at = person.statuses.iter().position(|m| m.id == story.msg.id)?;
            (person.jid == story.person).then_some((p, at))
        }) else {
            return self.close_status();
        };
        story.msg = self.people[p].statuses[at].clone();
        let (count, own) = (self.people[p].statuses.len(), self.people[p].own);
        let name = if own { "My status".to_owned() } else { self.people[p].name.clone() };
        let key = format!("status {}", story.msg.id);
        let path = story.media.as_ref().map(|m| self.wa.media_path(m));
        let there = path.as_ref().is_none_or(|path| self.wa.has(path));
        if let (false, Some(media), Some(bytes)) = (there, &story.media, &story.msg.media)
            && self.wa.fetch_state(media).is_none()
        {
            self.wa.fetch(media, bytes);
        }
        if there
            && story.plays()
            && self.player.as_ref().is_none_or(|(open, _)| *open != key)
            && let (Some(path), Some(media)) = (path.clone(), &story.media)
        {
            // Without a length in the message, plays for as long as there is something.
            let end = if media.seconds == 0 { LONGEST } else { f64::from(media.seconds) + 0.5 };
            let source = Source { path, video: media.kind == Kind::Video, hdr: false, start: 0.0, end };
            self.player = Some((key.clone(), Player::open(ui.ctx(), source, 0.0, false)));
        }
        let reply_id = egui::Id::unique("status reply");
        let writing = !story.reply.is_empty() || ui.memory(|m| m.has_focus(reply_id));
        let held = story.paused || writing || self.dialog.is_some();
        let mut done = 0.0;
        match &mut self.player {
            Some((_, player)) => {
                if !player.over() && player.playing() == held {
                    player.toggle();
                }
                done = if player.over() { 1.0 } else { (player.at() / player.source.end) as f32 };
                if player.error().is_some() {
                    done = 0.0; // stays, to be read
                }
                player.keep_drawing();
            }
            None if there && !story.plays() => {
                if !held {
                    story.seen += ui.input(|i| i.stable_dt).min(0.1);
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
                }
                done = story.seen / story.stay();
            }
            None => {}
        }
        let (mut close, mut step, mut delete, mut retry, mut like, mut send, mut again) = (false, 0, false, false, false, false, false);
        let bar = egui::Frame::new().fill(BACK).inner_margin(Margin::symmetric(18, 12));
        egui::Panel::top("status top").show_separator_line(false).frame(bar).show(ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.0), Sense::hover());
            let wide = (rect.width() + 4.0) / count as f32;
            for i in 0..count {
                let part = Rect::from_min_size(pos2(rect.left() + i as f32 * wide, rect.top()), vec2((wide - 4.0).max(1.0), 3.0));
                ui.painter().rect_filled(part, 1.5, Color32::from_gray(75));
                let full = if i == at { done.clamp(0.0, 1.0) } else { f32::from(i < at) };
                ui.painter().rect_filled(Rect::from_min_size(part.min, vec2(part.width() * full, 3.0)), 1.5, Color32::WHITE);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                let jid = if own { self.wa.own().unwrap_or_default() } else { story.person.clone() };
                avatar(ui, rect.center(), 19.0, &name, &jid, self.photo(&jid));
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(&name).font(bold(15.0)).color(Color32::WHITE));
                    ui.label(RichText::new(ago(story.msg.ts)).size(12.5).color(Color32::from_gray(185)));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    close = icon_button(ui, icons::X, "Close", true).clicked();
                    let (icon, label) = if story.paused { (icons::PLAY, "Play") } else { (icons::PAUSE, "Pause") };
                    if icon_button(ui, icon, label, true).clicked() {
                        story.paused = !story.paused;
                    }
                    if own {
                        delete = icon_button(ui, icons::TRASH, "Delete this status", true).clicked();
                    }
                });
            });
        });
        egui::Panel::bottom("status bottom").show_separator_line(false).frame(bar).show(ui, |ui| {
            if let Some(song) = &story.song {
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(format!("{}  {song}", icons::MUSIC_NOTE)).size(13.0).color(Color32::from_gray(200)));
                    if !story.plays() {
                        ui.label(RichText::new("This music can only be played on your phone.").size(12.5).color(Color32::from_gray(185)));
                    }
                });
                ui.add_space(6.0);
            }
            if story.media.is_some() && !story.words.is_empty() {
                egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                    ui.vertical_centered(|ui| ui.add(egui::Label::new(RichText::new(&story.words).size(16.0).color(Color32::WHITE)).wrap()));
                });
                ui.add_space(8.0);
            }
            if own {
                ui.vertical_centered(|ui| {
                    let (icon, _, meaning) = tick(story.msg.status, Color32::WHITE);
                    let state = if story.msg.status == store::READ { "Seen" } else { meaning };
                    let likes: Vec<&str> = story.msg.reactions.iter().filter(|r| !r.from_me).map(|r| r.name.as_str()).collect();
                    let likes = if likes.is_empty() { String::new() } else { format!(". Liked by {}", likes.join(", ")) };
                    ui.label(RichText::new(format!("{icon}  {state}{likes}")).color(Color32::WHITE));
                    retry = story.msg.status == store::FAILED && ui.button("Try again").clicked();
                });
                return;
            }
            ui.horizontal(|ui| {
                let liked = story.msg.reactions.iter().any(|r| r.from_me);
                let room = ui.available_width();
                ui.add_space((room - 620.0).max(0.0) / 2.0);
                let field = egui::TextEdit::singleline(&mut story.reply)
                    .id(reply_id)
                    .hint_text(format!("Reply to {name}"))
                    .margin(Margin::symmetric(14, 10))
                    .desired_width(room.min(620.0) - 110.0);
                let field = ui.add(field);
                send = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                let icon = RichText::new(icons::PAPER_PLANE_RIGHT).size(18.0).color(c().on_fill);
                send |= round_button(ui, icon, c().fill, "Send reply", !story.reply.trim().is_empty()).clicked();
                let (color, fill, label) = if liked { (c().on_fill, c().fill, "Take back like") } else { (c().text, c().raised, "Like") };
                like = round_button(ui, RichText::new(icons::HEART).size(18.0).color(color), fill, label, true).clicked();
            });
        });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BACK)).show(ui, |ui| {
            let all = ui.max_rect();
            let room = all.shrink2(vec2(70.0, 6.0));
            let click = ui.interact(all, ui.scope_id().with("pause"), Sense::click());
            if click.clicked() {
                story.paused = !story.paused;
            }
            let write = |text: &str| {
                ui.painter().text(room.center(), Align2::CENTER_CENTER, text, FontId::proportional(15.0), Color32::WHITE);
            };
            let small = |media: &Media| self.textures.bytes(&format!("thumb {}", media.file), || media.thumb.clone());
            match &story.media {
                None => poster(ui, Rect::from_center_size(room.center(), vec2(room.width().min(620.0), room.height())), &story.words, story.paper),
                Some(media) if !there => {
                    if let Some(picture) = small(media) {
                        // Small as it is, it fills the place of the real one.
                        let scale = (room.width() / picture.resolution_vec2().x).min(room.height() / picture.resolution_vec2().y).min(6.0);
                        cover(ui, &picture, Rect::from_center_size(room.center(), picture.resolution_vec2() * scale), 6.0);
                    }
                    if self.wa.fetch_state(media) == Some(Fetch::Failed) {
                        write("Could not download this status.");
                        let place = Rect::from_center_size(room.center() + vec2(0.0, 34.0), vec2(100.0, 32.0));
                        again = ui.place(place, egui::Button::new("Try again")).clicked();
                    } else {
                        ui.place(Rect::from_center_size(room.center(), Vec2::splat(32.0)), egui::Spinner::new().color(Color32::WHITE));
                    }
                }
                Some(media) => match &mut self.player {
                    Some((_, player)) => {
                        let error = player.error();
                        if let Some(e) = error {
                            write(&e);
                        } else if media.kind == Kind::Sound {
                            // The bars of a voice message, filled up to where it is.
                            let wide = room.width().min(420.0);
                            let bars = if media.waveform.is_empty() { &[30; 64][..] } else { &media.waveform };
                            for (i, level) in bars.iter().enumerate() {
                                let part = (i as f32 + 0.5) / bars.len() as f32;
                                let half = (f32::from(*level) * 0.6).max(3.0);
                                let color = if part <= done { c().accent } else { Color32::from_gray(110) };
                                let x = room.center().x + (part - 0.5) * wide;
                                ui.painter().vline(x, room.center().y - half..=room.center().y + half, Stroke::new(4.0, color));
                            }
                        } else if let Some(picture) = player.picture() {
                            show(ui, picture, room);
                        } else {
                            ui.place(Rect::from_center_size(room.center(), Vec2::splat(32.0)), egui::Spinner::new().color(Color32::WHITE));
                        }
                    }
                    None => {
                        let path = self.wa.media_path(media);
                        if let Some(picture) = self.textures.large(&path).or_else(|| self.textures.file(&path)) {
                            show(ui, &picture, room);
                        }
                    }
                },
            }
            let more = |by: isize| at.checked_add_signed(by).is_some_and(|n| n < count);
            for (x, by, icon, label) in [(35.0, -1, icons::CARET_LEFT, "Previous"), (all.width() - 35.0, 1, icons::CARET_RIGHT, "Next")] {
                if by < 0 && !more(by) {
                    continue;
                }
                let place = Rect::from_center_size(pos2(all.left() + x, room.center().y), Vec2::splat(38.0));
                let layout = egui::UiBuilder::new().max_rect(place).layout(Layout::left_to_right(Align::Center));
                let clicked = ui.scope_builder(layout, |ui| icon_button(ui, icon, label, true).clicked()).inner;
                let arrow = if by < 0 { Key::ArrowLeft } else { Key::ArrowRight };
                if clicked || !writing && ui.input(|i| i.key_pressed(arrow)) {
                    step = by;
                }
            }
        });
        if ui.memory(|m| m.focused().is_none()) && ui.input(|i| i.key_pressed(Key::Space)) {
            story.paused = !story.paused;
        }
        if again && let (Some(media), Some(bytes)) = (&story.media, &story.msg.media) {
            self.wa.fetch(media, bytes);
        }
        let mut result = Ok(());
        if like {
            result = self.wa.react(STATUS, &story.msg, if story.msg.reactions.iter().any(|r| r.from_me) { "" } else { LIKE });
        } else if send && !story.reply.trim().is_empty() {
            result = self.wa.answer_status(&story.msg, story.reply.trim());
            if result.is_ok() {
                story.reply.clear();
                self.wa.say(format!("Reply sent to {name}"));
            }
        } else if retry {
            result = self.wa.retry(STATUS, &story.msg);
        } else if delete {
            story.paused = true;
            self.dialog = Some(actions::Dialog::DeleteStatus(story.msg.id.clone()));
        }
        if let Err(e) = result {
            self.wa.say(e.to_string());
        }
        if step == 0 && done >= 1.0 && !held {
            step = 1;
        }
        let escape = self.dialog.is_none() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        if close || escape {
            return self.close_status();
        }
        if step == 0 {
            self.story = Some(story);
            return;
        }
        if let Some(m) = at.checked_add_signed(step).and_then(|n| self.people[p].statuses.get(n)).cloned() {
            return self.show_status(&story.person, m);
        }
        // On to the next person with something new, but not after watching one's own.
        match self.people.iter().find(|p| !own && p.fresh() && p.jid != story.person).map(|p| p.jid.clone()) {
            Some(jid) => self.watch_person_status(&jid),
            None => self.close_status(),
        }
    }

    /// Asks before a status is deleted. Returns whether to close.
    pub fn delete_status_dialog(&mut self, ui: &mut egui::Ui, id: &str) -> bool {
        ui.set_width(330.0);
        ui.label(RichText::new("Delete this status?").font(bold(18.0)));
        ui.add_space(6.0);
        ui.label(RichText::new("It is deleted for everyone who could see it.").color(c().muted));
        ui.add_space(16.0);
        let wide = vec2(ui.available_width(), 38.0);
        let red =
            egui::Button::new(RichText::new("Delete").color(c().error)).stroke(Stroke::new(1.0, c().error.gamma_multiply(0.6))).fill(Color32::TRANSPARENT);
        let (delete, cancel) =
            ui.vertical_centered(|ui| (ui.add(red.min_size(wide)).clicked(), ui.add(egui::Button::new("Cancel").min_size(wide)).clicked())).inner;
        if delete
            && let Some(m) = self.people.iter().flat_map(|p| &p.statuses).find(|m| m.id == id)
            && let Err(e) = self.wa.delete_status(m)
        {
            self.wa.say(e.to_string());
        }
        cancel || delete
    }

    /// Writes a new status, in place of the open chat.
    pub fn status_composer(&mut self, ui: &mut egui::Ui) {
        let Some(paper) = self.posting else { return };
        let mut close = false;
        let head = card().outer_margin(Margin { left: 0, right: crate::GAP, top: crate::GAP, bottom: 0 }).inner_margin(Margin::symmetric(16, 12));
        let audience = self.wa.audience();
        egui::Panel::top("new status").show_separator_line(false).frame(head).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new("New status").font(bold(16.0)));
                    let (note, color) = match &audience {
                        Ok(a) if a.known => (format!("Goes to {}, as set on your phone", people(a.people.len())), c().muted),
                        Ok(a) => (format!("Your phone has not shared its privacy setting. This goes to {}.", people(a.people.len())), c().error),
                        Err(e) => (e.to_string(), c().error),
                    };
                    ui.add(egui::Label::new(RichText::new(note).size(13.0).color(color)).wrap());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| close = icon_button(ui, icons::X, "Close", true).clicked());
            });
        });
        let (mut action, mut chosen) = (None, paper);
        for (chat, files) in self.picked.1.try_iter().collect::<Vec<_>>() {
            self.attach(ui.ctx(), &chat, files);
        }
        let has_files = self.attached.get(STATUS).is_some_and(|f| !f.is_empty());
        let foot = card().outer_margin(Margin { left: 0, right: crate::GAP, top: 0, bottom: crate::GAP }).inner_margin(12);
        egui::Panel::bottom("status composer").show_separator_line(false).frame(foot).show(ui, |ui| {
            if let Some(e) = &self.error {
                ui.colored_label(c().error, e);
                ui.add_space(6.0);
            }
            if self.recorder.is_some() {
                self.recording(ui, STATUS);
                // Sent or deleted.
                close |= self.recorder.is_none() && !self.wa.jobs(STATUS).is_empty();
                return;
            }
            if !has_files {
                ui.horizontal(|ui| {
                    ui.set_min_height(28.0);
                    ui.label(RichText::new("Background").size(13.0).color(c().muted));
                    for (i, color) in PAPERS.into_iter().enumerate() {
                        let (rect, response) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
                        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, i == paper, format!("Background {}", i + 1)));
                        ui.painter().circle_filled(rect.center(), 11.0, color);
                        if i == paper || response.has_focus() {
                            ui.painter().circle_stroke(rect.center(), 13.0, Stroke::new(2.0, c().text));
                        }
                        if response.clicked() {
                            chosen = i;
                        }
                    }
                });
                ui.add_space(8.0);
            }
            let draft = self.drafts.entry(STATUS.into()).or_default();
            action = composer(ui, draft, std::mem::take(&mut self.focus_composer), has_files);
        });
        self.posting = Some(chosen);
        let draft = self.drafts.get(STATUS).cloned().unwrap_or_default();
        match action {
            Some(Compose::Attach) => self.pick_files(ui.ctx(), STATUS),
            Some(Compose::Record) if self.wa.call().is_some() => self.error = Some("End the call before you record.".into()),
            Some(Compose::Record) => {
                self.player = None;
                self.recorder = Some(crate::player::Recorder::start(ui.ctx()));
            }
            Some(Compose::Send) => match audience.and_then(|_| self.post(draft.trim(), PAPERS[chosen])) {
                Ok(()) => {
                    self.drafts.remove(STATUS);
                    self.attached.remove(STATUS);
                    close = true;
                }
                Err(e) => self.error = Some(e.to_string()),
            },
            None => {}
        }
        if has_files && !close {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(c().bg)).show(ui, |ui| self.send_preview(ui, STATUS));
        } else {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(c().bg).inner_margin(16)).show(ui, |ui| {
                let room = ui.max_rect();
                let words = if draft.is_empty() { "Write something, or add a photo or video" } else { &draft };
                poster(ui, Rect::from_center_size(room.center(), vec2(room.width().min(620.0), room.height().min(520.0))), words, PAPERS[chosen]);
            });
        }
        if close || self.dialog.is_none() && self.recorder.is_none() && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.stop_posting();
        }
    }

    /// Puts the new status away. Its text and files stay for later.
    pub fn stop_posting(&mut self) {
        if self.posting.take().is_some() {
            self.player = None;
            self.recorder = None;
            self.error = None;
        }
    }

    fn post(&mut self, words: &str, paper: Color32) -> Result<(), Error> {
        let files = self.attached.get(STATUS).map(Vec::as_slice).unwrap_or_default();
        if files.is_empty() {
            return self.wa.post_text(words, paper);
        }
        for file in files {
            let whole = match file.info.as_ref().map(Info::get) {
                None => continue, // a photo
                Some(Some(Ok(probe))) => probe.seconds.unwrap_or(0.0),
                Some(Some(Err(e))) => return Err(e.into()),
                Some(None) => return Err("The video is still being read. Try again in a moment.".into()),
            };
            if file.trim.map_or(whole, |[start, end]| end - start) > LONGEST + 0.5 {
                return Err(format!("A status can be {LONGEST} seconds long. Drag the ends of the bar to shorten the video.").into());
            }
        }
        let out = files.iter().map(|f| Outgoing::File(f.path.clone(), crate::media::Format { hd: self.hd, trim: f.trim })).collect();
        self.wa.send_files(STATUS, out, words, None)
    }
}

fn people(count: usize) -> String {
    if count == 1 { "1 contact".into() } else { format!("{count} contacts") }
}

/// `ring` is whether there is something new, or `None` without any status.
fn status_row(ui: &mut egui::Ui, name: &str, note: &str, jid: &str, photo: Option<egui::TextureHandle>, ring: Option<bool>) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 66.0), Sense::click());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let label = if ring == Some(true) { format!("Status of {name}, new") } else { format!("Status of {name}") };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, if name == "My status" { name } else { &label }));
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 12.0, c().raised);
    }
    let center = pos2(rect.left() + 34.0, rect.center().y);
    avatar(ui, center, 20.0, name, jid, photo);
    if let Some(new) = ring {
        ui.painter().circle_stroke(center, 24.0, Stroke::new(2.0, if new { c().accent } else { c().edge }));
    }
    let text = Rect::from_min_max(pos2(rect.left() + 70.0, rect.top() + 11.0), pos2(rect.right() - 10.0, rect.bottom()));
    let mut place = ui.new_child(egui::UiBuilder::new().max_rect(text).layout(Layout::top_down(Align::Min)));
    place.spacing_mut().item_spacing.y = 2.0;
    place.add(egui::Label::new(RichText::new(name).font(bold(15.0))).truncate().selectable(false));
    place.add(egui::Label::new(RichText::new(note).size(13.0).color(c().muted)).truncate().selectable(false));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_goes_only_to_whom_the_phone_allows() {
        let list = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let to = |rule| pick(list("a b c"), list("b x"), rule).map(|(people, _)| people);
        assert_eq!(to(Some(Rule::All)), Some(list("a b c")));
        assert_eq!(to(Some(Rule::Except)), Some(list("a c")));
        assert_eq!(to(Some(Rule::Only)), Some(list("b x")));
        assert_eq!(to(None), None, "an unknown setting must not share anything");
    }

    #[test]
    fn a_text_keeps_its_color_and_an_answer_names_the_status() {
        let paper = PAPERS[3];
        let message = note("hello", paper);
        let m = Msg {
            id: "S".into(),
            sender: "1@s.whatsapp.net".into(),
            text: "hello".into(),
            status: store::SENT,
            media: Some(whatsapp_rust::waproto::codec::message_to_vec(&message)),
            ..Default::default()
        };
        let show = Show::of("1@s.whatsapp.net", m.clone());
        assert_eq!((show.paper, show.words.as_str(), show.plays()), (paper, "hello", false));
        let reply = answer(&m, "nice");
        let context = reply.context_info().unwrap();
        assert_eq!(
            (context.stanza_id.as_deref(), context.remote_jid.as_deref(), context.participant.as_deref()),
            (Some("S"), Some(STATUS), Some("1@s.whatsapp.net"))
        );
        assert_eq!(context.quoted_message.as_option().unwrap().text_content(), Some("hello"));
    }

    #[test]
    fn new_statuses_come_first_after_own() {
        let m = |person: &str, ts, status| Msg { person: person.into(), from_me: person.is_empty(), ts, status, ..Default::default() };
        let people =
            by_person(vec![m("old", 1, store::SENT), m("seen", 9, store::READ), m("", 0, store::SENT), m("new", 5, store::READ), m("new", 6, store::SENT)]);
        assert_eq!(people.iter().map(|p| p.jid.as_str()).collect::<Vec<_>>(), ["", "new", "old", "seen"]);
    }
}
