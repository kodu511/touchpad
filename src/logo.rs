//! The app's logo, a touchpad with a bar on three of its edges. The same shape
//! is in `assets/icon.svg` and `assets/icon.ico`.

use crate::canvas::{Canvas, Rect};

/// The logo is this many units wide and high.
const SIZE: f32 = 64.0;
const CORNER: f32 = 14.0;
const TILE: u32 = 0xFF_30_34_38;
const GRAY: u32 = 0xFF_A8_AF_B6;
const GREEN: u32 = 0xFF_34_E0_80;
/// The bars while the app is paused.
const PAUSED: u32 = 0xFF_70_76_7C;

/// How much of the left, bottom and right bar is there, from 0 to 1.
pub type Bars = [f32; 3];

/// The full bars in units, in the order of `Bars`.
const BARS: [(Rect, u32); 3] = [
    (bar(9.0, 12.0, 8.0, 40.0), GRAY),
    (bar(21.0, 44.0, 22.0, 8.0), GRAY),
    (bar(47.0, 12.0, 8.0, 40.0), GREEN),
];

const fn bar(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

/// Draws the logo with its upper left corner at `x` and `y`. The upright bars
/// grow from the bottom, and the flat one grows from the left.
pub fn draw(canvas: &mut Canvas, (x, y): (f32, f32), size: f32, bars: Bars) {
    let unit = size / SIZE;
    let tile = bar(x, y, size, size);
    canvas.fill(tile, CORNER * unit, TILE);
    for ((full, color), part) in BARS.into_iter().zip(bars) {
        if part <= 0.0 {
            continue;
        }
        let (w, h) = if full.h > full.w {
            (full.w, full.h * part)
        } else {
            (full.w * part, full.h)
        };
        let rect = Rect {
            x: x + full.x * unit,
            y: y + (full.y + full.h - h) * unit,
            w: w * unit,
            h: h * unit,
        };
        canvas.fill(rect, rect.w.min(rect.h) / 2.0, color);
    }
}

/// The logo as an icon. The bars start and end on whole pixels, so they stay
/// sharp at 16 pixels.
pub fn icon(size: i32, paused: bool) -> Canvas {
    let mut canvas = Canvas::new(size, size);
    let unit = size as f32 / SIZE;
    let side = size as f32;
    // GDI+ puts the middle of a pixel, not its corner, on a whole number.
    let fill = |canvas: &mut Canvas, x: f32, y: f32, w: f32, h: f32, radius: f32, color| {
        canvas.fill(bar(x - 0.5, y - 0.5, w, h), radius, color);
    };
    fill(&mut canvas, 0.0, 0.0, side, side, CORNER * unit, TILE);
    for (full, color) in BARS {
        let (left, top) = ((full.x * unit).round(), (full.y * unit).round());
        let right = ((full.x + full.w) * unit).round();
        let bottom = ((full.y + full.h) * unit).round();
        let (w, h) = (right - left, bottom - top);
        let color = if paused { PAUSED } else { color };
        fill(&mut canvas, left, top, w, h, w.min(h) / 2.0, color);
    }
    canvas
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_icon_has_sharp_bars() {
        let canvas = icon(16, false);
        let row: Vec<u32> = canvas.pixels()[8 * 16..9 * 16].to_vec();
        let green = row.iter().filter(|&&p| p == GREEN).count();
        let gray = row.iter().filter(|&&p| p == GRAY).count();
        assert_eq!((gray, green), (2, 2), "{row:08X?}");
    }

    #[test]
    fn bars_grow_from_the_bottom() {
        let mut canvas = Canvas::new(64, 64);
        draw(&mut canvas, (0.0, 0.0), 64.0, [0.5, 0.0, 0.0]);
        let at = |x: usize, y: usize| canvas.pixels()[y * 64 + x];
        assert_eq!(at(13, 45), GRAY);
        assert_eq!(at(13, 20), TILE);
        assert_eq!(at(51, 45), TILE);
    }

    /// Writes pictures of the icon to `target/preview`. `assets/icon.ico` was
    /// made from them.
    #[test]
    #[ignore = "writes files"]
    fn preview() {
        std::fs::create_dir_all("target/preview").unwrap();
        for paused in [false, true] {
            for size in [16, 20, 24, 32, 40, 48, 64, 256] {
                let name = if paused { "logo-paused" } else { "logo" };
                let pixels = icon(size, paused);
                let bytes: Vec<u8> = pixels
                    .pixels()
                    .iter()
                    .flat_map(|p| p.to_le_bytes())
                    .collect();
                std::fs::write(format!("target/preview/{name}-{size}x{size}.bgra"), bytes).unwrap();
            }
        }
    }
}
