//! Vector-painted pairing QR code for sharp output at any zoom.

use egui::{Color32, Rect, Ui, pos2, vec2};

/// QR quiet-zone width in modules.
const QUIET: usize = 4;

pub struct Qr {
    width: usize,
    dark: Vec<bool>,
}

impl Qr {
    pub fn encode(text: &str) -> Option<Self> {
        let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
        let width = code.width();
        let dark = code
            .to_colors()
            .into_iter()
            .map(|color| color == qrcode::Color::Dark)
            .collect();
        Some(Self { width, dark })
    }

    /// Paints the largest centered code that fits `rect`, including a white quiet zone.
    pub fn paint(&self, ui: &Ui, rect: Rect, dark: Color32, light: Color32) {
        let total = self.width + 2 * QUIET;
        // Use whole device pixels per module to avoid seams.
        let ppp = ui.ctx().pixels_per_point();
        let module = ((rect.width().min(rect.height()) / total as f32) * ppp).floor() / ppp;
        if module <= 0.0 {
            return;
        }
        let side = module * total as f32;
        let origin = rect.center() - vec2(side, side) / 2.0;
        let painter = ui.painter();
        painter.rect_filled(Rect::from_min_size(origin, vec2(side, side)), 4.0, light);
        let content = origin + vec2(module, module) * QUIET as f32;
        for y in 0..self.width {
            let mut x = 0;
            while x < self.width {
                if !self.dark[y * self.width + x] {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < self.width && self.dark[y * self.width + x] {
                    x += 1;
                }
                let min = content + vec2(start as f32 * module, y as f32 * module);
                let max = pos2(min.x + (x - start) as f32 * module, min.y + module);
                painter.rect_filled(Rect::from_min_max(min, max), 0.0, dark);
            }
        }
    }

    /// Renders the QR code as a compact, crisp standalone SVG string.
    pub fn to_svg(&self) -> String {
        let total = self.width + 2 * QUIET;
        let mut out = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {total} {total}\" shape-rendering=\"crispEdges\"><rect width=\"{total}\" height=\"{total}\" fill=\"#fff\"/><path fill=\"#000\" d=\""
        );
        for y in 0..self.width {
            let mut x = 0;
            while x < self.width {
                if !self.dark[y * self.width + x] {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < self.width && self.dark[y * self.width + x] {
                    x += 1;
                }
                let px = start + QUIET;
                let py = y + QUIET;
                let w = x - start;
                out.push_str(&format!("M{px} {py}h{w}v1h-{w}z"));
            }
        }
        out.push_str("\"/></svg>");
        out
    }

    /// Renders the QR code using compact Unicode half-blocks scannable in any terminal.
    pub fn to_ascii(&self) -> String {
        let quiet = 2usize;
        let total = self.width + 2 * quiet;
        let is_dark = |x: usize, y: usize| -> bool {
            if x < quiet || y < quiet || x >= quiet + self.width || y >= quiet + self.width {
                false
            } else {
                self.dark[(y - quiet) * self.width + (x - quiet)]
            }
        };
        let mut lines = Vec::new();
        let mut y = 0;
        while y < total {
            let mut line = String::with_capacity(total);
            for x in 0..total {
                let top = is_dark(x, y);
                let bot = if y + 1 < total { is_dark(x, y + 1) } else { false };
                // Invert for dark terminals or use standard black-on-white blocks:
                // White background = '█', black module = ' ' (works best on dark terminals).
                let ch = match (top, bot) {
                    (true, true) => ' ',
                    (true, false) => '▄',
                    (false, true) => '▀',
                    (false, false) => '█',
                };
                line.push(ch);
            }
            lines.push(line);
            y += 2;
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_a_linking_string() {
        let qr = Qr::encode("2@abcdefghijklmnopqrstuvwxyz,ABCDEFGHIJKLMNOPQRSTUVWXYZ,0123456789,=")
            .expect("encodes");
        assert!(qr.width >= 21);
        assert_eq!(qr.dark.len(), qr.width * qr.width);
        // The finder-pattern corner is always dark.
        assert!(qr.dark[0]);
    }
}
