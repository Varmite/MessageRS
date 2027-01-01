//! Everything to know about a person or a group.
use crate::theme::c;
use crate::viewer::{BACK, show};
use crate::wa::{Error, Status, Wa, save_whole};
use crate::{App, avatar, bold, icon_button, icons, media, round_button, store, tone_button};
use eframe::egui::{self, Align, Align2, Color32, FontId, Key, Layout, Margin, RichText, Sense, Stroke, Vec2, pos2, vec2};
use std::path::PathBuf;
use std::sync::Arc;
use whatsapp_rust::{GroupDescription, GroupSubject, Jid, PreviousDescription, PushNameOutcome, TextStatusExpiry};

#[derive(Clone, Default)]
pub struct Profile {
    pub loading: bool,
    failed: bool,
    /// What there is to read, with its name.
    facts: Vec<(&'static str, String)>,
    pub members: Vec<Member>,
    /// The About of a person, or the description of a group.
    about: String,
    /// Whether this account may change the group.
    open: bool,
}

/// What is typed while a profile is being changed.
pub struct Edit {
    name: String,
    about: String,
    /// What both were before.
    before: (String, String),
}

#[derive(Clone)]
pub struct Member {
    pub jid: String,
    pub name: String,
    admin: bool,
}

/// What to do after the page.
pub enum Act {
    Chat(String),
    Person(String),
    /// The profile photo over the whole window.
    Photo(String),
    Call(String, bool),
}

/// A name without the characters that Windows does not allow in files.
fn file_name(name: &str) -> String {
    let name: String = name.chars().map(|ch| if ch.is_control() || r#"<>:"/\|?*"#.contains(ch) { '_' } else { ch }).take(80).collect();
    let name = name.trim_matches([' ', '.']);
    if name.is_empty() { "Profile photo".into() } else { name.to_owned() }
}

impl Wa {
    /// This account's own id.
    pub fn own(&self) -> Option<String> {
        Some(self.client()?.pn()?.to_non_ad_string())
    }

    pub fn profile(&self, jid: &str) -> Profile {
        self.profiles.lock().unwrap().get(jid).cloned().unwrap_or_default()
    }

    /// Asks the server, while what is known already stays on screen.
    pub fn load_profile(self: &Arc<Self>, jid: &str) {
        let mut profiles = self.profiles.lock().unwrap();
        let profile = profiles.entry(jid.to_owned()).or_default();
        if std::mem::replace(&mut profile.loading, true) {
            return;
        }
        let (this, jid) = (self.clone(), jid.to_owned());
        self.rt.spawn(async move {
            let (photo, found) = tokio::join!(this.load_full_photo(&jid), this.find_profile(&jid));
            if let Err(e) = photo {
                eprintln!("could not load a full profile photo: {e}");
            }
            let mut profiles = this.profiles.lock().unwrap();
            match found {
                Ok(profile) => drop(profiles.insert(jid, profile)),
                Err(e) => {
                    eprintln!("could not load a profile: {e}");
                    let profile = profiles.entry(jid).or_default();
                    (profile.loading, profile.failed) = (false, true);
                }
            }
            this.ctx.request_repaint();
        });
    }

    async fn find_profile(&self, id: &str) -> Result<Profile, Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("not connected")?;
        let jid: Jid = id.parse()?;
        let mut profile = Profile::default();
        let mut fact = |name, text: Option<String>| profile.facts.extend(text.filter(|t| !t.trim().is_empty()).map(|t| (name, t)));
        if !store::is_group(id) {
            let info = client.contacts().get_user_info(std::slice::from_ref(&jid)).await?.into_values().next().ok_or("nobody has this number")?;
            profile.about = info.status.clone().unwrap_or_default();
            fact("About", info.status);
            fact("Username", info.username.map(|name| format!("@{name}")));
            if info.is_business
                && let Some(business) = client.get_business_profile(&jid).await?
            {
                fact("Business", Some(business.categories.into_iter().map(|c| c.name).collect::<Vec<_>>().join(", ")));
                fact("Description", Some(business.description));
                fact("Address", business.address);
                fact("Email", business.email);
                fact("Website", Some(business.website.join("\n")));
            }
            return Ok(profile);
        }
        let group = client.groups().fetch_metadata(&jid).await?;
        profile.about = group.description.clone().unwrap_or_default();
        fact("Description", group.description);
        fact("Created", group.creation_time.map(|at| crate::local_time(at as i64, "%e %B %Y")));
        self.store.write(|tx| {
            let pairs = group.participants.iter().filter_map(|p| Some((p.lid.as_ref().unwrap_or(&p.jid), p.phone_number.as_ref()?)));
            pairs.into_iter().try_for_each(|(lid, pn)| tx.link(&lid.to_non_ad_string(), &pn.to_non_ad_string()))
        })?;
        let own = self.own();
        for person in &group.participants {
            let jid = self.store.canonical(&person.jid.to_non_ad_string())?;
            let name = if own.as_ref() == Some(&jid) { "You".into() } else { self.store.name(&jid)? };
            profile.open |= name == "You" && (person.is_admin() || !group.is_locked);
            profile.members.push(Member { jid, name, admin: person.is_admin() });
        }
        profile.members.sort_by_cached_key(|m| (m.name != "You", !m.admin, m.name.to_lowercase()));
        Ok(profile)
    }

    /// Changes this account's own profile, the name a contact is saved under, or a group.
    fn save_profile(self: &Arc<Self>, jid: &str, edit: &Edit) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        let (name, about) = (edit.name.trim().to_owned(), edit.about.trim().to_owned());
        if name.is_empty() {
            return Err("The name cannot be empty.".into());
        }
        let (new_name, new_about) = (name != edit.before.0, about != edit.before.1);
        let (this, id, target, own) = (self.clone(), jid.to_owned(), jid.parse::<Jid>()?, self.own().as_deref() == Some(jid));
        self.rt.spawn(async move {
            let done = async {
                if store::is_group(&id) {
                    if new_name {
                        client.groups().set_subject(&target, GroupSubject::new(name.as_str())?).await?;
                        this.store.write(|tx| tx.group_name(&id, &name))?;
                    }
                    if new_about {
                        let text = if about.is_empty() { None } else { Some(GroupDescription::new(about.as_str())?) };
                        client.groups().set_description(&target, text, PreviousDescription::Resolve).await?;
                    }
                } else if own {
                    if new_name && let PushNameOutcome::SyncPending { source } = client.profile().set_push_name(&name).await? {
                        return Err(source.into());
                    }
                    if new_about && about.is_empty() {
                        client.profile().clear_text_status().await?;
                    } else if new_about {
                        client.profile().set_text_status(&about, None, TextStatusExpiry::Never).await?;
                    }
                } else if new_name {
                    let first = name.split_whitespace().next().map(str::to_owned);
                    client.chat_actions().save_contact(&target, Some(name.clone()), first, true).await?;
                    this.store.write(|tx| tx.saved_name(&id, &name))?;
                }
                Ok::<_, Error>(())
            };
            match done.await {
                Ok(()) => this.say("Saved".into()),
                Err(e) => this.say(format!("Could not save this: {e}")),
            }
            this.changed();
            this.load_profile(&id);
        });
        Ok(())
    }

    /// Changes this account's photo or a group's, or removes it.
    fn set_photo(self: &Arc<Self>, jid: &str, picture: Option<PathBuf>) {
        let (this, id) = (self.clone(), jid.to_owned());
        self.rt.spawn(async move {
            let done = async {
                let client = this.client().filter(|_| this.status() == Status::Online).ok_or("Not connected yet")?;
                let bytes = match picture {
                    Some(path) => Some(tokio::task::spawn_blocking(move || media::profile_photo(&path)).await??),
                    None => None,
                };
                let group = store::is_group(&id).then(|| id.parse::<Jid>()).transpose()?;
                match (&bytes, group) {
                    (Some(bytes), Some(group)) => drop(client.groups().set_profile_picture(&group, bytes.clone()).await?),
                    (Some(bytes), None) => drop(client.profile().set_profile_picture(bytes.clone()).await?),
                    (None, Some(group)) => drop(client.groups().remove_profile_picture(&group).await?),
                    (None, None) => drop(client.profile().remove_profile_picture().await?),
                }
                for path in [this.avatar_path(&id), this.full_photo_path(&id)] {
                    match &bytes {
                        Some(bytes) => save_whole(&path, bytes)?,
                        None => drop(std::fs::remove_file(&path)),
                    }
                    this.files.lock().unwrap().remove(&path);
                    this.new_avatars.lock().unwrap().push(path);
                }
                Ok::<_, Error>(())
            };
            this.say(match done.await {
                Ok(()) => "The photo was changed".into(),
                Err(e) => format!("Could not change the photo: {e}"),
            });
        });
    }

    /// The best photo of a profile that is on this computer.
    fn best_photo(self: &Arc<Self>, jid: &str) -> Option<PathBuf> {
        Some(self.full_photo_path(jid)).filter(|path| self.has(path)).or_else(|| self.avatar(jid))
    }

    /// Asks where to, then saves a profile photo there as a JPG.
    fn save_photo(self: &Arc<Self>, jid: &str, name: &str) {
        let Some(from) = self.best_photo(jid) else { return self.say("There is no photo to save.".into()) };
        let (this, name) = (self.clone(), file_name(name));
        // The dialog blocks its thread until it is answered.
        std::thread::spawn(move || {
            let dialog =
                rfd::FileDialog::new().set_title("Save profile photo").set_file_name(format!("{name}.jpg")).add_filter("JPG picture", &["jpg", "jpeg"]);
            let Some(to) = dialog.save_file() else { return };
            let done = std::fs::read(&from).map_err(Error::from).and_then(media::as_jpeg).and_then(|bytes| Ok(std::fs::write(&to, bytes)?));
            this.say(match done {
                Ok(()) => format!("Saved to {}", to.parent().unwrap_or(&to).display()),
                Err(e) => format!("Could not save the photo: {e}"),
            });
        });
    }

    pub fn set_muted(self: &Arc<Self>, chat: &str, muted: bool) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        let jid: Jid = self.store.wire(chat)?.parse()?;
        self.store.mute(chat, if muted { i64::MAX } else { 0 })?;
        let (this, chat) = (self.clone(), chat.to_owned());
        self.rt.spawn(async move {
            let actions = client.chat_actions();
            let result = if muted { actions.mute_chat(&jid).await } else { actions.unmute_chat(&jid).await };
            if let Err(e) = result {
                eprintln!("could not change the mute: {e}");
                let _ = this.store.mute(&chat, if muted { 0 } else { i64::MAX });
                this.say("Could not change notifications for this chat. Try again later.".into());
            }
        });
        Ok(())
    }
}

impl App {
    pub fn view_profile(&mut self, jid: &str) {
        let jid = self.store.canonical(jid).unwrap_or_else(|_| jid.to_owned());
        self.wa.load_profile(&jid);
        self.muted = self.store.muted(&jid).unwrap_or(false);
        self.profile_edit = None;
        self.dialog = Some(crate::actions::Dialog::Profile(jid));
    }

    /// The largest photo there is.
    fn full_photo(&self, jid: &str) -> Option<egui::TextureHandle> {
        let full: PathBuf = self.wa.full_photo_path(jid);
        let full = if self.wa.has(&full) { self.textures.file(&full) } else { None };
        full.or_else(|| self.photo(jid))
    }

    /// Returns whether to close it, and what to do next.
    pub fn profile_page(&mut self, ui: &mut egui::Ui, jid: &str) -> (bool, Option<Act>) {
        ui.set_width(360.0);
        let profile = self.wa.profile(jid);
        let own = self.wa.own().as_deref() == Some(jid);
        let group = store::is_group(jid);
        let title = if own { self.wa.own_name() } else { self.store.title(jid).unwrap_or_else(|_| store::fallback_name(jid)) };
        let mut act = None;
        // Leaves room for the button below and the edges of the window.
        let high = (ui.ctx().content_rect().height() - 170.0).max(200.0);
        // The page must be able to outgrow the size it had before.
        egui::ScrollArea::vertical().max_height(high).min_scrolled_height(high).auto_shrink([false, true]).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                let photo = self.full_photo(jid);
                let (rect, response) = ui.allocate_exact_size(Vec2::splat(136.0), if photo.is_some() { Sense::click() } else { Sense::hover() });
                if photo.is_some() {
                    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "View photo"));
                    if response.clone().on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("View photo").clicked() {
                        act = Some(Act::Photo(jid.to_owned()));
                    }
                }
                avatar(ui, rect.center(), 68.0, &title, jid, photo);
                if response.has_focus() {
                    ui.painter().circle_stroke(rect.center(), 70.0, Stroke::new(2.0, c().accent));
                }
                ui.add_space(10.0);
                if self.profile_edit.is_some() {
                    return;
                }
                ui.add(egui::Label::new(RichText::new(&title).font(bold(20.0))).wrap());
                let number = store::fallback_name(jid);
                let note = match profile.members.len() {
                    0 if group => "Group".into(),
                    1 => "Group, 1 member".into(),
                    n if group => format!("Group, {n} members"),
                    _ => number,
                };
                if note != title {
                    ui.label(RichText::new(note).color(c().muted));
                }
            });
            if self.profile_edit.is_some() {
                self.edit_profile(ui, jid, own, group);
                return;
            }
            // Someone without a known number cannot be saved as a contact.
            if own || if group { profile.open } else { jid.ends_with("@s.whatsapp.net") } {
                ui.add_space(12.0);
                let label = if own || group { "Edit" } else { "Edit name" };
                let button = egui::Button::new(format!("{}   {label}", icons::PENCIL_SIMPLE)).corner_radius(17);
                // What is there to change has to be known first.
                let known = !profile.loading && !profile.failed || !own && !group;
                if ui.vertical_centered(|ui| ui.add_enabled(known, button.min_size(vec2(0.0, 34.0))).clicked()).inner {
                    let name = if title == store::fallback_name(jid) { String::new() } else { title.clone() };
                    self.profile_edit = Some(Edit { name: name.clone(), about: profile.about.clone(), before: (name, profile.about.clone()) });
                }
            }
            if !own {
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.add_space((ui.available_width() - 4.0 * 38.0 - 3.0 * 12.0) / 2.0);
                    let plain = |icon: &str| RichText::new(icon).size(18.0);
                    if round_button(ui, plain(icons::CHAT_CIRCLE), c().raised, "Message", true).clicked() {
                        act = Some(Act::Chat(jid.to_owned()));
                    }
                    let ready = self.wa.status() == Status::Online && self.wa.call().is_none();
                    for (icon, label, video) in [(icons::PHONE, "Voice call", false), (icons::VIDEO_CAMERA, "Video call", true)] {
                        if round_button(ui, plain(icon), c().raised, label, ready).clicked() {
                            act = Some(Act::Call(jid.to_owned(), video));
                        }
                    }
                    let (icon, label) = if self.muted { (icons::BELL_SLASH, "Turn notifications on") } else { (icons::BELL, "Turn notifications off") };
                    if tone_button(ui, icon, label, self.wa.status() == Status::Online, self.muted).clicked() {
                        match self.wa.set_muted(jid, !self.muted) {
                            Ok(()) => self.muted = !self.muted,
                            Err(e) => self.error = Some(e.to_string()),
                        }
                    }
                });
            }
            for (name, text) in &profile.facts {
                ui.add_space(14.0);
                ui.label(RichText::new(*name).size(12.5).color(c().muted));
                ui.add(egui::Label::new(text).wrap());
            }
            if profile.loading {
                ui.add_space(14.0);
                ui.vertical_centered(|ui| ui.spinner());
            } else if profile.failed {
                ui.add_space(14.0);
                ui.label(RichText::new("The rest could not be loaded. Check your connection and open this again.").size(13.0).color(c().error));
            }
            if !profile.members.is_empty() {
                ui.add_space(16.0);
                ui.label(RichText::new("Members").font(bold(14.0)));
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                for member in &profile.members {
                    if self.person_row(ui, &member.jid, &member.name, member.admin, String::new) {
                        act = Some(Act::Person(member.jid.clone()));
                    }
                }
            }
        });
        if self.profile_edit.is_some() {
            return (false, act);
        }
        ui.add_space(16.0);
        let close = ui.vertical_centered(|ui| ui.add(egui::Button::new("Close").min_size(vec2(ui.available_width(), 38.0))).clicked()).inner;
        (close, act)
    }

    /// The boxes and buttons that change a profile.
    fn edit_profile(&mut self, ui: &mut egui::Ui, jid: &str, own: bool, group: bool) {
        let Some(edit) = &mut self.profile_edit else { return };
        let (mut save, mut cancel) = (false, false);
        let half = vec2((ui.available_width() - 10.0) / 2.0, 38.0);
        ui.spacing_mut().item_spacing.x = 10.0;
        if own || group {
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new("Change photo").min_size(half)).clicked() {
                    let (wa, id) = (self.wa.clone(), jid.to_owned());
                    std::thread::spawn(move || {
                        let dialog = rfd::FileDialog::new().set_title("Choose a photo").add_filter("Photos", media::IMAGES);
                        if let Some(path) = dialog.pick_file() {
                            wa.set_photo(&id, Some(path));
                        }
                    });
                }
                if ui.add_enabled(self.wa.best_photo(jid).is_some(), egui::Button::new("Remove photo").min_size(half)).clicked() {
                    self.wa.set_photo(jid, None);
                }
            });
            ui.add_space(4.0);
            ui.label(RichText::new("The middle of the photo is used.").size(12.5).color(c().muted));
        }
        let mut field = |ui: &mut egui::Ui, name: &str, text: &mut String, most: usize, tall: bool| {
            ui.add_space(14.0);
            let label = ui.label(RichText::new(name).size(12.5).color(c().muted));
            let edit = if tall { egui::TextEdit::multiline(text).desired_rows(3) } else { egui::TextEdit::singleline(text) };
            let edit = ui.add(edit.char_limit(most).margin(Margin::symmetric(14, 10)).desired_width(f32::INFINITY)).labelled_by(label.id);
            save |= !tall && edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        };
        // The limits are WhatsApp's.
        field(ui, if group { "Group name" } else { "Name" }, &mut edit.name, if own { 25 } else { 100 }, false);
        if own || group {
            let (name, most) = if group { ("Description", 2048) } else { ("About", 139) };
            field(ui, name, &mut edit.about, most, true);
        } else {
            ui.add_space(6.0);
            ui.label(RichText::new("Only you see this name. It is saved to the contacts on your phone, too.").size(12.5).color(c().muted));
        }
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            cancel = ui.add(egui::Button::new("Cancel").min_size(half)).clicked();
            save |= ui.add(egui::Button::new(RichText::new("Save").color(c().on_fill)).fill(c().fill).min_size(half)).clicked();
        });
        if save {
            match self.wa.save_profile(jid, edit) {
                Ok(()) => cancel = true,
                Err(e) => self.wa.say(e.to_string()),
            }
        }
        if cancel {
            self.profile_edit = None;
        }
    }

    /// A profile photo over the whole window, with who it shows.
    pub fn profile_photo_page(&mut self, ui: &mut egui::Ui, jid: &str) {
        let own = self.wa.own().as_deref() == Some(jid);
        let title = if own { self.wa.own_name() } else { self.store.title(jid).unwrap_or_else(|_| store::fallback_name(jid)) };
        let mut close = false;
        let bar = egui::Frame::new().fill(BACK).inner_margin(Margin::symmetric(18, 12));
        egui::Panel::top("photo top").show_separator_line(false).frame(bar).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(&title).font(bold(15.0)).color(Color32::WHITE));
                    let note = store::fallback_name(jid);
                    if note != title {
                        ui.label(RichText::new(note).size(12.5).color(Color32::from_gray(185)));
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    close = icon_button(ui, icons::X, "Close", true).clicked();
                    if ui.button("Save as JPG").clicked() {
                        self.wa.save_photo(jid, &title);
                    }
                });
            });
        });
        let about = self.wa.profile(jid).about;
        if !about.is_empty() {
            egui::Panel::bottom("photo bottom").show_separator_line(false).frame(bar).show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(110.0).show(ui, |ui| {
                    ui.vertical_centered(|ui| ui.add(egui::Label::new(RichText::new(about).color(Color32::WHITE)).wrap()));
                });
            });
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BACK)).show(ui, |ui| {
            let path = self.wa.best_photo(jid);
            if let Some(picture) = path.and_then(|path| self.textures.large(&path).or_else(|| self.textures.file(&path))) {
                show(ui, &picture, ui.max_rect().shrink(12.0));
            }
        });
        if close || ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            self.photo_page = None;
            self.textures.forget(|key| key.starts_with("large "));
            self.view_profile(jid);
        }
    }

    /// One person in a list, with a `note` below the name. Returns whether they were clicked.
    pub fn person_row(&self, ui: &mut egui::Ui, jid: &str, name: &str, admin: bool, note: impl FnOnce() -> String) -> bool {
        let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::click());
        // A group can have a thousand members, each with a photo to load.
        if !ui.is_rect_visible(rect) {
            return false;
        }
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
        if response.hovered() || response.has_focus() {
            ui.painter().rect_filled(rect, 10.0, c().raised);
        }
        avatar(ui, pos2(rect.left() + 26.0, rect.center().y), 17.0, name, jid, self.photo(jid));
        let mut right = rect.right() - 12.0;
        if admin {
            right = ui.painter().text(pos2(right, rect.center().y), Align2::RIGHT_CENTER, "Admin", FontId::proportional(12.0), c().accent).left() - 10.0;
        }
        let note = note();
        let middle = if note.is_empty() { rect.bottom() } else { rect.center().y + 5.0 };
        let mut line = |text: RichText, top: f32, bottom: f32| {
            let place = egui::Rect::from_min_max(pos2(rect.left() + 54.0, top), pos2(right, bottom));
            let mut place = ui.new_child(egui::UiBuilder::new().max_rect(place).layout(Layout::left_to_right(Align::Center)));
            place.add(egui::Label::new(text).truncate().selectable(false));
        };
        line(RichText::new(name), rect.top(), middle);
        if !note.is_empty() {
            line(RichText::new(note).size(12.5).color(c().muted), middle - 5.0, rect.bottom() - 2.0);
        }
        response.clicked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_file_names_that_windows_takes() {
        assert_eq!(file_name("Ana / Bo: \"hi\"?"), "Ana _ Bo_ _hi__");
        assert_eq!(file_name(" ... "), "Profile photo");
        assert_eq!(file_name("Zoë 🏔"), "Zoë 🏔");
    }
}
