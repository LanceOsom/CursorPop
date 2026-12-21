//! Pure, zero-allocation premultiplied-BGRA resampling, alpha-derived drop
//! shadow, and subpixel hotspot placement math.
//!
//! No Win32 dependency; all pixel buffers are provided by the caller so the
//! animation hot path allocates zero heap memory per frame.

/// Default shadow opacity when `drop_shadow = true`.
pub const DEFAULT_SHADOW_OPACITY: f32 = 0.34;

#[inline]
pub fn premultiply(argb: u32) -> u32 {
    let a = argb >> 24;
    if a == 0 {
        return 0;
    }
    if a == 255 {
        return argb;
    }
    let r = (((argb >> 16) & 0xFF) * a + 127) / 255;
    let g = (((argb >> 8) & 0xFF) * a + 127) / 255;
    let b = ((argb & 0xFF) * a + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

#[inline]
fn channels(p: u32) -> [f32; 4] {
    [
        ((p >> 24) & 0xFF) as f32,
        ((p >> 16) & 0xFF) as f32,
        ((p >> 8) & 0xFF) as f32,
        (p & 0xFF) as f32,
    ]
}

#[inline]
fn pack(a: f32, r: f32, g: f32, b: f32) -> u32 {
    let a_c = a.round().clamp(0.0, 255.0) as u32;
    let r_c = (r.round().clamp(0.0, 255.0) as u32).min(a_c);
    let g_c = (g.round().clamp(0.0, 255.0) as u32).min(a_c);
    let b_c = (b.round().clamp(0.0, 255.0) as u32).min(a_c);
    (a_c << 24) | (r_c << 16) | (g_c << 8) | b_c
}

/// Catmull-Rom cubic interpolation weights for fractional offset `t ∈ [0, 1]`.
#[inline]
fn catmull_rom_weights(t: f32) -> [f32; 4] {
    let t2 = t * t;
    let t3 = t2 * t;
    [
        -0.5 * t + t2 - 0.5 * t3,
        1.0 - 2.5 * t2 + 1.5 * t3,
        0.5 * t + 2.0 * t2 - 1.5 * t3,
        -0.5 * t2 + 0.5 * t3,
    ]
}

/// Premultiplied-alpha Catmull-Rom bicubic resample clamped to the inner 2x2
/// neighborhood bounds to prevent ringing/halos, writing directly into `dst`
/// at `(dst_off_x, dst_off_y)` with stride `dst_stride`. Zero heap allocs.
#[allow(clippy::too_many_arguments)]
pub fn resize_bicubic_into(
    src: &[u32],
    sw: u32,
    sh: u32,
    dst: &mut [u32],
    dst_stride: u32,
    dst_off_x: u32,
    dst_off_y: u32,
    dw: u32,
    dh: u32,
    eff_scale_x: f32,
    eff_scale_y: f32,
    sub_x: f32,
    sub_y: f32,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || eff_scale_x <= 0.0 || eff_scale_y <= 0.0 {
        return;
    }
    let stride = dst_stride as usize;
    let max_x = dst_off_x as usize + dw as usize;
    let max_y = dst_off_y as usize + dh as usize;
    if max_x > stride || dst.len() < (max_y - 1) * stride + max_x {
        return;
    }

    let sw_i = sw as i32;
    let sh_i = sh as i32;
    let sw_f = sw as f32;
    let sh_f = sh as f32;
    let inv_sx = 1.0 / eff_scale_x;
    let inv_sy = 1.0 / eff_scale_y;

    if sw == dw
        && sh == dh
        && (eff_scale_x - 1.0).abs() < 1e-4
        && (eff_scale_y - 1.0).abs() < 1e-4
        && sub_x.abs() < 1e-4
        && sub_y.abs() < 1e-4
        && src.len() >= (sw * sh) as usize
    {
        for y in 0..dh as usize {
            let s_off = y * sw as usize;
            let d_off = (dst_off_y as usize + y) * stride + dst_off_x as usize;
            dst[d_off..d_off + dw as usize].copy_from_slice(&src[s_off..s_off + dw as usize]);
        }
        return;
    }

    for y in 0..dh {
        let uy = y as f32 - sub_y;
        let fy = (uy + 0.5) * inv_sy - 0.5;
        let row_off = (dst_off_y + y) as usize * stride + dst_off_x as usize;
        if fy < -0.5 || fy > sh_f - 0.5 {
            dst[row_off..row_off + dw as usize].fill(0);
            continue;
        }
        let iy = fy.floor() as i32;
        let wy = catmull_rom_weights(fy - iy as f32);
        let ys = [
            (iy - 1).clamp(0, sh_i - 1) as usize,
            iy.clamp(0, sh_i - 1) as usize,
            (iy + 1).clamp(0, sh_i - 1) as usize,
            (iy + 2).clamp(0, sh_i - 1) as usize,
        ];

        for x in 0..dw {
            let ux = x as f32 - sub_x;
            let fx = (ux + 0.5) * inv_sx - 0.5;
            if fx < -0.5 || fx > sw_f - 0.5 {
                dst[row_off + x as usize] = 0;
                continue;
            }
            let ix = fx.floor() as i32;
            let wx = catmull_rom_weights(fx - ix as f32);
            let xs = [
                (ix - 1).clamp(0, sw_i - 1) as usize,
                ix.clamp(0, sw_i - 1) as usize,
                (ix + 1).clamp(0, sw_i - 1) as usize,
                (ix + 2).clamp(0, sw_i - 1) as usize,
            ];

            let mut acc = [0.0f32; 4];
            let mut min_c = [255.0f32; 4];
            let mut max_c = [0.0f32; 4];
            for (rj, &sy) in ys.iter().enumerate() {
                let wy_r = wy[rj];
                let s_row = sy * sw as usize;
                let mut row_acc = [0.0f32; 4];
                for (cj, &sx) in xs.iter().enumerate() {
                    let c = channels(src[s_row + sx]);
                    let w = wx[cj];
                    for k in 0..4 {
                        row_acc[k] += c[k] * w;
                    }
                    if (rj == 1 || rj == 2) && (cj == 1 || cj == 2) {
                        for k in 0..4 {
                            min_c[k] = min_c[k].min(c[k]);
                            max_c[k] = max_c[k].max(c[k]);
                        }
                    }
                }
                for k in 0..4 {
                    acc[k] += row_acc[k] * wy_r;
                }
            }
            for k in 0..4 {
                acc[k] = acc[k].clamp(min_c[k], max_c[k]);
            }
            dst[row_off + x as usize] = pack(acc[0], acc[1], acc[2], acc[3]);
        }
    }
}

/// Area-average downscale of premultiplied pixels directly into `dst` (used
/// when a native high-res `.cur` frame is larger than the target size).
#[allow(clippy::too_many_arguments)]
pub fn resize_area_into(
    src: &[u32],
    sw: u32,
    sh: u32,
    dst: &mut [u32],
    dst_stride: u32,
    dst_off_x: u32,
    dst_off_y: u32,
    dw: u32,
    dh: u32,
    eff_scale_x: f32,
    eff_scale_y: f32,
    sub_x: f32,
    sub_y: f32,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || eff_scale_x <= 0.0 || eff_scale_y <= 0.0 {
        return;
    }
    let stride = dst_stride as usize;
    let max_x = dst_off_x as usize + dw as usize;
    let max_y = dst_off_y as usize + dh as usize;
    if max_x > stride || dst.len() < (max_y - 1) * stride + max_x {
        return;
    }
    let x_ratio = 1.0 / eff_scale_x;
    let y_ratio = 1.0 / eff_scale_y;
    let sw_f = sw as f32;
    let sh_f = sh as f32;

    for y in 0..dh {
        let sy0 = ((y as f32 - sub_y) * y_ratio).max(0.0);
        let sy1 = ((y as f32 + 1.0 - sub_y) * y_ratio).min(sh_f);
        let row_off = (dst_off_y + y) as usize * stride + dst_off_x as usize;
        if sy1 <= sy0 {
            dst[row_off..row_off + dw as usize].fill(0);
            continue;
        }
        let iy0 = sy0.floor() as u32;
        let iy1 = (sy1.ceil() as u32).min(sh);
        for x in 0..dw {
            let sx0 = ((x as f32 - sub_x) * x_ratio).max(0.0);
            let sx1 = ((x as f32 + 1.0 - sub_x) * x_ratio).min(sw_f);
            if sx1 <= sx0 {
                dst[row_off + x as usize] = 0;
                continue;
            }
            let ix0 = sx0.floor() as u32;
            let ix1 = (sx1.ceil() as u32).min(sw);
            let mut acc = [0f32; 4];
            let mut wsum = 0f32;
            for sy in iy0..iy1 {
                let wy = (sy1.min((sy + 1) as f32) - sy0.max(sy as f32)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                for sx in ix0..ix1 {
                    let wx = (sx1.min((sx + 1) as f32) - sx0.max(sx as f32)).max(0.0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let weight = wx * wy;
                    let c = channels(src[(sy * sw + sx) as usize]);
                    for k in 0..4 {
                        acc[k] += c[k] * weight;
                    }
                    wsum += weight;
                }
            }
            let inv = if wsum > 0.0 { 1.0 / wsum } else { 0.0 };
            dst[row_off + x as usize] =
                pack(acc[0] * inv, acc[1] * inv, acc[2] * inv, acc[3] * inv);
        }
    }
}

// ---------------------------------------------------------------------------
// Opt-in alpha-derived drop shadow (zero per-frame heap alloc)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShadowLayout {
    pub pad_l: u32,
    pub pad_t: u32,
    pub pad_r: u32,
    pub pad_b: u32,
    pub radius: u32,
    pub off_x: i32,
    pub off_y: i32,
}

impl ShadowLayout {
    pub fn for_scale(enabled: bool, scale: f32) -> Self {
        if !enabled {
            return Self::default();
        }
        let s = scale.max(1.0);
        let radius = ((1.8 * s).round() as u32).clamp(1, 14);
        let off_x = (0.4 * s).round() as i32;
        let off_y = (1.6 * s).round() as i32;
        Self {
            pad_l: radius + (-off_x).max(0) as u32,
            pad_t: radius + (-off_y).max(0) as u32,
            pad_r: radius + off_x.max(0) as u32,
            pad_b: radius + off_y.max(0) as u32,
            radius,
            off_x,
            off_y,
        }
    }
}

pub struct ShadowScratch {
    pub buf_a: Vec<u8>,
    pub buf_b: Vec<u8>,
}

impl ShadowScratch {
    pub fn empty() -> Self {
        Self {
            buf_a: Vec::new(),
            buf_b: Vec::new(),
        }
    }

    pub fn ensure_len(&mut self, len: usize) {
        if self.buf_a.len() < len {
            self.buf_a.resize(len, 0);
        }
        if self.buf_b.len() < len {
            self.buf_b.resize(len, 0);
        }
    }
}

fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    let r = radius as i32;
    let w_i = w as i32;
    for y in 0..h {
        let row = y * w;
        let mut sum: u32 = 0;
        for dx in -r..=r {
            let sx = dx.clamp(0, w_i - 1) as usize;
            sum += src[row + sx] as u32;
        }
        dst[row] = (sum / win) as u8;
        for x in 1..w {
            let out_x = (x as i32 - r - 1).clamp(0, w_i - 1) as usize;
            let in_x = (x as i32 + r).clamp(0, w_i - 1) as usize;
            sum = sum - src[row + out_x] as u32 + src[row + in_x] as u32;
            dst[row + x] = (sum / win) as u8;
        }
    }
}

fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    let r = radius as i32;
    let h_i = h as i32;
    for x in 0..w {
        let mut sum: u32 = 0;
        for dy in -r..=r {
            let sy = dy.clamp(0, h_i - 1) as usize;
            sum += src[sy * w + x] as u32;
        }
        dst[x] = (sum / win) as u8;
        for y in 1..h {
            let out_y = (y as i32 - r - 1).clamp(0, h_i - 1) as usize;
            let in_y = (y as i32 + r).clamp(0, h_i - 1) as usize;
            sum = sum - src[out_y * w + x] as u32 + src[in_y * w + x] as u32;
            dst[y * w + x] = (sum / win) as u8;
        }
    }
}

/// Composite a soft black drop shadow derived solely from the rendered
/// cursor's alpha channel behind `[cur_x..cur_x+cur_w, cur_y..cur_y+cur_h]`
/// inside `dst[0..frame_h, 0..frame_w]` (zero heap alloc).
#[allow(clippy::too_many_arguments)]
pub fn composite_alpha_drop_shadow(
    dst: &mut [u32],
    dst_stride: u32,
    frame_w: u32,
    frame_h: u32,
    cur_x: u32,
    cur_y: u32,
    cur_w: u32,
    cur_h: u32,
    layout: ShadowLayout,
    opacity: f32,
    scratch_a: &mut [u8],
    scratch_b: &mut [u8],
) {
    if layout.radius == 0 || frame_w == 0 || frame_h == 0 || opacity <= 0.0 {
        return;
    }
    let fw = frame_w as usize;
    let fh = frame_h as usize;
    let len = fw * fh;
    let stride = dst_stride as usize;
    if scratch_a.len() < len || scratch_b.len() < len {
        return;
    }

    let sa = &mut scratch_a[..len];
    let sb = &mut scratch_b[..len];
    sa.fill(0);

    let fw_i = fw as i32;
    let fh_i = fh as i32;
    for y in 0..cur_h {
        let sy = (cur_y + y) as i32 + layout.off_y;
        if sy < 0 || sy >= fh_i {
            continue;
        }
        let d_row = (cur_y + y) as usize * stride;
        let s_row = sy as usize * fw;
        for x in 0..cur_w {
            let sx = (cur_x + x) as i32 + layout.off_x;
            if sx < 0 || sx >= fw_i {
                continue;
            }
            sa[s_row + sx as usize] = (dst[d_row + (cur_x + x) as usize] >> 24) as u8;
        }
    }

    let r = (layout.radius as usize).max(1);
    box_blur_h(sa, sb, fw, fh, r);
    box_blur_v(sb, sa, fw, fh, r);
    box_blur_h(sa, sb, fw, fh, r);
    box_blur_v(sb, sa, fw, fh, r);

    let op = opacity.clamp(0.0, 1.0);
    let cx0 = cur_x as usize;
    let cy0 = cur_y as usize;
    let cx1 = (cur_x + cur_w) as usize;
    let cy1 = (cur_y + cur_h) as usize;
    for y in 0..fh {
        let d_row = y * stride;
        let s_row = y * fw;
        let in_y = y >= cy0 && y < cy1;
        for x in 0..fw {
            let sh_a = (sa[s_row + x] as f32 * op).round() as u32;
            if in_y && x >= cx0 && x < cx1 {
                let fg = dst[d_row + x];
                let fg_a = fg >> 24;
                let out_a = fg_a + (sh_a * (255 - fg_a) + 127) / 255;
                dst[d_row + x] = (out_a << 24) | (fg & 0x00FF_FFFF);
            } else {
                dst[d_row + x] = sh_a << 24;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Subpixel hotspot alignment & DPI scaling
// ---------------------------------------------------------------------------

/// Scale base dimensions and hotspot when a monitor's effective DPI differs
/// from the system DPI used to capture the cursor bitmap.
pub fn scaled_base_for_dpi(
    base_w: u32,
    base_h: u32,
    hotspot_x: f32,
    hotspot_y: f32,
    system_dpi: u32,
    monitor_dpi: u32,
) -> (u32, u32, f32, f32) {
    if system_dpi == 0 || monitor_dpi == 0 || system_dpi == monitor_dpi {
        return (base_w.max(1), base_h.max(1), hotspot_x, hotspot_y);
    }
    let factor = monitor_dpi as f32 / system_dpi as f32;
    let sw = ((base_w as f32 * factor).round() as u32).max(1);
    let sh = ((base_h as f32 * factor).round() as u32).max(1);
    (
        sw,
        sh,
        (hotspot_x + 0.5) * factor - 0.5,
        (hotspot_y + 0.5) * factor - 0.5,
    )
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubpixelPlacement {
    pub win_hx: i32,
    pub win_hy: i32,
    pub sub_x: f32,
    pub sub_y: f32,
    pub cur_w: u32,
    pub cur_h: u32,
    pub frame_w: u32,
    pub frame_h: u32,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_placement(
    base_w: u32,
    base_h: u32,
    hotspot_x: f32,
    hotspot_y: f32,
    scale: f32,
    shadow: ShadowLayout,
    cap_w: u32,
    cap_h: u32,
) -> SubpixelPlacement {
    let scaled_hx = (hotspot_x + 0.5) * scale - 0.5;
    let scaled_hy = (hotspot_y + 0.5) * scale - 0.5;
    let win_hx = scaled_hx.round() as i32;
    let win_hy = scaled_hy.round() as i32;
    let sub_x = win_hx as f32 - scaled_hx;
    let sub_y = win_hy as f32 - scaled_hy;
    let max_cur_w = cap_w.saturating_sub(shadow.pad_l + shadow.pad_r).max(1);
    let max_cur_h = cap_h.saturating_sub(shadow.pad_t + shadow.pad_b).max(1);
    let cur_w = ((base_w as f32 * scale).ceil() as u32 + 1)
        .max(1)
        .min(max_cur_w);
    let cur_h = ((base_h as f32 * scale).ceil() as u32 + 1)
        .max(1)
        .min(max_cur_h);
    let frame_w = (cur_w + shadow.pad_l + shadow.pad_r).min(cap_w);
    let frame_h = (cur_h + shadow.pad_t + shadow.pad_b).min(cap_h);
    SubpixelPlacement {
        win_hx,
        win_hy,
        sub_x,
        sub_y,
        cur_w,
        cur_h,
        frame_w,
        frame_h,
    }
}

pub fn overlay_origin_for(
    pt_x: i32,
    pt_y: i32,
    win_hx: i32,
    win_hy: i32,
    pad_l: u32,
    pad_t: u32,
) -> (i32, i32) {
    let ox = win_hx.saturating_add(pad_l as i32);
    let oy = win_hy.saturating_add(pad_t as i32);
    (pt_x.saturating_sub(ox), pt_y.saturating_sub(oy))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(p: u32) -> u32 {
        p >> 24
    }
    fn red(p: u32) -> u32 {
        (p >> 16) & 0xFF
    }
    fn green(p: u32) -> u32 {
        (p >> 8) & 0xFF
    }
    fn blue(p: u32) -> u32 {
        p & 0xFF
    }

    fn resize_bicubic(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
        let mut out = vec![0u32; (dw * dh) as usize];
        resize_bicubic_into(
            src,
            sw,
            sh,
            &mut out,
            dw,
            0,
            0,
            dw,
            dh,
            dw as f32 / sw.max(1) as f32,
            dh as f32 / sh.max(1) as f32,
            0.0,
            0.0,
        );
        out
    }

    fn resize_area(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
        let mut out = vec![0u32; (dw * dh) as usize];
        resize_area_into(
            src,
            sw,
            sh,
            &mut out,
            dw,
            0,
            0,
            dw,
            dh,
            dw as f32 / sw.max(1) as f32,
            dh as f32 / sh.max(1) as f32,
            0.0,
            0.0,
        );
        out
    }

    #[test]
    fn bicubic_upscale_preserves_premultiplied_alpha_and_clamps_ringing() {
        let solid = pack(128.0, 100.0, 60.0, 30.0);
        let out_solid = resize_bicubic(&vec![solid; 16], 4, 4, 14, 14);
        for &px in &out_solid {
            assert_eq!(px, solid);
        }

        let mut src = vec![0u32; 8 * 8];
        for y in 0..8 {
            for x in 0..4 {
                src[y * 8 + x] = if y < 4 { 0xFFFF_FFFF } else { 0xFF00_0000 };
            }
        }
        let mut dst = vec![0u32; 28 * 28];
        resize_bicubic_into(&src, 8, 8, &mut dst, 28, 0, 0, 28, 28, 3.5, 3.5, 0.0, 0.0);
        for &px in &dst {
            assert!(
                red(px) <= alpha(px) && green(px) <= alpha(px) && blue(px) <= alpha(px),
                "premultiplied invariant violated: {px:#010x}"
            );
        }
        for y in 0..28 {
            assert_eq!(dst[y * 28 + 27], 0, "unexpected bleed at row {y}");
        }
        dst.fill(0xDEAD_BEEF);
        resize_bicubic_into(&src, 8, 8, &mut dst, 28, 0, 0, 28, 28, 3.5, 3.5, 0.0, 0.0);
        assert_eq!(dst[27], 0);
    }

    #[test]
    fn area_downscale_averages_premultiplied_pixels() {
        let src = vec![0xFFFF_FFFFu32, 0xFFFF_FFFF, 0, 0];
        let out = resize_area(&src, 2, 2, 1, 1);
        let p = out[0];
        assert_eq!((alpha(p), red(p), green(p), blue(p)), (128, 128, 128, 128));
    }

    #[test]
    fn drop_shadow_passthrough_vs_alpha_derived_composite() {
        let off = ShadowLayout::for_scale(false, 3.5);
        assert_eq!(off, ShadowLayout::default());

        let layout = ShadowLayout::for_scale(true, 2.0);
        assert!(layout.pad_l > 0 && layout.pad_t > 0 && layout.pad_r > 0 && layout.pad_b > 0);
        let (cur_w, cur_h) = (10u32, 10u32);
        let fw = cur_w + layout.pad_l + layout.pad_r;
        let fh = cur_h + layout.pad_t + layout.pad_b;
        let mut dst = vec![0u32; (fw * fh) as usize];
        for y in 0..cur_h {
            for x in 0..cur_w {
                dst[(layout.pad_t + y) as usize * fw as usize + (layout.pad_l + x) as usize] =
                    0xFFFF_0000;
            }
        }
        let mut scratch = ShadowScratch::empty();
        scratch.ensure_len((fw * fh) as usize);
        composite_alpha_drop_shadow(
            &mut dst,
            fw,
            fw,
            fh,
            layout.pad_l,
            layout.pad_t,
            cur_w,
            cur_h,
            layout,
            0.34,
            &mut scratch.buf_a,
            &mut scratch.buf_b,
        );

        let center = dst[(layout.pad_t + 5) as usize * fw as usize + (layout.pad_l + 5) as usize];
        assert_eq!(center, 0xFFFF_0000);

        let below =
            dst[(layout.pad_t + cur_h + 1) as usize * fw as usize + (layout.pad_l + 5) as usize];
        assert!(alpha(below) > 0, "expected shadow alpha below cursor");
        assert_eq!((red(below), green(below), blue(below)), (0, 0, 0));

        assert_eq!(alpha(dst[0]), 0);
        for &px in &dst {
            assert!(red(px) <= alpha(px) && green(px) <= alpha(px) && blue(px) <= alpha(px));
        }
    }

    #[test]
    fn subpixel_hotspot_invariance_across_scales_dpis_and_shadow() {
        for &sys_dpi in &[96u32, 120, 144] {
            for &mon_dpi in &[96u32, 144, 192] {
                let (bw, bh, hx, hy) = scaled_base_for_dpi(32, 32, 7.0, 3.0, sys_dpi, mon_dpi);
                for &scale in &[1.0f32, 1.75, 2.5, 3.5, 5.0] {
                    for &shadow_on in &[false, true] {
                        let sh = ShadowLayout::for_scale(shadow_on, scale);
                        let cap_w = ((bw as f32 * scale).ceil() as u32 + 1) + sh.pad_l + sh.pad_r;
                        let cap_h = ((bh as f32 * scale).ceil() as u32 + 1) + sh.pad_t + sh.pad_b;
                        let p = compute_placement(bw, bh, hx, hy, scale, sh, cap_w, cap_h);
                        assert!(p.sub_x >= -0.5001 && p.sub_x <= 0.5001);
                        assert!(p.sub_y >= -0.5001 && p.sub_y <= 0.5001);

                        let (pt_x, pt_y) = (-1920 + 500, -1080 + 300);
                        let (dst_x, dst_y) =
                            overlay_origin_for(pt_x, pt_y, p.win_hx, p.win_hy, sh.pad_l, sh.pad_t);
                        let mapped_x =
                            dst_x as f32 + sh.pad_l as f32 + (hx + 0.5) * scale - 0.5 + p.sub_x;
                        let mapped_y =
                            dst_y as f32 + sh.pad_t as f32 + (hy + 0.5) * scale - 0.5 + p.sub_y;
                        assert!((mapped_x - pt_x as f32).abs() < 1e-3);
                        assert!((mapped_y - pt_y as f32).abs() < 1e-3);
                    }
                }
            }
        }
    }
}
