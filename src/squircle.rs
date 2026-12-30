//! Gives every rounded rectangle corners that ease into the sides, instead of quarter circles.
use eframe::egui::{self, Color32, CornerRadius, Mesh, Pos2, Rect, Shape, Stroke, emath::GuiRounding, epaint};
use epaint::{PathShape, PathStroke, RectShape, tessellator::Path};
use std::f32::consts::{FRAC_PI_2, LN_2};

pub struct Squircles;

impl egui::Plugin for Squircles {
    fn debug_name(&self) -> &'static str {
        "squircles"
    }

    fn output_hook(&mut self, _: &egui::Context, output: &mut egui::FullOutput) {
        let scale = output.pixels_per_point;
        for clipped in &mut output.shapes {
            reshape(&mut clipped.shape, clipped.clip_rect, scale);
        }
    }
}

fn reshape(shape: &mut Shape, clip: Rect, scale: f32) {
    match shape {
        Shape::Vec(shapes) => shapes.iter_mut().for_each(|shape| reshape(shape, clip, scale)),
        // Shadows stay: their blur hides the difference.
        Shape::Rect(r) if r.corner_radius != CornerRadius::ZERO && r.blur_width == 0.0 && r.angle == 0.0 && r.visual_bounding_rect().intersects(clip) => {
            if let Some(new) = squircle(r, scale) {
                *shape = new;
            }
        }
        _ => {}
    }
}

fn squircle(r: &RectShape, scale: f32) -> Option<Shape> {
    let (mut rect, stroke) = (r.rect, r.stroke);
    let radius = |r: u8| f32::from(r).min(rect.size().min_elem() / 2.0);
    let radii = [r.corner_radius.se, r.corner_radius.sw, r.corner_radius.nw, r.corner_radius.ne].map(radius);
    let smallest = radii.into_iter().filter(|r| *r > 0.0).fold(f32::INFINITY, f32::min);
    // Too small to see, or bent more tightly than its own line is wide.
    if !(2.0..f32::INFINITY).contains(&smallest) || smallest <= stroke.width {
        return None;
    }
    if r.round_to_pixels.unwrap_or(true) {
        rect = rect.round_to_pixels(scale);
    }
    let points = outline(rect, radii);
    let Some(brush) = &r.brush else {
        let stroke = if stroke.is_empty() { PathStroke::NONE } else { PathStroke::from(stroke).with_kind(r.stroke_kind) };
        return Some(PathShape { points, closed: true, fill: r.fill, stroke }.into());
    };
    let (mut path, mut mesh) = (Path::default(), Mesh::with_texture(brush.fill_texture_id));
    path.add_line_loop(&points);
    let uv = |p: Pos2| brush.uv.lerp_inside((p - rect.min) / rect.size());
    path.fill_with_uv(1.0 / scale, r.fill, brush.fill_texture_id, uv, &mut mesh);
    let picture = Shape::mesh(mesh);
    if stroke == Stroke::NONE {
        return Some(picture);
    }
    let edge = PathShape { points, closed: true, fill: Color32::TRANSPARENT, stroke: PathStroke::from(stroke).with_kind(r.stroke_kind) };
    Some(Shape::Vec(vec![picture, edge.into()]))
}

/// Clockwise from the right side, with the radii in the same order: bottom right, bottom left, top left, top right.
fn outline(rect: Rect, radii: [f32; 4]) -> Vec<Pos2> {
    const STEPS: usize = 14;
    let room = rect.size().min_elem() / 2.0;
    let mut points: Vec<Pos2> = Vec::with_capacity(4 * (STEPS + 1));
    let corners = [rect.right_bottom(), rect.left_bottom(), rect.left_top(), rect.right_top()];
    for (quarter, (corner, radius)) in corners.into_iter().zip(radii).enumerate() {
        // The curve |x|^n + |y|^n = 1 over `reach`, cutting off as much of the corner as a circle would. Without room to reach further it is that circle,
        // so round buttons stay round.
        let reach = (1.84 * radius).min(room);
        let n = if radius > 0.0 { LN_2 / -(1.0 - (1.0 - std::f32::consts::FRAC_1_SQRT_2) * radius / reach).ln() } else { 2.0 };
        let inward = egui::vec2((rect.center().x - corner.x).signum(), (rect.center().y - corner.y).signum()) * reach;
        for step in 0..=if radius > 0.0 { STEPS } else { 0 } {
            let (sin, cos) = (step as f32 / STEPS as f32 * FRAC_PI_2).sin_cos();
            let [far, near] = [cos, sin].map(|v| 1.0 - v.max(0.0).powf(2.0 / n));
            // Corners alternate between starting on an upright side and on a level one.
            let (x, y) = if quarter % 2 == 0 { (far, near) } else { (near, far) };
            let point = corner + egui::vec2(inward.x * x, inward.y * y);
            // Points that coincide would leave artifacts.
            if points.last().is_none_or(|last| last.distance(point) > 0.01) {
                points.push(point);
            }
        }
    }
    if points.first().zip(points.last()).is_some_and(|(a, b)| a.distance(*b) <= 0.01) {
        points.pop();
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2};

    #[test]
    fn corners_are_cut_like_circles_but_circles_stay_circles() {
        let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(200.0, 100.0));
        let points = outline(rect, [16.0; 4]);
        for corner in [rect.right_bottom(), rect.left_bottom(), rect.left_top(), rect.right_top()] {
            let nearest = points.iter().map(|p| p.distance(corner)).fold(f32::INFINITY, f32::min);
            assert!((nearest - 16.0 * (2f32.sqrt() - 1.0)).abs() < 0.1, "{nearest}");
        }
        assert!(points.iter().all(|p| rect.expand(0.001).contains(*p)));
        // Convex and in one direction, or the fill would have holes.
        let turns = (0..points.len()).map(|i| {
            let [a, b, c] = [0, 1, 2].map(|k| points[(i + k) % points.len()]);
            (b - a).x * (c - b).y - (b - a).y * (c - b).x
        });
        assert!(turns.into_iter().all(|turn| turn > -0.001));
        let round = Rect::from_center_size(pos2(50.0, 50.0), vec2(38.0, 38.0));
        assert!(outline(round, [19.0; 4]).iter().all(|p| (p.distance(round.center()) - 19.0).abs() < 0.01));
        assert_eq!(outline(rect, [0.0; 4]).len(), 4);
    }
}
