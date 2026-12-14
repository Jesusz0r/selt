//! Compact RGBA8 framebuffer rasterizer for the offline browser engine.

use selt_shared::web_preview::WebPreviewRect;

use crate::dom::DomElement;

pub(crate) fn render_viewport(
    width: u32,
    height: u32,
    scroll_y: i32,
    url: &str,
    title: &str,
    elements: &[DomElement],
    highlighted: Option<WebPreviewRect>,
) -> Vec<u8> {
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let mut canvas = Canvas {
        buf: vec![0u8; w * h * 4],
        w,
        h,
    };

    canvas.fill_rect(0, 0, w as i32, h as i32, [15, 18, 26, 255]);
    canvas.fill_rect(0, 0, w as i32, 38, [22, 26, 36, 255]);
    canvas.fill_rect(0, 37, w as i32, 1, [42, 49, 64, 255]);

    let header_title = if title.is_empty() { url } else { title };
    canvas.draw_text(16, 13, 2, header_title, [235, 240, 248, 255]);

    for el in elements {
        if el.hidden {
            continue;
        }
        let ry = el.rect.y - scroll_y;
        if ry + el.rect.height as i32 <= 38 || ry >= h as i32 {
            continue;
        }
        let rw = el.rect.width as i32;
        let rh = el.rect.height as i32;
        let (bg, border, fg, scale) = match el.tag.as_str() {
            "h1" => (
                [20, 25, 35, 255],
                [46, 56, 74, 255],
                [244, 247, 252, 255],
                2,
            ),
            "h2" | "h3" => (
                [19, 23, 33, 255],
                [42, 50, 68, 255],
                [220, 228, 240, 255],
                2,
            ),
            "button" => (
                [44, 96, 206, 255],
                [90, 142, 245, 255],
                [250, 252, 255, 255],
                1,
            ),
            "input" | "textarea" | "select" => (
                [11, 13, 19, 255],
                [68, 78, 98, 255],
                [226, 232, 242, 255],
                1,
            ),
            "a" => (
                [22, 28, 40, 255],
                [56, 82, 128, 255],
                [125, 185, 255, 255],
                1,
            ),
            _ => (
                [20, 24, 33, 255],
                [42, 48, 62, 255],
                [202, 210, 224, 255],
                1,
            ),
        };
        canvas.fill_rect(el.rect.x, ry, rw, rh, bg);
        canvas.stroke_rect(el.rect.x, ry, rw, rh, border);

        let label = el.display_label();
        if !label.is_empty() {
            canvas.draw_text(el.rect.x + 10, ry + 10, scale, &label, fg);
        }
    }

    if let Some(rect) = highlighted {
        let ry = rect.y - scroll_y;
        let amber = [245, 158, 11, 255];
        canvas.stroke_rect(rect.x, ry, rect.width as i32, rect.height as i32, amber);
        canvas.stroke_rect(
            rect.x + 1,
            ry + 1,
            (rect.width as i32).saturating_sub(2),
            (rect.height as i32).saturating_sub(2),
            amber,
        );
    }

    canvas.buf
}

struct Canvas {
    buf: Vec<u8>,
    w: usize,
    h: usize,
}

impl Canvas {
    fn fill_rect(&mut self, x: i32, y: i32, rw: i32, rh: i32, rgba: [u8; 4]) {
        if rw <= 0 || rh <= 0 {
            return;
        }
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = (x + rw).min(self.w as i32).max(0) as usize;
        let y1 = (y + rh).min(self.h as i32).max(0) as usize;
        for py in y0..y1 {
            let row = py * self.w * 4;
            for px in x0..x1 {
                let idx = row + px * 4;
                self.buf[idx..idx + 4].copy_from_slice(&rgba);
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, rw: i32, rh: i32, rgba: [u8; 4]) {
        if rw <= 1 || rh <= 1 {
            return;
        }
        self.fill_rect(x, y, rw, 1, rgba);
        self.fill_rect(x, y + rh - 1, rw, 1, rgba);
        self.fill_rect(x, y, 1, rh, rgba);
        self.fill_rect(x + rw - 1, y, 1, rh, rgba);
    }

    fn draw_text(&mut self, x: i32, y: i32, scale: i32, text: &str, rgba: [u8; 4]) {
        let mut cx = x;
        let step = 6 * scale.max(1);
        for ch in text.chars().take(72) {
            if cx + step >= self.w as i32 - 8 {
                break;
            }
            let rows = glyph_5x7(ch.to_ascii_uppercase());
            for (ry, bits) in rows.iter().enumerate() {
                for rx in 0..5 {
                    if (bits & (1 << (4 - rx))) != 0 {
                        self.fill_rect(cx + rx * scale, y + ry as i32 * scale, scale, scale, rgba);
                    }
                }
            }
            cx += step;
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        ':' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '?' => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        ' ' => [0x00; 7],
        _ => [0x00, 0x0E, 0x0A, 0x0E, 0x0A, 0x0E, 0x00],
    }
}
