use egui::{Color32, ColorImage, Context, TextureHandle, TextureOptions};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformKind {
    Steam,
    Epic,
    BattleNet,
    EaOrigin,
    Ubisoft,
    Rockstar,
    Xbox,
    Gog,
    Riot,
    Wargaming,
    Gaijin,
    Other,
}

impl PlatformKind {
    pub fn from_name(name: &str) -> Self {
        let lc = name.trim().to_ascii_lowercase();
        if lc.contains("steam") {
            Self::Steam
        } else if lc.contains("epic") {
            Self::Epic
        } else if lc.contains("battle") || lc.contains("blizzard") {
            Self::BattleNet
        } else if lc.contains("origin") || lc == "ea" || lc.starts_with("ea ") || lc.contains("ea app") || lc.contains("electronic arts") {
            Self::EaOrigin
        } else if lc.contains("ubisoft") || lc.contains("uplay") {
            Self::Ubisoft
        } else if lc.contains("rockstar") {
            Self::Rockstar
        } else if lc.contains("xbox") || lc.contains("microsoft") || lc.contains("game pass") {
            Self::Xbox
        } else if lc.contains("gog") {
            Self::Gog
        } else if lc.contains("riot") {
            Self::Riot
        } else if lc.contains("wargaming") || lc.contains("world of") {
            Self::Wargaming
        } else if lc.contains("gaijin") {
            Self::Gaijin
        } else {
            Self::Other
        }
    }

    pub fn cache_key(self) -> &'static str {
        match self {
            Self::Steam => "plat_icon_steam",
            Self::Epic => "plat_icon_epic",
            Self::BattleNet => "plat_icon_battlenet",
            Self::EaOrigin => "plat_icon_ea",
            Self::Ubisoft => "plat_icon_ubisoft",
            Self::Rockstar => "plat_icon_rockstar",
            Self::Xbox => "plat_icon_xbox",
            Self::Gog => "plat_icon_gog",
            Self::Riot => "plat_icon_riot",
            Self::Wargaming => "plat_icon_wargaming",
            Self::Gaijin => "plat_icon_gaijin",
            Self::Other => "plat_icon_other",
        }
    }

    pub fn badge_bg(self) -> Color32 {
        match self {
            Self::Steam => Color32::from_rgb(23, 52, 86),
            Self::Epic => Color32::from_rgb(36, 36, 42),
            Self::BattleNet => Color32::from_rgb(16, 62, 118),
            Self::EaOrigin => Color32::from_rgb(176, 44, 38),
            Self::Ubisoft => Color32::from_rgb(26, 78, 168),
            Self::Rockstar => Color32::from_rgb(208, 146, 20),
            Self::Xbox => Color32::from_rgb(24, 124, 38),
            Self::Gog => Color32::from_rgb(112, 42, 146),
            Self::Riot => Color32::from_rgb(186, 32, 46),
            Self::Wargaming => Color32::from_rgb(182, 74, 24),
            Self::Gaijin => Color32::from_rgb(168, 42, 34),
            Self::Other => Color32::from_rgb(44, 44, 52),
        }
    }
}

pub fn ensure_platform_texture<'a>(
    ctx: &Context,
    cache: &'a mut HashMap<PlatformKind, TextureHandle>,
    kind: PlatformKind,
) -> &'a TextureHandle {
    cache.entry(kind).or_insert_with(|| {
        let img = rasterize_platform_icon(kind);
        ctx.load_texture(kind.cache_key(), img, TextureOptions::LINEAR)
    })
}

#[inline]
fn sd_circle(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (px - cx).hypot(py - cy) - r
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = (bax * bax + bay * bay).max(1e-6);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    (pax - bax * h).hypot(pay - bay * h)
}

#[inline]
fn sd_ring(px: f32, py: f32, cx: f32, cy: f32, r: f32, half_thick: f32) -> f32 {
    ((px - cx).hypot(py - cy) - r).abs() - half_thick
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn sd_ellipse_ring(px: f32, py: f32, cx: f32, cy: f32, rx: f32, ry: f32, angle: f32, half_thick: f32) -> f32 {
    let dx = px - cx;
    let dy = py - cy;
    let (s, c) = angle.sin_cos();
    let lx = dx * c + dy * s;
    let ly = -dx * s + dy * c;
    let nx = lx / rx;
    let ny = ly / ry;
    let d_norm = (nx.hypot(ny) - 1.0).abs();
    let grad = ((nx / rx).hypot(ny / ry)).max(1e-4);
    (d_norm / grad) - half_thick
}

#[inline]
fn sd_triangle(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let e0 = (b.0 - a.0, b.1 - a.1);
    let e1 = (c.0 - b.0, c.1 - b.1);
    let e2 = (a.0 - c.0, a.1 - c.1);
    let v0 = (px - a.0, py - a.1);
    let v1 = (px - b.0, py - b.1);
    let v2 = (px - c.0, py - c.1);
    let d0 = sd_segment(px, py, a.0, a.1, b.0, b.1);
    let d1 = sd_segment(px, py, b.0, b.1, c.0, c.1);
    let d2 = sd_segment(px, py, c.0, c.1, a.0, a.1);
    let dist = d0.min(d1).min(d2);
    let s0 = e0.0 * v0.1 - e0.1 * v0.0;
    let s1 = e1.0 * v1.1 - e1.1 * v1.0;
    let s2 = e2.0 * v2.1 - e2.1 * v2.0;
    let inside = (s0 >= 0.0 && s1 >= 0.0 && s2 >= 0.0) || (s0 <= 0.0 && s1 <= 0.0 && s2 <= 0.0);
    if inside { -dist } else { dist }
}

fn eval_glyph_sdf(kind: PlatformKind, u: f32, v: f32) -> f32 {
    let x = u * 32.0;
    let y = v * 32.0;
    match kind {
        PlatformKind::Steam => {
            let top_ring = sd_ring(x, y, 7.2, -5.8, 7.6, 2.3);
            let top_dot = sd_circle(x, y, 7.2, -5.8, 3.3);
            let bot_ring = sd_ring(x, y, -4.6, 8.6, 5.4, 2.0);
            let bot_dot = sd_circle(x, y, -4.6, 8.6, 2.3);
            let arm = sd_segment(x, y, -4.6, 8.6, 7.2, -5.8) - 4.2;
            let tail = sd_segment(x, y, -20.0, 1.8, -4.6, 8.6) - 3.6;
            let body = arm.min(tail).min(top_ring).min(bot_ring);
            let top_cut = sd_circle(x, y, 7.2, -5.8, 5.3);
            let bot_cut = sd_circle(x, y, -4.6, 8.6, 3.4);
            let hollowed = body.max(-top_cut).max(-bot_cut);
            hollowed.min(top_dot).min(bot_dot)
        }
        PlatformKind::Epic => {
            let shield_top = sd_rounded_box(x, y, 0.0, -2.5, 13.5, 14.5, 3.0);
            let shield_pt = sd_triangle(x, y, (-13.0, 9.0), (13.0, 9.0), (0.0, 19.5));
            let shield_outer = shield_top.min(shield_pt);
            let shield_inner_top = sd_rounded_box(x, y, 0.0, -2.5, 11.2, 12.2, 2.2);
            let shield_inner_pt = sd_triangle(x, y, (-10.6, 8.0), (10.6, 8.0), (0.0, 16.8));
            let shield_inner = shield_inner_top.min(shield_inner_pt);
            let border = shield_outer.max(-shield_inner);
            let stem = sd_rounded_box(x, y, -4.6, -1.5, 2.0, 8.2, 0.5);
            let bar_t = sd_rounded_box(x, y, 0.6, -8.0, 6.2, 1.7, 0.5);
            let bar_m = sd_rounded_box(x, y, -0.4, -1.5, 5.2, 1.6, 0.5);
            let bar_b = sd_rounded_box(x, y, 0.6, 5.0, 6.2, 1.7, 0.5);
            border.min(stem).min(bar_t).min(bar_m).min(bar_b)
        }
        PlatformKind::BattleNet => {
            let r1 = sd_ellipse_ring(x, y, 0.0, 0.0, 17.5, 7.2, 0.0, 1.9);
            let r2 = sd_ellipse_ring(x, y, 0.0, 0.0, 17.5, 7.2, std::f32::consts::FRAC_PI_3, 1.9);
            let r3 = sd_ellipse_ring(x, y, 0.0, 0.0, 17.5, 7.2, -std::f32::consts::FRAC_PI_3, 1.9);
            let core = sd_circle(x, y, 0.0, 0.0, 3.6);
            r1.min(r2).min(r3).min(core)
        }
        PlatformKind::EaOrigin => {
            let sx = x + y * 0.24;
            let e_top = sd_rounded_box(sx, y, -8.5, -7.2, 6.8, 1.9, 0.4);
            let e_mid = sd_rounded_box(sx, y, -9.2, 0.0, 6.2, 1.9, 0.4);
            let e_bot = sd_rounded_box(sx, y, -8.5, 7.2, 6.8, 1.9, 0.4);
            let e_stem = sd_rounded_box(sx, y, -13.4, 0.0, 2.0, 9.0, 0.4);
            let a_left = sd_segment(sx, y, 1.0, 8.6, 8.2, -8.6) - 2.1;
            let a_right = sd_segment(sx, y, 8.2, -8.6, 15.2, 8.6) - 2.1;
            let a_bar = sd_rounded_box(sx, y, 8.2, 2.6, 5.2, 1.7, 0.4);
            e_top
                .min(e_mid)
                .min(e_bot)
                .min(e_stem)
                .min(a_left)
                .min(a_right)
                .min(a_bar)
        }
        PlatformKind::Ubisoft => {
            let outer = sd_ring(x, y, 0.0, 0.0, 15.8, 2.5);
            let mid = sd_ring(x, y, 1.8, 1.6, 10.6, 2.1);
            let inner = sd_ring(x, y, 0.6, 2.2, 5.4, 2.0);
            let gap = sd_circle(x, y, -13.0, -9.5, 5.2);
            outer.max(-gap).min(mid).min(inner)
        }
        PlatformKind::Rockstar => {
            let sx = x + y * 0.16;
            let stem = sd_rounded_box(sx, y, -9.5, -0.5, 2.6, 11.5, 0.6);
            let top = sd_rounded_box(sx, y, -2.5, -9.5, 7.5, 2.4, 0.6);
            let mid = sd_rounded_box(sx, y, -3.0, 0.0, 6.8, 2.3, 0.6);
            let right_bowl = sd_rounded_box(sx, y, 3.2, -4.8, 2.5, 5.2, 0.8);
            let leg = sd_segment(sx, y, -1.0, 1.0, 4.5, 10.6) - 2.5;
            let star_v = sd_segment(x, y, 11.5, 4.0, 11.5, 14.5) - 1.8;
            let star_h = sd_segment(x, y, 6.2, 9.2, 16.8, 9.2) - 1.8;
            let star_d1 = sd_segment(x, y, 7.8, 5.6, 15.2, 12.8) - 1.4;
            let star_d2 = sd_segment(x, y, 15.2, 5.6, 7.8, 12.8) - 1.4;
            stem.min(top)
                .min(mid)
                .min(right_bowl)
                .min(leg)
                .min(star_v)
                .min(star_h)
                .min(star_d1)
                .min(star_d2)
        }
        PlatformKind::Xbox => {
            let sphere = sd_circle(x, y, 0.0, 0.0, 17.5);
            let x1 = sd_segment(x, y, -11.5, -11.5, 11.5, 11.5) - 2.8;
            let x2 = sd_segment(x, y, 11.5, -11.5, -11.5, 11.5) - 2.8;
            let cross = x1.min(x2);
            let rim = sd_ring(x, y, 0.0, 0.0, 16.2, 1.6);
            cross.max(sphere).min(rim)
        }
        PlatformKind::Gog => {
            let o_ring = sd_ring(x, y, 0.0, 0.0, 6.2, 2.3);
            let g1 = sd_ring(x, y, -13.2, 0.0, 5.6, 2.1).max(-sd_rounded_box(x, y, -9.2, -2.0, 3.0, 2.0, 0.2));
            let g1_bar = sd_rounded_box(x, y, -10.4, 0.8, 2.6, 1.3, 0.3);
            let g2 = sd_ring(x, y, 13.2, 0.0, 5.6, 2.1).max(-sd_rounded_box(x, y, 17.2, -2.0, 3.0, 2.0, 0.2));
            let g2_bar = sd_rounded_box(x, y, 16.0, 0.8, 2.6, 1.3, 0.3);
            o_ring.min(g1).min(g1_bar).min(g2).min(g2_bar)
        }
        PlatformKind::Riot => {
            let f1 = sd_rounded_box(x, y, -8.8, -5.0, 2.3, 7.2, 1.2);
            let f2 = sd_rounded_box(x, y, -3.0, -6.5, 2.4, 8.2, 1.2);
            let f3 = sd_rounded_box(x, y, 3.0, -5.8, 2.4, 7.8, 1.2);
            let f4 = sd_rounded_box(x, y, 8.8, -4.0, 2.2, 6.4, 1.2);
            let palm = sd_rounded_box(x, y, 0.0, 4.8, 10.6, 5.4, 2.2);
            let base = sd_rounded_box(x, y, -1.0, 12.2, 7.8, 2.8, 1.2);
            f1.min(f2).min(f3).min(f4).min(palm).min(base)
        }
        PlatformKind::Wargaming => {
            let l1 = sd_segment(x, y, -14.5, -9.5, -8.0, 10.5) - 2.6;
            let l2 = sd_segment(x, y, -8.0, 10.5, 0.0, -4.0) - 2.5;
            let l3 = sd_segment(x, y, 0.0, -4.0, 8.0, 10.5) - 2.5;
            let l4 = sd_segment(x, y, 8.0, 10.5, 14.5, -9.5) - 2.6;
            l1.min(l2).min(l3).min(l4)
        }
        PlatformKind::Gaijin => {
            let ring = sd_ring(x, y, 0.0, 0.0, 13.5, 3.0);
            let notch = sd_rounded_box(x, y, 10.5, -5.2, 6.0, 3.8, 0.5);
            let bar = sd_rounded_box(x, y, 5.6, 1.6, 7.8, 2.5, 0.8);
            let core = sd_circle(x, y, -1.5, 0.5, 3.5);
            ring.max(-notch).min(bar).min(core)
        }
        PlatformKind::Other => {
            let body = sd_rounded_box(x, y, 0.0, 0.0, 14.5, 9.5, 5.5);
            let dpad_h = sd_rounded_box(x, y, -6.0, 0.0, 3.6, 1.2, 0.4);
            let dpad_v = sd_rounded_box(x, y, -6.0, 0.0, 1.2, 3.6, 0.4);
            let b1 = sd_circle(x, y, 6.2, -2.4, 1.7);
            let b2 = sd_circle(x, y, 9.2, 1.2, 1.7);
            let cutouts = dpad_h.min(dpad_v).min(b1).min(b2);
            body.max(-cutouts)
        }
    }
}

pub fn rasterize_platform_icon(kind: PlatformKind) -> ColorImage {
    const SIZE: usize = 64;
    let half = SIZE as f32 * 0.5;
    let bg = kind.badge_bg();
    let fg: [u8; 3] = match kind {
        PlatformKind::Rockstar => [14, 14, 18],
        _ => [246, 247, 250],
    };

    let mut pixels = vec![Color32::TRANSPARENT; SIZE * SIZE];
    for py in 0..SIZE {
        let fy = py as f32 + 0.5;
        let v = (fy - half) / half;
        for px in 0..SIZE {
            let fx = px as f32 + 0.5;
            let u = (fx - half) / half;

            let plate_d = sd_rounded_box(fx, fy, half, half, half - 1.0, half - 1.0, 14.0);
            let plate_cov = (0.75 - plate_d).clamp(0.0, 1.0);
            if plate_cov <= 0.0 {
                continue;
            }

            let rim_cov = (1.0 - (plate_d + 1.2).abs()).clamp(0.0, 1.0) * 0.14;
            let glyph_d = eval_glyph_sdf(kind, u, v);
            let glyph_cov = (0.75 - glyph_d).clamp(0.0, 1.0);

            let base_r = bg.r() as f32 + (255.0 - bg.r() as f32) * rim_cov;
            let base_g = bg.g() as f32 + (255.0 - bg.g() as f32) * rim_cov;
            let base_b = bg.b() as f32 + (255.0 - bg.b() as f32) * rim_cov;

            let r = (base_r + (fg[0] as f32 - base_r) * glyph_cov).round() as u8;
            let g = (base_g + (fg[1] as f32 - base_g) * glyph_cov).round() as u8;
            let b = (base_b + (fg[2] as f32 - base_b) * glyph_cov).round() as u8;
            let a = (plate_cov * 255.0).round() as u8;
            pixels[py * SIZE + px] = Color32::from_rgba_unmultiplied(r, g, b, a);
        }
    }
    ColorImage::new([SIZE, SIZE], pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_kind_maps_common_store_names() {
        assert_eq!(PlatformKind::from_name("Steam"), PlatformKind::Steam);
        assert_eq!(PlatformKind::from_name("Epic Games"), PlatformKind::Epic);
        assert_eq!(PlatformKind::from_name("Battle.net"), PlatformKind::BattleNet);
        assert_eq!(PlatformKind::from_name("EA App"), PlatformKind::EaOrigin);
        assert_eq!(PlatformKind::from_name("Origin"), PlatformKind::EaOrigin);
        assert_eq!(PlatformKind::from_name("Ubisoft Connect"), PlatformKind::Ubisoft);
        assert_eq!(PlatformKind::from_name("Rockstar Games"), PlatformKind::Rockstar);
        assert_eq!(PlatformKind::from_name("Xbox"), PlatformKind::Xbox);
        assert_eq!(PlatformKind::from_name("GOG"), PlatformKind::Gog);
        assert_eq!(PlatformKind::from_name("Riot Games"), PlatformKind::Riot);
        assert_eq!(PlatformKind::from_name("Wargaming.net"), PlatformKind::Wargaming);
        assert_eq!(PlatformKind::from_name("Gaijin"), PlatformKind::Gaijin);
    }

    #[test]
    fn rasterized_icons_have_transparent_corners_and_visible_foreground() {
        for kind in [
            PlatformKind::Steam,
            PlatformKind::Epic,
            PlatformKind::BattleNet,
            PlatformKind::EaOrigin,
            PlatformKind::Ubisoft,
            PlatformKind::Rockstar,
            PlatformKind::Xbox,
            PlatformKind::Gog,
            PlatformKind::Riot,
            PlatformKind::Wargaming,
            PlatformKind::Gaijin,
            PlatformKind::Other,
        ] {
            let img = rasterize_platform_icon(kind);
            assert_eq!(img.resolution(), [64, 64]);
            assert_eq!(img.pixels()[0].a(), 0);
            let opaque = img.pixels().iter().filter(|p| p.a() == 255).count();
            assert!(opaque > 2000, "{kind:?} should have solid icon body");
        }
    }
}
