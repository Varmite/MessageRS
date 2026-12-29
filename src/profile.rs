//! Everything to know about a person or a group.
use crate::theme::c;
use crate::wa::{Error, Status, Wa};
use crate::{App, avatar, bold, icons, round_button, store, tone_button};
use eframe::egui::{self, Align, Align2, FontId, Layout, RichText, Sense, Vec2, pos2, vec2};
use std::path::PathBuf;
use std::sync::Arc;
use whatsapp_rust::Jid;

#[derive(Clone, Default)]
pub struct Profile {
    pub loading: bool,
    failed: bool,
    /// What there is to read, with its name.
    facts: Vec<(&'static str, String)>,
    members: Vec<Member>,
}

#[derive(Clone)]
struct Member {
    jid: String,
    name: String,
    admin: bool,
}

/// What to do after the page.
pub enum Act {
    Chat(String),
    Person(String),
    Call(String, bool),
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
            profile.members.push(Member { jid, name, admin: person.is_admin() });
        }
        profile.members.sort_by_cached_key(|m| (m.name != "You", !m.admin, m.name.to_lowercase()));
        Ok(profile)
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
        egui::ScrollArea::vertical().max_height(high).auto_shrink([false, true]).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(136.0), Sense::hover());
                avatar(ui, rect.center(), 68.0, &title, jid, self.full_photo(jid));
                ui.add_space(10.0);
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
                    if self.member(ui, member) {
                        act = Some(Act::Person(member.jid.clone()));
                    }
                }
            }
        });
        ui.add_space(16.0);
        let close = ui.vertical_centered(|ui| ui.add(egui::Button::new("Close").min_size(vec2(ui.available_width(), 38.0))).clicked()).inner;
        (close, act)
    }

    fn member(&self, ui: &mut egui::Ui, member: &Member) -> bool {
        let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::click());
        // A group can have a thousand members, each with a photo to load.
        if !ui.is_rect_visible(rect) {
            return false;
        }
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &member.name));
        if response.hovered() || response.has_focus() {
            ui.painter().rect_filled(rect, 10.0, c().raised);
        }
        avatar(ui, pos2(rect.left() + 26.0, rect.center().y), 17.0, &member.name, &member.jid, self.photo(&member.jid));
        let mut right = rect.right() - 12.0;
        if member.admin {
            right = ui.painter().text(pos2(right, rect.center().y), Align2::RIGHT_CENTER, "Admin", FontId::proportional(12.0), c().accent).left() - 10.0;
        }
        let name = egui::Rect::from_min_max(pos2(rect.left() + 54.0, rect.top()), pos2(right, rect.bottom()));
        let mut place = ui.new_child(egui::UiBuilder::new().max_rect(name).layout(Layout::left_to_right(Align::Center)));
        place.add(egui::Label::new(&member.name).truncate().selectable(false));
        response.clicked()
    }
}
