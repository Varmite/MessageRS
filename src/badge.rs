//! The app's icon with the number of unread messages in its top right corner.
use image::{GrayImage, Rgba, RgbaImage, imageops};

const SIDE: u32 = 256;
/// One digit in `digits.png`.
const CELL: [u32; 2] = [44, 56];

pub fn icon(size: u32, unread: i64) -> RgbaImage {
    const READ: &str = "the bundled pictures are valid";
    let mut icon = image::load_from_memory(include_bytes!("../assets/icon.png")).expect(READ).to_rgba8();
    if unread > 0 {
        let digits = image::load_from_memory(include_bytes!("../assets/digits.png")).expect(READ).to_luma8();
        // More would be too small to read. The tray tells the exact number.
        dot(&mut icon, &unread.min(99).to_string(), &digits);
    }
    imageops::resize(&icon, size, size, imageops::FilterType::Lanczos3)
}

fn dot(icon: &mut RgbaImage, number: &str, digits: &GrayImage) {
    /// Large, since the tray shows all of this in 16 pixels.
    const RADIUS: f32 = 68.0;
    /// A clear ring between the dot and the icon.
    const GAP: f32 = 12.0;
    let zoom = 1.9;
    let [wide, high] = CELL.map(|side| side as f32 * zoom);
    // Digits are narrower than their cells, so they can move closer together.
    let step = wide * 0.86;
    let stretch = (number.len() - 1) as f32 * step * 0.65;
    let (right, y) = (SIDE as f32 - RADIUS, RADIUS);
    let left = right - stretch;
    let start = (left + right) / 2.0 - (wide + (number.len() - 1) as f32 * step) / 2.0;
    for (px, py, pixel) in icon.enumerate_pixels_mut() {
        let (x, top) = (px as f32 + 0.5, py as f32 + 0.5);
        let away = (x - x.clamp(left, right)).hypot(top - y);
        pixel.0[3] = (f32::from(pixel.0[3]) * (away - RADIUS - GAP).clamp(0.0, 1.0)) as u8;
        let cover = (RADIUS - away + 0.5).clamp(0.0, 1.0);
        if cover == 0.0 {
            continue;
        }
        let ink = number.bytes().enumerate().map(|(i, digit)| {
            let (dx, dy) = ((x - start - i as f32 * step) / zoom, (top - y + high / 2.0) / zoom);
            let inside = (0.0..CELL[0] as f32).contains(&dx) && (0.0..CELL[1] as f32).contains(&dy);
            if inside { digits.get_pixel(u32::from(digit - b'0') * CELL[0] + dx as u32, dy as u32).0[0] } else { 0 }
        });
        let ink = f32::from(ink.max().unwrap_or(0)) / 255.0;
        let [r, g, b] = [226.0, 52.0, 58.0].map(|c: f32| (c + (255.0 - c) * ink) as u8);
        *pixel = Rgba([r, g, b, (cover * 255.0) as u8]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dot_is_there_only_with_unread_messages() {
        let red = |unread| icon(128, unread).pixels().filter(|p| p.0[0] > 180 && p.0[1] < 90 && p.0[3] > 200).count();
        assert_eq!(red(0), 0);
        assert!(red(1) > 1500 && red(12) > 1500 && red(5000) == red(99));
        let one = icon(256, 1);
        assert!(one.get_pixel(188, 10).0[0] > 200 && one.get_pixel(30, 128) == icon(256, 0).get_pixel(30, 128), "top right, with the rest untouched");
    }
}
