//! The card above the chat while a call rings, runs or has just ended.
use crate::call::{self, Call, Person, Phase};
use crate::theme::c;
use crate::{App, GAP, avatar, bold, card, cover, icon_button, icons, round_button, tone_button};
use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, Margin, RichText, Sense, TextureHandle, TextureOptions, Vec2, pos2, vec2};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Ends a call. Dark enough for a white icon.
const HANG_UP: Color32 = Color32::from_rgb(205, 52, 64);

/// Without a new picture for this long, someone in a group call has their camera off.
const STALE: Duration = Duration::from_secs(3);

/// A picture, the quarter turns that set it upright, and when it came.
type Picture = (TextureHandle, u8, Instant);

/// The newest picture from each side, kept until the next one replaces it.
#[derive(Default)]
pub struct Stage {
    peers: HashMap<String, Picture>,
    own: Option<TextureHandle>,
}

impl App {
    pub fn call_card(&mut self, ui: &mut egui::Ui, call: &Call) {
        let (peers, own) = self.wa.call_pictures();
        for (who, (picture, turns)) in peers {
            let texture = ui.ctx().load_texture("peer", picture, TextureOptions::LINEAR);
            self.stage.peers.insert(who, (texture, turns, Instant::now()));
        }
        if let Some(picture) = own {
            self.stage.own = Some(ui.ctx().load_texture("own", picture, TextureOptions::LINEAR));
        }
        // Their camera going off must not leave the last picture standing.
        if call.group {
            self.stage.peers.retain(|_, (_, _, at)| at.elapsed() < STALE);
        } else if !call.peer_camera {
            self.stage.peers.clear();
        }
        if !call.camera {
            self.stage.own = None;
        }
        let height = (ui.available_height() * 0.45).max(180.0);
        let frame = card().outer_margin(Margin { left: 0, right: GAP, top: GAP, bottom: 0 }).inner_margin(Margin::symmetric(16, 12));
        egui::Panel::top("call").show_separator_line(false).frame(frame).show(ui, |ui| {
            let talking = matches!(call.phase, Phase::Active(_));
            if talking && (call.video && call.group || !call.group && (call.peer_camera || call.camera)) {
                self.stage(ui, height, call);
                ui.add_space(12.0);
            }
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                avatar(ui, rect.center(), 21.0, &call.name, &call.chat, self.photo(&call.chat));
                ui.add_space(6.0);
                // The buttons come first, so that a long name gives way to them.
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    self.call_buttons(ui, call, talking);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add(egui::Label::new(RichText::new(&call.name).font(bold(16.0)).color(c().text)).truncate());
                            let (text, color) = status(call);
                            ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).truncate());
                        });
                    });
                });
            });
        });
        if matches!(call.phase, Phase::Active(_)) {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }

    fn call_buttons(&self, ui: &mut egui::Ui, call: &Call, talking: bool) {
        let light = |icon: &str| RichText::new(icon).size(18.0).color(Color32::WHITE);
        if call.phase == Phase::Ended {
            return;
        }
        if call.phase == Phase::Incoming {
            if round_button(ui, light(icons::PHONE_DISCONNECT), HANG_UP, "Decline", true).clicked() {
                self.wa.hang_up();
            }
            let icon = if call.video { icons::VIDEO_CAMERA } else { icons::PHONE };
            if round_button(ui, RichText::new(icon).size(18.0).color(c().on_fill), c().fill, "Answer", true).clicked() {
                self.wa.answer();
            }
            return;
        }
        if round_button(ui, light(icons::PHONE_DISCONNECT), HANG_UP, "Hang up", true).clicked() {
            self.wa.hang_up();
        }
        let fixed = call.group && !call.video;
        let (icon, label) = match (call.camera, call.asked) {
            _ if fixed => (icons::VIDEO_CAMERA_SLASH, "A group voice call cannot switch to video"),
            (true, _) => (icons::VIDEO_CAMERA, "Turn off camera"),
            (_, true) => (icons::VIDEO_CAMERA, "Accept video"),
            _ if !call.video => (icons::VIDEO_CAMERA, "Switch to video"),
            _ => (icons::VIDEO_CAMERA_SLASH, "Turn on camera"),
        };
        if tone_button(ui, icon, label, talking && !fixed, call.asked).clicked() {
            self.wa.toggle_camera();
        }
        let (icon, label) = if call.muted { (icons::MICROPHONE_SLASH, "Unmute") } else { (icons::MICROPHONE, "Mute") };
        if tone_button(ui, icon, label, true, call.muted).clicked() {
            self.wa.toggle_mute();
        }
    }

    fn stage(&self, ui: &mut egui::Ui, height: f32, call: &Call) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        ui.painter().rect_filled(rect, 12.0, c().field);
        if !call.group {
            let peer = self.stage.peers.values().next();
            self.portrait(ui, rect, peer, &call.name, &call.chat);
        } else if call.people.is_empty() {
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, "Waiting for others", FontId::proportional(15.0), c().muted);
        }
        if call.group && !call.people.is_empty() {
            // This side comes last, in a tile of its own.
            let own = self.stage.own.as_ref();
            let tiles = tiles(rect.shrink(6.0), call.people.len() + usize::from(own.is_some()));
            for (person, tile) in call.people.iter().zip(&tiles) {
                self.person(ui, *tile, person);
            }
            if let (Some(own), Some(tile)) = (own, tiles.last()) {
                cover(ui, own, *tile, 10.0);
            }
            return;
        }
        if let Some(own) = &self.stage.own {
            let size = vec2(176.0, 99.0);
            let corner = egui::Rect::from_min_size(pos2(rect.right() - size.x - 12.0, rect.bottom() - size.y - 12.0), size);
            ui.painter().rect_filled(corner.expand(2.0), 10.0, c().raised);
            cover(ui, own, corner, 9.0);
        }
    }

    fn person(&self, ui: &mut egui::Ui, tile: egui::Rect, person: &Person) {
        ui.painter().rect_filled(tile, 10.0, c().raised);
        self.portrait(ui, tile, self.stage.peers.get(&person.id), &person.name, &person.chat);
        let icon = if person.muted { format!("{} ", icons::MICROPHONE_SLASH) } else { String::new() };
        let mut label = egui::text::LayoutJob::simple_singleline(format!("{icon}{}", person.name), FontId::proportional(12.0), Color32::WHITE);
        label.wrap = egui::text::TextWrapping::truncate_at_width((tile.width() - 28.0).max(20.0));
        let label = ui.painter().layout_job(label);
        let pill = egui::Rect::from_min_size(tile.left_bottom() + vec2(6.0, -10.0 - label.size().y), label.size() + vec2(14.0, 4.0));
        ui.painter().rect_filled(pill, pill.height() / 2.0, Color32::from_black_alpha(170));
        ui.painter().galley(pill.min + vec2(7.0, 2.0), label, Color32::WHITE);
        let heard = if person.muted { "microphone off" } else { "microphone on" };
        let response = ui.interact(tile, ui.scope_id().with(&person.id), Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, format!("{}, {heard}", person.name)));
    }

    /// The person's video, or their photo while the camera is off.
    fn portrait(&self, ui: &egui::Ui, rect: egui::Rect, video: Option<&Picture>, name: &str, chat: &str) {
        let Some((picture, turns, _)) = video else {
            let radius = (rect.height() * 0.28).min(44.0);
            return avatar(ui, rect.center(), radius, name, chat, self.photo(chat));
        };
        let size = picture.resolution_vec2();
        let size = if turns % 2 == 1 { vec2(size.y, size.x) } else { size };
        let shown = egui::Rect::from_center_size(rect.center(), size * (rect.width() / size.x).min(rect.height() / size.y));
        let mut mesh = egui::Mesh::with_texture(picture.id());
        let corners = [shown.left_top(), shown.right_top(), shown.right_bottom(), shown.left_bottom()];
        for (pos, uv) in corners.into_iter().zip(call::turned(*turns)) {
            mesh.vertices.push(egui::epaint::Vertex { pos, uv, color: Color32::WHITE });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        ui.painter().add(mesh);
    }
}

/// Splits `rect` into equal tiles, in the arrangement that makes 16:9 video largest. A last row with room to spare is centered.
pub fn tiles(rect: egui::Rect, count: usize) -> Vec<egui::Rect> {
    const SPACE: f32 = 6.0;
    let size = |columns: usize| {
        let rows = count.div_ceil(columns);
        (rect.size() + Vec2::splat(SPACE)) / vec2(columns as f32, rows as f32) - Vec2::splat(SPACE)
    };
    let picture = |columns: &usize| (size(*columns).x / 16.0).min(size(*columns).y / 9.0);
    let Some(columns) = (1..=count).max_by(|a, b| picture(a).total_cmp(&picture(b))) else { return vec![] };
    let size = size(columns);
    let place = |i: usize| {
        let (row, column) = (i / columns, i % columns);
        let missing = columns - (count - row * columns).min(columns);
        let step = size + Vec2::splat(SPACE);
        egui::Rect::from_min_size(rect.min + vec2(step.x * (column as f32 + missing as f32 / 2.0), step.y * row as f32), size)
    };
    (0..count).map(place).collect()
}

/// "Ana", "Ana and Bo", "Ana, Bo and 3 others".
pub fn names(people: &[Person]) -> String {
    match people {
        [] => "Waiting for others".into(),
        [a] => a.name.clone(),
        [a, b] => format!("{} and {}", a.name, b.name),
        [a, b, c] => format!("{}, {} and {}", a.name, b.name, c.name),
        [a, b, rest @ ..] => format!("{}, {} and {} others", a.name, b.name, rest.len()),
    }
}

fn status(call: &Call) -> (String, Color32) {
    let kind = if call.video { "video" } else { "voice" };
    let text = match (&call.note, call.phase) {
        (Some(note), Phase::Ended) => return (note.clone(), c().text),
        (_, Phase::Incoming) => match &call.caller {
            Some(caller) => format!("{caller} started a group {kind} call"),
            None => format!("Incoming {kind} call"),
        },
        (None, Phase::Calling) => "Calling…".into(),
        (None, Phase::Connecting) => "Connecting…".into(),
        (note, Phase::Active(since)) => {
            let mut parts = vec![call::clock(since)];
            if call.group {
                parts.push(names(&call.people));
            }
            if call.asked {
                parts.push("wants to add video".into());
            }
            if call.peer_muted && !call.group {
                parts.push("microphone off".into());
            }
            parts.extend(note.clone());
            parts.join("  ·  ")
        }
        (Some(note), _) => return (note.clone(), c().error),
        (None, Phase::Ended) => "Call ended".into(),
    };
    (text, c().muted)
}

/// The header's buttons for starting a call.
pub fn call_buttons(ui: &mut egui::Ui, group: bool, ready: bool) -> Option<bool> {
    let label = |one: &'static str, all: &'static str| if group { all } else { one };
    let mut start = None;
    if icon_button(ui, icons::VIDEO_CAMERA, label("Video call", "Video call with the whole group"), ready).clicked() {
        start = Some(true);
    }
    if icon_button(ui, icons::PHONE, label("Voice call", "Voice call with the whole group"), ready).clicked() {
        start = Some(false);
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_fill_the_stage_without_overlap() {
        let stage = egui::Rect::from_min_size(pos2(10.0, 20.0), vec2(700.0, 330.0));
        assert!(tiles(stage, 0).is_empty());
        for count in 1..=32 {
            let all = tiles(stage, count);
            assert_eq!(all.len(), count);
            for (i, tile) in all.iter().enumerate() {
                assert!(stage.expand(0.1).contains_rect(*tile), "{count}: {tile:?}");
                assert!(tile.width() > 60.0 && tile.height() > 40.0, "{count}: {tile:?}");
                assert!(all[..i].iter().all(|other| !other.shrink(0.1).intersects(tile.shrink(0.1))));
            }
        }
        // Two people sit side by side on a wide stage; three leave the last one centered or in a row.
        assert_eq!(tiles(stage, 2)[0].top(), tiles(stage, 2)[1].top());
    }

    #[test]
    fn long_guest_lists_are_shortened() {
        let people: Vec<Person> =
            ["Ana", "Bo", "Cy", "Di"].iter().map(|n| Person { id: String::new(), chat: String::new(), name: n.to_string(), muted: false }).collect();
        assert_eq!([0, 1, 2, 3, 4].map(|n| names(&people[..n])), ["Waiting for others", "Ana", "Ana and Bo", "Ana, Bo and Cy", "Ana, Bo and 2 others"]);
    }
}
