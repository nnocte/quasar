use crate::vt_decoder::{release_frame, DecodedFrame};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const VSYNC_PHASE_BUCKET_MARGIN: f64 = 0.40;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn lag_bucket(lag_s: f64, refresh_interval_s: f64) -> u32 {
    if !lag_s.is_finite() || !refresh_interval_s.is_finite() || refresh_interval_s <= 0.0 || lag_s <= 0.0 {
        return 0;
    }
    let ratio = lag_s / refresh_interval_s;
    if ratio <= VSYNC_PHASE_BUCKET_MARGIN {
        0
    } else {
        ((ratio - VSYNC_PHASE_BUCKET_MARGIN).floor() as u32).saturating_add(1)
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn update_refresh_interval(
    current_s: f64,
    frame_dt_hint: Option<f64>,
    prev_target_ts: &mut f64,
    target_ts: f64,
) -> f64 {
    let prev = *prev_target_ts;
    *prev_target_ts = target_ts;
    if let Some(hint) = frame_dt_hint {
        if (0.002..=0.034).contains(&hint) {
            return current_s * 0.8 + hint * 0.2;
        }
    }
    if prev > 0.0 {
        let dt = target_ts - prev;
        // WHY: reject >=1.5x intervals so SkipTick or missed callbacks never inflate refresh_interval_s.
        if (0.002..=0.034).contains(&dt) && dt <= current_s * 1.5 {
            return current_s * 0.8 + dt * 0.2;
        }
    }
    current_s
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn vsync_submit_margin_s(refresh_interval_s: f64, margin_bump_s: f64) -> f64 {
    // WHY: empirically calibrated on Apple Silicon — ~4.0 ms at 60 Hz retains >=2.8 ms commit headroom while cutting missed-tick jumps vs 6.0 ms.
    let base = (refresh_interval_s * 0.24).clamp(0.0024, 0.0042);
    (base + margin_bump_s.clamp(0.0, 0.0020)).min(refresh_interval_s * 0.38)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct PhaseMonitor {
    floor_bucket: AtomicU32,
    excess_depth: AtomicU32,
    locked_ok: AtomicBool,
    calibrated_bucket: AtomicU32,
    late_slip: AtomicBool,
    last_lag_us: AtomicU32,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl PhaseMonitor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            floor_bucket: AtomicU32::new(0),
            excess_depth: AtomicU32::new(0),
            locked_ok: AtomicBool::new(false),
            calibrated_bucket: AtomicU32::new(u32::MAX),
            late_slip: AtomicBool::new(false),
            last_lag_us: AtomicU32::new(0),
        })
    }

    fn record(&self, lag_s: f64, refresh_interval_s: f64, is_calibration: bool, was_late_commit: bool) {
        let bucket = lag_bucket(lag_s, refresh_interval_s);
        let lag_us = (lag_s.max(0.0) * 1e6).min(u32::MAX as f64) as u32;
        self.last_lag_us.store(lag_us, Ordering::Relaxed);
        if is_calibration {
            // WHY: macOS CADisplayLink + displaySyncEnabled floors at bucket 1 (+16.7 ms) on current Apple Silicon; cap floor at 1 so >=2-frame slips always heal.
            let floor = bucket.min(1);
            self.floor_bucket.store(floor, Ordering::Release);
            self.calibrated_bucket.store(bucket, Ordering::Release);
            if bucket > floor {
                self.excess_depth.fetch_add(1, Ordering::Relaxed);
            } else {
                self.excess_depth.store(0, Ordering::Relaxed);
                self.locked_ok.store(true, Ordering::Relaxed);
            }
            return;
        }
        let floor = self.floor_bucket.load(Ordering::Acquire);
        if bucket > floor {
            self.excess_depth.fetch_add(1, Ordering::Relaxed);
            if was_late_commit {
                self.late_slip.store(true, Ordering::Relaxed);
            }
        } else {
            self.excess_depth.store(0, Ordering::Relaxed);
            self.locked_ok.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhaseStep {
    SkipTick,
    Present {
        anchor_early: bool,
        probe: bool,
        is_calibration: bool,
    },
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct PhaseController {
    monitor: Arc<PhaseMonitor>,
    cooldown: u32,
    attempts: u32,
    probe_countdown: u32,
    steady: bool,
    calibrated: bool,
    calibration_sent: bool,
    calibration_wait: u32,
    floor_bucket: u32,
    margin_bump_s: f64,
    anchor_early_ticks: u32,
    was_occluded: bool,
    last_drawable_size: (u64, u64),
    logged_floor: Option<u32>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl PhaseController {
    fn new() -> Self {
        Self {
            monitor: PhaseMonitor::new(),
            cooldown: 15,
            attempts: 0,
            probe_countdown: 0,
            steady: false,
            calibrated: false,
            calibration_sent: false,
            calibration_wait: 0,
            floor_bucket: 0,
            margin_bump_s: 0.0,
            anchor_early_ticks: 3,
            was_occluded: false,
            last_drawable_size: (0, 0),
            logged_floor: None,
        }
    }

    fn rearm(&mut self, cooldown: u32) {
        self.attempts = 0;
        self.cooldown = cooldown;
        self.steady = false;
        self.calibrated = false;
        self.calibration_sent = false;
        self.calibration_wait = 0;
        self.floor_bucket = 0;
        self.margin_bump_s = 0.0;
        self.probe_countdown = 0;
        self.monitor.floor_bucket.store(0, Ordering::Release);
        self.monitor.excess_depth.store(0, Ordering::Relaxed);
        self.monitor.locked_ok.store(false, Ordering::Relaxed);
        self.monitor.calibrated_bucket.store(u32::MAX, Ordering::Release);
        self.monitor.late_slip.store(false, Ordering::Relaxed);
        self.anchor_early_ticks = 3;
    }

    fn request_probe_soon(&mut self) {
        if self.calibrated && self.cooldown == 0 {
            self.probe_countdown = 0;
        }
    }

    fn step(&mut self, cur_ds: (u64, u64)) -> PhaseStep {
        if self.was_occluded {
            self.was_occluded = false;
            self.rearm(15);
        }
        if self.last_drawable_size != (0, 0) && cur_ds != self.last_drawable_size {
            self.rearm(15);
        }
        self.last_drawable_size = cur_ds;

        let cal = self.monitor.calibrated_bucket.swap(u32::MAX, Ordering::AcqRel);
        if cal != u32::MAX {
            self.calibrated = true;
            self.calibration_sent = false;
            self.calibration_wait = 0;
            self.floor_bucket = cal.min(1);
        }

        if self.monitor.late_slip.swap(false, Ordering::AcqRel) {
            self.margin_bump_s = (self.margin_bump_s + 0.0005).min(0.0020);
        }

        if self.monitor.locked_ok.swap(false, Ordering::Relaxed) {
            self.attempts = 0;
            self.steady = true;
        }
        let excess = self.monitor.excess_depth.load(Ordering::Relaxed);
        if excess > 0 {
            self.steady = false;
            self.probe_countdown = 0;
        }

        if self.cooldown > 0 {
            self.cooldown -= 1;
            if self.cooldown == 0 {
                self.monitor.excess_depth.store(0, Ordering::Relaxed);
                self.probe_countdown = 0;
                if self.attempts >= 3 {
                    self.attempts = 0;
                    self.calibrated = false;
                    self.calibration_sent = false;
                }
            }
        } else if !self.calibrated {
            if !self.calibration_sent {
                return PhaseStep::Present {
                    anchor_early: true,
                    probe: true,
                    is_calibration: true,
                };
            }
            if self.calibration_wait > 0 {
                self.calibration_wait -= 1;
                return PhaseStep::Present {
                    anchor_early: self.anchor_early_ticks > 0,
                    probe: false,
                    is_calibration: false,
                };
            }
            self.calibration_sent = false;
            return PhaseStep::Present {
                anchor_early: true,
                probe: true,
                is_calibration: true,
            };
        } else if excess >= 2 && self.attempts < 3 {
            // WHY: draining 1 queued drawable and anchoring the next ticks early snaps CAMetalLayer back to floor-bucket scanout (~16.7 ms lower latency at 60 Hz).
            self.monitor.excess_depth.store(0, Ordering::Relaxed);
            self.attempts += 1;
            self.cooldown = if self.attempts >= 3 { 180 } else { 30 };
            self.steady = false;
            self.probe_countdown = 0;
            self.anchor_early_ticks = 2;
            return PhaseStep::SkipTick;
        }

        let probe = if self.cooldown > 0 || !self.calibrated {
            false
        } else if !self.steady && self.attempts < 3 {
            true
        } else if self.probe_countdown == 0 {
            self.probe_countdown = 15;
            true
        } else {
            self.probe_countdown -= 1;
            false
        };

        PhaseStep::Present {
            anchor_early: self.anchor_early_ticks > 0,
            probe,
            is_calibration: false,
        }
    }

    fn note_presented(&mut self, is_calibration: bool) {
        if self.anchor_early_ticks > 0 {
            self.anchor_early_ticks -= 1;
        }
        if is_calibration {
            self.calibration_sent = true;
            self.calibration_wait = 6;
        }
    }

    fn take_lock_log(&mut self) -> Option<(u32, f64)> {
        if !self.calibrated || !self.steady {
            return None;
        }
        if self.logged_floor == Some(self.floor_bucket) {
            return None;
        }
        self.logged_floor = Some(self.floor_bucket);
        let lag_ms = self.monitor.last_lag_us.load(Ordering::Relaxed) as f64 / 1000.0;
        Some((self.floor_bucket, lag_ms))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ColorAdjust {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
}

impl Default for ColorAdjust {
    fn default() -> Self {
        Self { brightness: 0.0, contrast: 1.0, saturation: 1.0 }
    }
}

pub fn yuv_rows(full_range: bool, bt2020: bool) -> [[f32; 4]; 3] {
    let (kr, kb) = if bt2020 { (0.2627, 0.0593) } else { (0.2126, 0.0722) };
    let (y_scale, y_off, c_scale) = if full_range {
        (1.0f32, 0.0f32, 1.0f32)
    } else {
        (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0)
    };
    let r_scale = 2.0 * (1.0 - kr);
    let b_scale = 2.0 * (1.0 - kb);
    let g_cb = -2.0 * (1.0 - kb) * kb / (1.0 - kr - kb);
    let g_cr = -2.0 * (1.0 - kr) * kr / (1.0 - kr - kb);
    [
        [y_scale, 0.0, r_scale * c_scale, y_off],
        [y_scale, g_cb * c_scale, g_cr * c_scale, y_off],
        [y_scale, b_scale * c_scale, 0.0, y_off],
    ]
}

pub fn release_test_frame(frame: &DecodedFrame) {
    release_frame(frame);
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn crop_uv_transform(
    coded_w: u32,
    coded_h: u32,
    crop_x: u32,
    crop_y: u32,
    active_w: u32,
    active_h: u32,
) -> ([f32; 2], [f32; 2]) {
    let cw = coded_w.max(1);
    let ch = coded_h.max(1);
    let aw = active_w.clamp(1, cw);
    let ah = active_h.clamp(1, ch);
    let cx = crop_x.min(cw.saturating_sub(aw));
    let cy = crop_y.min(ch.saturating_sub(ah));
    if cx == 0 && cy == 0 && aw == cw && ah == ch {
        return ([1.0, 1.0], [0.0, 0.0]);
    }
    // WHY: inset cropped edges by 1 luma px (0.5 4:2:0 chroma texel) so bilinear filtering never samples black padding.
    let cwf = cw as f32;
    let chf = ch as f32;
    let mut u0 = if cx > 0 { (cx as f32 + 1.0) / cwf } else { 0.0 };
    let mut u1 = if cx + aw < cw { ((cx + aw) as f32 - 1.0) / cwf } else { 1.0 };
    if u1 < u0 {
        let mid = (cx as f32 + aw as f32 * 0.5) / cwf;
        u0 = mid;
        u1 = mid;
    }
    let mut v0 = if cy > 0 { (cy as f32 + 1.0) / chf } else { 0.0 };
    let mut v1 = if cy + ah < ch { ((cy + ah) as f32 - 1.0) / chf } else { 1.0 };
    if v1 < v0 {
        let mid = (cy as f32 + ah as f32 * 0.5) / chf;
        v0 = mid;
        v1 = mid;
    }
    ([u1 - u0, v1 - v0], [u0, v0])
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::ffi::*;
    use metal::foreign_types::{ForeignType, ForeignTypeRef};
    use metal::*;
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::ptr;

    const SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct Uniforms {
    float2 quad_scale;
    float2 quad_offset;
    float2 uv_scale;
    float2 uv_offset;
    float4 row0;
    float4 row1;
    float4 row2;
    float4 misc;
};
struct VSOut {
    float4 pos [[position]];
    float2 uv;
};
vertex VSOut vertex_main(uint vid [[vertex_id]],
                         device const float4* verts [[buffer(0)]],
                         constant Uniforms& u [[buffer(1)]]) {
    VSOut o;
    float4 v = verts[vid];
    o.uv = float2(v.z, 1.0 - v.w) * u.uv_scale + u.uv_offset;
    o.pos = float4(v.xy * u.quad_scale + u.quad_offset, 0.0, 1.0);
    return o;
}
fragment half4 fragment_main(VSOut in [[stage_in]],
                             texture2d<half> yTex [[texture(0)]],
                             texture2d<half> uvTex [[texture(1)]],
                             sampler smp [[sampler(0)]],
                             constant Uniforms& u [[buffer(1)]]) {
    half y = yTex.sample(smp, in.uv).r;
    half2 cbcr = uvTex.sample(smp, in.uv).rg - 0.5h;
    half3 yuv = half3(y, cbcr.x, cbcr.y);
    half3 rgb;
    rgb.x = dot(half3(u.row0.xyz), yuv) + half(u.row0.w);
    rgb.y = dot(half3(u.row1.xyz), yuv) + half(u.row1.w);
    rgb.z = dot(half3(u.row2.xyz), yuv) + half(u.row2.w);
    rgb = (rgb - 0.5h) * half(u.misc.y) + 0.5h + half(u.misc.x);
    half luma = dot(rgb, half3(0.2126h, 0.7152h, 0.0722h));
    rgb = mix(half3(luma), rgb, half(u.misc.z));
    return half4(saturate(rgb), 1.0h);
}

struct HudUniforms {
    float2 pill_origin;
    float2 pill_size;
    float2 viewport;
    float2 pad;
    float2 char_size;
    float2 atlas_cell;
    float2 inv_atlas;
    float radius;
    float atlas_scale;
    uint len;
    uint _pad0;
    uint _pad1;
    uint _pad2;
    uint chars[64];
};
struct HudVSOut {
    float4 pos [[position]];
    float2 local_px;
};
vertex HudVSOut hud_vertex(uint vid [[vertex_id]],
                           constant HudUniforms& u [[buffer(0)]]) {
    float2 corner = float2(float(vid & 1u), float((vid >> 1u) & 1u));
    float2 local_px = corner * u.pill_size;
    float2 screen_px = u.pill_origin + local_px;
    float2 ndc = float2((screen_px.x / u.viewport.x) * 2.0 - 1.0,
                        1.0 - (screen_px.y / u.viewport.y) * 2.0);
    HudVSOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.local_px = local_px;
    return o;
}
fragment float4 hud_fragment(HudVSOut in [[stage_in]],
                             texture2d<float> atlas [[texture(0)]],
                             sampler smp [[sampler(0)]],
                             constant HudUniforms& u [[buffer(0)]]) {
    float2 half_size = u.pill_size * 0.5;
    float2 q = abs(in.local_px - half_size) - (half_size - u.radius);
    float dist = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - u.radius;
    float pill_alpha = clamp(0.5 - dist, 0.0, 1.0);
    if (pill_alpha <= 0.001) {
        discard_fragment();
    }
    float border = clamp(1.0 - abs(dist + 0.5), 0.0, 1.0) * 0.14;
    float2 p = in.local_px - u.pad;
    float text_cov = 0.0;
    if (p.x >= 0.0 && p.y >= 0.0 && p.y < u.char_size.y) {
        int col = int(floor(p.x / u.char_size.x));
        if (col >= 0 && col < int(u.len)) {
            uint word = u.chars[col >> 2];
            uint ch = (word >> ((col & 3) * 8)) & 0xFFu;
            if (ch > 32u && ch <= 126u) {
                int glyph_idx = int(ch) - 32;
                float gx = (p.x - float(col) * u.char_size.x) * u.atlas_scale + 1.0;
                float gy = p.y * u.atlas_scale;
                float2 uv = float2((float(glyph_idx) * u.atlas_cell.x + gx) * u.inv_atlas.x,
                                   gy * u.inv_atlas.y);
                text_cov = atlas.sample(smp, uv).r;
            }
        }
    }
    float3 bg_rgb = mix(float3(0.035, 0.045, 0.070), float3(1.0), border);
    float bg_a = 0.78 * pill_alpha;
    float fg_a = text_cov * pill_alpha;
    float out_a = fg_a + bg_a * (1.0 - fg_a);
    float3 out_rgb = (float3(0.95, 0.97, 1.0) * fg_a + bg_rgb * bg_a * (1.0 - fg_a)) / max(out_a, 1e-4);
    return float4(out_rgb, out_a);
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct Uniforms {
        pub(super) quad_scale: [f32; 2],
        pub(super) quad_offset: [f32; 2],
        pub(super) uv_scale: [f32; 2],
        pub(super) uv_offset: [f32; 2],
        rows: [[f32; 4]; 3],
        misc: [f32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HudUniforms {
        pill_origin: [f32; 2],
        pill_size: [f32; 2],
        viewport: [f32; 2],
        pad: [f32; 2],
        char_size: [f32; 2],
        atlas_cell: [f32; 2],
        inv_atlas: [f32; 2],
        radius: f32,
        atlas_scale: f32,
        len: u32,
        _pad0: u32,
        _pad1: u32,
        _pad2: u32,
        chars: [u32; 64],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSizeF64 {
        width: f64,
        height: f64,
    }

    extern "C" {
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextSetAllowsAntialiasing(c: *mut c_void, allows: bool);
        fn CGContextSetShouldAntialias(c: *mut c_void, should: bool);
        fn CGContextSetAllowsFontSmoothing(c: *mut c_void, allows: bool);
        fn CGContextSetShouldSmoothFonts(c: *mut c_void, should: bool);
        fn CGContextSetGrayFillColor(c: *mut c_void, gray: f64, alpha: f64);

        fn CTFontCreateWithName(name: CFStringRef, size: f64, matrix: *const c_void) -> *mut c_void;
        fn CTFontGetGlyphsForCharacters(
            font: *mut c_void,
            characters: *const u16,
            glyphs: *mut u16,
            count: isize,
        ) -> bool;
        fn CTFontGetDescent(font: *mut c_void) -> f64;
        fn CTFontGetAdvancesForGlyphs(
            font: *mut c_void,
            orientation: u32,
            glyphs: *const u16,
            advances: *mut CGSizeF64,
            count: isize,
        ) -> f64;
        fn CTFontDrawGlyphs(
            font: *mut c_void,
            glyphs: *const u16,
            positions: *const CGPoint,
            count: usize,
            context: *mut c_void,
        );
    }

    const HUD_GLYPH_COUNT: usize = 95;
    const HUD_ATLAS_CELL_W: usize = 16;
    const HUD_ATLAS_CELL_H: usize = 28;
    const HUD_ATLAS_W: usize = HUD_GLYPH_COUNT * HUD_ATLAS_CELL_W;
    const HUD_ATLAS_H: usize = HUD_ATLAS_CELL_H;
    const HUD_ATLAS_FONT_PX: f64 = 22.0;
    const K_CG_IMAGE_ALPHA_ONLY: u32 = 7;

    struct HudAtlas {
        texture: Texture,
        advance_px: f32,
    }

    fn build_hud_atlas(device: &DeviceRef) -> Option<HudAtlas> {
        let mut pixels = vec![0u8; HUD_ATLAS_W * HUD_ATLAS_H];
        let mut advance_px = 13.25f32;
        unsafe {
            let ctx = CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                HUD_ATLAS_W,
                HUD_ATLAS_H,
                8,
                HUD_ATLAS_W,
                ptr::null(),
                K_CG_IMAGE_ALPHA_ONLY,
            );
            if ctx.is_null() {
                return None;
            }
            let font_name = cf_string("Menlo-Regular");
            let mut font = CTFontCreateWithName(font_name, HUD_ATLAS_FONT_PX, ptr::null());
            release(font_name);
            if font.is_null() {
                let fallback = cf_string("Courier");
                font = CTFontCreateWithName(fallback, HUD_ATLAS_FONT_PX, ptr::null());
                release(fallback);
            }
            if font.is_null() {
                release(ctx.cast());
                return None;
            }

            let mut chars = [0u16; HUD_GLYPH_COUNT];
            let mut glyphs = [0u16; HUD_GLYPH_COUNT];
            for (i, ch) in chars.iter_mut().enumerate() {
                *ch = (32 + i) as u16;
            }
            let _ = CTFontGetGlyphsForCharacters(font, chars.as_ptr(), glyphs.as_mut_ptr(), HUD_GLYPH_COUNT as isize);

            let zero_idx = (b'0' - 32) as usize;
            let mut adv = CGSizeF64 { width: 0.0, height: 0.0 };
            let _ = CTFontGetAdvancesForGlyphs(font, 0, &glyphs[zero_idx], &mut adv, 1);
            if adv.width > 6.0 && adv.width <= (HUD_ATLAS_CELL_W - 2) as f64 {
                advance_px = adv.width as f32;
            }

            let descent = CTFontGetDescent(font).clamp(2.0, 10.0);
            let baseline_y = (descent + 2.0).min((HUD_ATLAS_CELL_H - 4) as f64);
            let mut positions = [CGPoint { x: 0.0, y: 0.0 }; HUD_GLYPH_COUNT];
            for (i, pos) in positions.iter_mut().enumerate() {
                pos.x = (i * HUD_ATLAS_CELL_W) as f64 + 1.0;
                pos.y = baseline_y;
            }

            CGContextSetAllowsAntialiasing(ctx, true);
            CGContextSetShouldAntialias(ctx, true);
            CGContextSetAllowsFontSmoothing(ctx, false);
            CGContextSetShouldSmoothFonts(ctx, false);
            CGContextSetGrayFillColor(ctx, 1.0, 1.0);
            CTFontDrawGlyphs(font, glyphs.as_ptr(), positions.as_ptr(), HUD_GLYPH_COUNT, ctx);

            release(font.cast());
            release(ctx.cast());
        }

        let desc = TextureDescriptor::new();
        desc.set_texture_type(MTLTextureType::D2);
        desc.set_pixel_format(MTLPixelFormat::R8Unorm);
        desc.set_width(HUD_ATLAS_W as u64);
        desc.set_height(HUD_ATLAS_H as u64);
        desc.set_storage_mode(MTLStorageMode::Shared);
        desc.set_usage(MTLTextureUsage::ShaderRead);
        let texture = device.new_texture(&desc);
        texture.replace_region(
            MTLRegion::new_3d(0, 0, 0, HUD_ATLAS_W as u64, HUD_ATLAS_H as u64, 1),
            0,
            pixels.as_ptr().cast(),
            HUD_ATLAS_W as u64,
        );
        Some(HudAtlas { texture, advance_px })
    }

    struct OwnedCvTexture(CVMetalTextureRef);

    // SAFETY: CVMetalTextureRef is a CoreFoundation object whose CFRelease is thread-safe.
    unsafe impl Send for OwnedCvTexture {}

    impl OwnedCvTexture {
        fn into_raw(self) -> CVMetalTextureRef {
            let this = std::mem::ManuallyDrop::new(self);
            this.0
        }
    }

    impl Drop for OwnedCvTexture {
        fn drop(&mut self) {
            release(self.0.cast());
        }
    }

    struct CvTextureRelease([AtomicPtr<c_void>; 2]);

    impl CvTextureRelease {
        fn new(textures: [OwnedCvTexture; 2]) -> Self {
            let [y, uv] = textures;
            Self([AtomicPtr::new(y.into_raw()), AtomicPtr::new(uv.into_raw())])
        }

        fn release_now(&self) {
            for slot in &self.0 {
                let ptr = slot.swap(ptr::null_mut(), Ordering::AcqRel);
                if !ptr.is_null() {
                    release(ptr.cast());
                }
            }
        }
    }

    impl Drop for CvTextureRelease {
        fn drop(&mut self) {
            self.release_now();
        }
    }

    pub struct MetalRenderer {
        device: Device,
        queue: CommandQueue,
        pipeline: RenderPipelineState,
        hud_pipeline: RenderPipelineState,
        hud_atlas: Option<HudAtlas>,
        hud_chars: [u32; 64],
        hud_len: u32,
        hud_scale: f32,
        sampler: SamplerState,
        quad_buffer: Buffer,
        render_pass: RenderPassDescriptor,
        cache: CVMetalTextureCacheRef,
        pub layer: MetalLayer,
        upload_ring: VecDeque<Texture>,
        textures_since_flush: u64,
        pub zero_copy_textures: u64,
        pub uploaded_textures: u64,
        pub last_present_ns: f64,
    }

    type RendererResult<T> = Result<T, String>;

    const CACHE_FLUSH_EVERY: u64 = 16;

    impl MetalRenderer {
        pub fn new() -> RendererResult<Self> {
            Self::new_with_vsync(false)
        }

        pub fn new_with_vsync(vsync: bool) -> RendererResult<Self> {
            let device = Device::system_default().ok_or("no Metal device")?;
            let queue = device.new_command_queue();
            let options = CompileOptions::new();
            let library = device
                .new_library_with_source(SHADER, &options)
                .map_err(|e| format!("shader compile: {e}"))?;
            let vertex_fn = library.get_function("vertex_main", None).map_err(|e| format!("{e:?}"))?;
            let fragment_fn = library.get_function("fragment_main", None).map_err(|e| format!("{e:?}"))?;
            let descriptor = RenderPipelineDescriptor::new();
            descriptor.set_vertex_function(Some(&vertex_fn));
            descriptor.set_fragment_function(Some(&fragment_fn));
            let attachment = descriptor.color_attachments().object_at(0).expect("pipeline color attachment 0");
            attachment.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
            let pipeline = device.new_render_pipeline_state(&descriptor).map_err(|e| format!("pipeline: {e}"))?;

            let hud_vs = library.get_function("hud_vertex", None).map_err(|e| format!("{e:?}"))?;
            let hud_fs = library.get_function("hud_fragment", None).map_err(|e| format!("{e:?}"))?;
            let hud_desc = RenderPipelineDescriptor::new();
            hud_desc.set_vertex_function(Some(&hud_vs));
            hud_desc.set_fragment_function(Some(&hud_fs));
            let hud_att = hud_desc.color_attachments().object_at(0).expect("hud color attachment 0");
            hud_att.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
            hud_att.set_blending_enabled(true);
            hud_att.set_rgb_blend_operation(MTLBlendOperation::Add);
            hud_att.set_alpha_blend_operation(MTLBlendOperation::Add);
            hud_att.set_source_rgb_blend_factor(MTLBlendFactor::SourceAlpha);
            hud_att.set_destination_rgb_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
            hud_att.set_source_alpha_blend_factor(MTLBlendFactor::One);
            hud_att.set_destination_alpha_blend_factor(MTLBlendFactor::OneMinusSourceAlpha);
            let hud_pipeline = device
                .new_render_pipeline_state(&hud_desc)
                .map_err(|e| format!("hud pipeline: {e}"))?;
            let hud_atlas = build_hud_atlas(&device);

            let sampler_desc = SamplerDescriptor::new();
            sampler_desc.set_mag_filter(MTLSamplerMinMagFilter::Linear);
            sampler_desc.set_min_filter(MTLSamplerMinMagFilter::Linear);
            sampler_desc.set_address_mode_s(MTLSamplerAddressMode::ClampToEdge);
            sampler_desc.set_address_mode_t(MTLSamplerAddressMode::ClampToEdge);
            let sampler = device.new_sampler(&sampler_desc);

            let quad_data: [f32; 16] = [
                -1.0, -1.0, 0.0, 0.0,
                1.0, -1.0, 1.0, 0.0,
                -1.0, 1.0, 0.0, 1.0,
                1.0, 1.0, 1.0, 1.0,
            ];
            let quad_buffer = device.new_buffer_with_data(
                quad_data.as_ptr().cast(),
                (quad_data.len() * std::mem::size_of::<f32>()) as u64,
                MTLResourceOptions::StorageModeShared,
            );

            let render_pass = with_autorelease_pool(|| {
                let pass = RenderPassDescriptor::new();
                let att = pass.color_attachments().object_at(0).expect("render pass color attachment 0");
                att.set_clear_color(MTLClearColor::new(0.0, 0.0, 0.0, 1.0));
                att.set_store_action(MTLStoreAction::Store);
                pass.to_owned()
            });

            let mut cache: CVMetalTextureCacheRef = ptr::null_mut();
            let cache_attrs = empty_dict();
            let device_ptr = device.as_ptr().cast::<c_void>();
            let status = with_autorelease_pool(|| unsafe {
                CVMetalTextureCacheCreate(K_CF_ALLOCATOR_DEFAULT, cache_attrs, device_ptr, ptr::null(), &mut cache)
            });
            release(cache_attrs);
            if status != 0 || cache.is_null() {
                eprintln!("[metal] CVMetalTextureCacheCreate failed ({status}); upload path only");
                cache = ptr::null_mut();
            }

            let layer = MetalLayer::new();
            layer.set_device(&device);
            layer.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
            layer.set_presents_with_transaction(false);
            layer.set_framebuffer_only(true);
            layer.set_opaque(true);
            layer.remove_all_animations();
            layer.set_display_sync_enabled(vsync);
            // WHY: VSync-OFF needs 3 drawables on macOS; with 2, WindowServer input/event bursts exhaust the pool and stall nextDrawable() ~16.5 ms, clamping 120 fps streams to 60 fps on 60 Hz displays.
            layer.set_maximum_drawable_count(3);

            Ok(Self {
                device,
                queue,
                pipeline,
                hud_pipeline,
                hud_atlas,
                hud_chars: [0u32; 64],
                hud_len: 0,
                hud_scale: 2.0,
                sampler,
                quad_buffer,
                render_pass,
                cache,
                layer,
                upload_ring: VecDeque::with_capacity(12),
                textures_since_flush: 0,
                zero_copy_textures: 0,
                uploaded_textures: 0,
                last_present_ns: 0.0,
            })
        }

        pub fn set_hud_scale(&mut self, scale: f32) {
            if scale.is_finite() && scale > 0.25 {
                self.hud_scale = scale.clamp(1.0, 4.0);
            }
        }

        pub fn set_hud_text(&mut self, text: Option<&str>) {
            let Some(s) = text.filter(|t| !t.is_empty()) else {
                self.hud_len = 0;
                return;
            };
            self.hud_chars.fill(0);
            let mut count = 0usize;
            for ch in s.chars() {
                if count >= 256 {
                    break;
                }
                let ascii = if ch.is_ascii() {
                    let b = ch as u8;
                    if (32..=126).contains(&b) { b } else { b' ' }
                } else {
                    match ch {
                        '·' | '•' => b'|',
                        '×' => b'x',
                        '−' | '–' | '—' => b'-',
                        _ => b'?',
                    }
                };
                self.hud_chars[count >> 2] |= (ascii as u32) << ((count & 3) * 8);
                count += 1;
            }
            self.hud_len = count as u32;
        }

        pub fn layer_ptr(&self) -> *mut c_void {
            self.layer.as_ptr().cast::<c_void>()
        }

        #[cfg(test)]
        pub(super) fn maximum_drawable_count(&self) -> u64 {
            self.layer.maximum_drawable_count()
        }

        #[cfg(test)]
        pub(super) fn display_sync_enabled(&self) -> bool {
            self.layer.display_sync_enabled()
        }

        pub(super) fn apply_drawable_size(&self, width: u32, height: u32) {
            let layer_ref: &CAMetalLayer = unsafe { &*(self.layer_ptr().cast::<CAMetalLayer>()) };
            layer_ref.setDrawableSize(NSSize::new(width.max(1) as f64, height.max(1) as f64));
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn uniforms_for(
            src_w: u32,
            src_h: u32,
            coded_w: u32,
            coded_h: u32,
            crop_x: u32,
            crop_y: u32,
            dst_w: u32,
            dst_h: u32,
            adjust: ColorAdjust,
            full_range: bool,
            is_10bit: bool,
        ) -> (Uniforms, bool) {
            let (sw, sh) = (src_w.max(1) as f32, src_h.max(1) as f32);
            let (dw, dh) = (dst_w.max(1) as f32, dst_h.max(1) as f32);
            let src_aspect = sw / sh;
            let dst_aspect = dw / dh;
            let (sx, sy) = if src_aspect > dst_aspect {
                (1.0, dst_aspect / src_aspect)
            } else {
                (src_aspect / dst_aspect, 1.0)
            };
            let fills_viewport = sx >= 0.9995 && sy >= 0.9995;
            let bt2020 = is_10bit && src_w >= 2560;
            let (uv_scale, uv_offset) = crop_uv_transform(coded_w, coded_h, crop_x, crop_y, src_w, src_h);
            (
                Uniforms {
                    quad_scale: [sx, sy],
                    quad_offset: [0.0, 0.0],
                    uv_scale,
                    uv_offset,
                    rows: yuv_rows(full_range, bt2020),
                    misc: [adjust.brightness, adjust.contrast, adjust.saturation, 0.0],
                },
                fills_viewport,
            )
        }

        fn cv_texture(
            &mut self,
            pb: CVPixelBufferRef,
            format: u64,
            plane: usize,
            w: u32,
            h: u32,
        ) -> RendererResult<(OwnedCvTexture, *const TextureRef)> {
            if self.cache.is_null() {
                return Err("no CVMetalTextureCache".to_string());
            }
            let mut tex: CVMetalTextureRef = ptr::null_mut();
            let status = unsafe {
                CVMetalTextureCacheCreateTextureFromImage(
                    K_CF_ALLOCATOR_DEFAULT,
                    self.cache,
                    pb,
                    ptr::null(),
                    format,
                    w as usize,
                    h as usize,
                    plane,
                    &mut tex,
                )
            };
            if status != 0 || tex.is_null() {
                return Err(format!("CVMetalTextureCacheCreateTextureFromImage failed ({status})"));
            }
            let owned = OwnedCvTexture(tex);
            unsafe {
                let mtl = CVMetalTextureGetTexture(owned.0);
                if mtl.is_null() {
                    return Err("CVMetalTextureGetTexture returned null".to_string());
                }
                self.zero_copy_textures += 1;
                self.textures_since_flush += 1;
                Ok((owned, TextureRef::from_ptr(mtl.cast())))
            }
        }

        // WHY: run cache cleanup after commit so GPU work starts immediately.
        fn post_commit_maintenance(&mut self) {
            if !self.cache.is_null() && self.textures_since_flush >= CACHE_FLUSH_EVERY {
                self.textures_since_flush = 0;
                unsafe {
                    CVMetalTextureCacheFlush(self.cache, 0);
                }
            }
        }

        fn upload_plane(&self, pb: CVPixelBufferRef, plane: usize, format: MTLPixelFormat) -> RendererResult<Texture> {
            let w = unsafe { CVPixelBufferGetWidthOfPlane(pb, plane) } as u64;
            let h = unsafe { CVPixelBufferGetHeightOfPlane(pb, plane) } as u64;
            let desc = TextureDescriptor::new();
            desc.set_texture_type(MTLTextureType::D2);
            desc.set_pixel_format(format);
            desc.set_width(w);
            desc.set_height(h);
            desc.set_storage_mode(MTLStorageMode::Shared);
            desc.set_usage(MTLTextureUsage::ShaderRead);
            let texture = self.device.new_texture(&desc);
            let locked = unsafe { CVPixelBufferLockBaseAddress(pb, 1) };
            if locked != 0 {
                return Err("CVPixelBufferLockBaseAddress failed".to_string());
            }
            let base = unsafe { CVPixelBufferGetBaseAddressOfPlane(pb, plane) };
            let bpr = unsafe { CVPixelBufferGetBytesPerRowOfPlane(pb, plane) };
            texture.replace_region(MTLRegion::new_3d(0, 0, 0, w, h, 1), 0, base, bpr as u64);
            unsafe { CVPixelBufferUnlockBaseAddress(pb, 1) };
            Ok(texture)
        }

        #[allow(clippy::too_many_arguments)]
        fn encode(
            &mut self,
            target: &TextureRef,
            present_drawable: Option<&MetalDrawableRef>,
            y_tex: &TextureRef,
            uv_tex: &TextureRef,
            cv_textures: Option<[OwnedCvTexture; 2]>,
            src_w: u32,
            src_h: u32,
            coded_w: u32,
            coded_h: u32,
            crop_x: u32,
            crop_y: u32,
            dst_w: u32,
            dst_h: u32,
            adjust: ColorAdjust,
            full_range: bool,
            is_10bit: bool,
        ) {
            let start = std::time::Instant::now();
            let (uniforms, fills_viewport) = Self::uniforms_for(
                src_w,
                src_h,
                coded_w,
                coded_h,
                crop_x,
                crop_y,
                dst_w,
                dst_h,
                adjust,
                full_range,
                is_10bit,
            );
            let attachment = self
                .render_pass
                .color_attachments()
                .object_at(0)
                .expect("render pass color attachment 0");
            attachment.set_texture(Some(target));
            attachment.set_load_action(if fills_viewport {
                MTLLoadAction::DontCare
            } else {
                MTLLoadAction::Clear
            });

            let command = self.queue.new_command_buffer();
            let encoder = command.new_render_command_encoder(&self.render_pass);
            // WHY: clear texture immediately so the reusable descriptor never retains a drawable.
            attachment.set_texture(None);

            encoder.set_render_pipeline_state(&self.pipeline);
            encoder.set_vertex_buffer(0, Some(&self.quad_buffer), 0);
            encoder.set_vertex_bytes(
                1,
                std::mem::size_of::<Uniforms>() as u64,
                ptr::addr_of!(uniforms).cast(),
            );
            encoder.set_fragment_bytes(
                1,
                std::mem::size_of::<Uniforms>() as u64,
                ptr::addr_of!(uniforms).cast(),
            );
            encoder.set_fragment_texture(0, Some(y_tex));
            encoder.set_fragment_texture(1, Some(uv_tex));
            encoder.set_fragment_sampler_state(0, Some(&self.sampler));
            encoder.draw_primitives(MTLPrimitiveType::TriangleStrip, 0, 4);

            if self.hud_len > 0 {
                if let Some(atlas) = &self.hud_atlas {
                    let scale = self.hud_scale;
                    let atlas_scale = 2.0 / scale;
                    let char_w = atlas.advance_px * 0.5 * scale;
                    let char_h = (HUD_ATLAS_CELL_H as f32) * 0.5 * scale;
                    let pad_x = 8.0 * scale;
                    let pad_y = 3.0 * scale;
                    let margin_x = 10.0 * scale;
                    let margin_y = 8.0 * scale;
                    let max_pill_w = (dst_w as f32 - margin_x * 2.0).max(char_w + pad_x * 2.0);
                    let pill_w = ((self.hud_len as f32) * char_w + pad_x * 2.0).min(max_pill_w);
                    let pill_h = char_h + pad_y * 2.0;
                    let hud_u = HudUniforms {
                        pill_origin: [margin_x, margin_y],
                        pill_size: [pill_w, pill_h],
                        viewport: [dst_w.max(1) as f32, dst_h.max(1) as f32],
                        pad: [pad_x, pad_y],
                        char_size: [char_w, char_h],
                        atlas_cell: [HUD_ATLAS_CELL_W as f32, HUD_ATLAS_CELL_H as f32],
                        inv_atlas: [1.0 / (HUD_ATLAS_W as f32), 1.0 / (HUD_ATLAS_H as f32)],
                        radius: 6.0 * scale,
                        atlas_scale,
                        len: self.hud_len,
                        _pad0: 0,
                        _pad1: 0,
                        _pad2: 0,
                        chars: self.hud_chars,
                    };
                    encoder.set_render_pipeline_state(&self.hud_pipeline);
                    encoder.set_vertex_bytes(
                        0,
                        std::mem::size_of::<HudUniforms>() as u64,
                        ptr::addr_of!(hud_u).cast(),
                    );
                    encoder.set_fragment_bytes(
                        0,
                        std::mem::size_of::<HudUniforms>() as u64,
                        ptr::addr_of!(hud_u).cast(),
                    );
                    encoder.set_fragment_texture(0, Some(&atlas.texture));
                    encoder.set_fragment_sampler_state(0, Some(&self.sampler));
                    encoder.draw_primitives(MTLPrimitiveType::TriangleStrip, 0, 4);
                }
            }

            encoder.end_encoding();
            if let Some(drawable) = present_drawable {
                command.present_drawable(drawable);
            }
            if let Some(cv_textures) = cv_textures {
                let release_guard = CvTextureRelease::new(cv_textures);
                let handler = block2::RcBlock::new(move |_cb: *mut AnyObject| {
                    release_guard.release_now();
                });
                unsafe {
                    let cb_obj = command.as_ptr() as *mut AnyObject;
                    let _: () = msg_send![cb_obj, addCompletedHandler: &*handler];
                }
            }
            command.commit();
            self.last_present_ns = start.elapsed().as_secs_f64() * 1e9;
            self.post_commit_maintenance();
        }

        // WHY: swap in any newer frame after next_drawable() wait to avoid presenting stale frames.
        pub fn present_to_layer_with_refresh<F>(
            &mut self,
            frame: &mut DecodedFrame,
            adjust: ColorAdjust,
            mut refresh_latest: F,
        ) -> RendererResult<(bool, bool)>
        where
            F: FnMut() -> Option<DecodedFrame>,
        {
            with_autorelease_pool(|| {
                let Some(ptr) = self.layer.next_drawable().map(|d| d as *const MetalDrawableRef) else {
                    return Ok((false, false));
                };
                let mut refreshed = false;
                if let Some(newer) = refresh_latest() {
                    let stale = std::mem::replace(frame, newer);
                    release_frame(&stale);
                    refreshed = true;
                }
                let drawable = unsafe { &*ptr };
                self.present_frame(frame, drawable, adjust)?;
                Ok((true, refreshed))
            })
        }

        pub fn present_frame(
            &mut self,
            frame: &DecodedFrame,
            drawable: &MetalDrawableRef,
            adjust: ColorAdjust,
        ) -> RendererResult<()> {
            let target = drawable.texture();
            let full_range = matches!(frame.pixel_format, PIXEL_FORMAT_NV12_FULL | PIXEL_FORMAT_P010_FULL);
            let (y_format, uv_format, is_p010) = match frame.pixel_format {
                PIXEL_FORMAT_P010_VIDEO | PIXEL_FORMAT_P010_FULL => (MTL_R16_UNORM, MTL_RG16_UNORM, true),
                _ => (MTL_R8_UNORM, MTL_RG8_UNORM, false),
            };
            let src_w = frame.width;
            let src_h = frame.height;
            let plane0_w = unsafe { CVPixelBufferGetWidthOfPlane(frame.pixel_buffer, 0) as u32 };
            let plane0_h = unsafe { CVPixelBufferGetHeightOfPlane(frame.pixel_buffer, 0) as u32 };
            let coded_w = if plane0_w > 0 { plane0_w } else { frame.coded_width.max(src_w) };
            let coded_h = if plane0_h > 0 { plane0_h } else { frame.coded_height.max(src_h) };
            let plane1_w = unsafe { CVPixelBufferGetWidthOfPlane(frame.pixel_buffer, 1) as u32 };
            let plane1_h = unsafe { CVPixelBufferGetHeightOfPlane(frame.pixel_buffer, 1) as u32 };
            let uv_w = if plane1_w > 0 { plane1_w } else { coded_w.div_ceil(2) };
            let uv_h = if plane1_h > 0 { plane1_h } else { coded_h.div_ceil(2) };
            let dst_w = target.width() as u32;
            let dst_h = target.height() as u32;

            let textures = self.cv_texture(frame.pixel_buffer, y_format, 0, coded_w, coded_h).and_then(|y| {
                Ok((y, self.cv_texture(frame.pixel_buffer, uv_format, 1, uv_w, uv_h)?))
            });
            match textures {
                Ok(((y_cv, y_tex_ptr), (uv_cv, uv_ptr))) => {
                    let y_tex = unsafe { &*y_tex_ptr };
                    let uv_tex = unsafe { &*uv_ptr };
                    self.encode(
                        target,
                        Some(drawable),
                        y_tex,
                        uv_tex,
                        Some([y_cv, uv_cv]),
                        src_w,
                        src_h,
                        coded_w,
                        coded_h,
                        frame.crop_x,
                        frame.crop_y,
                        dst_w,
                        dst_h,
                        adjust,
                        full_range,
                        is_p010,
                    );
                    Ok(())
                }
                Err(_) => {
                    let (y_fmt, uv_fmt) = if is_p010 {
                        (MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm)
                    } else {
                        (MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm)
                    };
                    let y_tex = self.upload_plane(frame.pixel_buffer, 0, y_fmt)?;
                    let uv_tex = self.upload_plane(frame.pixel_buffer, 1, uv_fmt)?;
                    self.upload_ring.push_back(y_tex);
                    self.upload_ring.push_back(uv_tex);
                    while self.upload_ring.len() > 8 {
                        self.upload_ring.pop_front();
                    }
                    self.uploaded_textures += 1;
                    let (y_owned, uv_owned): (Texture, Texture) = {
                        let n = self.upload_ring.len();
                        (self.upload_ring[n - 2].clone(), self.upload_ring[n - 1].clone())
                    };
                    self.encode(
                        target,
                        Some(drawable),
                        &y_owned,
                        &uv_owned,
                        None,
                        src_w,
                        src_h,
                        coded_w,
                        coded_h,
                        frame.crop_x,
                        frame.crop_y,
                        dst_w,
                        dst_h,
                        adjust,
                        full_range,
                        is_p010,
                    );
                    Ok(())
                }
            }
        }

        pub fn render_offscreen(&mut self, frame: &DecodedFrame, width: u32, height: u32) -> RendererResult<Texture> {
            with_autorelease_pool(|| {
                let desc = TextureDescriptor::new();
                desc.set_texture_type(MTLTextureType::D2);
                desc.set_pixel_format(MTLPixelFormat::BGRA8Unorm);
                desc.set_width(width as u64);
                desc.set_height(height as u64);
                desc.set_storage_mode(MTLStorageMode::Shared);
                desc.set_usage(MTLTextureUsage::RenderTarget);
                let target = self.device.new_texture(&desc);
                let full_range = matches!(frame.pixel_format, PIXEL_FORMAT_NV12_FULL | PIXEL_FORMAT_P010_FULL);
                let is_p010 = matches!(frame.pixel_format, PIXEL_FORMAT_P010_VIDEO | PIXEL_FORMAT_P010_FULL);
                let (yf, uvf) = if is_p010 {
                    (MTL_R16_UNORM, MTL_RG16_UNORM)
                } else {
                    (MTL_R8_UNORM, MTL_RG8_UNORM)
                };
                let plane0_w = unsafe { CVPixelBufferGetWidthOfPlane(frame.pixel_buffer, 0) as u32 };
                let plane0_h = unsafe { CVPixelBufferGetHeightOfPlane(frame.pixel_buffer, 0) as u32 };
                let coded_w = if plane0_w > 0 { plane0_w } else { frame.coded_width.max(frame.width) };
                let coded_h = if plane0_h > 0 { plane0_h } else { frame.coded_height.max(frame.height) };
                let plane1_w = unsafe { CVPixelBufferGetWidthOfPlane(frame.pixel_buffer, 1) as u32 };
                let plane1_h = unsafe { CVPixelBufferGetHeightOfPlane(frame.pixel_buffer, 1) as u32 };
                let uv_w = if plane1_w > 0 { plane1_w } else { coded_w.div_ceil(2) };
                let uv_h = if plane1_h > 0 { plane1_h } else { coded_h.div_ceil(2) };
                let (y_cv, y_ptr) = self.cv_texture(frame.pixel_buffer, yf, 0, coded_w, coded_h)?;
                let (uv_cv, uv_ptr) = self.cv_texture(frame.pixel_buffer, uvf, 1, uv_w, uv_h)?;
                self.encode(
                    &target,
                    None,
                    unsafe { &*y_ptr },
                    unsafe { &*uv_ptr },
                    Some([y_cv, uv_cv]),
                    frame.width,
                    frame.height,
                    coded_w,
                    coded_h,
                    frame.crop_x,
                    frame.crop_y,
                    width,
                    height,
                    ColorAdjust::default(),
                    full_range,
                    is_p010,
                );
                let sync = self.queue.new_command_buffer();
                sync.commit();
                sync.wait_until_completed();
                Ok(target)
            })
        }

        pub fn readback_bgra(&self, texture: &TextureRef) -> Vec<u8> {
            let w = texture.width() as usize;
            let h = texture.height() as usize;
            let mut out = vec![0u8; w * h * 4];
            texture.get_bytes(out.as_mut_ptr().cast(), (w * 4) as u64, MTLRegion::new_3d(0, 0, 0, w as u64, h as u64, 1), 0);
            out
        }

        pub fn make_test_frame(&self, width: u32, height: u32) -> RendererResult<DecodedFrame> {
            let attrs = unsafe {
                let k1 = cf_string("IOSurfaceProperties");
                let v1 = empty_dict();
                let k2 = cf_string("MetalCompatibility");
                let pairs = [(k1, v1), (k2, kCFBooleanTrue)];
                let d = make_dict(&pairs);
                release(k1);
                release(v1);
                release(k2);
                d
            };
            let mut pb: CVPixelBufferRef = ptr::null_mut();
            let status = unsafe {
                CVPixelBufferCreate(K_CF_ALLOCATOR_DEFAULT, width as usize, height as usize, PIXEL_FORMAT_NV12_VIDEO, attrs, &mut pb)
            };
            release(attrs);
            if status != 0 || pb.is_null() {
                return Err(format!("CVPixelBufferCreate failed ({status})"));
            }
            let locked = unsafe { CVPixelBufferLockBaseAddress(pb, 0) };
            if locked != 0 {
                release(pb.cast());
                return Err("lock failed".to_string());
            }
            unsafe {
                let plane0 = CVPixelBufferGetBaseAddressOfPlane(pb, 0).cast::<u8>();
                let bpr0 = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                let plane1 = CVPixelBufferGetBaseAddressOfPlane(pb, 1).cast::<u8>();
                let bpr1 = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                let h0 = CVPixelBufferGetHeightOfPlane(pb, 0);
                let h1 = CVPixelBufferGetHeightOfPlane(pb, 1);
                let w1 = CVPixelBufferGetWidthOfPlane(pb, 1);
                for y in 0..h0 {
                    for x in 0..width as usize {
                        *plane0.add(y * bpr0 + x) = (16 + (x * 219 / width.max(1) as usize)) as u8;
                    }
                }
                for y in 0..h1 {
                    for x in 0..w1 {
                        *plane1.add(y * bpr1 + x * 2) = 128;
                        *plane1.add(y * bpr1 + x * 2 + 1) = 128;
                    }
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
            }
            Ok(DecodedFrame {
                pixel_buffer: pb,
                width,
                height,
                coded_width: width,
                coded_height: height,
                crop_x: 0,
                crop_y: 0,
                pixel_format: PIXEL_FORMAT_NV12_VIDEO,
                decoded_at: std::time::Instant::now(),
            })
        }

        #[cfg(test)]
        pub(super) fn make_padded_test_frame(
            &self,
            coded_width: u32,
            coded_height: u32,
            crop_x: u32,
            crop_y: u32,
            active_width: u32,
            active_height: u32,
        ) -> RendererResult<DecodedFrame> {
            let attrs = unsafe {
                let k1 = cf_string("IOSurfaceProperties");
                let v1 = empty_dict();
                let k2 = cf_string("MetalCompatibility");
                let pairs = [(k1, v1), (k2, kCFBooleanTrue)];
                let d = make_dict(&pairs);
                release(k1);
                release(v1);
                release(k2);
                d
            };
            let mut pb: CVPixelBufferRef = ptr::null_mut();
            let status = unsafe {
                CVPixelBufferCreate(
                    K_CF_ALLOCATOR_DEFAULT,
                    coded_width as usize,
                    coded_height as usize,
                    PIXEL_FORMAT_NV12_VIDEO,
                    attrs,
                    &mut pb,
                )
            };
            release(attrs);
            if status != 0 || pb.is_null() {
                return Err(format!("CVPixelBufferCreate failed ({status})"));
            }
            let locked = unsafe { CVPixelBufferLockBaseAddress(pb, 0) };
            if locked != 0 {
                release(pb.cast());
                return Err("lock failed".to_string());
            }
            unsafe {
                let plane0 = CVPixelBufferGetBaseAddressOfPlane(pb, 0).cast::<u8>();
                let bpr0 = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                let plane1 = CVPixelBufferGetBaseAddressOfPlane(pb, 1).cast::<u8>();
                let bpr1 = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                let h0 = CVPixelBufferGetHeightOfPlane(pb, 0);
                let h1 = CVPixelBufferGetHeightOfPlane(pb, 1);
                let w1 = CVPixelBufferGetWidthOfPlane(pb, 1);
                let x0 = crop_x as usize;
                let y0 = crop_y as usize;
                let x1 = (crop_x + active_width).min(coded_width) as usize;
                let y1 = (crop_y + active_height).min(coded_height) as usize;
                for y in 0..h0 {
                    for x in 0..coded_width as usize {
                        let inside = x >= x0 && x < x1 && y >= y0 && y < y1;
                        *plane0.add(y * bpr0 + x) = if inside { 210 } else { 16 };
                    }
                }
                for y in 0..h1 {
                    for x in 0..w1 {
                        *plane1.add(y * bpr1 + x * 2) = 128;
                        *plane1.add(y * bpr1 + x * 2 + 1) = 128;
                    }
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
            }
            Ok(DecodedFrame {
                pixel_buffer: pb,
                width: active_width,
                height: active_height,
                coded_width,
                coded_height,
                crop_x,
                crop_y,
                pixel_format: PIXEL_FORMAT_NV12_VIDEO,
                decoded_at: std::time::Instant::now(),
            })
        }
    }

    impl Drop for MetalRenderer {
        fn drop(&mut self) {
            // WHY: drain in-flight command buffers so completion handlers release all CVMetalTextureRefs before freeing the cache.
            let fence = self.queue.new_command_buffer();
            fence.commit();
            fence.wait_until_completed();
            release(self.cache.cast());
        }
    }

    unsafe impl Send for MetalRenderer {}

    // === Dedicated-Thread Display-Synced VSync Presenter ===

    use crate::vt_decoder::FrameSlot;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject, ProtocolObject};
    use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass};
    use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes, NSSize};
    use objc2_quartz_core::{
        CADisplayLink, CAFrameRateRange, CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate,
        CAMetalLayer,
    };
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    struct VsyncShared {
        hud_scale_bits: AtomicU32,
        hud_gen: AtomicU64,
        hud_text: Mutex<Option<String>>,
        preferred_hz_bits: AtomicU32,
        hz_gen: AtomicU64,
        stream_dims: AtomicU64,
        present_ms_bits: AtomicU64,
        present_logged: AtomicBool,
        layer_lock: Mutex<()>,
        pause_requested: AtomicBool,
        pending_drawable_size: AtomicU64,
    }

    impl VsyncShared {
        fn new(initial_scale: f32, preferred_hz: f32) -> Self {
            Self {
                hud_scale_bits: AtomicU32::new(initial_scale.clamp(1.0, 4.0).to_bits()),
                hud_gen: AtomicU64::new(0),
                hud_text: Mutex::new(None),
                preferred_hz_bits: AtomicU32::new(preferred_hz.clamp(60.0, 360.0).to_bits()),
                hz_gen: AtomicU64::new(0),
                stream_dims: AtomicU64::new(0),
                present_ms_bits: AtomicU64::new(f64::NAN.to_bits()),
                present_logged: AtomicBool::new(false),
                layer_lock: Mutex::new(()),
                pause_requested: AtomicBool::new(false),
                pending_drawable_size: AtomicU64::new(0),
            }
        }

        fn set_drawable_size(&self, width: u32, height: u32) {
            let packed = ((width.max(1) as u64) << 32) | (height.max(1) as u64);
            self.pending_drawable_size.store(packed, Ordering::Release);
        }

        fn take_pending_drawable_size(&self) -> Option<(u32, u32)> {
            let packed = self.pending_drawable_size.swap(0, Ordering::AcqRel);
            let w = (packed >> 32) as u32;
            let h = (packed & 0xFFFF_FFFF) as u32;
            if w > 0 && h > 0 { Some((w, h)) } else { None }
        }

        fn with_layer_paused<R>(&self, f: impl FnOnce() -> R) -> R {
            struct PauseReset<'a>(&'a AtomicBool);
            impl Drop for PauseReset<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            self.pause_requested.store(true, Ordering::Release);
            let reset = PauseReset(&self.pause_requested);
            let guard = self.layer_lock.lock().unwrap_or_else(|e| e.into_inner());
            let result = f();
            drop(reset);
            drop(guard);
            result
        }
    }

    struct VsyncRenderState {
        renderer: MetalRenderer,
        slot: Arc<FrameSlot>,
        shared: Arc<VsyncShared>,
        stop: Arc<AtomicBool>,
        adjust: ColorAdjust,
        applied_hud_gen: u64,
        applied_hz_gen: u64,
        prev_target_ts: f64,
        refresh_interval_s: f64,
        ema_pushed: f64,
        high_rate_mode: bool,
        present_ms_ema: Option<f64>,
        present_error_logged: bool,
        phase: PhaseController,
    }

    impl VsyncRenderState {
        fn sync_controls(&mut self) {
            let scale = f32::from_bits(self.shared.hud_scale_bits.load(Ordering::Acquire));
            self.renderer.set_hud_scale(scale);
            let hud_gen = self.shared.hud_gen.load(Ordering::Acquire);
            if hud_gen != self.applied_hud_gen {
                self.applied_hud_gen = hud_gen;
                let text = self.shared.hud_text.lock().unwrap().clone();
                self.renderer.set_hud_text(text.as_deref());
            }
        }

        fn next_frame_for_vblank(
            &mut self,
            now_ca: f64,
            target_ts: f64,
            frame_dt_hint: Option<f64>,
            anchor_early: bool,
        ) -> (Option<DecodedFrame>, f64) {
            self.refresh_interval_s = update_refresh_interval(
                self.refresh_interval_s,
                frame_dt_hint,
                &mut self.prev_target_ts,
                target_ts,
            );

            let margin = vsync_submit_margin_s(self.refresh_interval_s, self.phase.margin_bump_s);
            let effective_margin = if anchor_early {
                (self.refresh_interval_s * 0.55).max(margin)
            } else {
                margin
            };
            let wait_s = (target_ts - effective_margin - now_ca).max(0.0);
            let deadline = Instant::now() + Duration::from_secs_f64(wait_s);
            let late_latch = self.high_rate_mode && !anchor_early;
            self.slot.set_vsync_late_latch(late_latch);

            let (frame, pushed) = self.slot.take_for_vsync(deadline, late_latch, &self.stop);
            if frame.is_some() || pushed > 0 {
                self.ema_pushed = self.ema_pushed * 0.94 + (pushed as f64) * 0.06;
                if !self.high_rate_mode && self.ema_pushed > 1.30 {
                    self.high_rate_mode = true;
                } else if self.high_rate_mode && self.ema_pushed < 1.05 {
                    self.high_rate_mode = false;
                }
            }
            (frame, margin)
        }

        fn record_presented(&mut self, frame: &DecodedFrame) {
            if frame.width > 0 && frame.height > 0 {
                let packed = ((frame.width as u64) << 32) | (frame.height as u64);
                self.shared.stream_dims.store(packed, Ordering::Release);
            }
            if !self.shared.present_logged.swap(true, Ordering::AcqRel) {
                eprintln!(
                    "[present] first vsync frame presented {}x{} pf={:#x}",
                    frame.width, frame.height, frame.pixel_format
                );
            }
            let ms = frame.decoded_at.elapsed().as_secs_f64() * 1000.0;
            let ema = match self.present_ms_ema {
                Some(prev) => prev * 0.8 + ms * 0.2,
                None => ms,
            };
            self.present_ms_ema = Some(ema);
            self.shared.present_ms_bits.store(ema.to_bits(), Ordering::Release);
        }

        fn present_on_metal_link(&mut self, link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            if self.stop.load(Ordering::Acquire)
                || self.slot.is_occluded()
                || self.shared.pause_requested.load(Ordering::Acquire)
            {
                return;
            }
            let hz_gen = self.shared.hz_gen.load(Ordering::Acquire);
            if hz_gen != self.applied_hz_gen {
                self.applied_hz_gen = hz_gen;
                let pref = f32::from_bits(self.shared.preferred_hz_bits.load(Ordering::Acquire)).clamp(60.0, 360.0);
                link.setPreferredFrameRateRange(CAFrameRateRange {
                    minimum: pref,
                    maximum: pref,
                    preferred: pref,
                });
            }

            let now_ca = unsafe { CACurrentMediaTime() };
            let target_ts = update.targetTimestamp();
            let (Some(frame), _) = self.next_frame_for_vblank(now_ca, target_ts, None, false) else {
                return;
            };
            if self.stop.load(Ordering::Acquire) {
                release_frame(&frame);
                return;
            }
            self.sync_controls();
            let present_res = {
                let Ok(_layer_guard) = self.shared.layer_lock.try_lock() else {
                    release_frame(&frame);
                    return;
                };
                if self.stop.load(Ordering::Acquire) || self.shared.pause_requested.load(Ordering::Acquire) {
                    drop(_layer_guard);
                    release_frame(&frame);
                    return;
                }
                if let Some((w, h)) = self.shared.take_pending_drawable_size() {
                    self.renderer.apply_drawable_size(w, h);
                }
                let drawable_obj = update.drawable();
                let drawable_ptr = Retained::as_ptr(&drawable_obj) as *mut _;
                let drawable_ref = unsafe { MetalDrawableRef::from_ptr(drawable_ptr) };
                self.renderer.present_frame(&frame, drawable_ref, self.adjust)
            };
            match present_res {
                Ok(()) => self.record_presented(&frame),
                Err(e) => {
                    if !self.present_error_logged {
                        self.present_error_logged = true;
                        eprintln!("[present] vsync error: {e}");
                    }
                }
            }
            release_frame(&frame);
        }

        fn present_on_ca_link(&mut self, link: &CADisplayLink) {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            if self.slot.is_occluded() || self.shared.pause_requested.load(Ordering::Acquire) {
                self.phase.was_occluded = true;
                return;
            }
            let hz_gen = self.shared.hz_gen.load(Ordering::Acquire);
            if hz_gen != self.applied_hz_gen {
                self.applied_hz_gen = hz_gen;
                let pref = f32::from_bits(self.shared.preferred_hz_bits.load(Ordering::Acquire)).clamp(60.0, 360.0);
                link.setPreferredFrameRateRange(CAFrameRateRange {
                    minimum: pref,
                    maximum: pref,
                    preferred: pref,
                });
            }

            let ds = {
                let Ok(_layer_guard) = self.shared.layer_lock.try_lock() else {
                    self.phase.was_occluded = true;
                    return;
                };
                if self.shared.pause_requested.load(Ordering::Acquire) {
                    self.phase.was_occluded = true;
                    return;
                }
                if let Some((w, h)) = self.shared.take_pending_drawable_size() {
                    self.renderer.apply_drawable_size(w, h);
                }
                self.renderer.layer.drawable_size()
            };
            let (anchor_early, should_probe, is_calibration) =
                match self.phase.step((ds.width.to_bits(), ds.height.to_bits())) {
                    PhaseStep::SkipTick => {
                        let target_ts = link.targetTimestamp();
                        let link_dt = target_ts - link.timestamp();
                        let hint = if (0.002..=0.034).contains(&link_dt) {
                            Some(link_dt)
                        } else {
                            Some(link.duration())
                        };
                        self.refresh_interval_s = update_refresh_interval(
                            self.refresh_interval_s,
                            hint,
                            &mut self.prev_target_ts,
                            target_ts,
                        );
                        eprintln!(
                            "[present] vsync phase heal SkipTick (attempt={} floor_bucket={} margin_ms={:.2})",
                            self.phase.attempts,
                            self.phase.floor_bucket,
                            vsync_submit_margin_s(self.refresh_interval_s, self.phase.margin_bump_s) * 1000.0
                        );
                        return;
                    }
                    PhaseStep::Present {
                        anchor_early,
                        probe,
                        is_calibration,
                    } => (anchor_early, probe, is_calibration),
                };

            let now_ca = unsafe { CACurrentMediaTime() };
            let target_ts = link.targetTimestamp();
            let link_dt = target_ts - link.timestamp();
            let frame_dt_hint = if (0.002..=0.034).contains(&link_dt) {
                Some(link_dt)
            } else {
                Some(link.duration())
            };
            let (Some(mut frame), margin) =
                self.next_frame_for_vblank(now_ca, target_ts, frame_dt_hint, anchor_early)
            else {
                return;
            };
            if self.stop.load(Ordering::Acquire) {
                release_frame(&frame);
                return;
            }
            self.sync_controls();
            let present_res = {
                let Ok(_layer_guard) = self.shared.layer_lock.try_lock() else {
                    self.phase.was_occluded = true;
                    release_frame(&frame);
                    return;
                };
                if self.stop.load(Ordering::Acquire) || self.shared.pause_requested.load(Ordering::Acquire) {
                    self.phase.was_occluded = true;
                    drop(_layer_guard);
                    release_frame(&frame);
                    return;
                }
                if let Some((w, h)) = self.shared.take_pending_drawable_size() {
                    self.renderer.apply_drawable_size(w, h);
                }
                let nd_start = Instant::now();
                if let Some(drawable) = self.renderer.layer.next_drawable() {
                    if nd_start.elapsed() > Duration::from_micros(1500) {
                        self.phase.request_probe_soon();
                    }
                    if let Some(newer) = self.slot.take_latest_vsync_nonblocking() {
                        let stale = std::mem::replace(&mut frame, newer);
                        release_frame(&stale);
                    }
                    let drawable_ptr = drawable as *const MetalDrawableRef;
                    if should_probe {
                        let monitor = self.phase.monitor.clone();
                        let refresh_interval_s = self.refresh_interval_s;
                        let commit_ca = unsafe { CACurrentMediaTime() };
                        let was_late_commit = !anchor_early && (target_ts - commit_ca) < (margin + 0.0015);
                        let handler = block2::RcBlock::new(move |dr: *mut AnyObject| {
                            if dr.is_null() {
                                return;
                            }
                            let pt: f64 = unsafe { msg_send![dr, presentedTime] };
                            if pt > 0.0 {
                                monitor.record(pt - target_ts, refresh_interval_s, is_calibration, was_late_commit);
                            }
                        });
                        unsafe {
                            let dr_obj = drawable_ptr as *mut AnyObject;
                            let _: () = msg_send![dr_obj, addPresentedHandler: &*handler];
                        }
                    }
                    Some(
                        self.renderer
                            .present_frame(&frame, unsafe { &*drawable_ptr }, self.adjust),
                    )
                } else {
                    None
                }
            };
            if let Some(res) = present_res {
                match res {
                    Ok(()) => {
                        self.phase.note_presented(is_calibration);
                        if let Some((floor_bucket, lag_ms)) = self.phase.take_lock_log() {
                            eprintln!(
                                "[present] vsync phase locked floor_bucket={floor_bucket} lag_ms={lag_ms:.2} refresh_ms={:.2} margin_ms={:.2} high_rate={}",
                                self.refresh_interval_s * 1000.0,
                                margin * 1000.0,
                                self.high_rate_mode
                            );
                        }
                        self.record_presented(&frame);
                    }
                    Err(e) => {
                        if !self.present_error_logged {
                            self.present_error_logged = true;
                            eprintln!("[present] vsync error: {e}");
                        }
                    }
                }
            }
            release_frame(&frame);
        }
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = Cell<*mut VsyncRenderState>]
        struct CaDisplayLinkTarget;

        impl CaDisplayLinkTarget {
            #[unsafe(method(onTick:))]
            fn on_tick(&self, link: &CADisplayLink) {
                let state_ptr = self.ivars().get();
                if state_ptr.is_null() {
                    return;
                }
                with_autorelease_pool(|| {
                    let state = unsafe { &mut *state_ptr };
                    state.present_on_ca_link(link);
                });
            }
        }
    );

    impl CaDisplayLinkTarget {
        fn new(state_ptr: *mut VsyncRenderState) -> Retained<Self> {
            let this = Self::alloc().set_ivars(Cell::new(state_ptr));
            unsafe { msg_send![super(this), init] }
        }
    }

    fn run_ca_display_link_loop(
        state: Box<VsyncRenderState>,
        link: Retained<CADisplayLink>,
        target: Retained<CaDisplayLinkTarget>,
        run_loop_slot: Arc<Mutex<Option<usize>>>,
    ) {
        with_autorelease_pool(|| {
            let rl = unsafe { CFRunLoopGetCurrent() };
            retain(rl.cast());
            {
                let mut guard = run_loop_slot.lock().unwrap();
                if state.stop.load(Ordering::Acquire) {
                    drop(guard);
                    target.ivars().set(ptr::null_mut());
                    link.invalidate();
                    release(rl.cast());
                    return;
                }
                *guard = Some(rl as usize);
            }

            let ns_rl = NSRunLoop::currentRunLoop();
            unsafe {
                link.addToRunLoop_forMode(&ns_rl, NSRunLoopCommonModes);
                while !state.stop.load(Ordering::Acquire) {
                    CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 0);
                }
            }

            {
                let mut guard = run_loop_slot.lock().unwrap();
                *guard = None;
            }
            target.ivars().set(ptr::null_mut());
            link.invalidate();
            drop(link);
            drop(target);
            release(rl.cast());
        });
        drop(state);
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = Cell<*mut VsyncRenderState>]
        struct MetalDisplayLinkDelegate;

        unsafe impl CAMetalDisplayLinkDelegate for MetalDisplayLinkDelegate {
            #[unsafe(method(metalDisplayLink:needsUpdate:))]
            fn metal_display_link_needs_update(
                &self,
                link: &CAMetalDisplayLink,
                update: &CAMetalDisplayLinkUpdate,
            ) {
                let state_ptr = self.ivars().get();
                if state_ptr.is_null() {
                    return;
                }
                with_autorelease_pool(|| {
                    let state = unsafe { &mut *state_ptr };
                    state.present_on_metal_link(link, update);
                });
            }
        }
    );

    impl MetalDisplayLinkDelegate {
        fn new(state_ptr: *mut VsyncRenderState) -> Retained<Self> {
            let this = Self::alloc().set_ivars(Cell::new(state_ptr));
            unsafe { msg_send![super(this), init] }
        }
    }

    fn run_metal_display_link_loop(
        mut state: VsyncRenderState,
        run_loop_slot: Arc<Mutex<Option<usize>>>,
        preferred_hz: f32,
    ) {
        with_autorelease_pool(|| {
            let layer_ref: &CAMetalLayer =
                unsafe { &*(state.renderer.layer_ptr().cast::<CAMetalLayer>()) };
            let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), layer_ref);
            let pref = preferred_hz.clamp(60.0, 360.0);
            link.setPreferredFrameLatency(1.0);
            link.setPreferredFrameRateRange(CAFrameRateRange {
                minimum: pref,
                maximum: pref,
                preferred: pref,
            });
            let state_ptr: *mut VsyncRenderState = &mut state;
            let delegate = MetalDisplayLinkDelegate::new(state_ptr);
            let proto: &ProtocolObject<dyn CAMetalDisplayLinkDelegate> = ProtocolObject::from_ref(&*delegate);
            link.setDelegate(Some(proto));

            let rl = unsafe { CFRunLoopGetCurrent() };
            retain(rl.cast());
            {
                let mut guard = run_loop_slot.lock().unwrap();
                if state.stop.load(Ordering::Acquire) {
                    drop(guard);
                    delegate.ivars().set(ptr::null_mut());
                    link.invalidate();
                    release(rl.cast());
                    return;
                }
                *guard = Some(rl as usize);
            }

            let ns_rl = NSRunLoop::currentRunLoop();
            unsafe {
                link.addToRunLoop_forMode(&ns_rl, NSRunLoopCommonModes);
                while !state.stop.load(Ordering::Acquire) {
                    CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 0);
                }
            }

            {
                let mut guard = run_loop_slot.lock().unwrap();
                *guard = None;
            }
            delegate.ivars().set(ptr::null_mut());
            link.setDelegate(None);
            link.invalidate();
            release(rl.cast());
        });
    }

    struct CvTick {
        state: Mutex<(u64, f64)>,
        cv: Condvar,
    }

    unsafe extern "C" fn cv_display_link_cb(
        display_link: CVDisplayLinkRef,
        _in_now: *const c_void,
        _in_output_time: *const c_void,
        _flags_in: u64,
        _flags_out: *mut u64,
        user_info: *mut c_void,
    ) -> i32 {
        if user_info.is_null() {
            return 0;
        }
        let tick = &*(user_info.cast::<CvTick>());
        let period = CVDisplayLinkGetActualOutputVideoRefreshPeriod(display_link);
        let period_s = if period > 0.002 && period < 0.034 {
            period
        } else {
            1.0 / 60.0
        };
        let mut g = tick.state.lock().unwrap();
        g.0 = g.0.wrapping_add(1);
        g.1 = period_s;
        drop(g);
        tick.cv.notify_one();
        0
    }

    fn run_cv_display_link_loop(mut state: VsyncRenderState) {
        let tick = Box::new(CvTick {
            state: Mutex::new((0, state.refresh_interval_s)),
            cv: Condvar::new(),
        });
        let tick_ptr: *mut c_void = (&*tick as *const CvTick as *mut CvTick).cast();
        let mut dl: CVDisplayLinkRef = ptr::null_mut();
        let created = unsafe { CVDisplayLinkCreateWithActiveCGDisplays(&mut dl) };
        if created != 0 || dl.is_null() {
            return;
        }
        unsafe {
            let _ = CVDisplayLinkSetOutputCallback(dl, cv_display_link_cb, tick_ptr);
            let _ = CVDisplayLinkStart(dl);
        }

        let mut last_seq = 0u64;
        while !state.stop.load(Ordering::Acquire) {
            let period_s = {
                let mut g = tick.state.lock().unwrap();
                while g.0 == last_seq && !state.stop.load(Ordering::Acquire) {
                    let (next_g, _) = tick.cv.wait_timeout(g, Duration::from_millis(50)).unwrap();
                    g = next_g;
                }
                last_seq = g.0;
                g.1
            };
            if state.stop.load(Ordering::Acquire) {
                break;
            }
            if state.slot.is_occluded() || state.shared.pause_requested.load(Ordering::Acquire) {
                continue;
            }
            let now_ca = unsafe { CACurrentMediaTime() };
            let target_ts = now_ca + period_s * 0.78;
            let (Some(mut frame), _) = state.next_frame_for_vblank(now_ca, target_ts, Some(period_s), false) else {
                continue;
            };
            if state.stop.load(Ordering::Acquire) {
                release_frame(&frame);
                break;
            }
            state.sync_controls();
            let present_res = with_autorelease_pool(|| {
                let Ok(_layer_guard) = state.shared.layer_lock.try_lock() else {
                    return None;
                };
                if state.stop.load(Ordering::Acquire) || state.shared.pause_requested.load(Ordering::Acquire) {
                    return None;
                }
                if let Some((w, h)) = state.shared.take_pending_drawable_size() {
                    state.renderer.apply_drawable_size(w, h);
                }
                if let Some(drawable) = state.renderer.layer.next_drawable() {
                    if let Some(newer) = state.slot.take_latest_vsync_nonblocking() {
                        let stale = std::mem::replace(&mut frame, newer);
                        release_frame(&stale);
                    }
                    let drawable_ptr = drawable as *const MetalDrawableRef;
                    Some(
                        state
                            .renderer
                            .present_frame(&frame, unsafe { &*drawable_ptr }, state.adjust),
                    )
                } else {
                    None
                }
            });
            if let Some(res) = present_res {
                match res {
                    Ok(()) => state.record_presented(&frame),
                    Err(e) => {
                        if !state.present_error_logged {
                            state.present_error_logged = true;
                            eprintln!("[present] vsync cv error: {e}");
                        }
                    }
                }
            }
            release_frame(&frame);
        }

        unsafe {
            let _ = CVDisplayLinkStop(dl);
            CVDisplayLinkRelease(dl);
        }
        drop(tick);
    }

    pub struct VsyncPresenter {
        slot: Arc<FrameSlot>,
        shared: Arc<VsyncShared>,
        stop: Arc<AtomicBool>,
        run_loop: Arc<Mutex<Option<usize>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl VsyncPresenter {
        pub fn start(
            renderer: MetalRenderer,
            slot: Arc<FrameSlot>,
            adjust: ColorAdjust,
            initial_scale: f32,
            preferred_hz: f32,
        ) -> Self {
            Self::start_for_window(renderer, slot, adjust, initial_scale, preferred_hz, None)
        }

        pub fn start_for_window(
            renderer: MetalRenderer,
            slot: Arc<FrameSlot>,
            adjust: ColorAdjust,
            initial_scale: f32,
            preferred_hz: f32,
            ns_window: Option<*mut c_void>,
        ) -> Self {
            let hz = preferred_hz.clamp(60.0, 360.0);
            slot.set_vsync_mode(true);
            let shared = Arc::new(VsyncShared::new(initial_scale, hz));
            let stop = Arc::new(AtomicBool::new(false));
            let run_loop = Arc::new(Mutex::new(None));

            let mut state = Box::new(VsyncRenderState {
                renderer,
                slot: slot.clone(),
                shared: shared.clone(),
                stop: stop.clone(),
                adjust,
                applied_hud_gen: 0,
                applied_hz_gen: 0,
                prev_target_ts: 0.0,
                refresh_interval_s: 1.0 / hz as f64,
                ema_pushed: 1.0,
                high_rate_mode: false,
                present_ms_ema: None,
                present_error_logged: false,
                phase: PhaseController::new(),
            });

            // WHY: NSWindow CADisplayLink + layer.nextDrawable avoids CAMetalDisplayLink's +1 VSync pipeline latency (~15-18 ms faster) while preserving ProMotion.
            let ca_link_pair: Option<(usize, usize)> = ns_window
                .filter(|p| !p.is_null())
                .and_then(|win_ptr| {
                    with_autorelease_pool(|| unsafe {
                        let win: &AnyObject = &*(win_ptr.cast::<AnyObject>());
                        let responds: bool = msg_send![win, respondsToSelector: sel!(displayLinkWithTarget:selector:)];
                        if !responds {
                            return None;
                        }
                        let state_ptr: *mut VsyncRenderState = &mut *state;
                        let target = CaDisplayLinkTarget::new(state_ptr);
                        let link: Option<Retained<CADisplayLink>> =
                            msg_send![win, displayLinkWithTarget: &*target, selector: sel!(onTick:)];
                        let link = link?;
                        link.setPreferredFrameRateRange(CAFrameRateRange {
                            minimum: hz,
                            maximum: hz,
                            preferred: hz,
                        });
                        Some((Retained::into_raw(link) as usize, Retained::into_raw(target) as usize))
                    })
                });

            let rl_slot = run_loop.clone();
            let handle = match std::thread::Builder::new().name("vsync-present".into()).spawn(move || {
                crate::promote_current_thread_interactive();
                if let Some((link_raw, target_raw)) = ca_link_pair {
                    let link = unsafe { Retained::from_raw(link_raw as *mut CADisplayLink) };
                    let target = unsafe { Retained::from_raw(target_raw as *mut CaDisplayLinkTarget) };
                    if let (Some(link), Some(target)) = (link, target) {
                        eprintln!("[present] vsync backend=CADisplayLink hz={hz:.1}");
                        run_ca_display_link_loop(state, link, target, rl_slot);
                        return;
                    }
                }
                if AnyClass::get(c"CAMetalDisplayLink").is_some() {
                    eprintln!("[present] vsync backend=CAMetalDisplayLink hz={hz:.1}");
                    run_metal_display_link_loop(*state, rl_slot, hz);
                } else {
                    eprintln!("[present] vsync backend=CVDisplayLink hz={hz:.1}");
                    run_cv_display_link_loop(*state);
                }
            }) {
                Ok(h) => Some(h),
                Err(_) => {
                    if let Some((link_raw, target_raw)) = ca_link_pair {
                        unsafe {
                            if let Some(target) = Retained::from_raw(target_raw as *mut CaDisplayLinkTarget) {
                                target.ivars().set(ptr::null_mut());
                            }
                            if let Some(link) = Retained::from_raw(link_raw as *mut CADisplayLink) {
                                link.invalidate();
                            }
                        }
                    }
                    None
                }
            };

            Self {
                slot,
                shared,
                stop,
                run_loop,
                handle,
            }
        }

        pub fn set_hud_scale(&self, scale: f32) {
            if scale.is_finite() && scale > 0.25 {
                self.shared
                    .hud_scale_bits
                    .store(scale.clamp(1.0, 4.0).to_bits(), Ordering::Release);
            }
        }

        pub fn set_hud_text(&self, text: Option<&str>) {
            *self.shared.hud_text.lock().unwrap() = text.filter(|s| !s.is_empty()).map(str::to_string);
            self.shared.hud_gen.fetch_add(1, Ordering::Release);
        }

        pub fn set_preferred_hz(&self, hz: f32) {
            if hz.is_finite() && hz >= 30.0 {
                self.shared
                    .preferred_hz_bits
                    .store(hz.clamp(60.0, 360.0).to_bits(), Ordering::Release);
                self.shared.hz_gen.fetch_add(1, Ordering::Release);
            }
        }

        pub fn set_drawable_size(&self, width: u32, height: u32) {
            self.shared.set_drawable_size(width, height);
        }

        pub fn with_layer_paused<R>(&self, f: impl FnOnce() -> R) -> R {
            self.shared.with_layer_paused(f)
        }

        pub fn stream_dims(&self) -> Option<(u32, u32)> {
            let packed = self.shared.stream_dims.load(Ordering::Acquire);
            let w = (packed >> 32) as u32;
            let h = (packed & 0xFFFF_FFFF) as u32;
            if w > 0 && h > 0 { Some((w, h)) } else { None }
        }

        pub fn present_ms(&self) -> Option<f64> {
            let v = f64::from_bits(self.shared.present_ms_bits.load(Ordering::Acquire));
            if v.is_finite() { Some(v) } else { None }
        }
    }

    impl Drop for VsyncPresenter {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.slot.wake_vsync();
            {
                let guard = self.run_loop.lock().unwrap();
                if let Some(rl_ptr) = *guard {
                    unsafe {
                        CFRunLoopStop(rl_ptr as CFRunLoopRef);
                        CFRunLoopWakeUp(rl_ptr as CFRunLoopRef);
                    }
                }
            }
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            self.slot.set_vsync_mode(false);
        }
    }

    // === Dedicated-Thread Immediate (VSync OFF) Presenter ===

    pub struct ImmediatePresenter {
        slot: Arc<FrameSlot>,
        shared: Arc<VsyncShared>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ImmediatePresenter {
        pub fn start(
            mut renderer: MetalRenderer,
            slot: Arc<FrameSlot>,
            adjust: ColorAdjust,
            initial_scale: f32,
        ) -> Self {
            slot.set_vsync_mode(false);
            let shared = Arc::new(VsyncShared::new(initial_scale, 60.0));
            let stop = Arc::new(AtomicBool::new(false));
            let slot_bg = slot.clone();
            let shared_bg = shared.clone();
            let stop_bg = stop.clone();

            // WHY: off-main-thread immediate presentation keeps 1000 Hz input free of next_drawable waits and prevents AppKit bursts from dropping 120 FPS frames.
            let handle = std::thread::Builder::new()
                .name("present-imm".into())
                .spawn(move || {
                    crate::promote_current_thread_interactive();
                    let mut applied_hud_gen = 0u64;
                    let mut present_ms_ema: Option<f64> = None;
                    let mut present_error_logged = false;

                    while let Some(mut frame) = slot_bg.wait_take_latest(&stop_bg) {
                        if stop_bg.load(Ordering::Acquire) {
                            release_frame(&frame);
                            break;
                        }
                        if shared_bg.pause_requested.load(Ordering::Acquire) {
                            release_frame(&frame);
                            continue;
                        }
                        let scale = f32::from_bits(shared_bg.hud_scale_bits.load(Ordering::Acquire));
                        renderer.set_hud_scale(scale);
                        let hud_gen = shared_bg.hud_gen.load(Ordering::Acquire);
                        if hud_gen != applied_hud_gen {
                            applied_hud_gen = hud_gen;
                            let text = shared_bg.hud_text.lock().unwrap().clone();
                            renderer.set_hud_text(text.as_deref());
                        }
                        let present_res = {
                            let Ok(_layer_guard) = shared_bg.layer_lock.try_lock() else {
                                release_frame(&frame);
                                continue;
                            };
                            if stop_bg.load(Ordering::Acquire) || shared_bg.pause_requested.load(Ordering::Acquire) {
                                drop(_layer_guard);
                                release_frame(&frame);
                                continue;
                            }
                            if let Some((w, h)) = shared_bg.take_pending_drawable_size() {
                                with_autorelease_pool(|| renderer.apply_drawable_size(w, h));
                            }
                            renderer.present_to_layer_with_refresh(&mut frame, adjust, || {
                                slot_bg.take_latest_if_visible()
                            })
                        };
                        match present_res {
                            Ok((true, refreshed)) => {
                                if refreshed && !slot_bg.is_occluded() && slot_bg.is_focused() {
                                    slot_bg.dropped_stale.fetch_add(1, Ordering::Relaxed);
                                }
                                if frame.width > 0 && frame.height > 0 {
                                    let packed = ((frame.width as u64) << 32) | (frame.height as u64);
                                    shared_bg.stream_dims.store(packed, Ordering::Release);
                                }
                                if !shared_bg.present_logged.swap(true, Ordering::AcqRel) {
                                    eprintln!(
                                        "[present] first frame presented {}x{} pf={:#x}",
                                        frame.width, frame.height, frame.pixel_format
                                    );
                                }
                                let ms = frame.decoded_at.elapsed().as_secs_f64() * 1000.0;
                                let ema = match present_ms_ema {
                                    Some(prev) => prev * 0.8 + ms * 0.2,
                                    None => ms,
                                };
                                present_ms_ema = Some(ema);
                                shared_bg.present_ms_bits.store(ema.to_bits(), Ordering::Release);
                            }
                            Ok((false, _)) => {
                                if !present_error_logged {
                                    present_error_logged = true;
                                    eprintln!("[present] no drawable available");
                                }
                            }
                            Err(e) => {
                                if !present_error_logged {
                                    present_error_logged = true;
                                    eprintln!("[present] error: {e}");
                                }
                            }
                        }
                        release_frame(&frame);
                    }
                })
                .ok();

            Self {
                slot,
                shared,
                stop,
                handle,
            }
        }

        pub fn set_hud_scale(&self, scale: f32) {
            if scale.is_finite() && scale > 0.25 {
                self.shared
                    .hud_scale_bits
                    .store(scale.clamp(1.0, 4.0).to_bits(), Ordering::Release);
            }
        }

        pub fn set_hud_text(&self, text: Option<&str>) {
            *self.shared.hud_text.lock().unwrap() = text.filter(|s| !s.is_empty()).map(str::to_string);
            self.shared.hud_gen.fetch_add(1, Ordering::Release);
        }

        pub fn set_drawable_size(&self, width: u32, height: u32) {
            self.shared.set_drawable_size(width, height);
        }

        pub fn with_layer_paused<R>(&self, f: impl FnOnce() -> R) -> R {
            self.shared.with_layer_paused(f)
        }

        pub fn stream_dims(&self) -> Option<(u32, u32)> {
            let packed = self.shared.stream_dims.load(Ordering::Acquire);
            let w = (packed >> 32) as u32;
            let h = (packed & 0xFFFF_FFFF) as u32;
            if w > 0 && h > 0 { Some((w, h)) } else { None }
        }

        pub fn present_ms(&self) -> Option<f64> {
            let v = f64::from_bits(self.shared.present_ms_bits.load(Ordering::Acquire));
            if v.is_finite() { Some(v) } else { None }
        }
    }

    impl Drop for ImmediatePresenter {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.slot.wake_all();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;

    pub struct DummyTexture;

    pub struct MetalRenderer {
        pub zero_copy_textures: u64,
        pub uploaded_textures: u64,
        pub last_present_ns: f64,
    }

    impl MetalRenderer {
        pub fn new() -> Result<Self, String> {
            Self::new_with_vsync(false)
        }

        pub fn new_with_vsync(_vsync: bool) -> Result<Self, String> {
            Err("Metal requires macOS".to_string())
        }

        pub fn set_hud_scale(&mut self, _scale: f32) {}

        pub fn set_hud_text(&mut self, _text: Option<&str>) {}

        pub fn layer_ptr(&self) -> *mut c_void {
            ptr::null_mut()
        }

        pub fn present_to_layer_with_refresh<F>(
            &mut self,
            _frame: &mut DecodedFrame,
            _adjust: ColorAdjust,
            _refresh_latest: F,
        ) -> Result<(bool, bool), String>
        where
            F: FnMut() -> Option<DecodedFrame>,
        {
            Err("Metal requires macOS".to_string())
        }

        pub fn render_offscreen(&mut self, _frame: &DecodedFrame, _width: u32, _height: u32) -> Result<DummyTexture, String> {
            Err("Metal requires macOS".to_string())
        }

        pub fn readback_bgra(&self, _texture: &DummyTexture) -> Vec<u8> {
            Vec::new()
        }

        pub fn make_test_frame(&self, _width: u32, _height: u32) -> Result<DecodedFrame, String> {
            Err("Metal requires macOS".to_string())
        }
    }

    pub struct VsyncPresenter;

    impl VsyncPresenter {
        pub fn start(
            _renderer: MetalRenderer,
            _slot: std::sync::Arc<crate::vt_decoder::FrameSlot>,
            _adjust: ColorAdjust,
            _initial_scale: f32,
            _preferred_hz: f32,
        ) -> Self {
            Self
        }

        pub fn start_for_window(
            _renderer: MetalRenderer,
            _slot: std::sync::Arc<crate::vt_decoder::FrameSlot>,
            _adjust: ColorAdjust,
            _initial_scale: f32,
            _preferred_hz: f32,
            _ns_window: Option<*mut c_void>,
        ) -> Self {
            Self
        }

        pub fn set_hud_scale(&self, _scale: f32) {}

        pub fn set_hud_text(&self, _text: Option<&str>) {}

        pub fn set_preferred_hz(&self, _hz: f32) {}

        pub fn set_drawable_size(&self, _width: u32, _height: u32) {}

        pub fn with_layer_paused<R>(&self, f: impl FnOnce() -> R) -> R {
            f()
        }

        pub fn stream_dims(&self) -> Option<(u32, u32)> {
            None
        }

        pub fn present_ms(&self) -> Option<f64> {
            None
        }
    }

    pub struct ImmediatePresenter;

    impl ImmediatePresenter {
        pub fn start(
            _renderer: MetalRenderer,
            _slot: std::sync::Arc<crate::vt_decoder::FrameSlot>,
            _adjust: ColorAdjust,
            _initial_scale: f32,
        ) -> Self {
            Self
        }

        pub fn set_hud_scale(&self, _scale: f32) {}

        pub fn set_hud_text(&self, _text: Option<&str>) {}

        pub fn set_drawable_size(&self, _width: u32, _height: u32) {}

        pub fn with_layer_paused<R>(&self, f: impl FnOnce() -> R) -> R {
            f()
        }

        pub fn stream_dims(&self) -> Option<(u32, u32)> {
            None
        }

        pub fn present_ms(&self) -> Option<f64> {
            None
        }
    }
}

pub use imp::{ImmediatePresenter, MetalRenderer, VsyncPresenter};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt709_video_range_black_and_white_levels() {
        let rows = yuv_rows(false, false);
        let y_black = 16.0f32 / 255.0;
        let y_white = 235.0f32 / 255.0;
        for row in &rows {
            let b = row[0] * y_black + row[3];
            let w = row[0] * y_white + row[3];
            assert!(b.abs() < 1e-5);
            assert!((w - 1.0).abs() < 1e-5);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_hud_renders_upright_glyphs_in_single_pass() {
        let mut renderer = MetalRenderer::new().expect("renderer");
        let frame = renderer.make_test_frame(640, 360).expect("test frame");
        renderer.set_hud_scale(2.0);
        renderer.set_hud_text(Some("TTTTTTTTTT"));
        let tex = renderer.render_offscreen(&frame, 640, 360).expect("offscreen");
        let pixels = renderer.readback_bgra(&tex);
        release_test_frame(&frame);

        let mut top_sum: u64 = 0;
        let mut bot_sum: u64 = 0;
        for y in 22..36usize {
            for x in 36..170usize {
                top_sum += pixels[(y * 640 + x) * 4 + 2] as u64;
            }
        }
        for y in 36..50usize {
            for x in 36..170usize {
                bot_sum += pixels[(y * 640 + x) * 4 + 2] as u64;
            }
        }
        assert!(top_sum > 20_000, "HUD glyphs did not render bright pixels (top_sum={top_sum})");
        assert!(
            top_sum > bot_sum,
            "HUD glyphs appear vertically inverted (top_sum={top_sum}, bot_sum={bot_sum})"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vsync_presenter_starts_updates_and_stops_cleanly() {
        let renderer = MetalRenderer::new_with_vsync(true).expect("vsync renderer");
        let slot = crate::vt_decoder::FrameSlot::new();
        let frame = renderer.make_test_frame(320, 180).expect("test frame");
        slot.store_frame(frame);
        let presenter = VsyncPresenter::start(renderer, slot.clone(), ColorAdjust::default(), 2.0, 60.0);
        presenter.set_hud_scale(2.0);
        presenter.set_hud_text(Some("60 fps"));
        presenter.set_preferred_hz(120.0);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let t0 = std::time::Instant::now();
        drop(presenter);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(1),
            "VsyncPresenter drop took too long: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn vsync_phase_controller_calibrates_floor_heals_backs_off_and_rearms() {
        let mut pc = PhaseController::new();
        let ds1 = (2624.0f64.to_bits(), 1640.0f64.to_bits());
        let ds2 = (1920.0f64.to_bits(), 1080.0f64.to_bits());
        let refresh_interval_s = 1.0 / 60.0;

        assert_eq!(lag_bucket(0.0005, refresh_interval_s), 0);
        assert_eq!(lag_bucket(0.0167, refresh_interval_s), 1);
        assert_eq!(lag_bucket(0.0334, refresh_interval_s), 2);
        assert_eq!(lag_bucket(0.0501, refresh_interval_s), 3);

        for i in 0..15 {
            let step = pc.step(ds1);
            assert_eq!(
                step,
                PhaseStep::Present {
                    anchor_early: i < 3,
                    probe: false,
                    is_calibration: false,
                }
            );
            pc.note_presented(false);
        }

        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: true,
                probe: true,
                is_calibration: true,
            }
        );
        pc.note_presented(true);

        pc.monitor.record(0.0167, refresh_interval_s, true, false);
        let step = pc.step(ds1);
        assert_eq!(
            step,
            PhaseStep::Present {
                anchor_early: false,
                probe: true,
                is_calibration: false,
            }
        );
        assert_eq!(pc.floor_bucket, 1);
        assert!(pc.steady);
        assert_eq!(pc.take_lock_log().map(|(b, _)| b), Some(1));
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: false,
                probe: false,
                is_calibration: false,
            }
        );

        pc.monitor.record(0.0334, refresh_interval_s, false, true);
        pc.monitor.record(0.0334, refresh_interval_s, false, true);
        assert_eq!(pc.step(ds1), PhaseStep::SkipTick);
        assert!((pc.margin_bump_s - 0.0005).abs() < 1e-6);
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: true,
                probe: false,
                is_calibration: false,
            }
        );
        pc.note_presented(false);
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: true,
                probe: false,
                is_calibration: false,
            }
        );
        pc.note_presented(false);

        for _ in 0..27 {
            assert_eq!(
                pc.step(ds1),
                PhaseStep::Present {
                    anchor_early: false,
                    probe: false,
                    is_calibration: false,
                }
            );
        }
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: false,
                probe: true,
                is_calibration: false,
            }
        );
        pc.monitor.record(0.0167, refresh_interval_s, false, false);
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: false,
                probe: true,
                is_calibration: false,
            }
        );
        assert!(pc.steady);

        for attempt in 0..3 {
            pc.monitor.record(0.0334, refresh_interval_s, false, false);
            pc.monitor.record(0.0334, refresh_interval_s, false, false);
            assert_eq!(pc.step(ds1), PhaseStep::SkipTick);
            let wait = if attempt < 2 { 30 } else { 180 };
            for tick in 0..wait {
                let s = pc.step(ds1);
                if tick + 1 < wait {
                    assert!(matches!(s, PhaseStep::Present { probe: false, .. }));
                }
                pc.note_presented(false);
            }
        }
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: true,
                probe: true,
                is_calibration: true,
            }
        );
        pc.note_presented(true);
        pc.monitor.record(0.0005, refresh_interval_s, true, false);
        let _ = pc.step(ds1);
        assert_eq!(pc.floor_bucket, 0);
        pc.monitor.record(0.0167, refresh_interval_s, false, false);
        pc.monitor.record(0.0167, refresh_interval_s, false, false);
        assert_eq!(pc.step(ds1), PhaseStep::SkipTick);

        pc.was_occluded = true;
        for _ in 0..15 {
            assert!(matches!(pc.step(ds1), PhaseStep::Present { probe: false, .. }));
            pc.note_presented(false);
        }
        assert_eq!(pc.margin_bump_s, 0.0);
        assert_eq!(
            pc.step(ds1),
            PhaseStep::Present {
                anchor_early: true,
                probe: true,
                is_calibration: true,
            }
        );
        pc.note_presented(true);
        pc.monitor.record(0.0334, refresh_interval_s, true, false);
        let _ = pc.step(ds1);
        assert_eq!(pc.floor_bucket, 1, "calibration must never accept >=2 VSyncs as floor");

        for _ in 0..15 {
            assert!(matches!(pc.step(ds2), PhaseStep::Present { probe: false, .. }));
            pc.note_presented(false);
        }
        assert_eq!(
            pc.step(ds2),
            PhaseStep::Present {
                anchor_early: true,
                probe: true,
                is_calibration: true,
            }
        );
    }

    #[test]
    fn vsync_refresh_interval_ignores_skipped_tick_gaps() {
        let mut prev = 1.0;
        let t60 = 1.0 / 60.0;
        let mut interval = t60;
        interval = update_refresh_interval(interval, None, &mut prev, 1.0 + 2.0 * t60);
        assert!((interval - t60).abs() < 1e-6);
        let t120 = 1.0 / 120.0;
        let next_ts = prev + 3.0 * t120;
        interval = update_refresh_interval(interval, Some(t120), &mut prev, next_ts);
        assert!(interval < t60);
        assert!((vsync_submit_margin_s(t60, 0.0) - 0.0040).abs() < 1e-4);
        assert!((vsync_submit_margin_s(t60, 0.0020) - 0.0060).abs() < 1e-4);
        assert!((vsync_submit_margin_s(t120, 0.0) - 0.0024).abs() < 1e-4);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn immediate_presenter_starts_updates_and_stops_cleanly() {
        let renderer = MetalRenderer::new_with_vsync(false).expect("immediate renderer");
        let slot = crate::vt_decoder::FrameSlot::new();
        let frame = renderer.make_test_frame(320, 180).expect("test frame");
        slot.store_frame(frame);
        let presenter = ImmediatePresenter::start(renderer, slot.clone(), ColorAdjust::default(), 2.0);
        presenter.set_hud_scale(2.0);
        presenter.set_hud_text(Some("120 fps"));
        std::thread::sleep(std::time::Duration::from_millis(30));
        let t0 = std::time::Instant::now();
        drop(presenter);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(1),
            "ImmediatePresenter drop took too long: {:?}",
            t0.elapsed()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vsync_configures_metal_layer_drawable_count_and_display_sync() {
        let immediate = MetalRenderer::new_with_vsync(false).expect("immediate renderer");
        assert_eq!(immediate.maximum_drawable_count(), 3);
        assert!(!immediate.display_sync_enabled());

        let vsync = MetalRenderer::new_with_vsync(true).expect("vsync renderer");
        assert_eq!(vsync.maximum_drawable_count(), 3);
        assert!(vsync.display_sync_enabled());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn immediate_presenter_pauses_and_applies_drawable_size_without_deadlock() {
        let renderer = MetalRenderer::new_with_vsync(false).expect("immediate renderer");
        let slot = crate::vt_decoder::FrameSlot::new();
        let frame1 = renderer.make_test_frame(320, 180).expect("test frame 1");
        let frame2 = renderer.make_test_frame(320, 180).expect("test frame 2");
        slot.store_frame(frame1);
        let presenter = ImmediatePresenter::start(renderer, slot.clone(), ColorAdjust::default(), 2.0);
        presenter.set_drawable_size(1280, 720);
        let mut ran = false;
        presenter.with_layer_paused(|| {
            ran = true;
        });
        assert!(ran);
        slot.store_frame(frame2);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let t0 = std::time::Instant::now();
        drop(presenter);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(1),
            "ImmediatePresenter drop took too long after pause/resize: {:?}",
            t0.elapsed()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vsync_presenter_pauses_and_applies_drawable_size_without_deadlock() {
        let renderer = MetalRenderer::new_with_vsync(true).expect("vsync renderer");
        let slot = crate::vt_decoder::FrameSlot::new();
        let frame1 = renderer.make_test_frame(320, 180).expect("test frame 1");
        let frame2 = renderer.make_test_frame(320, 180).expect("test frame 2");
        slot.store_frame(frame1);
        let presenter = VsyncPresenter::start(renderer, slot.clone(), ColorAdjust::default(), 2.0, 60.0);
        presenter.set_drawable_size(1920, 1080);
        let mut ran = false;
        presenter.with_layer_paused(|| {
            ran = true;
        });
        assert!(ran);
        slot.store_frame(frame2);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let t0 = std::time::Instant::now();
        drop(presenter);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(1),
            "VsyncPresenter drop took too long after pause/resize: {:?}",
            t0.elapsed()
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn presenter_stubs_support_drawable_size_and_pause() {
        let vsync = VsyncPresenter;
        vsync.set_drawable_size(1920, 1080);
        let v_res = vsync.with_layer_paused(|| 42u32);
        assert_eq!(v_res, 42);

        let imm = ImmediatePresenter;
        imm.set_drawable_size(1280, 720);
        let i_res = imm.with_layer_paused(|| 99u32);
        assert_eq!(i_res, 99);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_offscreen_burst_releases_cv_textures_via_completion_handler() {
        let mut renderer = MetalRenderer::new().expect("renderer");
        let frame = renderer.make_test_frame(320, 180).expect("test frame");
        let burst = 20usize;
        for _ in 0..burst {
            let tex = renderer.render_offscreen(&frame, 320, 180).expect("offscreen");
            let pixels = renderer.readback_bgra(&tex);
            let idx = (90 * 320 + 240) * 4;
            assert!(
                pixels[idx + 2] > 100,
                "expected rendered gradient pixel to be bright, got B={} G={} R={}",
                pixels[idx],
                pixels[idx + 1],
                pixels[idx + 2]
            );
        }
        assert_eq!(renderer.zero_copy_textures, (burst * 2) as u64);
        release_test_frame(&frame);
        drop(renderer);
    }

    #[test]
    fn crop_uv_transform_identity_and_insets_cropped_edges() {
        assert_eq!(crop_uv_transform(2560, 1600, 0, 0, 2560, 1600), ([1.0, 1.0], [0.0, 0.0]));

        let (scale, offset) = crop_uv_transform(3392, 2112, 0, 0, 3360, 2100);
        assert_eq!(offset, [0.0, 0.0]);
        assert!((scale[0] - 3359.0 / 3392.0).abs() < 1e-6);
        assert!((scale[1] - 2099.0 / 2112.0).abs() < 1e-6);

        let (c_scale, c_offset) = crop_uv_transform(3392, 2112, 16, 6, 3360, 2100);
        assert!((c_offset[0] - 17.0 / 3392.0).abs() < 1e-6);
        assert!((c_offset[1] - 7.0 / 2112.0).abs() < 1e-6);
        assert!((c_offset[0] + c_scale[0] - 3375.0 / 3392.0).abs() < 1e-6);
        assert!((c_offset[1] + c_scale[1] - 2105.0 / 2112.0).abs() < 1e-6);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn uniforms_for_cropped_av1_fills_16x10_viewport() {
        let (u, fills) = MetalRenderer::uniforms_for(
            3360,
            2100,
            3392,
            2112,
            0,
            0,
            3024,
            1890,
            ColorAdjust::default(),
            false,
            false,
        );
        assert!(fills, "cropped 3360x2100 stream must fill 3024x1890 (16:10) viewport");
        assert!((u.quad_scale[0] - 1.0).abs() < 1e-5);
        assert!((u.quad_scale[1] - 1.0).abs() < 1e-5);
        assert!((u.uv_scale[0] - 3359.0 / 3392.0).abs() < 1e-6);
        assert!((u.uv_scale[1] - 2099.0 / 2112.0).abs() < 1e-6);
        assert_eq!(u.uv_offset, [0.0, 0.0]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_offscreen_crops_amd_av1_3392x2112_padding_without_black_edges() {
        let mut renderer = MetalRenderer::new().expect("renderer");
        let frame = renderer
            .make_padded_test_frame(3392, 2112, 0, 0, 3360, 2100)
            .expect("padded frame");
        let dst_w = 1600usize;
        let dst_h = 1000usize;
        let tex = renderer.render_offscreen(&frame, dst_w as u32, dst_h as u32).expect("offscreen");
        let pixels = renderer.readback_bgra(&tex);
        release_test_frame(&frame);

        let sample_r = |x: usize, y: usize| pixels[(y * dst_w + x) * 4 + 2];
        for (label, x, y) in [
            ("top-left", 0, 0),
            ("top-mid", dst_w / 2, 0),
            ("top-right", dst_w - 1, 0),
            ("mid-left", 0, dst_h / 2),
            ("center", dst_w / 2, dst_h / 2),
            ("mid-right", dst_w - 1, dst_h / 2),
            ("bottom-left", 0, dst_h - 1),
            ("bottom-mid", dst_w / 2, dst_h - 1),
            ("bottom-right", dst_w - 1, dst_h - 1),
        ] {
            let r = sample_r(x, y);
            assert!(
                r >= 200,
                "expected {label} ({x},{y}) to render bright active content without black padding or bleed, got R={r}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_offscreen_crops_centered_clean_aperture_without_edge_bleed() {
        let mut renderer = MetalRenderer::new().expect("renderer");
        let frame = renderer
            .make_padded_test_frame(672, 412, 16, 6, 640, 400)
            .expect("centered clean aperture frame");
        let dst_w = 640usize;
        let dst_h = 400usize;
        let tex = renderer.render_offscreen(&frame, dst_w as u32, dst_h as u32).expect("offscreen");
        let pixels = renderer.readback_bgra(&tex);
        release_test_frame(&frame);

        let sample_r = |x: usize, y: usize| pixels[(y * dst_w + x) * 4 + 2];
        for (label, x, y) in [
            ("top-left", 0, 0),
            ("top-right", dst_w - 1, 0),
            ("bottom-left", 0, dst_h - 1),
            ("bottom-right", dst_w - 1, dst_h - 1),
            ("center", dst_w / 2, dst_h / 2),
        ] {
            let r = sample_r(x, y);
            assert!(
                r >= 200,
                "expected {label} ({x},{y}) to be bright without padding bleed, got R={r}"
            );
        }
    }
}
