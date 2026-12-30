//! Photos and videos: the page that shows one in full, and the preview before sending.
use crate::media::{self, Kind};
use crate::player::{Info, Player, Source};
use crate::theme::c;
use crate::{App, album, bold, card, cover, icon_button, icons, round_button, tabs};
use eframe::egui::{self, Align, Align2, Color32, FontId, Key, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, TextureHandle, Vec2, pos2, vec2};
use std::borrow::Cow;
use std::path::PathBuf;

/// Around a picture in full, in both modes, so that its own colors stand out.
pub const BACK: Color32 = Color32::from_rgb(14, 15, 15);
/// A shorter video would be over before it is seen.
const SHORTEST: f64 = 1.0;

/// A file waiting to be sent.
pub struct Attachment {
    pub path: PathBuf,
    /// Known for videos only, after a moment.
    pub info: Option<Info>,
    /// The part of the video to send.
    pub trim: Option<[f64; 2]>,
}

impl Attachment {
    /// `None` for files that are neither photo nor video.
    pub fn new(path: PathBuf, ctx: &egui::Context) -> Option<Self> {
        let video = media::is_video(&path);
        (video || media::has_ext(&path, media::IMAGES)).then(|| Self { info: video.then(|| Info::of(&path, ctx)), path, trim: None })
    }

    fn name(&self) -> Cow<'_, str> {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with(media::PASTED) { "Pasted picture".into() } else { name }
    }
}

/// Notices Ctrl+V when files were copied: egui keeps that press to itself, so only the release arrives.
#[derive(Default)]
pub struct PasteKeys {
    /// Ctrl was held and no other key has used it since.
    ctrl: bool,
    /// This press of V was a letter, or pasted something already.
    taken: bool,
}

impl PasteKeys {
    fn files_wanted(&mut self, events: &[egui::Event]) -> bool {
        let mut wanted = false;
        for event in events {
            match event {
                egui::Event::ModifiersChanged(now) if now.any() => *self = Self { ctrl: now.command_only(), taken: self.taken && !now.command_only() },
                egui::Event::Key { key: Key::V, pressed: false, modifiers, .. } => {
                    wanted |= !self.taken && (self.ctrl || modifiers.command_only());
                    *self = Self::default();
                }
                egui::Event::Key { key: Key::V, .. } | egui::Event::Paste(_) | egui::Event::PasteImage(_) => *self = Self { ctrl: false, taken: true },
                egui::Event::Key { pressed: true, .. } | egui::Event::Copy | egui::Event::Cut => self.ctrl = false,
                _ => {}
            }
        }
        wanted
    }
}

/// Dragging along a video.
pub struct Scrub {
    at: f64,
    was_playing: bool,
}

fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// The largest centered place for a picture of this shape, not blown up beyond twice its size.
fn fit(size: Vec2, room: Rect) -> Rect {
    let scale = (room.width() / size.x).min(room.height() / size.y).min(2.0);
    Rect::from_center_size(room.center(), size * scale)
}

pub fn show(ui: &egui::Ui, texture: &TextureHandle, room: Rect) {
    let rect = fit(texture.resolution_vec2(), room);
    egui::Image::new((texture.id(), rect.size())).corner_radius(6).paint_at(ui, rect);
}

/// Moves the two ends of `trim`, or the playhead. Returns where to look now, if that changed, and whether the drag is over.
fn trim_bar(ui: &mut egui::Ui, trim: &mut [f64; 2], length: f64, at: f64) -> Option<(f64, bool)> {
    let (room, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    let track = room.shrink2(vec2(12.0, 4.0));
    let x = |t: f64| track.left() + (t / length) as f32 * track.width();
    let time = |x: f32| f64::from(((x - track.left()) / track.width()).clamp(0.0, 1.0)) * length;
    let mut look = None;
    let playhead = ui.interact(track, ui.scope_id().with("playhead"), Sense::click_and_drag());
    playhead.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, "Position in the video"));
    if let Some(pos) = playhead.interact_pointer_pos() {
        look = Some((time(pos.x).clamp(trim[0], trim[1]), !playhead.dragged()));
    }
    let painter = ui.painter();
    painter.rect(track, 6.0, c().field, Stroke::new(1.0, c().edge), StrokeKind::Inside);
    let kept = Rect::from_x_y_ranges(x(trim[0])..=x(trim[1]), track.y_range());
    painter.rect(kept, 6.0, c().mine, Stroke::new(2.0, c().accent), StrokeKind::Inside);
    painter.vline(x(at.clamp(trim[0], trim[1])), track.y_range().shrink(5.0), Stroke::new(2.0, c().text));
    let shortest = SHORTEST.min(length);
    for (end, name) in [(0, "Start of the video"), (1, "End of the video")] {
        let grip = Rect::from_center_size(pos2(x(trim[end]), track.center().y), vec2(12.0, room.height()));
        let response =
            ui.interact(grip.expand2(vec2(5.0, 0.0)), ui.scope_id().with(name), Sense::click_and_drag()).on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, format!("{name}: {}", clock(trim[end]))));
        let mut wanted = response.dragged().then(|| response.interact_pointer_pos()).flatten().map(|pos| time(pos.x));
        if response.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(response.id, egui::EventFilter { horizontal_arrows: true, ..Default::default() });
            });
            let step = ui.input(|i| f64::from(i.num_presses(Key::ArrowRight) as i32 - i.num_presses(Key::ArrowLeft) as i32)) * 0.5;
            wanted = wanted.or((step != 0.0).then_some(trim[end] + step));
        }
        if let Some(t) = wanted {
            trim[end] = if end == 0 { t.clamp(0.0, trim[1] - shortest) } else { t.clamp(trim[0] + shortest, length) };
        }
        if wanted.is_some() || response.drag_stopped() {
            // The very end has no picture.
            look = Some((if end == 0 { trim[0] } else { (trim[1] - 0.1).max(trim[0]) }, !response.dragged()));
        }
        let color = if response.hovered() || response.dragged() || response.has_focus() { c().text } else { c().accent };
        ui.painter().rect_filled(grip.shrink2(vec2(2.0, 0.0)), 4.0, color);
    }
    look
}

impl App {
    /// Shows `at` in the open video. While dragging, each new picture waits for the one before it.
    fn scrub(&mut self, at: f64, done: bool) {
        let Some((_, player)) = &mut self.player else { return };
        let was_playing = self.scrub.as_ref().map_or_else(|| player.playing(), |s| s.was_playing);
        if done {
            player.jump(at, !was_playing);
            self.scrub = None;
        } else {
            if !player.seeking() {
                player.jump(at, true);
            }
            self.scrub = Some(Scrub { at, was_playing });
        }
    }

    /// Opens the page for one photo or video of the open chat.
    pub fn view(&mut self, ctx: &egui::Context, id: &str) {
        let Some(media) = self.rows.iter().find(|r| r.msg.id == id).and_then(|r| r.media.as_ref()) else { return };
        self.scrub = None;
        self.player = (media.kind == Kind::Video).then(|| {
            let source = Source { path: self.wa.media_path(media), video: true, hdr: false, start: 0.0, end: f64::from(media.seconds.max(1)) + 0.5 };
            (id.to_owned(), Player::open(ctx, source, 0.0, false))
        });
        self.viewer = Some(id.to_owned());
    }

    pub fn close_viewer(&mut self) {
        self.viewer = None;
        self.player = None;
        self.scrub = None;
        self.focus_composer = true;
        // These take a lot of memory and are quick to load again.
        self.textures.forget(|key| key.starts_with("large "));
    }

    pub fn viewer_page(&mut self, ui: &mut egui::Ui, id: &str) {
        let shown: Vec<usize> = (0..self.rows.len())
            .filter(|i| self.rows[*i].media.as_ref().is_some_and(|m| matches!(m.kind, Kind::Image | Kind::Video) && self.wa.has(&self.wa.media_path(m))))
            .collect();
        let Some(place) = shown.iter().position(|i| self.rows[*i].msg.id == id) else { return self.close_viewer() };
        let i = shown[place];
        let (mut close, mut go, mut save) = (false, None, None);
        let bar = egui::Frame::new().fill(BACK).inner_margin(Margin::symmetric(18, 12));
        egui::Panel::top("viewer top").show_separator_line(false).frame(bar).show(ui, |ui| {
            let m = &self.rows[i].msg;
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(if m.from_me { "You" } else { &m.sender_name }).font(bold(15.0)).color(Color32::WHITE));
                    let (date, time) = crate::local(m.ts);
                    ui.label(RichText::new(format!("{}, {time}", crate::day_label(date))).size(12.5).color(Color32::from_gray(185)));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    close = icon_button(ui, icons::X, "Close", true).clicked();
                    let together = album(&self.rows, i);
                    if together.len() > 1 && ui.button(format!("Save all {}", together.len())).clicked() {
                        save = Some(together);
                    }
                    if ui.button("Save as").clicked() {
                        save = Some(i..i + 1);
                    }
                });
            });
        });
        let caption = self.rows[i].media.as_ref().map(|m| m.caption.clone()).unwrap_or_default();
        let video = self.player.is_some();
        if video || !caption.is_empty() {
            egui::Panel::bottom("viewer bottom").show_separator_line(false).frame(bar).show(ui, |ui| {
                if !caption.is_empty() {
                    ui.vertical_centered(|ui| ui.add(egui::Label::new(RichText::new(&caption).color(Color32::WHITE)).wrap()));
                }
                if video {
                    self.controls(ui);
                }
            });
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BACK)).show(ui, |ui| {
            let room = ui.max_rect().shrink2(vec2(70.0, 6.0));
            let back = ui.interact(ui.max_rect(), ui.scope_id().with("back"), Sense::click());
            if let Some((_, player)) = &mut self.player {
                let error = player.error();
                match player.picture() {
                    Some(picture) => show(ui, picture, room),
                    None if error.is_none() => {
                        drop(ui.put(Rect::from_center_size(room.center(), Vec2::splat(32.0)), egui::Spinner::new().color(Color32::WHITE)))
                    }
                    None => {}
                }
                if let Some(e) = error {
                    ui.painter().text(room.center(), Align2::CENTER_CENTER, e, FontId::proportional(15.0), Color32::WHITE);
                } else if back.clicked() {
                    player.toggle();
                }
            } else if let Some(media) = &self.rows[i].media {
                let path = self.wa.media_path(media);
                // The small one fills in until the sharp one is ready.
                if let Some(picture) = self.textures.large(&path).or_else(|| self.textures.file(&path)) {
                    show(ui, &picture, room);
                }
            }
            let middle = room.center().y;
            for (x, step, icon, label) in [(35.0, -1, icons::CARET_LEFT, "Previous"), (ui.max_rect().width() - 35.0, 1, icons::CARET_RIGHT, "Next")] {
                let Some(next) = place.checked_add_signed(step).filter(|n| *n < shown.len()) else { continue };
                let rect = Rect::from_center_size(pos2(ui.max_rect().left() + x, middle), Vec2::splat(38.0));
                let clicked = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)), |ui| {
                        icon_button(ui, icon, label, true).clicked()
                    })
                    .inner;
                let key = if step < 0 { Key::ArrowLeft } else { Key::ArrowRight };
                if clicked || ui.input(|i| i.key_pressed(key)) {
                    go = Some(shown[next]);
                }
            }
            if ui.memory(|m| m.focused().is_none())
                && ui.input(|i| i.key_pressed(Key::Space))
                && let Some((_, player)) = &mut self.player
            {
                player.toggle();
            }
        });
        if let Some(range) = save {
            self.save(range.map(|i| self.rows[i].msg.id.clone()).collect());
        }
        if let Some(next) = go {
            let id = self.rows[next].msg.id.clone();
            self.view(ui.ctx(), &id);
        } else if close || self.dialog.is_none() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            self.close_viewer();
        }
    }

    /// Play, position and length of the open video.
    fn controls(&mut self, ui: &mut egui::Ui) {
        let Some((_, player)) = &mut self.player else { return };
        let mut look = None;
        ui.horizontal(|ui| {
            let (icon, label) = if player.playing() { (icons::PAUSE, "Pause") } else { (icons::PLAY, "Play") };
            if round_button(ui, RichText::new(icon).size(18.0).color(c().on_fill), c().fill, label, true).clicked() {
                player.toggle();
            }
            // Half a second was added for the rounding of the length in the message.
            let end = player.source.end - 0.5;
            let mut at = self.scrub.as_ref().map_or(player.at(), |s| s.at).min(end);
            ui.label(RichText::new(clock(at)).color(Color32::WHITE));
            ui.spacing_mut().slider_width = ui.available_width() - 60.0;
            let slider = ui.add(egui::Slider::new(&mut at, 0.0..=end).show_value(false).trailing_fill(true));
            slider.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, "Position in the video"));
            if slider.changed() || slider.drag_stopped() {
                look = Some((at, !slider.dragged()));
            }
            ui.label(RichText::new(clock(end)).color(Color32::WHITE));
        });
        if let Some((at, done)) = look {
            self.scrub(at, done);
        }
    }

    /// The files about to be sent, one of them large, in place of the messages.
    pub fn send_preview(&mut self, ui: &mut egui::Ui, jid: &str) {
        let Some(files) = self.attached.get_mut(jid).filter(|f| !f.is_empty()) else { return };
        self.shown = self.shown.min(files.len() - 1);
        let mut look = None;
        let (mut remove, mut clear, mut add) = (None, false, false);
        let part = |top: i8, bottom: i8| egui::Frame::new().inner_margin(Margin { left: 16, right: 16, top, bottom });
        egui::Panel::top("preview top").show_separator_line(false).frame(part(14, 10)).show(ui, |ui| {
            ui.horizontal(|ui| {
                clear = icon_button(ui, icons::X, "Send nothing", true).clicked();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // Laid out from the right, so SD comes first on screen.
                    tabs(ui, &mut self.hd, &[(true, "HD"), (false, "SD")]);
                    let note = if self.hd { "Best quality, larger files" } else { "Smaller files, sent faster" };
                    ui.label(RichText::new(note).size(12.5).color(c().muted));
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let name = files[self.shown].name();
                        ui.add(egui::Label::new(RichText::new(name).font(bold(15.0))).truncate());
                    });
                });
            });
        });
        egui::Panel::bottom("preview strip").show_separator_line(false).frame(part(10, 14)).show(ui, |ui| {
            egui::ScrollArea::horizontal().show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (i, file) in files.iter().enumerate() {
                        let (rect, response) = ui.allocate_exact_size(Vec2::splat(58.0), Sense::click());
                        let name = file.name();
                        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, i == self.shown, &name));
                        ui.painter().rect_filled(rect, 8.0, c().raised);
                        if let Some(texture) = self.textures.file(&file.path) {
                            cover(ui, &texture, rect, 8.0);
                        }
                        if i == self.shown || response.has_focus() {
                            ui.painter().rect_stroke(rect, 8.0, Stroke::new(2.5, c().accent), StrokeKind::Outside);
                        }
                        let corner = Rect::from_center_size(rect.right_top() + vec2(-10.0, 10.0), Vec2::splat(20.0));
                        let cross = ui.interact(corner, response.id.with("remove"), Sense::click()).on_hover_text("Remove");
                        cross.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Remove {name}")));
                        ui.painter().circle_filled(corner.center(), 9.0, Color32::from_black_alpha(if cross.hovered() { 230 } else { 170 }));
                        ui.painter().text(corner.center(), Align2::CENTER_CENTER, icons::X, FontId::proportional(11.0), Color32::WHITE);
                        if cross.clicked() {
                            remove = Some(i);
                        } else if response.clicked() {
                            self.shown = i;
                        }
                    }
                    add = icon_button(ui, icons::PLUS, "Add more", true).clicked();
                });
            });
        });
        let file = &mut files[self.shown];
        let key = format!("preview {}", file.path.display());
        let info = file.info.as_ref().map(Info::get);
        // The length of a video decides everything below it.
        let length = match &info {
            Some(Some(Ok(probe))) => probe.seconds.filter(|s| *s > 0.0).map(|s| (s, probe.hdr)),
            _ => None,
        };
        if let Some((length, hdr)) = length {
            let mut trim = file.trim.unwrap_or([0.0, length]);
            if self.player.as_ref().is_none_or(|(open, _)| *open != key) {
                let source = Source { path: file.path.clone(), video: true, hdr, start: trim[0], end: trim[1] };
                self.player = Some((key.clone(), Player::open(ui.ctx(), source, trim[0], true)));
                self.scrub = None;
            }
            if let Some((_, player)) = &mut self.player {
                egui::Panel::bottom("trim").show_separator_line(false).frame(part(8, 0)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (icon, label) = if player.playing() { (icons::PAUSE, "Pause") } else { (icons::PLAY, "Play") };
                        if icon_button(ui, icon, label, true).clicked() {
                            player.toggle();
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(format!("{} of {}", clock((trim[1] - trim[0]).round()), clock(length.round()))).size(12.5).color(c().muted));
                            let at = self.scrub.as_ref().map_or(player.at(), |s| s.at);
                            look = trim_bar(ui, &mut trim, length, at);
                        });
                    });
                });
                (player.source.start, player.source.end) = (trim[0], trim[1]);
            }
            file.trim = (trim != [0.0, length]).then_some(trim);
        } else {
            self.player = None;
        }
        egui::CentralPanel::default().frame(part(0, 0)).show(ui, |ui| {
            let room = ui.max_rect();
            let picture = match &mut self.player {
                Some((_, player)) => player.picture().cloned(),
                None if info.is_none() => self.textures.large(&file.path),
                None => None,
            };
            let problem = match (&self.player, &info) {
                (Some((_, player)), _) => player.error(),
                (_, Some(Some(Err(e)))) => Some(e.clone()),
                _ => None,
            };
            if let Some(e) = problem {
                ui.painter().text(room.center(), Align2::CENTER_CENTER, e, FontId::proportional(14.5), c().error);
            } else if let Some(picture) = picture.or_else(|| self.textures.file(&file.path)) {
                show(ui, &picture, room);
            } else {
                ui.put(Rect::from_center_size(room.center(), Vec2::splat(32.0)), egui::Spinner::new());
            }
        });
        if let Some(i) = remove {
            files.remove(i);
            self.player = None;
        } else if clear {
            files.clear();
            self.player = None;
        }
        if add {
            self.pick_files(ui.ctx(), jid);
        }
        if let Some((at, done)) = look {
            self.scrub(at, done);
        }
    }

    /// Takes files dropped on the window. Shows where they will go while they hover over it.
    pub fn drop_files(&mut self, ui: &mut egui::Ui) {
        let (hovering, dropped) = ui.input(|i| (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.iter().map(|f| f.path().to_owned()).collect::<Vec<_>>()));
        let Some(open) = self.target() else { return };
        if !dropped.is_empty() {
            self.close_viewer();
            self.attach(ui.ctx(), &open, dropped);
        }
        if hovering {
            let rect = ui.max_rect().shrink(24.0);
            let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            painter.rect_filled(ui.max_rect(), 0.0, c().bg.gamma_multiply(0.92));
            painter.rect_stroke(rect, 16.0, Stroke::new(2.0, c().accent), StrokeKind::Inside);
            let name = self.chats.iter().find(|chat| chat.jid == open).map_or("this chat", |chat| &chat.name);
            let text = if self.posting.is_some() {
                "Drop photos and videos to share them as a status".into()
            } else {
                format!("Drop photos and videos to send them to {name}")
            };
            painter.text(rect.center(), Align2::CENTER_CENTER, text, bold(18.0), c().text);
        }
    }

    /// Pictures and files pasted with Ctrl+V. Text goes to the text box by itself.
    pub fn paste_files(&mut self, ctx: &egui::Context) {
        let keys = &mut self.paste_keys;
        let (pictures, files) = ctx.input(|i| {
            let picture = |e: &egui::Event| if let egui::Event::PasteImage(picture) = e { Some(picture.clone()) } else { None };
            (i.events.iter().filter_map(picture).collect::<Vec<_>>(), keys.files_wanted(&i.events))
        });
        let Some(open) = self.target() else { return };
        let mut paths = vec![];
        for picture in pictures {
            match media::save_pasted(&picture, &self.wa.media_dir()) {
                Ok(path) => paths.push(path),
                Err(e) => self.error = Some(format!("Could not paste the picture: {e}")),
            }
        }
        if files {
            // An error means that no files were copied.
            paths.extend(arboard::Clipboard::new().and_then(|mut c| c.get().file_list()).unwrap_or_default());
        }
        if !paths.is_empty() {
            self.close_viewer();
            self.attach(ctx, &open, paths);
        }
    }

    pub fn attach(&mut self, ctx: &egui::Context, chat: &str, paths: Vec<PathBuf>) {
        let count = paths.len();
        let files: Vec<_> = paths.into_iter().filter_map(|path| Attachment::new(path, ctx)).collect();
        if files.len() < count {
            self.error = Some("Only photos and videos can be sent for now.".into());
        }
        if !files.is_empty() {
            let list = self.attached.entry(chat.to_owned()).or_default();
            self.shown = list.len();
            list.extend(files);
        }
        self.focus_composer = true;
    }

    pub fn pick_files(&self, ctx: &egui::Context, chat: &str) {
        let (answer, chat, ctx) = (self.picked.0.clone(), chat.to_owned(), ctx.clone());
        std::thread::spawn(move || {
            let all: Vec<&str> = media::IMAGES.iter().chain(media::VIDEOS).copied().collect();
            let dialog = rfd::FileDialog::new().set_title("Send photos and videos").add_filter("Photos and videos", &all).add_filter("All files", &["*"]);
            if let Some(files) = dialog.pick_files() {
                let _ = answer.send((chat, files));
                ctx.request_repaint();
            }
        });
    }

    /// Asks where to, then copies the photos and videos of these messages there.
    pub fn save(&self, ids: Vec<String>) {
        let mut items = vec![];
        for row in self.rows.iter().filter(|r| ids.contains(&r.msg.id)) {
            let Some(media) = &row.media else { continue };
            let ext = media.file.rsplit('.').next().unwrap_or("bin").to_owned();
            let (date, _) = crate::local(row.msg.ts);
            let time = crate::local_time(row.msg.ts, "%H.%M.%S");
            items.push((row.msg.clone(), format!("MessageRS {date} {time}"), ext));
        }
        let wa = self.wa.clone();
        // The dialog blocks its thread until it is answered.
        std::thread::spawn(move || {
            if let [(msg, stem, ext)] = items.as_slice() {
                if let Some(to) = rfd::FileDialog::new().set_title("Save as").set_file_name(format!("{stem}.{ext}")).add_filter(ext, &[ext]).save_file() {
                    wa.save_as(vec![(msg.clone(), to)]);
                }
            } else if let Some(folder) = rfd::FileDialog::new().set_title("Save all to").pick_folder() {
                let mut taken = std::collections::HashSet::new();
                let named = items.into_iter().map(|(msg, stem, ext)| {
                    let name = free_name(&stem, &ext, |name| taken.contains(name) || folder.join(name).exists());
                    taken.insert(name.clone());
                    (msg, folder.join(name))
                });
                wa.save_as(named.collect());
            }
        });
    }

    /// A line about something that just happened, at the bottom of the window for a few seconds.
    pub fn notice(&mut self, ui: &egui::Ui) {
        if let Some(text) = self.wa.take_notice() {
            self.notice = Some((text, std::time::Instant::now()));
        }
        let Some((text, since)) = &self.notice else { return };
        let left = std::time::Duration::from_secs(6).saturating_sub(since.elapsed());
        if left.is_zero() {
            self.notice = None;
            return;
        }
        ui.ctx().request_repaint_after(left);
        let area = egui::Area::new(egui::Id::unique("notice")).order(egui::Order::Foreground).anchor(Align2::CENTER_BOTTOM, vec2(0.0, -96.0));
        area.show(ui.ctx(), |ui| card().inner_margin(Margin::symmetric(18, 12)).show(ui, |ui| ui.add(egui::Label::new(text).wrap())));
    }
}

/// The first of "name.ext", "name (2).ext" and so on that is not taken.
fn free_name(stem: &str, ext: &str, taken: impl Fn(&str) -> bool) -> String {
    (1..).map(|n| if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") }).find(|name| !taken(name)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_v_is_noticed_only_when_nothing_was_pasted() {
        use egui::{Event, Modifiers};
        let v = |pressed, modifiers| Event::Key { key: Key::V, physical_key: None, pressed, repeat: false, modifiers };
        let (ctrl, none) = (Modifiers::CTRL | Modifiers::COMMAND, Modifiers::NONE);
        let wanted = |events: &[Event]| PasteKeys::default().files_wanted(events);
        assert!(wanted(&[Event::ModifiersChanged(ctrl), v(false, ctrl)]));
        assert!(wanted(&[Event::ModifiersChanged(ctrl), Event::ModifiersChanged(none), v(false, none)]), "Ctrl let go first");
        assert!(!wanted(&[v(true, none), v(false, none)]), "the letter");
        assert!(!wanted(&[Event::ModifiersChanged(ctrl), Event::Paste("hi".into()), v(false, ctrl)]), "text");
        assert!(!wanted(&[Event::ModifiersChanged(ctrl), Event::Copy, Event::ModifiersChanged(none), v(false, none)]), "Windows+V after a copy");
        let lost = [Event::Paste("hi".into()), Event::ModifiersChanged(none), Event::ModifiersChanged(ctrl), v(false, ctrl)];
        assert!(wanted(&lost), "the last release went to another window");
        let mut keys = PasteKeys::default();
        assert!(keys.files_wanted(&[Event::ModifiersChanged(ctrl), v(false, ctrl)]) && keys.files_wanted(&[v(false, ctrl)]), "twice with Ctrl held");
    }

    #[test]
    fn saving_never_replaces_a_file() {
        assert_eq!(free_name("a", "jpg", |_| false), "a.jpg");
        assert_eq!(free_name("a", "jpg", |name| ["a.jpg", "a (2).jpg"].contains(&name)), "a (3).jpg");
    }

    #[test]
    fn pictures_fit_their_room() {
        let room = Rect::from_min_size(pos2(10.0, 10.0), vec2(400.0, 300.0));
        assert_eq!(fit(vec2(4000.0, 1000.0), room).size(), vec2(400.0, 100.0));
        assert_eq!(fit(vec2(50.0, 50.0), room).size(), vec2(100.0, 100.0));
        assert_eq!(fit(vec2(300.0, 900.0), room).center(), room.center());
    }
}
