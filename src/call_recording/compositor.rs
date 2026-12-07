use std::collections::BTreeMap;

pub const CANVAS_W: u32 = 1280;
pub const CANVAS_H: u32 = 720;
pub const PIP_MAX_W: u32 = 280;
pub const PIP_MAX_H: u32 = 210;
pub const PIP_MARGIN: u32 = 16;

const GROUP_GAP: u32 = 6;
const PIP_BORDER_PX: u32 = 2;
const BG_BGRA: [u8; 4] = [0x12, 0x12, 0x12, 0xFF];
const PIP_BORDER_BGRA: [u8; 4] = [0x3A, 0x3A, 0x3A, 0xFF];

#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RectU32 {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Centers a `(src_w, src_h)` frame proportionally inside `(dst_x, dst_y, dst_w, dst_h)`
/// without stretching. Returns a zero-size rect if `src_w`, `src_h`, `dst_w`, or `dst_h` is 0.
pub fn aspect_fit(
    src_w: u32,
    src_h: u32,
    dst_x: u32,
    dst_y: u32,
    dst_w: u32,
    dst_h: u32,
) -> RectU32 {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return RectU32 {
            x: dst_x,
            y: dst_y,
            w: 0,
            h: 0,
        };
    }

    let sw = src_w as u64;
    let sh = src_h as u64;
    let dw = dst_w as u64;
    let dh = dst_h as u64;

    let (w, h) = if sw * dh >= dw * sh {
        let fitted_h = ((dw * sh) / sw).max(1).min(dh) as u32;
        (dst_w, fitted_h)
    } else {
        let fitted_w = ((dh * sw) / sh).max(1).min(dw) as u32;
        (fitted_w, dst_h)
    };

    RectU32 {
        x: dst_x + (dst_w - w) / 2,
        y: dst_y + (dst_h - h) / 2,
        w,
        h,
    }
}

/// Computes the bottom-right Picture-in-Picture rectangle for the local camera,
/// preserving aspect ratio inside `(PIP_MAX_W, PIP_MAX_H)` with `PIP_MARGIN`.
pub fn pip_rect(src_w: u32, src_h: u32, canvas_w: u32, canvas_h: u32) -> RectU32 {
    let max_w = PIP_MAX_W.min(canvas_w);
    let max_h = PIP_MAX_H.min(canvas_h);
    let fit = aspect_fit(src_w, src_h, 0, 0, max_w, max_h);
    if fit.w == 0 || fit.h == 0 {
        return RectU32 {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        };
    }

    RectU32 {
        x: canvas_w.saturating_sub(PIP_MARGIN).saturating_sub(fit.w),
        y: canvas_h.saturating_sub(PIP_MARGIN).saturating_sub(fit.h),
        w: fit.w,
        h: fit.h,
    }
}

/// Computes a clean grid of tile rectangles (`1x1`, `1x2`, `2x2`, `2x3`, `3x3`, ...)
/// with a `6px` dark gap between tiles.
pub fn group_grid_rects(count: usize, canvas_w: u32, canvas_h: u32) -> Vec<RectU32> {
    if count == 0 || canvas_w == 0 || canvas_h == 0 {
        return Vec::new();
    }

    let (cols, rows): (u32, u32) = match count {
        1 => (1, 1),
        2 => (2, 1),
        3..=4 => (2, 2),
        5..=6 => (3, 2),
        7..=9 => (3, 3),
        n => {
            let c = (n as f64).sqrt().ceil() as u32;
            let r = (n as u32).div_ceil(c);
            (c, r)
        }
    };

    let total_gap_x = cols.saturating_sub(1) * GROUP_GAP;
    let total_gap_y = rows.saturating_sub(1) * GROUP_GAP;
    let tile_w = canvas_w.saturating_sub(total_gap_x) / cols;
    let tile_h = canvas_h.saturating_sub(total_gap_y) / rows;

    let mut rects = Vec::with_capacity(count);
    for i in 0..count {
        let idx = i as u32;
        let col = idx % cols;
        let row = idx / cols;
        rects.push(RectU32 {
            x: col * (tile_w + GROUP_GAP),
            y: row * (tile_h + GROUP_GAP),
            w: tile_w,
            h: tile_h,
        });
    }
    rects
}

pub struct FrameCompositor {
    bgra: Vec<u8>,
    dirty: bool,
    remote: Option<RgbaFrame>,
    group_frames: BTreeMap<String, RgbaFrame>,
    local: Option<RgbaFrame>,
}

impl Default for FrameCompositor {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCompositor {
    pub fn new() -> Self {
        Self {
            bgra: vec![0u8; (CANVAS_W * CANVAS_H * 4) as usize],
            dirty: true,
            remote: None,
            group_frames: BTreeMap::new(),
            local: None,
        }
    }

    pub fn set_remote(&mut self, frame: Option<RgbaFrame>) {
        self.remote = frame;
        self.dirty = true;
    }

    pub fn set_group_frame(&mut self, id: String, frame: RgbaFrame) {
        self.group_frames.insert(id, frame);
        self.dirty = true;
    }

    pub fn remove_group_participant(&mut self, id: &str) {
        if self.group_frames.remove(id).is_some() {
            self.dirty = true;
        }
    }

    pub fn set_local(&mut self, frame: Option<RgbaFrame>) {
        self.local = frame;
        self.dirty = true;
    }

    pub fn render_bgra(&mut self) -> &[u8] {
        if !self.dirty {
            return &self.bgra;
        }

        for px in self.bgra.as_chunks_mut::<4>().0 {
            *px = BG_BGRA;
        }

        if !self.group_frames.is_empty() {
            let rects = group_grid_rects(self.group_frames.len(), CANVAS_W, CANVAS_H);
            for (frame, tile) in self.group_frames.values().zip(rects.iter()) {
                let dst = aspect_fit(frame.width, frame.height, tile.x, tile.y, tile.w, tile.h);
                blit_rgba_to_bgra(frame, &mut self.bgra, CANVAS_W, CANVAS_H, dst);
            }
        } else if let Some(remote) = &self.remote {
            let dst = aspect_fit(remote.width, remote.height, 0, 0, CANVAS_W, CANVAS_H);
            blit_rgba_to_bgra(remote, &mut self.bgra, CANVAS_W, CANVAS_H, dst);
        }

        if let Some(local) = &self.local {
            let pip = pip_rect(local.width, local.height, CANVAS_W, CANVAS_H);
            if pip.w > 0 && pip.h > 0 {
                draw_rect_border(
                    &mut self.bgra,
                    CANVAS_W,
                    CANVAS_H,
                    pip,
                    PIP_BORDER_PX,
                    PIP_BORDER_BGRA,
                );
                blit_rgba_to_bgra(local, &mut self.bgra, CANVAS_W, CANVAS_H, pip);
            }
        }

        self.dirty = false;
        &self.bgra
    }

    /// Converts a packed BGRA buffer (`w * h * 4` bytes) to planar I420 (YUV420p)
    /// using BT.601 studio-range coefficients for `openh264`.
    pub fn bgra_to_i420(bgra: &[u8], w: u32, h: u32, out_yuv: &mut Vec<u8>) {
        let width = w as usize;
        let height = h as usize;
        let y_len = width * height;
        let uv_w = width / 2;
        let uv_h = height / 2;
        let uv_len = uv_w * uv_h;
        out_yuv.resize(y_len + uv_len * 2, 0);

        if bgra.len() < y_len * 4 || width == 0 || height == 0 {
            return;
        }

        let (y_plane, uv_planes) = out_yuv.split_at_mut(y_len);
        let (u_plane, v_plane) = uv_planes.split_at_mut(uv_len);

        for row in 0..height {
            let src_row = &bgra[row * width * 4..(row + 1) * width * 4];
            let y_row = &mut y_plane[row * width..(row + 1) * width];
            for col in 0..width {
                let p = &src_row[col * 4..col * 4 + 4];
                let b = p[0] as i32;
                let g = p[1] as i32;
                let r = p[2] as i32;
                let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
                y_row[col] = y.clamp(0, 255) as u8;
            }
        }

        let row_stride = width * 4;
        for uv_row in 0..uv_h {
            let r0 = uv_row * 2 * row_stride;
            let r1 = r0 + row_stride;
            for uv_col in 0..uv_w {
                let c0 = uv_col * 8;
                let p00 = &bgra[r0 + c0..r0 + c0 + 4];
                let p01 = &bgra[r0 + c0 + 4..r0 + c0 + 8];
                let p10 = &bgra[r1 + c0..r1 + c0 + 4];
                let p11 = &bgra[r1 + c0 + 4..r1 + c0 + 8];

                let b = (p00[0] as i32 + p01[0] as i32 + p10[0] as i32 + p11[0] as i32 + 2) >> 2;
                let g = (p00[1] as i32 + p01[1] as i32 + p10[1] as i32 + p11[1] as i32 + 2) >> 2;
                let r = (p00[2] as i32 + p01[2] as i32 + p10[2] as i32 + p11[2] as i32 + 2) >> 2;

                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;

                let idx = uv_row * uv_w + uv_col;
                u_plane[idx] = u.clamp(0, 255) as u8;
                v_plane[idx] = v.clamp(0, 255) as u8;
            }
        }
    }
}

fn blit_rgba_to_bgra(
    src: &RgbaFrame,
    canvas: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    dst: RectU32,
) {
    if src.width == 0 || src.height == 0 || dst.w == 0 || dst.h == 0 {
        return;
    }
    let expected_src = (src.width as usize) * (src.height as usize) * 4;
    if src.rgba.len() < expected_src {
        return;
    }

    let max_x = (dst.x + dst.w).min(canvas_w);
    let max_y = (dst.y + dst.h).min(canvas_h);
    if max_x <= dst.x || max_y <= dst.y {
        return;
    }

    let draw_w = max_x - dst.x;
    let draw_h = max_y - dst.y;
    let x_step = ((src.width as u64) << 16) / (dst.w as u64);
    let y_step = ((src.height as u64) << 16) / (dst.h as u64);
    let src_stride = (src.width as usize) * 4;
    let dst_stride = (canvas_w as usize) * 4;

    for dy in 0..draw_h {
        let sy = (((dy as u64) * y_step) >> 16).min((src.height - 1) as u64) as usize;
        let src_row = &src.rgba[sy * src_stride..(sy + 1) * src_stride];
        let dst_offset = ((dst.y + dy) as usize) * dst_stride + (dst.x as usize) * 4;
        let dst_row = &mut canvas[dst_offset..dst_offset + (draw_w as usize) * 4];

        for dx in 0..draw_w {
            let sx = (((dx as u64) * x_step) >> 16).min((src.width - 1) as u64) as usize;
            let sp = &src_row[sx * 4..sx * 4 + 4];
            let dp = &mut dst_row[(dx as usize) * 4..(dx as usize) * 4 + 4];
            dp[0] = sp[2];
            dp[1] = sp[1];
            dp[2] = sp[0];
            dp[3] = 0xFF;
        }
    }
}

fn draw_rect_border(
    canvas: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    inner: RectU32,
    border: u32,
    color_bgra: [u8; 4],
) {
    let bx0 = inner.x.saturating_sub(border);
    let by0 = inner.y.saturating_sub(border);
    let bx1 = (inner.x + inner.w + border).min(canvas_w);
    let by1 = (inner.y + inner.h + border).min(canvas_h);
    let ix1 = (inner.x + inner.w).min(canvas_w);
    let iy1 = (inner.y + inner.h).min(canvas_h);
    let stride = (canvas_w as usize) * 4;

    for y in by0..by1 {
        let row = &mut canvas[(y as usize) * stride..((y + 1) as usize) * stride];
        if y < inner.y || y >= iy1 {
            for x in bx0..bx1 {
                let off = (x as usize) * 4;
                row[off..off + 4].copy_from_slice(&color_bgra);
            }
        } else {
            for x in bx0..inner.x {
                let off = (x as usize) * 4;
                row[off..off + 4].copy_from_slice(&color_bgra);
            }
            for x in ix1..bx1 {
                let off = (x as usize) * 4;
                row[off..off + 4].copy_from_slice(&color_bgra);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects_overlap(a: RectU32, b: RectU32) -> bool {
        a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
    }

    fn solid_frame(w: u32, h: u32, r: u8, g: u8, b: u8) -> RgbaFrame {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
        RgbaFrame {
            width: w,
            height: h,
            rgba,
        }
    }

    #[test]
    fn portrait_remote_has_zero_overlap_with_bottom_right_pip() {
        let pip = pip_rect(1280, 720, CANVAS_W, CANVAS_H);
        assert_eq!(pip.w, PIP_MAX_W);
        assert_eq!(pip.x + pip.w + PIP_MARGIN, CANVAS_W);
        assert_eq!(pip.y + pip.h + PIP_MARGIN, CANVAS_H);

        for (rw, rh) in [(720, 1280), (480, 854)] {
            let remote = aspect_fit(rw, rh, 0, 0, CANVAS_W, CANVAS_H);
            assert_eq!(remote.h, CANVAS_H);
            assert!(!rects_overlap(remote, pip));
        }
    }

    #[test]
    fn landscape_remote_fills_canvas() {
        let remote = aspect_fit(1280, 720, 0, 0, CANVAS_W, CANVAS_H);
        assert_eq!(
            remote,
            RectU32 {
                x: 0,
                y: 0,
                w: CANVAS_W,
                h: CANVAS_H,
            }
        );
    }

    #[test]
    fn mid_call_rotation_updates_cleanly() {
        let mut comp = FrameCompositor::new();
        comp.set_remote(Some(solid_frame(720, 1280, 200, 10, 20)));
        let portrait_buf = comp.render_bgra().to_vec();
        // Top-left corner (0, 0) should be background #121212 when remote is portrait.
        assert_eq!(&portrait_buf[0..4], &BG_BGRA);

        // Rotate mid-call to 1280x720 landscape.
        comp.set_remote(Some(solid_frame(1280, 720, 200, 10, 20)));
        let landscape_buf = comp.render_bgra();
        // Top-left corner (0, 0) should now be remote BGR [20, 10, 200, 255].
        assert_eq!(&landscape_buf[0..4], &[20, 10, 200, 255]);
    }

    #[test]
    fn group_grid_rects_stay_within_bounds() {
        for count in 1..=9 {
            let rects = group_grid_rects(count, CANVAS_W, CANVAS_H);
            assert_eq!(rects.len(), count);
            for (i, r) in rects.iter().enumerate() {
                assert!(r.w > 0 && r.h > 0);
                assert!(r.x + r.w <= CANVAS_W);
                assert!(r.y + r.h <= CANVAS_H);
                for (j, other) in rects.iter().enumerate() {
                    if i != j {
                        assert!(!rects_overlap(*r, *other));
                    }
                }
            }
        }
    }

    #[test]
    fn dirty_flag_avoids_redundant_rerender() {
        let mut comp = FrameCompositor::new();
        assert!(comp.dirty);
        let _ = comp.render_bgra();
        assert!(!comp.dirty);

        // Removing a non-existent participant should keep dirty=false.
        comp.remove_group_participant("missing");
        assert!(!comp.dirty);

        // Setting local frame marks dirty=true, render clears it.
        comp.set_local(Some(solid_frame(320, 240, 10, 20, 30)));
        assert!(comp.dirty);
        let _ = comp.render_bgra();
        assert!(!comp.dirty);
    }
}
