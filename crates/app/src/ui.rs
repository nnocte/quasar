use crate::platform_icons::{ensure_platform_texture, PlatformKind};
use crate::state::{
    avatar_fetch_url, filter_and_sort_games_local, is_raster_image_url, parse_avatar_crop, resolve_platform_label,
    CmdSender, Command, GameSummary, GamesFilter, GamesSection, KeybindAction, Phase, PlaygroundEntry, QrAuthState,
    SettingsFile, Shared, ToastKind,
};
use crate::theme::*;
use crate::widgets::{
    action_button, card_cta_button, draw_ambient_glow, draw_brand_emblem, hairline_divider, icon_pill_button,
    latency_bar, nav_rail_button, segmented_control, segmented_control_auto, segmented_control_with_enabled,
    setting_toggle_row, shader_color_preview, toggle_switch, ButtonKind,
};
use crate::updater::{github_repo_url, UpdateState, CURRENT_VERSION};
use quasar_api::client::QR_LOGIN_TIMEOUT;
use quasar_protocol::launch::{format_elapsed_duration, format_queue_eta, truncate_utf8};
use quasar_protocol::stream_options::{
    option_for_preset, snap_auto_resolution, AspectRatio, EncodingPreset, QualityPreset, ResolutionPreset,
    MAX_STREAM_BITRATE_MBPS, MIN_STREAM_BITRATE_MBPS, RESOLUTION_OPTIONS,
};
use egui::{
    Align, Align2, Area, Color32, ColorImage, CornerRadius, CursorIcon, FontFamily, FontId, Frame, Id, Layout, Margin,
    Order, Panel, Rect, RichText, ScrollArea, Sense, Shadow, Stroke, StrokeKind, TextureHandle, TextureOptions,
    UiBuilder, pos2, vec2,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const APP_NAME: &str = "Quasar";
const APP_COPYRIGHT: &str = "© 2026 Nocte (nocte.dev)";
const APP_AUTHOR_URL: &str = "https://nocte.dev";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Games,
    Servers,
    Account,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSort {
    Ping,
    Jitter,
}

pub struct UiState {
    pub tab: Tab,
    pub games_section: GamesSection,
    pub games_filter: GamesFilter,
    pub applied_library_filter: GamesFilter,
    pub applied_install_filter: GamesFilter,
    pub last_search_text: String,
    pub search_debounce_deadline: Option<Instant>,
    pub textures: HashMap<String, TextureHandle>,
    pub failed_textures: HashSet<String>,
    pub platform_icon_textures: HashMap<PlatformKind, TextureHandle>,
    pub avatar_texture: Option<(String, TextureHandle)>,
    pub qr_handle: Option<TextureHandle>,
    pub qr_for_url: Option<String>,
    pub qr_auto_requested: bool,
    pub open_browser_on_next_qr: bool,
    pub server_region_filter: &'static str,
    pub server_sort: ServerSort,
    pub expanded_server_id: Option<u64>,
    pub hovered_toast_ids: HashSet<u64>,
    pub capturing_keybind: Option<KeybindAction>,
    pub last_splash_h: f32,
    pub last_login_h: f32,
    pub last_restoring_h: f32,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            tab: Tab::Games,
            games_section: GamesSection::MyGames,
            games_filter: GamesFilter::default(),
            applied_library_filter: GamesFilter::default(),
            applied_install_filter: GamesFilter::default(),
            last_search_text: String::new(),
            search_debounce_deadline: None,
            textures: HashMap::new(),
            failed_textures: HashSet::new(),
            platform_icon_textures: HashMap::new(),
            avatar_texture: None,
            qr_handle: None,
            qr_for_url: None,
            qr_auto_requested: false,
            open_browser_on_next_qr: false,
            server_region_filter: "All Regions",
            server_sort: ServerSort::Ping,
            expanded_server_id: None,
            hovered_toast_ids: HashSet::new(),
            capturing_keybind: None,
            last_splash_h: 0.0,
            last_login_h: 0.0,
            last_restoring_h: 0.0,
        }
    }
}

fn send(cmd_tx: &CmdSender, cmd: Command) {
    let _ = cmd_tx.send(cmd);
}

fn open_external_url(url: &str) {
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(target_os = "macos"))]
    let opener = "xdg-open";
    let _ = std::process::Command::new(opener).arg(url).spawn();
}

pub fn draw(
    root: &mut egui::Ui,
    shared: &Arc<Mutex<Shared>>,
    cmd_tx: &CmdSender,
    ui: &mut UiState,
    launch_w: u32,
    launch_h: u32,
) {
    let mut g = shared.lock().unwrap();
    {
        static LAST_PHASE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(255);
        let tag = match g.phase {
            Phase::LoggedOut => 0,
            Phase::Restoring => 1,
            Phase::Library => 2,
            Phase::Launching => 3,
            Phase::Streaming => 4,
        };
        if LAST_PHASE.swap(tag, std::sync::atomic::Ordering::Relaxed) != tag {
            log::info!("[ui] phase -> {:?}", g.phase);
        }
    }

    if ui.tab != Tab::Settings {
        ui.capturing_keybind = None;
    }

    if g.phase != Phase::LoggedOut && (ui.qr_handle.is_some() || ui.qr_for_url.is_some()) {
        ui.qr_handle = None;
        ui.qr_for_url = None;
        ui.open_browser_on_next_qr = false;
    }

    match g.phase {
        Phase::LoggedOut | Phase::Restoring => draw_login(root, &mut g, cmd_tx, ui),
        Phase::Library => {
            draw_shell(root, &mut g, cmd_tx, ui, launch_w, launch_h);
            draw_bottom_right_popups(root.ctx(), &mut g, ui, cmd_tx, launch_w, launch_h);
        }
        Phase::Launching => draw_launch_splash(root, &mut g, cmd_tx, ui, launch_w, launch_h),
        Phase::Streaming => {}
    }

    let save_after = if g.settings_dirty_from_ui {
        g.settings_dirty_from_ui = false;
        true
    } else {
        false
    };
    drop(g);
    if save_after {
        // WHY: save after releasing shared lock to preserve strict SETTINGS_SAVE_LOCK -> shared lock order.
        SettingsFile::save_latest_from_shared(shared);
    }
}

fn request_visible_image(g: &mut Shared, cmd_tx: &CmdSender, url: &str) {
    if !g.images.contains_key(url) && !g.queued_images.contains(url) {
        g.queued_images.insert(url.to_string());
        send(cmd_tx, Command::FetchImages(vec![url.to_string()]));
    }
}

fn ensure_game_texture<'a>(
    ctx: &egui::Context,
    g: &Shared,
    ui: &'a mut UiState,
    url: &str,
) -> Option<&'a TextureHandle> {
    if !ui.textures.contains_key(url) && !ui.failed_textures.contains(url) {
        if let Some(bytes) = g.images.get(url) {
            match image::load_from_memory(bytes) {
                Ok(dyn_img) => {
                    let (sw, sh) = (dyn_img.width(), dyn_img.height());
                    let processed = if sw == sh && sw <= 512 {
                        dyn_img
                    } else {
                        let target = sw.min(sh).clamp(256, 512);
                        dyn_img.resize_to_fill(target, target, image::imageops::FilterType::Lanczos3)
                    };
                    let rgba = processed.to_rgba8();
                    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
                    let color = ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw());
                    let handle = ctx.load_texture(url, color, TextureOptions::LINEAR);
                    ui.textures.insert(url.to_string(), handle);
                }
                Err(_) => {
                    ui.failed_textures.insert(url.to_string());
                }
            }
        }
    }
    ui.textures.get(url)
}

fn truncate_to_width(painter: &egui::Painter, text: &str, font: &FontId, max_width: f32) -> (String, bool) {
    let full = painter.layout_no_wrap(text.to_string(), font.clone(), TEXT_PRIMARY);
    if full.size().x <= max_width {
        return (text.to_string(), false);
    }
    let char_ends: Vec<usize> = text
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .collect();
    let mut lo = 0usize;
    let mut hi = char_ends.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand = format!("{}…", text[..char_ends[mid - 1]].trim_end());
        let w = painter.layout_no_wrap(cand, font.clone(), TEXT_PRIMARY).size().x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        ("…".to_string(), true)
    } else {
        (format!("{}…", text[..char_ends[lo - 1]].trim_end()), true)
    }
}

fn ensure_platform_icon_id(
    ctx: &egui::Context,
    g: &mut Shared,
    ui: &mut UiState,
    cmd_tx: &CmdSender,
    platform_id: Option<u64>,
    platform_name: &str,
) -> egui::TextureId {
    if let Some(pid) = platform_id {
        if let Some(icon_url) = g.platform_icons.get(&pid).cloned() {
            if is_raster_image_url(&icon_url) {
                request_visible_image(g, cmd_tx, &icon_url);
                let cache_key = format!("plat_cdn:{icon_url}");
                if !ui.textures.contains_key(&cache_key) && !ui.failed_textures.contains(&cache_key) {
                    if let Some(bytes) = g.images.get(&icon_url) {
                        match image::load_from_memory(bytes) {
                            Ok(dyn_img) => {
                                let resized = dyn_img.resize(64, 64, image::imageops::FilterType::Lanczos3);
                                let rgba = resized.to_rgba8();
                                let (w, h) = (rgba.width() as usize, rgba.height() as usize);
                                let color = ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw());
                                let handle = ctx.load_texture(&cache_key, color, TextureOptions::LINEAR);
                                ui.textures.insert(cache_key.clone(), handle);
                            }
                            Err(_) => {
                                ui.failed_textures.insert(cache_key.clone());
                            }
                        }
                    }
                }
                if let Some(handle) = ui.textures.get(&cache_key) {
                    return handle.id();
                }
            }
        }
    }
    let kind = PlatformKind::from_name(platform_name);
    ensure_platform_texture(ctx, &mut ui.platform_icon_textures, kind).id()
}

fn ensure_avatar_texture_id(
    ctx: &egui::Context,
    g: &mut Shared,
    ui: &mut UiState,
    cmd_tx: &CmdSender,
) -> Option<egui::TextureId> {
    let raw_url = g.user_avatar.clone()?;
    if let Some((cached_key, handle)) = &ui.avatar_texture {
        if cached_key == &raw_url {
            return Some(handle.id());
        }
    }
    let fetch_url = avatar_fetch_url(&raw_url);
    request_visible_image(g, cmd_tx, &fetch_url);
    if ui.failed_textures.contains(&raw_url) {
        return None;
    }
    let bytes = g.images.get(&fetch_url)?;
    match image::load_from_memory(bytes) {
        Ok(mut dyn_img) => {
            if let Some((cw, ch, cx, cy)) = parse_avatar_crop(&raw_url) {
                let (iw, ih) = (dyn_img.width(), dyn_img.height());
                // WHY: only crop when CDN returned the uncropped original rather than an already-cropped image.
                if (iw != cw || ih != ch) && cx < iw && cy < ih {
                    let w = cw.min(iw - cx).max(1);
                    let h = ch.min(ih - cy).max(1);
                    dyn_img = dyn_img.crop_imm(cx, cy, w, h);
                }
            }
            const SIZE: u32 = 144;
            let resized = dyn_img.resize_to_fill(SIZE, SIZE, image::imageops::FilterType::Lanczos3);
            let mut rgba = resized.to_rgba8();
            let half = SIZE as f32 * 0.5;
            let radius = half - 0.5;
            for (y, row) in rgba.enumerate_rows_mut() {
                let dy = y as f32 + 0.5 - half;
                for (x, _, px) in row {
                    let dx = x as f32 + 0.5 - half;
                    let dist = dx.hypot(dy);
                    let cov = (radius - dist + 0.5).clamp(0.0, 1.0);
                    px[3] = ((px[3] as f32) * cov).round() as u8;
                }
            }
            let color = ColorImage::from_rgba_unmultiplied([SIZE as usize, SIZE as usize], rgba.as_raw());
            let handle = ctx.load_texture("user_avatar", color, TextureOptions::LINEAR);
            let id = handle.id();
            ui.avatar_texture = Some((raw_url, handle));
            Some(id)
        }
        Err(e) => {
            log::warn!("[avatar] failed to decode avatar image from {fetch_url}: {e}");
            ui.failed_textures.insert(raw_url);
            None
        }
    }
}

fn paint_user_avatar(
    ui_ed: &mut egui::Ui,
    g: &mut Shared,
    ui: &mut UiState,
    cmd_tx: &CmdSender,
    rect: Rect,
    font_size: f32,
) {
    let ctx = ui_ed.ctx().clone();
    let av_tex = ensure_avatar_texture_id(&ctx, g, ui, cmd_tx);
    let r = rect.width().min(rect.height()) * 0.5;
    if let Some(tex_id) = av_tex {
        egui::Image::new(egui::load::SizedTexture::new(tex_id, rect.size())).paint_at(ui_ed, rect);
        ui_ed
            .painter()
            .circle_stroke(rect.center(), r, Stroke::new(1.0, BORDER_DEFAULT));
    } else {
        let initial = g
            .user_name
            .as_deref()
            .or(g.user_email.as_deref())
            .and_then(|s| s.chars().next())
            .unwrap_or('Q')
            .to_ascii_uppercase()
            .to_string();
        ui_ed.painter().circle_filled(rect.center(), r, BG_ELEVATED);
        ui_ed
            .painter()
            .circle_stroke(rect.center(), r, Stroke::new(1.0, BORDER_DEFAULT));
        ui_ed.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            initial,
            FontId::new(font_size, semibold_family()),
            TEXT_PRIMARY,
        );
    }
}

fn best_server_entry(g: &Shared) -> Option<&PlaygroundEntry> {
    if g.preferred_playground_id != 0 {
        if let Some(p) = g.playgrounds.iter().find(|p| p.id == g.preferred_playground_id) {
            return Some(p);
        }
    }
    g.playgrounds.iter().find(|p| p.ping_ms.is_some()).or_else(|| g.playgrounds.first())
}

fn best_ping_ms(g: &Shared) -> Option<f64> {
    if g.preferred_playground_id != 0 {
        if let Some(ms) = g
            .playgrounds
            .iter()
            .find(|p| p.id == g.preferred_playground_id)
            .and_then(|p| p.ping_ms)
        {
            return Some(ms);
        }
    }
    g.playgrounds.iter().filter_map(|p| p.ping_ms).reduce(f64::min)
}

#[inline]
fn sdf_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn blend_rgb(bg: [u8; 3], fg: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        (bg[0] as f32 + (fg[0] as f32 - bg[0] as f32) * t).round() as u8,
        (bg[1] as f32 + (fg[1] as f32 - bg[1] as f32) * t).round() as u8,
        (bg[2] as f32 + (fg[2] as f32 - bg[2] as f32) * t).round() as u8,
    ]
}

fn build_qr_color_image(url: &str) -> Option<ColorImage> {
    let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::L).ok()?;
    let n = code.width();
    let colors = code.to_colors();

    const CELL: usize = 12;
    const QUIET: usize = 22;
    let cell_f = CELL as f32;
    let quiet_f = QUIET as f32;
    let grid_px = n * CELL;
    let size = grid_px + QUIET * 2;
    let half_size = size as f32 * 0.5;
    let plate_r = 18.0_f32;

    const LIGHT: [u8; 3] = [247, 245, 244];
    const DARK: [u8; 3] = [14, 12, 13];

    let finders = [(0usize, 0usize), (n - 7, 0usize), (0usize, n - 7)];
    let is_dark = |mx: isize, my: isize| -> bool {
        mx >= 0
            && my >= 0
            && (mx as usize) < n
            && (my as usize) < n
            && colors[(my as usize) * n + (mx as usize)] == qrcode::Color::Dark
    };

    let mut pixels = vec![Color32::TRANSPARENT; size * size];
    let corner_r = 0.28 * cell_f;

    for py in 0..size {
        let fy = py as f32 + 0.5;
        for px in 0..size {
            let fx = px as f32 + 0.5;
            let plate_d = sdf_rounded_box(fx, fy, half_size, half_size, half_size, half_size, plate_r);
            let plate_alpha = (0.5 - plate_d).clamp(0.0, 1.0);
            if plate_alpha <= 0.0 {
                continue;
            }

            let mut rgb = LIGHT;
            if fx >= quiet_f && fy >= quiet_f {
                let gx = fx - quiet_f;
                let gy = fy - quiet_f;
                let grid_f = grid_px as f32;
                if gx < grid_f && gy < grid_f {
                    let mx = (gx / cell_f) as usize;
                    let my = (gy / cell_f) as usize;

                    let finder_origin = finders
                        .iter()
                        .copied()
                        .find(|&(ox, oy)| mx >= ox && mx < ox + 7 && my >= oy && my < oy + 7);

                    if let Some((ox, oy)) = finder_origin {
                        let fcx = (ox as f32 + 3.5) * cell_f;
                        let fcy = (oy as f32 + 3.5) * cell_f;
                        let outer_d = sdf_rounded_box(gx, gy, fcx, fcy, 3.5 * cell_f, 3.5 * cell_f, 1.45 * cell_f);
                        let hole_d = sdf_rounded_box(gx, gy, fcx, fcy, 2.5 * cell_f, 2.5 * cell_f, 0.70 * cell_f);
                        let ring_d = outer_d.max(-hole_d);
                        let ring_cov = (0.5 - ring_d).clamp(0.0, 1.0);
                        let inner_d = sdf_rounded_box(gx, gy, fcx, fcy, 1.5 * cell_f, 1.5 * cell_f, 0.55 * cell_f);
                        let inner_cov = (0.5 - inner_d).clamp(0.0, 1.0);
                        if ring_cov > 0.0 {
                            rgb = blend_rgb(rgb, DARK, ring_cov);
                        }
                        if inner_cov > 0.0 {
                            rgb = blend_rgb(rgb, DARK, inner_cov);
                        }
                    } else if colors[my * n + mx] == qrcode::Color::Dark {
                        let lx = gx - mx as f32 * cell_f;
                        let ly = gy - my as f32 * cell_f;
                        let left_half = lx < cell_f * 0.5;
                        let top_half = ly < cell_f * 0.5;
                        let imx = mx as isize;
                        let imy = my as isize;
                        let h_dark = if left_half {
                            is_dark(imx - 1, imy)
                        } else {
                            is_dark(imx + 1, imy)
                        };
                        let v_dark = if top_half {
                            is_dark(imx, imy - 1)
                        } else {
                            is_dark(imx, imy + 1)
                        };
                        let cov = if !h_dark && !v_dark {
                            let in_corner_x = if left_half { lx < corner_r } else { lx > cell_f - corner_r };
                            let in_corner_y = if top_half { ly < corner_r } else { ly > cell_f - corner_r };
                            if in_corner_x && in_corner_y {
                                let acx = if left_half { corner_r } else { cell_f - corner_r };
                                let acy = if top_half { corner_r } else { cell_f - corner_r };
                                (0.5 - ((lx - acx).hypot(ly - acy) - corner_r)).clamp(0.0, 1.0)
                            } else {
                                1.0
                            }
                        } else {
                            1.0
                        };
                        rgb = blend_rgb(LIGHT, DARK, cov);
                    }
                }
            }

            let a = (plate_alpha * 255.0).round() as u8;
            pixels[py * size + px] = Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], a);
        }
    }

    Some(ColorImage::new([size, size], pixels))
}

fn format_countdown(rem: Duration) -> String {
    let total_secs = rem.as_secs();
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}

fn draw_login(root: &mut egui::Ui, g: &mut Shared, cmd_tx: &CmdSender, ui: &mut UiState) {
    let ctx = root.ctx().clone();
    if g.phase == Phase::LoggedOut && matches!(g.qr_state, QrAuthState::Idle) && !ui.qr_auto_requested {
        ui.qr_auto_requested = true;
        send(cmd_tx, Command::QrLogin);
    }

    if ui.open_browser_on_next_qr {
        if let QrAuthState::Active { url, .. } = &g.qr_state {
            open_external_url(url);
            ui.open_browser_on_next_qr = false;
        }
    }

    egui::CentralPanel::default()
        .frame(Frame::NONE.fill(BG_VOID))
        .show(root, |ui_ed| {
            let full = ui_ed.max_rect();
            draw_ambient_glow(ui_ed.painter(), full.center(), full.width().min(full.height()) * 0.44);

            let is_restoring = g.phase == Phase::Restoring;
            let card_w = if is_restoring { 340.0 } else { 384.0 };
            let default_est_h = if is_restoring { 188.0 } else { 496.0 };
            let tracked_h = if is_restoring { ui.last_restoring_h } else { ui.last_login_h };
            let card_h = if tracked_h > 80.0 { tracked_h } else { default_est_h };

            let left_pad = ((full.width() - card_w) * 0.5).max(16.0);
            let top_pad = ((full.height() - card_h) * 0.5).max(16.0);
            let card_box = Rect::from_min_size(
                pos2(full.left() + left_pad, full.top() + top_pad),
                vec2(card_w, (full.height() - top_pad).max(160.0)),
            );

            let card_frame = Frame::new()
                .fill(BG_SURFACE)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, BORDER_DEFAULT))
                .inner_margin(Margin::symmetric(28, 26))
                .shadow(Shadow {
                    offset: [0, 10],
                    blur: 24,
                    spread: 0,
                    color: Color32::from_black_alpha(120),
                });

            ui_ed.scope_builder(UiBuilder::new().max_rect(card_box), |slot| {
                let frame_resp = card_frame
                    .show(slot, |ui_ed| {
                        let inner_w = card_w - 56.0;
                        ui_ed.set_width(inner_w);
                        ui_ed.vertical_centered(|ui_ed| {
                            let (emblem_rect, _) = ui_ed.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                            draw_brand_emblem(ui_ed, emblem_rect);
                            ui_ed.add_space(10.0);
                            ui_ed.label(brand_text(APP_NAME, 22.0).color(TEXT_PRIMARY));

                            if is_restoring {
                                ctx.request_repaint_after(Duration::from_millis(32));
                                ui_ed.add_space(22.0);
                                ui_ed.add(egui::Spinner::new().size(22.0).color(ACCENT));
                                ui_ed.add_space(10.0);
                                ui_ed.label(semibold("Restoring session...", 13.5).color(TEXT_PRIMARY));
                                ui_ed.add_space(8.0);
                                return;
                            }

                            ui_ed.add_space(4.0);
                            ui_ed.label(
                                RichText::new("Scan the QR code with your phone to sign in")
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            );
                            ui_ed.add_space(18.0);

                            let now = Instant::now();
                            let qr_plate_size = 204.0;

                            let active_info = match &g.qr_state {
                                QrAuthState::Active { url, expires_at } => {
                                    let rem = expires_at.saturating_duration_since(now);
                                    if rem.is_zero() {
                                        None
                                    } else {
                                        Some((url.clone(), rem))
                                    }
                                }
                                _ => None,
                            };
                            let is_expired = matches!(g.qr_state, QrAuthState::Expired)
                                || matches!(g.qr_state, QrAuthState::Active { .. } if active_info.is_none());

                            if let Some((url, remaining)) = active_info.clone() {
                                if ui.qr_for_url.as_deref() != Some(&url) {
                                    if let Some(color) = build_qr_color_image(&url) {
                                        ui.qr_handle =
                                            Some(ctx.load_texture("qr-login", color, TextureOptions::LINEAR));
                                        ui.qr_for_url = Some(url.clone());
                                    }
                                }

                                let low_time = remaining <= Duration::from_secs(30);
                                let timer_col = if low_time { PING_FAIR } else { TEXT_SECONDARY };
                                let bar_col = if low_time { PING_FAIR } else { ACCENT };

                                if let Some(handle) = &ui.qr_handle {
                                    ui_ed.image(egui::load::SizedTexture::new(
                                        handle.id(),
                                        vec2(qr_plate_size, qr_plate_size),
                                    ));
                                } else {
                                    ui_ed.allocate_exact_size(vec2(qr_plate_size, qr_plate_size), Sense::hover());
                                }

                                ui_ed.add_space(12.0);

                                let frac = (remaining.as_secs_f32() / QR_LOGIN_TIMEOUT.as_secs_f32()).clamp(0.0, 1.0);
                                let (bar_rect, _) = ui_ed.allocate_exact_size(vec2(qr_plate_size, 2.0), Sense::hover());
                                if ui_ed.is_rect_visible(bar_rect) {
                                    ui_ed
                                        .painter()
                                        .rect_filled(bar_rect, CornerRadius::same(1), BG_INTERACTIVE);
                                    let fill_w = (bar_rect.width() * frac).max(2.0);
                                    let fill_rect = Rect::from_min_size(bar_rect.min, vec2(fill_w, bar_rect.height()));
                                    ui_ed.painter().rect_filled(fill_rect, CornerRadius::same(1), bar_col);
                                }

                                ui_ed.add_space(8.0);

                                ui_ed.allocate_ui_with_layout(
                                    vec2(qr_plate_size, 28.0),
                                    Layout::left_to_right(Align::Center),
                                    |row| {
                                        row.spacing_mut().item_spacing.x = 5.0;
                                        row.label(RichText::new("Expires in").size(11.5).color(timer_col));
                                        row.label(
                                            mono(format_countdown(remaining), 11.5).color(if low_time {
                                                PING_FAIR
                                            } else {
                                                TEXT_PRIMARY
                                            }),
                                        );

                                        row.with_layout(Layout::right_to_left(Align::Center), |r| {
                                            if icon_pill_button(
                                                r,
                                                icons::ARROWS_CLOCKWISE,
                                                Some("New QR"),
                                                "Generate a fresh QR code",
                                                false,
                                            )
                                            .clicked()
                                            {
                                                ui.qr_handle = None;
                                                ui.qr_for_url = None;
                                                send(cmd_tx, Command::QrRefresh);
                                            }
                                        });
                                    },
                                );

                                let rem_ms = remaining.as_millis() as u64;
                                let wait_ms = (rem_ms % 1000).clamp(50, 1000);
                                ctx.request_repaint_after(Duration::from_millis(wait_ms));
                            } else if is_expired {
                                ui.qr_handle = None;
                                ui.qr_for_url = None;

                                Frame::new()
                                    .fill(BG_VOID)
                                    .corner_radius(CornerRadius::same(10))
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                    .inner_margin(Margin::same(12))
                                    .show(ui_ed, |stage| {
                                        stage.allocate_ui_with_layout(
                                            vec2(qr_plate_size - 24.0, qr_plate_size - 24.0),
                                            Layout::top_down(Align::Center),
                                            |box_ui| {
                                                box_ui.add_space(26.0);
                                                box_ui.label(
                                                    RichText::new(icons::QR_CODE).size(26.0).color(TEXT_MUTED),
                                                );
                                                box_ui.add_space(10.0);
                                                box_ui.label(semibold("QR code expired", 13.5).color(TEXT_PRIMARY));
                                                box_ui.add_space(3.0);
                                                box_ui.label(
                                                    RichText::new("Timed out after 3 minutes")
                                                        .size(11.0)
                                                        .color(TEXT_MUTED),
                                                );
                                                box_ui.add_space(14.0);
                                                if action_button(
                                                    box_ui,
                                                    Some(icons::ARROWS_CLOCKWISE),
                                                    "Generate New QR",
                                                    ButtonKind::Subtle,
                                                    vec2(0.0, 32.0),
                                                )
                                                .clicked()
                                                {
                                                    send(cmd_tx, Command::QrRefresh);
                                                }
                                            },
                                        );
                                    });
                                ui_ed.add_space(10.0);
                                ui_ed.label(
                                    RichText::new("Generate a new code or sign in via browser below")
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                Frame::new()
                                    .fill(BG_VOID)
                                    .corner_radius(CornerRadius::same(10))
                                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                    .inner_margin(Margin::same(12))
                                    .show(ui_ed, |stage| {
                                        stage.allocate_ui_with_layout(
                                            vec2(qr_plate_size - 24.0, qr_plate_size - 24.0),
                                            Layout::top_down(Align::Center),
                                            |box_ui| {
                                                box_ui.add_space(64.0);
                                                box_ui.add(egui::Spinner::new().size(20.0).color(TEXT_SECONDARY));
                                                box_ui.add_space(10.0);
                                                box_ui.label(
                                                    RichText::new("Generating QR code...")
                                                        .size(12.0)
                                                        .color(TEXT_SECONDARY),
                                                );
                                            },
                                        );
                                    });
                                ctx.request_repaint_after(Duration::from_millis(50));
                            }

                            ui_ed.add_space(16.0);
                            let (div_rect, _) = ui_ed.allocate_exact_size(vec2(inner_w, 14.0), Sense::hover());
                            if ui_ed.is_rect_visible(div_rect) {
                                let dp = ui_ed.painter();
                                let cy = div_rect.center().y;
                                let gap = 16.0;
                                dp.line_segment(
                                    [pos2(div_rect.left(), cy), pos2(div_rect.center().x - gap, cy)],
                                    Stroke::new(1.0, BORDER_SUBTLE),
                                );
                                dp.line_segment(
                                    [pos2(div_rect.center().x + gap, cy), pos2(div_rect.right(), cy)],
                                    Stroke::new(1.0, BORDER_SUBTLE),
                                );
                                dp.text(
                                    div_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "or",
                                    FontId::new(11.0, FontFamily::Proportional),
                                    TEXT_MUTED,
                                );
                            }
                            ui_ed.add_space(12.0);

                            let browser_btn = action_button(
                                ui_ed,
                                Some(icons::BROWSER),
                                "Click here to log in using your browser",
                                ButtonKind::Primary,
                                vec2(inner_w, 38.0),
                            );
                            if browser_btn.clicked() {
                                match &active_info {
                                    Some((url, rem)) if *rem > Duration::from_secs(5) => {
                                        open_external_url(url);
                                    }
                                    _ => {
                                        ui.open_browser_on_next_qr = true;
                                        send(cmd_tx, Command::QrRefresh);
                                    }
                                }
                            }
                            ui_ed.add_space(8.0);
                            ui_ed.label(
                                RichText::new("Supports Google, Steam, Apple & Email accounts")
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    })
                    .response;
                if is_restoring {
                    ui.last_restoring_h = frame_resp.rect.height();
                } else {
                    ui.last_login_h = frame_resp.rect.height();
                }
            });
        });
}

fn centered_row(ui: &mut egui::Ui, height: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    let w = ui.available_width().max(1.0);
    ui.allocate_ui_with_layout(
        vec2(w, height),
        Layout::left_to_right(Align::Center),
        add_contents,
    );
}

fn draw_shell(
    root: &mut egui::Ui,
    g: &mut Shared,
    cmd_tx: &CmdSender,
    ui: &mut UiState,
    launch_w: u32,
    launch_h: u32,
) {
    let best_ms = best_ping_ms(g);
    let active_server = best_server_entry(g).cloned();

    Panel::left("nav_rail")
        .exact_size(210.0)
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().fill(BG_RAIL).inner_margin(Margin::symmetric(12, 14)))
        .show(root, |ui_ed| {
            let panel_rect = ui_ed.max_rect().expand2(vec2(12.0, 14.0));
            ui_ed.painter().line_segment(
                [panel_rect.right_top(), panel_rect.right_bottom()],
                Stroke::new(1.0, BORDER_SUBTLE),
            );

            let header_w = ui_ed.available_width();
            ui_ed.allocate_ui_with_layout(vec2(header_w, 34.0), Layout::left_to_right(Align::Center), |brand| {
                brand.add_space(4.0);
                let (emblem_rect, _) = brand.allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
                draw_brand_emblem(brand, emblem_rect);
                brand.add_space(9.0);
                brand.label(brand_text(APP_NAME, 17.5).color(TEXT_PRIMARY));
            });

            ui_ed.add_space(18.0);

            if nav_rail_button(
                ui_ed,
                "games",
                icons::GAME_CONTROLLER,
                icons::fill::GAME_CONTROLLER,
                "Games",
                None,
                ui.tab == Tab::Games,
            )
            .clicked()
            {
                ui.tab = Tab::Games;
            }

            ui_ed.add_space(2.0);

            if nav_rail_button(
                ui_ed,
                "servers",
                icons::SPEEDOMETER,
                icons::fill::SPEEDOMETER,
                "Servers",
                None,
                ui.tab == Tab::Servers,
            )
            .clicked()
            {
                ui.tab = Tab::Servers;
                if g.playgrounds.iter().all(|p| p.ping_ms.is_none()) && !g.pinging_playgrounds {
                    send(cmd_tx, Command::PingPlaygrounds);
                }
            }

            ui_ed.add_space(2.0);

            if nav_rail_button(
                ui_ed,
                "account",
                icons::USER_CIRCLE,
                icons::fill::USER_CIRCLE,
                "Account",
                None,
                ui.tab == Tab::Account,
            )
            .clicked()
            {
                ui.tab = Tab::Account;
            }

            ui_ed.add_space(2.0);

            if nav_rail_button(
                ui_ed,
                "settings",
                icons::GEAR,
                icons::fill::GEAR,
                "Settings",
                None,
                ui.tab == Tab::Settings,
            )
            .clicked()
            {
                ui.tab = Tab::Settings;
            }

            ui_ed.with_layout(Layout::bottom_up(Align::LEFT), |foot| {
                let foot_w = foot.available_width();

                foot.allocate_ui_with_layout(vec2(foot_w, 38.0), Layout::left_to_right(Align::Center), |row| {
                    row.spacing_mut().item_spacing.x = 6.0;
                    let profile_w = (foot_w - 34.0).max(110.0);
                    let (prof_rect, prof_resp) = row.allocate_exact_size(vec2(profile_w, 38.0), Sense::click());
                    if row.is_rect_visible(prof_rect) {
                        let bg = if prof_resp.hovered() {
                            BG_ELEVATED
                        } else {
                            Color32::TRANSPARENT
                        };
                        let border = if prof_resp.hovered() {
                            Stroke::new(1.0, BORDER_SUBTLE)
                        } else {
                            Stroke::NONE
                        };
                        row.painter()
                            .rect(prof_rect, CornerRadius::same(7), bg, border, StrokeKind::Inside);

                        let av_rect = Rect::from_min_size(
                            pos2(prof_rect.left() + 4.0, prof_rect.center().y - 14.0),
                            vec2(28.0, 28.0),
                        );
                        paint_user_avatar(row, g, ui, cmd_tx, av_rect, 11.5);

                        let display_name = g
                            .user_name
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .or(g.user_email.as_deref())
                            .unwrap_or("Quasar User");
                        let plan_label = g.subscription_plan_label().to_string();
                        let text_x = av_rect.right() + 8.0;
                        let max_text_w = (prof_rect.right() - text_x - 4.0).max(20.0);
                        let name_font = FontId::new(12.0, semibold_family());
                        let (name_rendered, _) = truncate_to_width(row.painter(), display_name, &name_font, max_text_w);
                        let plan_font = FontId::new(10.5, FontFamily::Proportional);
                        let (plan_rendered, _) = truncate_to_width(row.painter(), &plan_label, &plan_font, max_text_w);
                        row.painter().text(
                            pos2(text_x, prof_rect.center().y - 6.5),
                            Align2::LEFT_CENTER,
                            name_rendered,
                            name_font,
                            TEXT_PRIMARY,
                        );
                        row.painter().text(
                            pos2(text_x, prof_rect.center().y + 7.5),
                            Align2::LEFT_CENTER,
                            plan_rendered,
                            plan_font,
                            if g.user_can_play {
                                ACCENT_BRIGHT
                            } else {
                                TEXT_MUTED
                            },
                        );
                    }
                    if prof_resp
                        .on_hover_text("Open Account")
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        ui.tab = Tab::Account;
                    }

                    row.with_layout(Layout::right_to_left(Align::Center), |r| {
                        if icon_pill_button(r, icons::SIGN_OUT, None, "Sign out", false).clicked() {
                            ui.textures.clear();
                            ui.failed_textures.clear();
                            ui.avatar_texture = None;
                            ui.search_debounce_deadline = None;
                            ui.last_search_text.clear();
                            ui.qr_handle = None;
                            ui.qr_for_url = None;
                            ui.qr_auto_requested = false;
                            ui.open_browser_on_next_qr = false;
                            send(cmd_tx, Command::Logout);
                        }
                    });
                });

                foot.add_space(8.0);
                hairline_divider(foot);
                foot.add_space(8.0);

                let (srv_rect, srv_resp) = foot.allocate_exact_size(vec2(foot_w, 30.0), Sense::click());
                if foot.is_rect_visible(srv_rect) {
                    let p = foot.painter();
                    let bg = if srv_resp.hovered() {
                        BG_ELEVATED
                    } else {
                        BG_SURFACE
                    };
                    let stroke = if srv_resp.hovered() {
                        Stroke::new(1.0, BORDER_STRONG)
                    } else {
                        Stroke::new(1.0, BORDER_DEFAULT)
                    };
                    p.rect(srv_rect, CornerRadius::same(7), bg, stroke, StrokeKind::Inside);

                    let col = ping_color(best_ms);
                    let ping_str = best_ms
                        .map(|v| format!("{v:.0} ms"))
                        .unwrap_or_else(|| "—".into());
                    let ping_font = FontId::new(11.5, FontFamily::Monospace);
                    let ping_galley = p.layout_no_wrap(ping_str, ping_font, col);
                    let ping_w = ping_galley.size().x;
                    let ping_pos = pos2(
                        srv_rect.right() - 10.0 - ping_w,
                        srv_rect.center().y - ping_galley.size().y * 0.5,
                    );
                    p.galley(ping_pos, ping_galley, col);

                    let raw_srv_label: String = if g.preferred_playground_id != 0 {
                        active_server
                            .as_ref()
                            .map(|s| s.title.clone())
                            .unwrap_or_else(|| "Selected".to_string())
                    } else if let Some(s) = &active_server {
                        format!("Auto ({})", s.title)
                    } else {
                        "Auto".to_string()
                    };
                    let lbl_font = FontId::new(11.5, FontFamily::Proportional);
                    let max_lbl_w = (srv_rect.width() - 20.0 - ping_w - 8.0).max(24.0);
                    let (srv_label, _) = truncate_to_width(p, &raw_srv_label, &lbl_font, max_lbl_w);
                    let lbl_col = if srv_resp.hovered() {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    };
                    let lbl_galley = p.layout_no_wrap(srv_label, lbl_font, lbl_col);
                    p.galley(
                        pos2(srv_rect.left() + 10.0, srv_rect.center().y - lbl_galley.size().y * 0.5),
                        lbl_galley,
                        lbl_col,
                    );
                }
                if srv_resp
                    .on_hover_text("Open server latency view")
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .clicked()
                {
                    ui.tab = Tab::Servers;
                    if g.playgrounds.iter().all(|p| p.ping_ms.is_none()) && !g.pinging_playgrounds {
                        send(cmd_tx, Command::PingPlaygrounds);
                    }
                }
            });
        });

    if let Some(deadline) = ui.search_debounce_deadline {
        let now = Instant::now();
        if now >= deadline {
            ui.search_debounce_deadline = None;
            if ui.games_section != GamesSection::MyGames {
                dispatch_games_query(ui, cmd_tx, ui.games_section, 1, false);
            }
        } else {
            let rem = deadline.saturating_duration_since(now).clamp(Duration::from_millis(16), Duration::from_millis(280));
            root.ctx().request_repaint_after(rem);
        }
    }

    Panel::top("top_header")
        .exact_size(52.0)
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().fill(BG_VOID).inner_margin(Margin::symmetric(20, 10)))
        .show(root, |ui_ed| {
            let bar_rect = ui_ed.max_rect().expand2(vec2(20.0, 10.0));
            ui_ed.painter().line_segment(
                [bar_rect.left_bottom(), bar_rect.right_bottom()],
                Stroke::new(1.0, BORDER_SUBTLE),
            );

            ui_ed.allocate_ui_with_layout(
                vec2(ui_ed.available_width(), 32.0),
                Layout::left_to_right(Align::Center),
                |bar| {
                    match ui.tab {
                        Tab::Games => {
                            bar.label(display("GAMES", 17.5).color(TEXT_PRIMARY));
                        }
                        Tab::Servers => {
                            bar.label(display("SERVERS", 17.5).color(TEXT_PRIMARY));
                            if g.pinging_playgrounds {
                                bar.ctx().request_repaint_after(Duration::from_millis(32));
                            }
                            bar.with_layout(Layout::right_to_left(Align::Center), |right| {
                                right.spacing_mut().item_spacing.x = 8.0;
                                if g.pinging_playgrounds {
                                    let (done, total) = g.ping_progress;
                                    let frac = if total > 0 {
                                        (done as f32 / total as f32).clamp(0.05, 1.0)
                                    } else {
                                        0.1
                                    };
                                    let (prect, _) = right.allocate_exact_size(vec2(86.0, 4.0), Sense::hover());
                                    right
                                        .painter()
                                        .rect_filled(prect, CornerRadius::same(2), BG_INTERACTIVE);
                                    right.painter().rect_filled(
                                        Rect::from_min_size(prect.min, vec2(prect.width() * frac, 4.0)),
                                        CornerRadius::same(2),
                                        ACCENT,
                                    );
                                    right.label(mono(format!("{done}/{total}"), 11.5).color(TEXT_PRIMARY));
                                    right.add(egui::Spinner::new().size(14.0).color(ACCENT));
                                } else if action_button(
                                    right,
                                    Some(icons::PULSE),
                                    "Test Connection",
                                    ButtonKind::Primary,
                                    vec2(0.0, 28.0),
                                )
                                .clicked()
                                {
                                    send(cmd_tx, Command::PingPlaygrounds);
                                }

                                if icon_pill_button(
                                    right,
                                    icons::ARROWS_CLOCKWISE,
                                    Some("Reload"),
                                    "Reload server list",
                                    false,
                                )
                                .clicked()
                                {
                                    send(cmd_tx, Command::RefreshPlaygrounds);
                                }
                            });
                        }
                        Tab::Account => {
                            bar.label(display("ACCOUNT", 17.5).color(TEXT_PRIMARY));
                            bar.with_layout(Layout::right_to_left(Align::Center), |right| {
                                if g.account_refreshing {
                                    right.ctx().request_repaint_after(Duration::from_millis(32));
                                    right.add(egui::Spinner::new().size(15.0).color(ACCENT));
                                    right.label(RichText::new("Refreshing...").size(12.0).color(TEXT_SECONDARY));
                                } else if icon_pill_button(
                                    right,
                                    icons::ARROWS_CLOCKWISE,
                                    Some("Refresh Details"),
                                    "Refresh account and subscription status",
                                    false,
                                )
                                .clicked()
                                {
                                    send(cmd_tx, Command::RefreshAccount);
                                }
                            });
                        }
                        Tab::Settings => {
                            bar.label(display("SETTINGS", 17.5).color(TEXT_PRIMARY));
                            let update_state = g.update_state.clone();
                            let gh_url = github_repo_url();
                            let ver_text = format!("v{CURRENT_VERSION}");
                            bar.with_layout(Layout::right_to_left(Align::Center), |right| {
                                right.spacing_mut().item_spacing.x = 10.0;
                                match &update_state {
                                    UpdateState::Checking => {
                                        right.ctx().request_repaint_after(Duration::from_millis(32));
                                        right.label(RichText::new("Checking...").size(12.0).color(TEXT_SECONDARY));
                                        right.add(egui::Spinner::new().size(14.0).color(ACCENT));
                                    }
                                    UpdateState::Downloading { version, downloaded, total } => {
                                        right.ctx().request_repaint_after(Duration::from_millis(32));
                                        let pct = total
                                            .filter(|&t| t > 0)
                                            .map(|t| format!(" ({:.0}%)", (*downloaded as f64 / t as f64 * 100.0).clamp(0.0, 100.0)))
                                            .unwrap_or_default();
                                        right.label(
                                            semibold(format!("Updating v{version}{pct}"), 12.0).color(ACCENT_BRIGHT),
                                        );
                                        right.add(egui::Spinner::new().size(14.0).color(ACCENT));
                                    }
                                    UpdateState::Installing { .. } => {
                                        right.ctx().request_repaint_after(Duration::from_millis(32));
                                        right.label(semibold("Relaunching...", 12.0).color(ACCENT_BRIGHT));
                                        right.add(egui::Spinner::new().size(14.0).color(ACCENT));
                                    }
                                    UpdateState::Available(info) => {
                                        if action_button(
                                            right,
                                            Some(icons::CLOUD_ARROW_DOWN),
                                            &format!("Update to v{}", info.version),
                                            ButtonKind::Primary,
                                            vec2(0.0, 28.0),
                                        )
                                        .on_hover_text("Download update from GitHub and relaunch")
                                        .clicked()
                                        {
                                            send(cmd_tx, Command::InstallUpdate);
                                        }
                                    }
                                    UpdateState::Idle | UpdateState::UpToDate | UpdateState::Error(_) => {
                                        if action_button(
                                            right,
                                            None,
                                            "Check for Updates",
                                            ButtonKind::Subtle,
                                            vec2(0.0, 28.0),
                                        )
                                        .clicked()
                                        {
                                            send(cmd_tx, Command::CheckForUpdates);
                                        }
                                    }
                                }

                                if icon_pill_button(
                                    right,
                                    icons::ARROW_SQUARE_OUT,
                                    Some("GitHub"),
                                    &gh_url,
                                    false,
                                )
                                .clicked()
                                {
                                    open_external_url(&gh_url);
                                }

                                let copy_galley = right.painter().layout_no_wrap(
                                    APP_COPYRIGHT.to_string(),
                                    FontId::new(11.5, FontFamily::Proportional),
                                    Color32::PLACEHOLDER,
                                );
                                let (copy_rect, copy_resp) =
                                    right.allocate_exact_size(copy_galley.size(), Sense::click());
                                let copy_resp = copy_resp
                                    .on_hover_text(APP_AUTHOR_URL)
                                    .on_hover_cursor(CursorIcon::PointingHand);
                                if right.is_rect_visible(copy_rect) {
                                    let col = if copy_resp.hovered() { TEXT_PRIMARY } else { TEXT_MUTED };
                                    right.painter().galley(copy_rect.min, copy_galley, col);
                                }
                                if copy_resp.clicked() {
                                    open_external_url(APP_AUTHOR_URL);
                                }

                                right.label(mono(ver_text, 11.5).color(ACCENT_BRIGHT));
                            });
                        }
                    }

                    if ui.tab == Tab::Games {
                        let is_remote = ui.games_section != GamesSection::MyGames;
                        bar.with_layout(Layout::right_to_left(Align::Center), |right| {
                            right.spacing_mut().item_spacing.x = 8.0;
                            let mut trigger_immediate_remote = false;

                            let hint = match ui.games_section {
                                GamesSection::MyGames => "Search my games...",
                                GamesSection::Library => "Search library...",
                                GamesSection::Install => "Search install catalog...",
                            };

                            Frame::new()
                                .fill(BG_SURFACE)
                                .corner_radius(CornerRadius::same(7))
                                .stroke(Stroke::new(1.0, BORDER_DEFAULT))
                                .inner_margin(Margin::symmetric(9, 0))
                                .show(right, |sbox| {
                                    sbox.allocate_ui_with_layout(
                                        vec2(264.0, 28.0),
                                        Layout::left_to_right(Align::Center),
                                        |row| {
                                            row.spacing_mut().item_spacing.x = 7.0;
                                            row.label(
                                                RichText::new(icons::MAGNIFYING_GLASS)
                                                    .size(13.0)
                                                    .color(TEXT_MUTED),
                                            );
                                            let clear_reserve = if ui.games_filter.search.is_empty() { 4.0 } else { 22.0 };
                                            let input_w = (row.available_width() - clear_reserve).max(110.0);
                                            let resp = row.add(
                                                egui::TextEdit::singleline(&mut ui.games_filter.search)
                                                    .hint_text(hint)
                                                    .frame(Frame::NONE)
                                                    .margin(Margin::ZERO)
                                                    .align(Align2::LEFT_CENTER)
                                                    .desired_width(input_w),
                                            );
                                            if resp.changed() || ui.games_filter.search != ui.last_search_text {
                                                ui.last_search_text = ui.games_filter.search.clone();
                                                if is_remote {
                                                    ui.search_debounce_deadline =
                                                        Some(Instant::now() + Duration::from_millis(260));
                                                }
                                            }
                                            if is_remote
                                                && resp.lost_focus()
                                                && row.input(|i| i.key_pressed(egui::Key::Enter))
                                            {
                                                ui.search_debounce_deadline = None;
                                                trigger_immediate_remote = true;
                                            }
                                            if !ui.games_filter.search.is_empty() {
                                                row.with_layout(Layout::right_to_left(Align::Center), |clr| {
                                                    if clr
                                                        .add(
                                                            egui::Button::new(
                                                                RichText::new(icons::X)
                                                                    .size(11.0)
                                                                    .color(TEXT_MUTED),
                                                            )
                                                            .frame(false)
                                                            .min_size(vec2(16.0, 16.0)),
                                                        )
                                                        .on_hover_cursor(CursorIcon::PointingHand)
                                                        .clicked()
                                                    {
                                                        ui.games_filter.search.clear();
                                                        ui.last_search_text.clear();
                                                        ui.search_debounce_deadline = None;
                                                        if is_remote {
                                                            trigger_immediate_remote = true;
                                                        }
                                                    }
                                                });
                                            }
                                        },
                                    );
                                });

                            if trigger_immediate_remote {
                                dispatch_games_query(ui, cmd_tx, ui.games_section, 1, false);
                            }
                        });
                    }
                },
            );
        });

    let installed_ids: HashSet<u64> = g.installed.iter().map(|x| x.id).collect();
    egui::CentralPanel::default()
        .frame(Frame::new().fill(BG_VOID).inner_margin(Margin::ZERO))
        .show(root, |ui_ed| match ui.tab {
            Tab::Games => draw_games_tab(ui_ed, g, cmd_tx, ui, &installed_ids, launch_w, launch_h),
            Tab::Servers => draw_servers_tab(ui_ed, g, cmd_tx, ui),
            Tab::Account => draw_account_tab(ui_ed, g, cmd_tx, ui),
            Tab::Settings => draw_settings_tab(ui_ed, g, cmd_tx, ui, launch_w, launch_h),
        });
}

fn draw_bottom_right_popups(
    ctx: &egui::Context,
    g: &mut Shared,
    ui: &mut UiState,
    cmd_tx: &CmdSender,
    launch_w: u32,
    launch_h: u32,
) {
    let now = Instant::now();
    g.toasts.retain(|t| {
        if ui.hovered_toast_ids.contains(&t.id) {
            true
        } else {
            now.saturating_duration_since(t.created_at) < t.duration
        }
    });

    let has_toasts = !g.toasts.is_empty();
    let active_session = g.active_session.clone();
    if !has_toasts && active_session.is_none() {
        ui.hovered_toast_ids.clear();
        return;
    }

    if has_toasts {
        ctx.request_repaint_after(Duration::from_millis(80));
    }

    let mut new_hovered = HashSet::new();
    let mut dismissed_ids: Vec<u64> = Vec::new();
    let toasts_snapshot = g.toasts.clone();

    Area::new(Id::unique("bottom_right_popups"))
        .anchor(Align2::RIGHT_BOTTOM, vec2(-18.0, -18.0))
        .order(Order::Foreground)
        .show(ctx, |stack| {
            // WHY: Area::anchor(RIGHT_BOTTOM) already pins bottom-right; top-down layout avoids egui bottom-up inversion.
            stack.set_width(308.0);
            stack.spacing_mut().item_spacing.y = 8.0;

            for toast in toasts_snapshot.iter() {
                let accent = match toast.kind {
                    ToastKind::Error => PING_HIGH,
                    ToastKind::Warning => PING_FAIR,
                    ToastKind::Success => PLAY_GREEN_BRIGHT,
                    ToastKind::Info => ACCENT_BRIGHT,
                };

                let elapsed = now.saturating_duration_since(toast.created_at).as_secs_f32();
                let remaining_frac = (1.0 - elapsed / toast.duration.as_secs_f32().max(0.1)).clamp(0.0, 1.0);

                let frame_resp = stack
                    .push_id(toast.id, |slot| {
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(19, 17, 18, 250))
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, BORDER_DEFAULT))
                            .inner_margin(Margin {
                                left: 12,
                                right: 12,
                                top: 10,
                                bottom: 9,
                            })
                            .shadow(Shadow {
                                offset: [0, 6],
                                blur: 16,
                                spread: 0,
                                color: Color32::from_black_alpha(115),
                            })
                            .show(slot, |card| {
                                let inner_w = 284.0;
                                card.set_width(inner_w);
                                card.spacing_mut().item_spacing.y = 0.0;

                                let top_y = card.cursor().top();
                                let left_x = card.cursor().left();
                                let close_sz = 18.0;
                                let text_w = inner_w - close_sz - 8.0;

                                card.allocate_ui_with_layout(
                                    vec2(text_w, 16.0),
                                    Layout::top_down(Align::LEFT),
                                    |body| {
                                        body.set_width(text_w);
                                        body.spacing_mut().item_spacing.y = 3.0;
                                        body.add(
                                            egui::Label::new(
                                                semibold(truncate_utf8(&toast.title, 40), 12.5).color(TEXT_PRIMARY),
                                            )
                                            .wrap(),
                                        );
                                        if let Some(detail) = &toast.detail {
                                            body.add(
                                                egui::Label::new(
                                                    RichText::new(truncate_utf8(detail, 72))
                                                        .size(11.0)
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    },
                                );

                                let close_rect = Rect::from_min_size(
                                    pos2(left_x + inner_w - close_sz, top_y - 1.0),
                                    vec2(close_sz, close_sz),
                                );
                                let close_resp = card
                                    .interact(close_rect, card.scope_id().with(("toast_x", toast.id)), Sense::click())
                                    .on_hover_cursor(CursorIcon::PointingHand);
                                if close_resp.hovered() {
                                    card.painter().rect_filled(
                                        close_rect,
                                        CornerRadius::same(4),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                                    );
                                }
                                card.painter().text(
                                    close_rect.center(),
                                    Align2::CENTER_CENTER,
                                    icons::X,
                                    FontId::new(11.0, FontFamily::Proportional),
                                    if close_resp.hovered() { TEXT_PRIMARY } else { TEXT_MUTED },
                                );
                                if close_resp.clicked() {
                                    dismissed_ids.push(toast.id);
                                }

                                card.add_space(9.0);
                                let (bar_rect, _) = card.allocate_exact_size(vec2(inner_w, 3.0), Sense::hover());
                                card.painter().rect_filled(bar_rect, CornerRadius::same(2), BG_INTERACTIVE);
                                let fill_w = (bar_rect.width() * remaining_frac).max(0.0);
                                if fill_w > 0.5 {
                                    let fill_rect = Rect::from_min_size(bar_rect.min, vec2(fill_w, bar_rect.height()));
                                    card.painter().rect_filled(fill_rect, CornerRadius::same(2), accent);
                                }
                            })
                            .response
                    })
                    .inner;

                if frame_resp.hovered() || stack.rect_contains_pointer(frame_resp.rect) {
                    new_hovered.insert(toast.id);
                }
            }

            if let Some(active) = active_session {
                let game_name = active
                    .app_id
                    .and_then(|aid| g.find_game(aid).map(|gm| gm.name))
                    .unwrap_or_else(|| "Active Session".to_string());

                let resp = Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(19, 17, 18, 250))
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(1.0, BORDER_DEFAULT))
                    .inner_margin(Margin::symmetric(12, 11))
                    .shadow(Shadow {
                        offset: [0, 8],
                        blur: 20,
                        spread: 0,
                        color: Color32::from_black_alpha(130),
                    })
                    .show(stack, |card| {
                        card.set_width(284.0);
                        centered_row(card, 20.0, |hdr| {
                            let (dot_r, _) = hdr.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                            hdr.painter().circle_filled(dot_r.center(), 3.2, PLAY_GREEN_BRIGHT);
                            hdr.label(semibold(truncate_utf8(&game_name, 22), 12.5).color(TEXT_PRIMARY));
                            hdr.with_layout(Layout::right_to_left(Align::Center), |r| {
                                r.label(mono("LIVE", 10.5).color(PLAY_GREEN_BRIGHT));
                            });
                        });
                        card.add_space(10.0);
                        card.horizontal(|btns| {
                            btns.spacing_mut().item_spacing.x = 8.0;
                            let half = (btns.available_width() - 8.0) * 0.5;
                            if action_button(
                                btns,
                                Some(icons::PLAY),
                                "Reconnect",
                                ButtonKind::Play,
                                vec2(half, 30.0),
                            )
                            .clicked()
                            {
                                send(
                                    cmd_tx,
                                    Command::ResumeActiveSession {
                                        session_id: active.session_id.clone(),
                                        app_id: active.app_id.unwrap_or(0),
                                        width: launch_w,
                                        height: launch_h,
                                    },
                                );
                            }
                            if action_button(
                                btns,
                                Some(icons::X),
                                "End",
                                ButtonKind::Danger,
                                vec2(half, 30.0),
                            )
                            .clicked()
                            {
                                send(cmd_tx, Command::FinishActiveSession(active.session_id.clone()));
                            }
                        });
                    })
                    .response;

                let stripe = Rect::from_min_size(
                    pos2(resp.rect.left() + 1.0, resp.rect.top() + 8.0),
                    vec2(2.0, (resp.rect.height() - 16.0).max(4.0)),
                );
                stack
                    .painter()
                    .rect_filled(stripe, CornerRadius::same(1), PLAY_GREEN_BRIGHT);
            }
        });

    ui.hovered_toast_ids = new_hovered;
    if !dismissed_ids.is_empty() {
        g.toasts.retain(|t| !dismissed_ids.contains(&t.id));
    }
}

fn dispatch_games_query(
    ui: &mut UiState,
    cmd_tx: &CmdSender,
    section: GamesSection,
    page: u32,
    append: bool,
) {
    match section {
        GamesSection::MyGames => {
            send(cmd_tx, Command::LoadInstalled);
        }
        GamesSection::Library => {
            ui.applied_library_filter = ui.games_filter.clone();
            send(
                cmd_tx,
                Command::GamesQuery {
                    section,
                    filter: ui.games_filter.clone(),
                    page,
                    append,
                },
            );
        }
        GamesSection::Install => {
            ui.applied_install_filter = ui.games_filter.clone();
            send(
                cmd_tx,
                Command::GamesQuery {
                    section,
                    filter: ui.games_filter.clone(),
                    page,
                    append,
                },
            );
        }
    }
}

fn draw_games_section_switch(ui_ed: &mut egui::Ui, g: &Shared, ui: &mut UiState, cmd_tx: &CmdSender) {
    let my_count = g.installed.len();
    let lib_total = if g.library.total > 0 {
        g.library.total as usize
    } else {
        g.library.games.len()
    };
    let inst_total = if g.install_catalog.total > 0 {
        g.install_catalog.total as usize
    } else {
        g.install_catalog.games.len()
    };

    centered_row(ui_ed, 32.0, |row| {
        row.spacing_mut().item_spacing.x = 18.0;
        let entries = [
            (GamesSection::MyGames, "My Games", my_count),
            (GamesSection::Library, "Library", lib_total),
            (GamesSection::Install, "Install", inst_total),
        ];
        for (sec, label, count) in entries {
            let selected = ui.games_section == sec;
            let label_galley = row.painter().layout_no_wrap(
                label.to_string(),
                FontId::new(13.0, if selected { semibold_family() } else { FontFamily::Proportional }),
                if selected { TEXT_PRIMARY } else { TEXT_SECONDARY },
            );
            let count_galley = if count > 0 {
                Some(row.painter().layout_no_wrap(
                    count.to_string(),
                    FontId::new(11.0, FontFamily::Monospace),
                    if selected { TEXT_SECONDARY } else { TEXT_MUTED },
                ))
            } else {
                None
            };
            let w = label_galley.size().x
                + count_galley.as_ref().map(|c| c.size().x + 6.0).unwrap_or(0.0)
                + 4.0;
            let (rect, resp) = row.allocate_exact_size(vec2(w, 32.0), Sense::click());
            if row.is_rect_visible(rect) {
                let p = row.painter();
                let fg = if selected || resp.hovered() {
                    TEXT_PRIMARY
                } else {
                    TEXT_SECONDARY
                };
                p.text(
                    pos2(rect.left() + 2.0, rect.center().y - 1.0),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::new(13.0, if selected { semibold_family() } else { FontFamily::Proportional }),
                    fg,
                );
                if let Some(cg) = count_galley {
                    p.galley(
                        pos2(
                            rect.left() + 2.0 + label_galley.size().x + 6.0,
                            rect.center().y - cg.size().y * 0.5 - 0.5,
                        ),
                        cg,
                        if selected { TEXT_SECONDARY } else { TEXT_MUTED },
                    );
                }
                if selected {
                    p.line_segment(
                        [pos2(rect.left(), rect.bottom() - 1.0), pos2(rect.right(), rect.bottom() - 1.0)],
                        Stroke::new(2.0, ACCENT_BRIGHT),
                    );
                }
            }
            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() && !selected {
                ui.games_section = sec;
                ui.search_debounce_deadline = None;
                match sec {
                    GamesSection::MyGames => {}
                    GamesSection::Library => {
                        if !g.library.loaded_once || ui.applied_library_filter != ui.games_filter {
                            dispatch_games_query(ui, cmd_tx, GamesSection::Library, 1, false);
                        }
                    }
                    GamesSection::Install => {
                        if !g.install_catalog.loaded_once || ui.applied_install_filter != ui.games_filter {
                            dispatch_games_query(ui, cmd_tx, GamesSection::Install, 1, false);
                        }
                    }
                }
                if g.facets.genres.is_empty() || g.facets.order_by.is_empty() {
                    send(cmd_tx, Command::LoadFacets);
                }
            }
        }
    });
    hairline_divider(ui_ed);
}

fn draw_games_tab(
    ui_ed: &mut egui::Ui,
    g: &mut Shared,
    cmd_tx: &CmdSender,
    ui: &mut UiState,
    installed_ids: &HashSet<u64>,
    launch_w: u32,
    launch_h: u32,
) {
    Frame::NONE
        .inner_margin(Margin {
            left: 20,
            right: 20,
            top: 14,
            bottom: 0,
        })
        .show(ui_ed, |hdr| {
            draw_games_section_switch(hdr, g, ui, cmd_tx);
            hdr.add_space(10.0);

            let filter_before = (
                ui.games_filter.free_only,
                ui.games_filter.controller_only,
                ui.games_filter.platform.clone(),
                ui.games_filter.genre.clone(),
                ui.games_filter.order_by.clone(),
            );
            let mut reset_clicked = false;
            let platforms_list = g.facets.platforms.clone();
            let genres_list = g.facets.genres.clone();
            let order_list = g.facets.order_by.clone();
            hdr.horizontal_wrapped(|row| {
                row.spacing_mut().item_spacing = vec2(8.0, 6.0);
                if filter_chip(row, Some(icons::TAG), "Free", ui.games_filter.free_only).clicked() {
                    ui.games_filter.free_only = !ui.games_filter.free_only;
                }
                if filter_chip(row, Some(icons::GAME_CONTROLLER), "Controller", ui.games_filter.controller_only).clicked() {
                    ui.games_filter.controller_only = !ui.games_filter.controller_only;
                }

                row.separator();

                platform_facet_combo(row, g, ui, cmd_tx, &platforms_list);
                facet_combo(
                    row,
                    "Genres",
                    "All Genres",
                    &genres_list,
                    &mut ui.games_filter.genre,
                );
                let default_order = [
                    ("popularity".to_string(), "Popularity".to_string()),
                    ("new".to_string(), "Newest".to_string()),
                    ("az".to_string(), "A -> Z".to_string()),
                    ("za".to_string(), "Z -> A".to_string()),
                ];
                let order_items = if order_list.is_empty() {
                    &default_order[..]
                } else {
                    &order_list[..]
                };
                facet_combo(
                    row,
                    "Sort by",
                    "Default",
                    order_items,
                    &mut ui.games_filter.order_by,
                );

                if icon_pill_button(row, icons::ARROWS_CLOCKWISE, None, "Refresh games", false).clicked() {
                    send(cmd_tx, Command::LoadInstalled);
                    send(cmd_tx, Command::LoadFacets);
                    if ui.games_section != GamesSection::MyGames {
                        dispatch_games_query(ui, cmd_tx, ui.games_section, 1, false);
                    } else {
                        dispatch_games_query(ui, cmd_tx, GamesSection::Library, 1, false);
                        dispatch_games_query(ui, cmd_tx, GamesSection::Install, 1, false);
                    }
                }

                if !ui.games_filter.is_empty()
                    && icon_pill_button(row, icons::X, Some("Reset"), "Clear all filters", false).clicked()
                {
                    ui.games_filter = GamesFilter::default();
                    ui.last_search_text.clear();
                    ui.search_debounce_deadline = None;
                    reset_clicked = true;
                }
            });

            let filter_after = (
                ui.games_filter.free_only,
                ui.games_filter.controller_only,
                ui.games_filter.platform.clone(),
                ui.games_filter.genre.clone(),
                ui.games_filter.order_by.clone(),
            );
            if (filter_before != filter_after || reset_clicked) && ui.games_section != GamesSection::MyGames {
                dispatch_games_query(ui, cmd_tx, ui.games_section, 1, false);
            }
        });

    ui_ed.add_space(12.0);

    let (games, is_loading, can_load_more, cur_page, total_count): (Vec<GameSummary>, bool, bool, u32, u64) =
        match ui.games_section {
            GamesSection::MyGames => {
                let filtered = filter_and_sort_games_local(&g.installed, &ui.games_filter);
                let total = filtered.len() as u64;
                (filtered, !g.installed_loaded, false, 1, total)
            }
            GamesSection::Library => {
                let st = &g.library;
                let has_more = ui.games_filter.search.trim().is_empty() && st.current_page < st.last_page;
                (st.games.clone(), st.loading || !st.loaded_once, has_more, st.current_page, st.total)
            }
            GamesSection::Install => {
                let st = &g.install_catalog;
                let has_more = ui.games_filter.search.trim().is_empty() && st.current_page < st.last_page;
                (st.games.clone(), st.loading || !st.loaded_once, has_more, st.current_page, st.total)
            }
        };

    if games.is_empty() {
        ui_ed.add_space(64.0);
        ui_ed.vertical_centered(|empty| {
            if is_loading {
                empty.ctx().request_repaint_after(Duration::from_millis(32));
                empty.add(egui::Spinner::new().size(24.0).color(TEXT_SECONDARY));
                empty.add_space(10.0);
                empty.label(RichText::new("Loading games...").size(13.0).color(TEXT_SECONDARY));
            } else if !ui.games_filter.is_empty() {
                empty.label(semibold("No games match these filters", 14.5).color(TEXT_PRIMARY));
                empty.add_space(10.0);
                if action_button(
                    empty,
                    Some(icons::X),
                    "Reset",
                    ButtonKind::Subtle,
                    vec2(0.0, 32.0),
                )
                .clicked()
                {
                    ui.games_filter = GamesFilter::default();
                    if ui.games_section != GamesSection::MyGames {
                        dispatch_games_query(ui, cmd_tx, ui.games_section, 1, false);
                    }
                }
            } else if ui.games_section == GamesSection::MyGames {
                empty.label(semibold("No games in My Games yet", 15.0).color(TEXT_PRIMARY));
                empty.add_space(6.0);
                empty.label(
                    RichText::new("Add titles from Library or Install to launch them here.")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                empty.add_space(14.0);
                if action_button(
                    empty,
                    None,
                    "Browse Library",
                    ButtonKind::Primary,
                    vec2(0.0, 34.0),
                )
                .clicked()
                {
                    ui.games_section = GamesSection::Library;
                    if !g.library.loaded_once {
                        dispatch_games_query(ui, cmd_tx, GamesSection::Library, 1, false);
                    }
                }
            } else {
                empty.label(semibold("No games available", 14.5).color(TEXT_PRIMARY));
            }
        });
        return;
    }

    ScrollArea::vertical()
        .id_salt(("games_scroll", ui.games_section as u8))
        .auto_shrink([false, false])
        .show(ui_ed, |scroll_ui| {
            Frame::NONE
                .inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 0,
                    bottom: 16,
                })
                .show(scroll_ui, |inner_ui| {
                    let avail = inner_ui.available_width().max(200.0);
                    let gap = 14.0;
                    let cols = ((avail + gap) / (204.0 + gap)).floor().max(1.0) as usize;
                    let card_w = ((avail - gap * (cols.saturating_sub(1) as f32)) / cols as f32).floor();

                    for chunk in games.chunks(cols) {
                        inner_ui.horizontal(|row_ui| {
                            row_ui.spacing_mut().item_spacing.x = gap;
                            for game in chunk {
                                draw_game_card(
                                    row_ui,
                                    g,
                                    ui,
                                    game,
                                    installed_ids.contains(&game.id),
                                    card_w,
                                    cmd_tx,
                                    launch_w,
                                    launch_h,
                                );
                            }
                        });
                        inner_ui.add_space(14.0);
                    }

                    if can_load_more {
                        inner_ui.add_space(4.0);
                        inner_ui.vertical_centered(|foot| {
                            if is_loading {
                                foot.ctx().request_repaint_after(Duration::from_millis(32));
                                foot.add(egui::Spinner::new().size(20.0).color(ACCENT));
                            } else {
                                let label = if total_count > games.len() as u64 {
                                    format!("Load More ({} / {})", games.len(), total_count)
                                } else {
                                    "Load More".to_string()
                                };
                                if action_button(
                                    foot,
                                    Some(icons::PLUS),
                                    &label,
                                    ButtonKind::Subtle,
                                    vec2(0.0, 34.0),
                                )
                                .clicked()
                                {
                                    dispatch_games_query(ui, cmd_tx, ui.games_section, cur_page + 1, true);
                                }
                            }
                        });
                        inner_ui.add_space(8.0);
                    }
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_game_card(
    ui_ed: &mut egui::Ui,
    g: &mut Shared,
    ui: &mut UiState,
    game: &GameSummary,
    is_installed: bool,
    card_w: f32,
    cmd_tx: &CmdSender,
    launch_w: u32,
    launch_h: u32,
) {
    let art_h = card_w.round();
    let footer_h = 56.0;
    let total_h = art_h + footer_h;
    // WHY: allocate card once without a background hover widget that steals footer title/platform tooltips.
    let (_, card_rect) = ui_ed.allocate_space(vec2(card_w, total_h));

    let art_rect = Rect::from_min_size(card_rect.min, vec2(card_w, art_h));
    let footer_rect = Rect::from_min_size(pos2(card_rect.left(), art_rect.bottom()), vec2(card_w, footer_h));

    let pointer_on_this_layer = ui_ed
        .ctx()
        .input(|i| i.pointer.latest_pos())
        .map(|pos| ui_ed.ctx().layer_id_at(pos) == Some(ui_ed.layer_id()))
        .unwrap_or(false);
    let card_hovered = g.phase == Phase::Library && pointer_on_this_layer && ui_ed.rect_contains_pointer(card_rect);
    let hover_t = ui_ed
        .ctx()
        .animate_bool_responsive(Id::unique(("card_hov", ui.games_section as u8, game.id)), card_hovered);

    let platform_label = resolve_platform_label(game, &g.platform_names).map(str::to_string);

    if ui_ed.is_rect_visible(card_rect) {
        let p = ui_ed.painter();
        p.rect_filled(card_rect, CornerRadius::same(8), BG_SURFACE);

        let ctx = ui_ed.ctx().clone();
        let mut painted = false;
        if let Some(url) = &game.image_url {
            request_visible_image(g, cmd_tx, url);
            if let Some(handle) = ensure_game_texture(&ctx, g, ui, url) {
                egui::Image::new(egui::load::SizedTexture::new(handle.id(), art_rect.size()))
                    .corner_radius(CornerRadius {
                        nw: 8,
                        ne: 8,
                        sw: 0,
                        se: 0,
                    })
                    .paint_at(ui_ed, art_rect);
                painted = true;
            }
        }
        if !painted {
            p.rect_filled(
                art_rect,
                CornerRadius {
                    nw: 8,
                    ne: 8,
                    sw: 0,
                    se: 0,
                },
                BG_ELEVATED,
            );
            p.text(
                art_rect.center(),
                Align2::CENTER_CENTER,
                icons::GAME_CONTROLLER,
                FontId::new(24.0, FontFamily::Proportional),
                TEXT_MUTED,
            );
        }

        if hover_t > 0.02 {
            p.rect_filled(
                art_rect,
                CornerRadius {
                    nw: 8,
                    ne: 8,
                    sw: 0,
                    se: 0,
                },
                Color32::from_rgba_unmultiplied(10, 9, 10, (hover_t * 172.0) as u8),
            );
        }

        let border = if card_hovered {
            Stroke::new(1.0, BORDER_STRONG)
        } else {
            Stroke::new(1.0, BORDER_SUBTLE)
        };
        p.rect_stroke(card_rect, CornerRadius::same(8), border, StrokeKind::Inside);
    }

    if hover_t > 0.15 && ui_ed.is_rect_visible(art_rect) {
        let mut ov = ui_ed.new_child(
            UiBuilder::new()
                .id_salt(("card_overlay_actions", ui.games_section as u8, game.id))
                .max_rect(art_rect),
        );
        if is_installed {
            let rem_size = 28.0;
            let rem_rect = Rect::from_min_size(
                pos2(art_rect.right() - rem_size - 8.0, art_rect.top() + 8.0),
                vec2(rem_size, rem_size),
            );
            let rem_resp = ov
                .interact(
                    rem_rect,
                    ov.scope_id().with(("card_remove", game.id)),
                    Sense::click(),
                )
                .on_hover_text("Remove from My Games")
                .on_hover_cursor(CursorIcon::PointingHand);
            let rem_bg = if rem_resp.hovered() {
                Color32::from_rgba_unmultiplied(BRAND_CRIMSON.r(), BRAND_CRIMSON.g(), BRAND_CRIMSON.b(), 236)
            } else {
                Color32::from_rgba_unmultiplied(14, 12, 13, 214)
            };
            let rem_border = if rem_resp.hovered() {
                Color32::from_rgba_unmultiplied(255, 160, 166, 170)
            } else {
                Color32::from_rgba_unmultiplied(247, 245, 244, 42)
            };
            let rem_fg = if rem_resp.hovered() { TEXT_PRIMARY } else { PING_HIGH };
            ov.painter().rect(
                rem_rect,
                CornerRadius::same(7),
                rem_bg,
                Stroke::new(1.0, rem_border),
                StrokeKind::Inside,
            );
            ov.painter().text(
                rem_rect.center(),
                Align2::CENTER_CENTER,
                icons::TRASH,
                FontId::new(14.0, FontFamily::Proportional),
                rem_fg,
            );
            if rem_resp.clicked() {
                send(cmd_tx, Command::Uninstall(game.id));
            }

            let cta_slot = Rect::from_center_size(art_rect.center(), vec2((art_rect.width() - 16.0).max(60.0), 36.0));
            let mut play_ui = ov.new_child(
                UiBuilder::new()
                    .id_salt(("card_play_cta", game.id))
                    .max_rect(cta_slot)
                    .layout(Layout::top_down(Align::Center)),
            );
            if card_cta_button(&mut play_ui, icons::fill::PLAY, true, "PLAY", ButtonKind::Play).clicked() {
                send(
                    cmd_tx,
                    Command::Launch {
                        app_id: game.id,
                        width: launch_w,
                        height: launch_h,
                        force_new: false,
                    },
                );
            }
        } else {
            let cta_slot = Rect::from_center_size(art_rect.center(), vec2((art_rect.width() - 16.0).max(60.0), 36.0));
            let mut btn_ui = ov.new_child(
                UiBuilder::new()
                    .id_salt(("card_inst_cta", game.id))
                    .max_rect(cta_slot)
                    .layout(Layout::top_down(Align::Center)),
            );
            if card_cta_button(
                &mut btn_ui,
                icons::CLOUD_ARROW_DOWN,
                false,
                "INSTALL",
                ButtonKind::Primary,
            )
            .clicked()
            {
                send(cmd_tx, Command::Install(game.id));
            }
        }
    }

    if ui_ed.is_rect_visible(footer_rect) {
        let ctx = ui_ed.ctx().clone();
        let plat_tex_id = platform_label.as_deref().map(|plat| {
            ensure_platform_icon_id(&ctx, g, ui, cmd_tx, game.platform_id, plat)
        });
        let inner_footer = footer_rect.shrink2(vec2(10.0, 7.0));
        let mut fui = ui_ed.new_child(
            UiBuilder::new()
                .id_salt(("card_footer", ui.games_section as u8, game.id))
                .max_rect(inner_footer),
        );
        fui.vertical(|col| {
            col.spacing_mut().item_spacing.y = 5.0;
            let title_font = FontId::new(13.8, semibold_family());
            let max_title_w = (inner_footer.width() - 2.0).max(40.0);
            let (rendered_title, was_truncated) =
                truncate_to_width(col.painter(), &game.name, &title_font, max_title_w);
            let mut title_resp = col.add(
                egui::Label::new(RichText::new(rendered_title).font(title_font).color(TEXT_PRIMARY))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false)
                    .sense(Sense::hover()),
            );
            if was_truncated {
                title_resp = title_resp.on_hover_text(&game.name);
            }
            let _ = title_resp;

            col.allocate_ui_with_layout(
                vec2(inner_footer.width(), 18.0),
                Layout::left_to_right(Align::Center),
                |meta| {
                    meta.spacing_mut().item_spacing.x = 7.0;
                    if let (Some(plat), Some(tex_id)) = (&platform_label, plat_tex_id) {
                        meta.add(
                            egui::Image::new(egui::load::SizedTexture::new(tex_id, vec2(16.0, 16.0)))
                                .sense(Sense::hover()),
                        )
                        .on_hover_text(plat.as_str());
                    }
                    if game.is_free {
                        meta.label(semibold("Free", 10.5).color(PLAY_GREEN_BRIGHT));
                    }
                    if is_installed && ui.games_section != GamesSection::MyGames {
                        meta.label(RichText::new("In Library").size(10.5).color(TEXT_MUTED));
                    }
                    if game.controller {
                        meta.with_layout(Layout::right_to_left(Align::Center), |r| {
                            r.add(
                                egui::Label::new(
                                    RichText::new(icons::GAME_CONTROLLER).size(12.5).color(TEXT_MUTED),
                                )
                                .sense(Sense::hover()),
                            )
                            .on_hover_text("Controller supported");
                        });
                    }
                },
            );
        });
    }
}

fn platform_facet_combo(
    ui_ed: &mut egui::Ui,
    g: &mut Shared,
    ui: &mut UiState,
    cmd_tx: &CmdSender,
    items: &[(String, String)],
) {
    let ctx = ui_ed.ctx().clone();
    let current = items
        .iter()
        .find(|(k, _)| k == &ui.games_filter.platform)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "Platforms".to_string());
    let has_selection = !ui.games_filter.platform.is_empty();
    let selected_text = if has_selection {
        semibold(truncate_utf8(&current, 16), 12.0).color(SELECTED_FG)
    } else {
        RichText::new(truncate_utf8(&current, 16)).size(12.0).color(TEXT_PRIMARY)
    };
    ui_ed.scope(|s| {
        if has_selection {
            let v = &mut s.style_mut().visuals;
            v.widgets.inactive.bg_fill = SELECTED_BG;
            v.widgets.inactive.weak_bg_fill = SELECTED_BG;
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, SELECTED_BORDER);
            v.widgets.hovered.bg_fill = SELECTED_BG_HOVER;
            v.widgets.hovered.weak_bg_fill = SELECTED_BG_HOVER;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, SELECTED_BORDER);
        }
        egui::ComboBox::from_id_salt(("facet", "Platforms"))
            .selected_text(selected_text)
            .width(138.0)
            .show_ui(s, |cb| {
                if cb
                    .selectable_label(ui.games_filter.platform.is_empty(), "All Platforms")
                    .clicked()
                {
                    ui.games_filter.platform.clear();
                }
                for (k, v) in items {
                    let is_sel = ui.games_filter.platform == *k;
                    let pid = k.parse::<u64>().ok();
                    let tex_id = ensure_platform_icon_id(&ctx, g, ui, cmd_tx, pid, v);
                    let row_w = cb.available_width().max(132.0);
                    let (rect, resp) = cb.allocate_exact_size(vec2(row_w, 24.0), Sense::click());
                    if cb.is_rect_visible(rect) {
                        let bg = if is_sel {
                            SELECTED_BG
                        } else if resp.hovered() {
                            BG_INTERACTIVE
                        } else {
                            Color32::TRANSPARENT
                        };
                        let border = if is_sel {
                            Stroke::new(1.0, SELECTED_BORDER)
                        } else {
                            Stroke::NONE
                        };
                        cb.painter()
                            .rect(rect, CornerRadius::same(5), bg, border, StrokeKind::Inside);
                        let icon_rect = Rect::from_min_size(
                            pos2(rect.left() + 6.0, rect.center().y - 7.5),
                            vec2(15.0, 15.0),
                        );
                        egui::Image::new(egui::load::SizedTexture::new(tex_id, vec2(15.0, 15.0)))
                            .paint_at(cb, icon_rect);
                        cb.painter().text(
                            pos2(icon_rect.right() + 7.0, rect.center().y),
                            Align2::LEFT_CENTER,
                            truncate_utf8(v, 18),
                            FontId::new(12.0, if is_sel { semibold_family() } else { FontFamily::Proportional }),
                            if is_sel { SELECTED_FG } else { TEXT_PRIMARY },
                        );
                    }
                    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        ui.games_filter.platform = k.clone();
                        cb.close();
                    }
                }
            });
    });
}

fn facet_combo(
    ui_ed: &mut egui::Ui,
    label: &str,
    all_label: &str,
    items: &[(String, String)],
    selected: &mut String,
) {
    let current = items
        .iter()
        .find(|(k, _)| k == selected)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| label.to_string());
    let has_selection = !selected.is_empty();
    let selected_text = if has_selection {
        semibold(truncate_utf8(&current, 16), 12.0).color(SELECTED_FG)
    } else {
        RichText::new(truncate_utf8(&current, 16)).size(12.0).color(TEXT_PRIMARY)
    };
    ui_ed.scope(|s| {
        if has_selection {
            let v = &mut s.style_mut().visuals;
            v.widgets.inactive.bg_fill = SELECTED_BG;
            v.widgets.inactive.weak_bg_fill = SELECTED_BG;
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, SELECTED_BORDER);
            v.widgets.hovered.bg_fill = SELECTED_BG_HOVER;
            v.widgets.hovered.weak_bg_fill = SELECTED_BG_HOVER;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, SELECTED_BORDER);
        }
        egui::ComboBox::from_id_salt(("facet", label))
            .selected_text(selected_text)
            .width(130.0)
            .show_ui(s, |ui_ed| {
                if ui_ed.selectable_label(selected.is_empty(), all_label).clicked() {
                    selected.clear();
                }
                for (k, v) in items {
                    if ui_ed.selectable_label(selected == k, v).clicked() {
                        *selected = k.clone();
                    }
                }
            });
    });
}

fn filter_chip(ui: &mut egui::Ui, icon: Option<&str>, label: &str, active: bool) -> egui::Response {
    let text = match icon {
        Some(ic) => format!("{ic}  {label}"),
        None => label.to_string(),
    };
    let g = ui
        .painter()
        .layout_no_wrap(text, FontId::new(11.5, semibold_family()), Color32::PLACEHOLDER);
    let w = (g.size().x + 16.0).round();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if active {
            if resp.hovered() {
                SELECTED_BG_HOVER
            } else {
                SELECTED_BG
            }
        } else if resp.hovered() {
            BG_ELEVATED
        } else {
            BG_SURFACE
        };
        let border = if active {
            SELECTED_BORDER
        } else if resp.hovered() {
            BORDER_DEFAULT
        } else {
            BORDER_SUBTLE
        };
        let fg = if active {
            SELECTED_FG
        } else if resp.hovered() {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        ui.painter()
            .rect(rect, CornerRadius::same(6), bg, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley(
            pos2(rect.center().x - g.size().x * 0.5, rect.center().y - g.size().y * 0.5),
            g,
            fg,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

#[derive(Clone, Copy)]
struct ServerCols {
    status_x: f32,
    status_w: f32,
    country_x: f32,
    country_w: f32,
    server_x: f32,
    latency_x: f32,
    latency_w: f32,
    ping_x: f32,
    ping_w: f32,
    jitter_x: f32,
    jitter_w: f32,
    action_x: f32,
    action_w: f32,
}

impl ServerCols {
    fn compute(inner_w: f32) -> Self {
        let gap = 12.0;
        let status_w = 50.0;
        let country_w = 126.0;
        let server_w = 154.0;
        let ping_w = 72.0;
        let jitter_w = 68.0;
        let action_w = 114.0;
        let fixed = status_w + country_w + server_w + ping_w + jitter_w + action_w + gap * 6.0;
        let latency_w = (inner_w - fixed).max(76.0);

        let status_x = 0.0;
        let country_x = status_x + status_w + gap;
        let server_x = country_x + country_w + gap;
        let latency_x = server_x + server_w + gap;
        let ping_x = latency_x + latency_w + gap;
        let jitter_x = ping_x + ping_w + gap;
        let action_x = jitter_x + jitter_w + gap;
        Self {
            status_x,
            status_w,
            country_x,
            country_w,
            server_x,
            latency_x,
            latency_w,
            ping_x,
            ping_w,
            jitter_x,
            jitter_w,
            action_x,
            action_w,
        }
    }
}

fn full_country_pill_label(p: &PlaygroundEntry) -> String {
    let trimmed = p.country.trim();
    if !trimmed.is_empty() && trimmed.len() > 2 {
        return trimmed.to_uppercase();
    }
    let iso = if !p.country_code.is_empty() {
        p.country_code.as_str()
    } else {
        trimmed
    };
    match iso.to_ascii_uppercase().as_str() {
        "US" => "UNITED STATES",
        "CA" => "CANADA",
        "MX" => "MEXICO",
        "BR" => "BRAZIL",
        "AR" => "ARGENTINA",
        "CL" => "CHILE",
        "CO" => "COLOMBIA",
        "PE" => "PERU",
        "DE" => "GERMANY",
        "FR" => "FRANCE",
        "GB" | "UK" => "UNITED KINGDOM",
        "NL" => "NETHERLANDS",
        "IT" => "ITALY",
        "ES" => "SPAIN",
        "PL" => "POLAND",
        "RO" => "ROMANIA",
        "SE" => "SWEDEN",
        "UA" => "UKRAINE",
        "RS" => "SERBIA",
        "SK" => "SLOVAKIA",
        "CZ" => "CZECHIA",
        "AT" => "AUSTRIA",
        "CH" => "SWITZERLAND",
        "BE" => "BELGIUM",
        "IE" => "IRELAND",
        "FI" => "FINLAND",
        "NO" => "NORWAY",
        "DK" => "DENMARK",
        "HU" => "HUNGARY",
        "BG" => "BULGARIA",
        "PT" => "PORTUGAL",
        "GR" => "GREECE",
        "TR" => "TURKEY",
        "JP" => "JAPAN",
        "KR" => "SOUTH KOREA",
        "SG" => "SINGAPORE",
        "AU" => "AUSTRALIA",
        other if !other.is_empty() => return other.to_string(),
        _ => "UNKNOWN",
    }
    .to_string()
}

fn draw_servers_tab(ui_ed: &mut egui::Ui, g: &mut Shared, cmd_tx: &CmdSender, ui: &mut UiState) {
    if g.pinging_playgrounds {
        ui_ed.ctx().request_repaint_after(Duration::from_millis(32));
    }

    Frame::NONE
        .inner_margin(Margin {
            left: 20,
            right: 20,
            top: 14,
            bottom: 0,
        })
        .show(ui_ed, |hdr| {
            centered_row(hdr, 32.0, |row| {
                let regions = ["All Regions", "Europe", "North America", "South America"];
                let region_idx = regions.iter().position(|&r| r == ui.server_region_filter);
                if let Some(clicked) = segmented_control_auto(row, &regions, region_idx) {
                    ui.server_region_filter = regions[clicked];
                }

                row.with_layout(Layout::right_to_left(Align::Center), |right| {
                    right.spacing_mut().item_spacing.x = 8.0;
                    let sorts = [ServerSort::Ping, ServerSort::Jitter];
                    let sort_idx = sorts.iter().position(|&s| s == ui.server_sort);
                    if let Some(clicked) = segmented_control_auto(right, &["Ping", "Jitter"], sort_idx) {
                        ui.server_sort = sorts[clicked];
                    }
                });
            });
        });

    ui_ed.add_space(12.0);

    let mut filtered: Vec<PlaygroundEntry> = g
        .playgrounds
        .iter()
        .filter(|p| ui.server_region_filter == "All Regions" || p.region_group == ui.server_region_filter)
        .cloned()
        .collect();

    filtered.sort_by(|a, b| match ui.server_sort {
        ServerSort::Ping => match (a.ping_ms, b.ping_ms) {
            (Some(pa), Some(pb)) => pa
                .partial_cmp(&pb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.title.cmp(&b.title)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.title.cmp(&b.title),
        },
        ServerSort::Jitter => match (a.jitter_ms, b.jitter_ms) {
            (Some(ja), Some(jb)) => ja
                .partial_cmp(&jb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.title.cmp(&b.title)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.title.cmp(&b.title),
        },
    });

    if filtered.is_empty() {
        ui_ed.add_space(48.0);
        ui_ed.vertical_centered(|empty| {
            empty.label(semibold("No servers match this filter", 14.5).color(TEXT_PRIMARY));
        });
        return;
    }

    let max_ping_ms = filtered
        .iter()
        .filter_map(|p| p.ping_ms)
        .fold(0.0_f64, f64::max);

    ScrollArea::vertical()
        .id_salt("servers_scroll")
        .auto_shrink([false, false])
        .show(ui_ed, |scroll| {
            Frame::NONE
                .inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 0,
                    bottom: 16,
                })
                .show(scroll, |inner| {
                    let table_w = inner.available_width().max(700.0);
                    let inner_w = (table_w - 28.0).max(672.0);
                    let cols = ServerCols::compute(inner_w);

                    Frame::new()
                        .fill(BG_SURFACE)
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(Margin::ZERO)
                        .show(inner, |table| {
                            table.set_width(table_w);
                            table.spacing_mut().item_spacing.y = 0.0;

                            Frame::new()
                                .fill(BG_RAIL)
                                .corner_radius(CornerRadius {
                                    nw: 8,
                                    ne: 8,
                                    sw: 0,
                                    se: 0,
                                })
                                .inner_margin(Margin::symmetric(14, 9))
                                .show(table, |hdr| {
                                    let (hrect, _) = hdr.allocate_exact_size(vec2(inner_w, 16.0), Sense::hover());
                                    let p = hdr.painter();
                                    let cy = hrect.center().y;
                                    let font = FontId::new(10.5, semibold_family());
                                    p.text(
                                        pos2(hrect.left() + cols.status_x + cols.status_w * 0.5, cy),
                                        Align2::CENTER_CENTER,
                                        "STATUS",
                                        font.clone(),
                                        TEXT_MUTED,
                                    );
                                    p.text(
                                        pos2(hrect.left() + cols.country_x, cy),
                                        Align2::LEFT_CENTER,
                                        "COUNTRY",
                                        font.clone(),
                                        TEXT_MUTED,
                                    );
                                    p.text(
                                        pos2(hrect.left() + cols.server_x, cy),
                                        Align2::LEFT_CENTER,
                                        "SERVER",
                                        font.clone(),
                                        TEXT_MUTED,
                                    );
                                    p.text(
                                        pos2(hrect.left() + cols.latency_x, cy),
                                        Align2::LEFT_CENTER,
                                        "LATENCY",
                                        font.clone(),
                                        TEXT_MUTED,
                                    );
                                    p.text(
                                        pos2(hrect.left() + cols.ping_x + cols.ping_w, cy),
                                        Align2::RIGHT_CENTER,
                                        "PING",
                                        font.clone(),
                                        TEXT_MUTED,
                                    );
                                    p.text(
                                        pos2(hrect.left() + cols.jitter_x + cols.jitter_w, cy),
                                        Align2::RIGHT_CENTER,
                                        "JITTER",
                                        font,
                                        TEXT_MUTED,
                                    );
                                });
                            hairline_divider(table);

                            for (idx, p) in filtered.iter().enumerate() {
                                if idx > 0 {
                                    hairline_divider(table);
                                }
                                let is_selected = g.preferred_playground_id == p.id;
                                let expanded = ui.expanded_server_id == Some(p.id);
                                let row_bg = if is_selected {
                                    Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 24)
                                } else {
                                    Color32::TRANSPARENT
                                };

                                let row_resp = Frame::new()
                                    .fill(row_bg)
                                    .inner_margin(Margin::symmetric(14, 9))
                                    .show(table, |row_wrap| {
                                        let (_, rrect) = row_wrap.allocate_space(vec2(inner_w, 34.0));
                                        let cy = rrect.center().y;
                                        let x0 = rrect.left();

                                        let sq_size = 12.0;
                                        let status_rect = Rect::from_min_size(
                                            pos2(
                                                (x0 + cols.status_x + (cols.status_w - sq_size) * 0.5).round(),
                                                (cy - sq_size * 0.5).round(),
                                            ),
                                            vec2(sq_size, sq_size),
                                        );
                                        let status_col = if p.available { PLAY_GREEN_BRIGHT } else { PING_HIGH };
                                        row_wrap
                                            .painter()
                                            .rect_filled(status_rect, CornerRadius::same(2), status_col);
                                        row_wrap
                                            .interact(status_rect, row_wrap.scope_id().with(("srv_st", p.id)), Sense::hover())
                                            .on_hover_text(if p.available { "Online" } else { "Offline" });

                                        let country_label = full_country_pill_label(p);
                                        let pill_font = FontId::new(10.5, semibold_family());
                                        let country_trimmed = truncate_utf8(&country_label, 16);
                                        {
                                            let painter = row_wrap.painter();
                                            let cg = painter.layout_no_wrap(
                                                country_trimmed.to_string(),
                                                pill_font,
                                                TEXT_SECONDARY,
                                            );
                                            let pill_w = (cg.size().x + 14.0).min(cols.country_w).round();
                                            let pill_rect = Rect::from_min_size(
                                                pos2(x0 + cols.country_x, (cy - 11.0).round()),
                                                vec2(pill_w, 22.0),
                                            );
                                            painter.rect(
                                                pill_rect,
                                                CornerRadius::same(5),
                                                BG_ELEVATED,
                                                Stroke::new(1.0, BORDER_SUBTLE),
                                                StrokeKind::Inside,
                                            );
                                            painter.galley(
                                                pos2(
                                                    pill_rect.center().x - cg.size().x * 0.5,
                                                    pill_rect.center().y - cg.size().y * 0.5,
                                                ),
                                                cg,
                                                TEXT_SECONDARY,
                                            );

                                            painter.text(
                                                pos2(x0 + cols.server_x, cy),
                                                Align2::LEFT_CENTER,
                                                truncate_utf8(&p.title, 20),
                                                FontId::new(13.0, semibold_family()),
                                                TEXT_PRIMARY,
                                            );
                                        }

                                        let lat_rect = Rect::from_min_size(
                                            pos2(x0 + cols.latency_x, cy - 8.0),
                                            vec2(cols.latency_w, 16.0),
                                        );
                                        let mut lat_ui = row_wrap.new_child(
                                            UiBuilder::new()
                                                .id_salt(("srv_lat", p.id))
                                                .max_rect(lat_rect),
                                        );
                                        latency_bar(&mut lat_ui, p.ping_ms, max_ping_ms, cols.latency_w);

                                        {
                                            let painter = row_wrap.painter();
                                            let ms_str = if p.probing && p.ping_ms.is_none() {
                                                "...".to_string()
                                            } else {
                                                p.ping_ms
                                                    .map(|ms| format!("{ms:.1} ms"))
                                                    .unwrap_or_else(|| "—".into())
                                            };
                                            painter.text(
                                                pos2(x0 + cols.ping_x + cols.ping_w, cy),
                                                Align2::RIGHT_CENTER,
                                                ms_str,
                                                FontId::new(12.5, FontFamily::Monospace),
                                                ping_color(p.ping_ms),
                                            );

                                            let jit_text = p
                                                .jitter_ms
                                                .map(|j| format!("±{j:.1} ms"))
                                                .unwrap_or_else(|| "—".into());
                                            painter.text(
                                                pos2(x0 + cols.jitter_x + cols.jitter_w, cy),
                                                Align2::RIGHT_CENTER,
                                                jit_text,
                                                FontId::new(12.0, FontFamily::Monospace),
                                                TEXT_SECONDARY,
                                            );
                                        }

                                        let act_rect = Rect::from_min_size(
                                            pos2(x0 + cols.action_x, cy - 14.0),
                                            vec2(cols.action_w, 28.0),
                                        );
                                        let mut act_ui = row_wrap.new_child(
                                            UiBuilder::new()
                                                .id_salt(("srv_act", p.id))
                                                .max_rect(act_rect),
                                        );
                                        act_ui.with_layout(Layout::right_to_left(Align::Center), |right| {
                                            right.spacing_mut().item_spacing.x = 8.0;
                                            let sel_lbl = if is_selected { "Selected" } else { "Select" };
                                            let sel_kind = if is_selected {
                                                ButtonKind::Primary
                                            } else {
                                                ButtonKind::Subtle
                                            };
                                            if action_button(
                                                right,
                                                if is_selected { Some(icons::CHECK) } else { None },
                                                sel_lbl,
                                                sel_kind,
                                                vec2(0.0, 26.0),
                                            )
                                            .on_hover_text(if is_selected {
                                                "Reset to Auto server"
                                            } else {
                                                "Select this server"
                                            })
                                            .clicked()
                                            {
                                                let target = if is_selected { 0 } else { p.id };
                                                send(cmd_tx, Command::SetPreferredPlayground(target));
                                            }

                                            let caret = if expanded {
                                                icons::CARET_DOWN
                                            } else {
                                                icons::CARET_RIGHT
                                            };
                                            if icon_pill_button(right, caret, None, "Gateway nodes", expanded).clicked() {
                                                ui.expanded_server_id = if expanded { None } else { Some(p.id) };
                                            }
                                        });
                                    })
                                    .response;

                                if is_selected {
                                    let accent_bar = Rect::from_min_size(
                                        pos2(row_resp.rect.left(), row_resp.rect.top() + 6.0),
                                        vec2(2.5, (row_resp.rect.height() - 12.0).max(4.0)),
                                    );
                                    table.painter().rect_filled(accent_bar, CornerRadius::same(1), ACCENT);
                                }

                                if expanded {
                                    Frame::new()
                                        .fill(BG_VOID)
                                        .inner_margin(Margin::symmetric(20, 8))
                                        .show(table, |drawer| {
                                            drawer.set_width((table_w - 40.0).max(360.0));
                                            if p.gateway_probes.is_empty() {
                                                drawer.label(mono(p.gateway_hosts.join("   |   "), 11.0).color(TEXT_MUTED));
                                            } else {
                                                drawer.horizontal_wrapped(|nodes| {
                                                    nodes.spacing_mut().item_spacing = vec2(16.0, 4.0);
                                                    for gp in &p.gateway_probes {
                                                        let rtt_txt = gp
                                                            .rtt_ms
                                                            .map(|v| format!("{v:.1}ms"))
                                                            .unwrap_or_else(|| "timeout".into());
                                                        nodes.horizontal(|pair| {
                                                            pair.spacing_mut().item_spacing.x = 6.0;
                                                            pair.label(mono(&gp.host, 11.0).color(TEXT_SECONDARY));
                                                            pair.label(mono(rtt_txt, 11.0).color(ping_color(gp.rtt_ms)));
                                                        });
                                                    }
                                                });
                                            }
                                        });
                                }
                            }
                        });
                });
        });
}

fn account_info_row(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    let w = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.text(
            pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::new(12.5, FontFamily::Proportional),
            TEXT_SECONDARY,
        );
        p.text(
            pos2(rect.right(), rect.center().y),
            Align2::RIGHT_CENTER,
            value,
            FontId::new(13.0, semibold_family()),
            value_color,
        );
    }
}

fn draw_account_tab(ui_ed: &mut egui::Ui, g: &mut Shared, cmd_tx: &CmdSender, ui: &mut UiState) {
    if g.account_refreshing {
        ui_ed.ctx().request_repaint_after(Duration::from_millis(32));
    }

    let display_name = g
        .user_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Not set")
        .to_string();
    let display_email = g
        .user_email
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Not set")
        .to_string();
    let display_birthdate = g
        .user_birthdate
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Not set")
        .to_string();
    let display_gender = g
        .user_gender
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Not set")
        .to_string();
    let can_play = g.user_can_play;
    let plan_name = g.subscription_plan_label().to_string();
    let sub = g.subscription.clone();
    let free_time = g.user_free_time.clone();

    ScrollArea::vertical()
        .id_salt("account_scroll")
        .auto_shrink([false, false])
        .show(ui_ed, |scroll| {
            Frame::NONE
                .inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 14,
                    bottom: 20,
                })
                .show(scroll, |inner| {
                    let full_w = inner.available_width().max(520.0);
                    let col_w = full_w.min(820.0);
                    let left_pad = ((full_w - col_w) * 0.5).max(0.0);

                    inner.horizontal(|outer| {
                        if left_pad > 0.5 {
                            outer.add_space(left_pad);
                        }
                        outer.vertical(|col| {
                            col.set_width(col_w);

                            settings_section_header(col, col_w, "Profile", |_| {});
                            settings_group(col, col_w, |card| {
                                let hdr_w = card.available_width().max(200.0);
                                let (_, hdr_rect) = card.allocate_space(vec2(hdr_w, 64.0));
                                let av_size = 60.0;
                                let av_rect = Rect::from_min_size(
                                    pos2(hdr_rect.left(), (hdr_rect.center().y - av_size * 0.5).round()),
                                    vec2(av_size, av_size),
                                );
                                paint_user_avatar(card, g, ui, cmd_tx, av_rect, 22.0);

                                let hero_name = if display_name != "Not set" {
                                    display_name.as_str()
                                } else {
                                    display_email.as_str()
                                };
                                let text_x = av_rect.right() + 16.0;
                                let name_g = card.painter().layout_no_wrap(
                                    hero_name.to_string(),
                                    FontId::new(17.5, semibold_family()),
                                    TEXT_PRIMARY,
                                );
                                let email_g = card.painter().layout_no_wrap(
                                    display_email.clone(),
                                    FontId::new(12.5, FontFamily::Proportional),
                                    TEXT_SECONDARY,
                                );
                                let text_gap = 4.0;
                                let block_h = name_g.size().y + text_gap + email_g.size().y;
                                let block_top = (hdr_rect.center().y - block_h * 0.5).round();
                                let name_h = name_g.size().y;
                                card.painter().galley(pos2(text_x, block_top), name_g, TEXT_PRIMARY);
                                card.painter()
                                    .galley(pos2(text_x, block_top + name_h + text_gap), email_g, TEXT_SECONDARY);

                                card.add_space(4.0);
                                hairline_divider(card);
                                card.add_space(4.0);

                                account_info_row(card, "Nickname", &display_name, TEXT_PRIMARY);
                                card.add_space(4.0);
                                hairline_divider(card);
                                card.add_space(4.0);

                                account_info_row(card, "Email", &display_email, TEXT_PRIMARY);
                                card.add_space(4.0);
                                hairline_divider(card);
                                card.add_space(4.0);

                                account_info_row(
                                    card,
                                    "Birthdate",
                                    &display_birthdate,
                                    if display_birthdate == "Not set" { TEXT_MUTED } else { TEXT_PRIMARY },
                                );
                                card.add_space(4.0);
                                hairline_divider(card);
                                card.add_space(4.0);

                                account_info_row(
                                    card,
                                    "Gender",
                                    &display_gender,
                                    if display_gender == "Not set" { TEXT_MUTED } else { TEXT_PRIMARY },
                                );
                            });

                            col.add_space(18.0);

                            settings_section_header(col, col_w, "My Subscription", |_| {});
                            settings_group(col, col_w, |card| {
                                let has_active_sub = sub.is_some() || g.subscriptions_count > 0;
                                let (status_title, status_sub, status_col, badge_bg, badge_border) = if can_play {
                                    let sub_msg = if has_active_sub {
                                        "You have an active subscription"
                                    } else {
                                        "You have active play time available"
                                    };
                                    (
                                        "You can play",
                                        sub_msg,
                                        PLAY_GREEN_BRIGHT,
                                        Color32::from_rgba_unmultiplied(36, 168, 92, 28),
                                        Color32::from_rgba_unmultiplied(62, 207, 124, 102),
                                    )
                                } else {
                                    (
                                        "You can't play",
                                        "You don't have an active subscription",
                                        PING_HIGH,
                                        Color32::from_rgba_unmultiplied(BRAND_CRIMSON.r(), BRAND_CRIMSON.g(), BRAND_CRIMSON.b(), 28),
                                        Color32::from_rgba_unmultiplied(BRAND_CRIMSON.r(), BRAND_CRIMSON.g(), BRAND_CRIMSON.b(), 110),
                                    )
                                };

                                let banner_w = (card.available_width() - 24.0).max(200.0);
                                Frame::new()
                                    .fill(badge_bg)
                                    .corner_radius(CornerRadius::same(7))
                                    .stroke(Stroke::new(1.0, badge_border))
                                    .inner_margin(Margin::symmetric(12, 10))
                                    .show(card, |banner| {
                                        banner.set_width(banner_w);
                                        centered_row(banner, 22.0, |row| {
                                            let (sq_rect, _) = row.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                            row.painter().rect_filled(sq_rect, CornerRadius::same(2), status_col);
                                            row.label(semibold(status_title, 13.5).color(status_col));
                                            row.with_layout(Layout::right_to_left(Align::Center), |r| {
                                                r.label(RichText::new(status_sub).size(11.5).color(TEXT_SECONDARY));
                                            });
                                        });
                                    });

                                card.add_space(6.0);

                                let plan_display = if let Some(s) = sub.as_ref() {
                                    if !s.status.is_empty() {
                                        format!("{} ({})", s.plan_name, s.status)
                                    } else {
                                        s.plan_name.clone()
                                    }
                                } else {
                                    plan_name.clone()
                                };
                                account_info_row(
                                    card,
                                    "Plan",
                                    &plan_display,
                                    if can_play { TEXT_PRIMARY } else { TEXT_MUTED },
                                );

                                card.add_space(4.0);
                                hairline_divider(card);
                                card.add_space(4.0);

                                let date_label = match sub.as_ref() {
                                    Some(s) if s.has_expiration => "Expiration Date",
                                    Some(_) => "Renews / Expires",
                                    None => "Expiration Date",
                                };
                                let date_val = sub
                                    .as_ref()
                                    .and_then(|s| s.formatted_expiration_date())
                                    .unwrap_or_else(|| "—".to_string());
                                account_info_row(
                                    card,
                                    date_label,
                                    &date_val,
                                    if date_val == "—" { TEXT_MUTED } else { TEXT_PRIMARY },
                                );

                                card.add_space(4.0);
                                hairline_divider(card);
                                card.add_space(4.0);

                                let countdown_val = sub
                                    .as_ref()
                                    .and_then(|s| s.remaining_countdown(std::time::SystemTime::now()))
                                    .or_else(|| free_time.clone())
                                    .unwrap_or_else(|| "—".to_string());
                                let countdown_col = if countdown_val == "Expired" {
                                    PING_HIGH
                                } else if countdown_val == "—" {
                                    TEXT_MUTED
                                } else {
                                    ACCENT_BRIGHT
                                };
                                account_info_row(card, "Time Remaining", &countdown_val, countdown_col);
                            });
                        });
                    });
                });
        });
}

fn settings_section_header(
    ui: &mut egui::Ui,
    width: f32,
    title: &str,
    right_slot: impl FnOnce(&mut egui::Ui),
) {
    ui.allocate_ui_with_layout(vec2(width, 24.0), Layout::left_to_right(Align::Center), |row| {
        row.label(semibold(title, 13.0).color(TEXT_PRIMARY));
        row.with_layout(Layout::right_to_left(Align::Center), right_slot);
    });
    ui.add_space(6.0);
}

fn hud_metric_chip(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let icon = if active { icons::EYE } else { icons::EYE_SLASH };
    let text = format!("{icon}  {label}");
    let g = ui
        .painter()
        .layout_no_wrap(text, FontId::new(11.5, semibold_family()), Color32::PLACEHOLDER);
    let w = (g.size().x + 16.0).round();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if active {
            if resp.hovered() {
                SELECTED_BG_HOVER
            } else {
                SELECTED_BG
            }
        } else if resp.hovered() {
            BG_ELEVATED
        } else {
            BG_VOID
        };
        let border = if active {
            SELECTED_BORDER
        } else if resp.hovered() {
            BORDER_DEFAULT
        } else {
            BORDER_SUBTLE
        };
        let fg = if active {
            SELECTED_FG
        } else if resp.hovered() {
            TEXT_SECONDARY
        } else {
            TEXT_MUTED
        };
        ui.painter()
            .rect(rect, CornerRadius::same(6), bg, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley(
            pos2(rect.center().x - g.size().x * 0.5, rect.center().y - g.size().y * 0.5),
            g,
            fg,
        );
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn settings_group(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_SURFACE)
        .corner_radius(CornerRadius::same(8))
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |card| {
            card.vertical(|card| {
                card.set_width((width - 34.0).max(200.0));
                add_contents(card);
            });
        });
}

fn draw_resolution_group_header(cb: &mut egui::Ui, label: &str) {
    cb.add_space(4.0);
    hairline_divider(cb);
    cb.add_space(4.0);
    let w = cb.available_width().max(120.0);
    let (rect, _) = cb.allocate_exact_size(vec2(w, 18.0), Sense::hover());
    if cb.is_rect_visible(rect) {
        cb.painter().text(
            pos2(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::new(11.5, bold_family()),
            TEXT_SECONDARY,
        );
    }
}

fn paint_resolution_tier_pill(
    p: &egui::Painter,
    left_x: f32,
    center_y: f32,
    tier: &str,
    selected: bool,
) {
    let is_hi_res = matches!(tier, "4K" | "2K" | "1440p" | "1600p");
    let pill_font = FontId::new(10.0, semibold_family());
    let pill_fg = if selected {
        SELECTED_FG
    } else if is_hi_res {
        BRAND_AMBER
    } else {
        TEXT_SECONDARY
    };
    let pg = p.layout_no_wrap(tier.to_string(), pill_font, pill_fg);
    let pill_w = (pg.size().x + 12.0).round();
    let pill_h = 17.0;
    let pill_rect = Rect::from_min_size(
        pos2(left_x.round(), (center_y - pill_h * 0.5).round()),
        vec2(pill_w, pill_h),
    );
    let pill_bg = if selected {
        Color32::from_rgba_unmultiplied(247, 245, 244, 34)
    } else if is_hi_res {
        Color32::from_rgba_unmultiplied(BRAND_AMBER.r(), BRAND_AMBER.g(), BRAND_AMBER.b(), 22)
    } else {
        BG_ELEVATED
    };
    let pill_border = if selected {
        Color32::from_rgba_unmultiplied(247, 245, 244, 68)
    } else if is_hi_res {
        Color32::from_rgba_unmultiplied(BRAND_AMBER.r(), BRAND_AMBER.g(), BRAND_AMBER.b(), 82)
    } else {
        BORDER_DEFAULT
    };
    p.rect(
        pill_rect,
        CornerRadius::same(4),
        pill_bg,
        Stroke::new(1.0, pill_border),
        StrokeKind::Inside,
    );
    p.galley(
        pos2(
            pill_rect.center().x - pg.size().x * 0.5,
            pill_rect.center().y - pg.size().y * 0.5,
        ),
        pg,
        pill_fg,
    );
}

fn draw_resolution_row(cb: &mut egui::Ui, selected: bool, dims_text: &str, tier_pill: Option<&str>) -> bool {
    let row_w = cb.available_width().max(210.0);
    let (rect, resp) = cb.allocate_exact_size(vec2(row_w, 26.0), Sense::click());
    if cb.is_rect_visible(rect) {
        let p = cb.painter();
        let bg = if selected {
            SELECTED_BG
        } else if resp.hovered() {
            BG_INTERACTIVE
        } else {
            Color32::TRANSPARENT
        };
        let border = if selected {
            Stroke::new(1.0, SELECTED_BORDER)
        } else {
            Stroke::NONE
        };
        p.rect(rect, CornerRadius::same(5), bg, border, StrokeKind::Inside);

        let text_font = FontId::new(
            12.5,
            if selected {
                semibold_family()
            } else {
                FontFamily::Proportional
            },
        );
        let text_col = if selected { SELECTED_FG } else { TEXT_PRIMARY };
        let tg = p.layout_no_wrap(dims_text.to_string(), text_font, text_col);
        let text_x = rect.left() + 10.0;
        let text_w = tg.size().x;
        p.galley(pos2(text_x, rect.center().y - tg.size().y * 0.5), tg, text_col);

        if let Some(tier) = tier_pill {
            paint_resolution_tier_pill(p, text_x + text_w + 8.0, rect.center().y, tier, selected);
        }
    }
    let clicked = resp.on_hover_cursor(CursorIcon::PointingHand).clicked();
    if clicked {
        cb.close();
    }
    clicked
}

#[allow(clippy::too_many_arguments)]
fn draw_aligned_f32_slider_row(
    ui: &mut egui::Ui,
    label: &str,
    label_font: FontId,
    label_color: Color32,
    label_w: f32,
    val: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    step: f64,
    val_text: &str,
    val_w: f32,
    reset_tooltip: Option<&str>,
) -> (bool, bool) {
    let avail_w = ui.available_width().max(220.0);
    let row_h = if reset_tooltip.is_some() { 28.0 } else { 24.0 };
    let (_, row_rect) = ui.allocate_space(vec2(avail_w, row_h));
    let cy = row_rect.center().y;
    let gap = 12.0;

    let reset_w = if reset_tooltip.is_some() { 28.0 } else { 0.0 };

    let val_right_x = if reset_w > 0.0 {
        row_rect.right() - reset_w - gap
    } else {
        row_rect.right()
    };
    let slider_x = row_rect.left() + label_w + gap;
    let slider_w = (val_right_x - val_w - gap - slider_x).max(110.0);

    if ui.is_rect_visible(row_rect) {
        let p = ui.painter();
        p.text(pos2(row_rect.left(), cy), Align2::LEFT_CENTER, label, label_font, label_color);
        p.text(
            pos2(val_right_x, cy),
            Align2::RIGHT_CENTER,
            val_text,
            FontId::new(12.0, FontFamily::Monospace),
            TEXT_PRIMARY,
        );
    }

    let slider_rect = Rect::from_min_size(pos2(slider_x, cy - 11.0), vec2(slider_w, 22.0));
    let mut sl_ui = ui.new_child(
        UiBuilder::new()
            .id_salt(("aligned_slider", label))
            .max_rect(slider_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    sl_ui.spacing_mut().slider_width = slider_w;
    let changed = sl_ui
        .add(egui::Slider::new(val, range).step_by(step).show_value(false))
        .changed();

    let mut reset_clicked = false;
    if let Some(tip) = reset_tooltip {
        let reset_rect = Rect::from_min_size(pos2(row_rect.right() - reset_w, cy - 14.0), vec2(reset_w, 28.0));
        let mut rst_ui = ui.new_child(
            UiBuilder::new()
                .id_salt(("aligned_slider_rst", label))
                .max_rect(reset_rect)
                .layout(Layout::right_to_left(Align::Center)),
        );
        if icon_pill_button(&mut rst_ui, icons::ARROWS_CLOCKWISE, None, tip, false).clicked() {
            reset_clicked = true;
        }
    }
    (changed, reset_clicked)
}

fn draw_settings_tab(
    ui_ed: &mut egui::Ui,
    g: &mut Shared,
    cmd_tx: &CmdSender,
    ui: &mut UiState,
    launch_w: u32,
    launch_h: u32,
) {
    let hw_av1 = g.hw_av1;
    let hw_hevc = g.hw_hevc;
    let audio_outputs = g.audio_outputs.clone();
    let audio_inputs = g.audio_inputs.clone();
    let selected_server_title = if g.preferred_playground_id != 0 {
        g.playgrounds
            .iter()
            .find(|p| p.id == g.preferred_playground_id)
            .map(|p| p.title.clone())
    } else {
        None
    };
    let mut only_my_region = g.only_my_region;

    let settings = g.settings.get_or_insert_with(SettingsFile::default);
    let mut dirty = false;
    let auto_dims = snap_auto_resolution(launch_w, launch_h);

    ScrollArea::vertical()
        .id_salt("settings_scroll")
        .auto_shrink([false, false])
        .show(ui_ed, |scroll| {
            Frame::NONE
                .inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 14,
                    bottom: 20,
                })
                .show(scroll, |inner| {
                    let full_w = inner.available_width().max(520.0);
                    let col_w = full_w.min(860.0);
                    let left_pad = ((full_w - col_w) * 0.5).max(0.0);

                    inner.horizontal(|outer| {
                        if left_pad > 0.5 {
                            outer.add_space(left_pad);
                        }
                        outer.vertical(|col| {
                            col.set_width(col_w);

                            settings_section_header(col, col_w, "Stream & Display", |_| {});
                            settings_group(col, col_w, |card| {
                                let col_gap = 16.0;
                                let left_w = ((card.available_width() - col_gap) * 0.54).floor();
                                let right_w = (card.available_width() - col_gap - left_w).max(180.0);

                                card.horizontal_top(|row| {
                                    row.spacing_mut().item_spacing.x = col_gap;
                                    row.allocate_ui_with_layout(
                                        vec2(left_w, 52.0),
                                        Layout::top_down(Align::LEFT),
                                        |res_col| {
                                            res_col.label(RichText::new("Resolution").size(12.0).color(TEXT_SECONDARY));
                                            res_col.add_space(4.0);
                                            let sel_opt = option_for_preset(settings.resolution);
                                            let sel_dims = if sel_opt.width == 0 {
                                                format!("Auto ({}×{})", auto_dims.0, auto_dims.1)
                                            } else {
                                                format!("{}×{}", sel_opt.width, sel_opt.height)
                                            };
                                            let cb_resp = egui::ComboBox::from_id_salt("resolution_select")
                                                .selected_text(semibold(&sel_dims, 12.5).color(TEXT_PRIMARY))
                                                .width(left_w)
                                                .show_ui(res_col, |cb| {
                                                    cb.spacing_mut().item_spacing.y = 2.0;
                                                    let auto_label = format!("Auto ({}×{})", auto_dims.0, auto_dims.1);
                                                    if draw_resolution_row(
                                                        cb,
                                                        settings.resolution == ResolutionPreset::Auto,
                                                        &auto_label,
                                                        None,
                                                    ) {
                                                        settings.resolution = ResolutionPreset::Auto;
                                                        dirty = true;
                                                    }

                                                    draw_resolution_group_header(cb, "16:9");
                                                    for opt in RESOLUTION_OPTIONS.iter().filter(|o| o.aspect == AspectRatio::Ratio16x9) {
                                                        let dims = format!("{}×{}", opt.width, opt.height);
                                                        if draw_resolution_row(
                                                            cb,
                                                            settings.resolution == opt.value,
                                                            &dims,
                                                            Some(opt.tier),
                                                        ) {
                                                            settings.resolution = opt.value;
                                                            dirty = true;
                                                        }
                                                    }

                                                    draw_resolution_group_header(cb, "16:10");
                                                    for opt in RESOLUTION_OPTIONS.iter().filter(|o| o.aspect == AspectRatio::Ratio16x10) {
                                                        let dims = format!("{}×{}", opt.width, opt.height);
                                                        if draw_resolution_row(
                                                            cb,
                                                            settings.resolution == opt.value,
                                                            &dims,
                                                            Some(opt.tier),
                                                        ) {
                                                            settings.resolution = opt.value;
                                                            dirty = true;
                                                        }
                                                    }
                                                });

                                            if sel_opt.width > 0 {
                                                let btn_rect = cb_resp.response.rect;
                                                let pad_x = res_col.spacing().button_padding.x;
                                                let dims_w = res_col
                                                    .painter()
                                                    .layout_no_wrap(
                                                        sel_dims,
                                                        FontId::new(12.5, semibold_family()),
                                                        TEXT_PRIMARY,
                                                    )
                                                    .size()
                                                    .x;
                                                let pill_x = btn_rect.left() + pad_x + dims_w + 8.0;
                                                if pill_x + 44.0 < btn_rect.right() - 22.0 {
                                                    paint_resolution_tier_pill(
                                                        res_col.painter(),
                                                        pill_x,
                                                        btn_rect.center().y,
                                                        sel_opt.tier,
                                                        false,
                                                    );
                                                }
                                            }
                                        },
                                    );

                            row.allocate_ui_with_layout(
                                vec2(right_w, 52.0),
                                Layout::top_down(Align::LEFT),
                                |fps_col| {
                                    fps_col.label(RichText::new("Frame Rate").size(12.0).color(TEXT_SECONDARY));
                                    fps_col.add_space(4.0);
                                    let sel_fps = if settings.max_framerate > 60 { Some(1) } else { Some(0) };
                                    if let Some(idx) = segmented_control(
                                        fps_col,
                                        &[("60 FPS", None), ("120 FPS", None)],
                                        sel_fps,
                                        right_w,
                                    ) {
                                        settings.max_framerate = if idx == 1 { 120 } else { 60 };
                                        dirty = true;
                                    }
                                },
                            );
                        });

                        card.add_space(12.0);

                        card.label(RichText::new("Video Codec").size(12.0).color(TEXT_SECONDARY));
                        card.add_space(4.0);
                        let codec_presets = [
                            EncodingPreset::Auto,
                            EncodingPreset::Av1,
                            EncodingPreset::Hevc,
                            EncodingPreset::H264,
                        ];
                        let codec_idx = codec_presets.iter().position(|&c| c == settings.encoding);
                        if let Some(idx) = segmented_control_with_enabled(
                            card,
                            &[
                                ("Auto", None, true, None),
                                ("AV1", None, hw_av1, Some("AV1 hardware decode is unavailable on this device")),
                                ("H.265", None, hw_hevc, Some("H.265 hardware decode is unavailable on this device")),
                                ("H.264", None, true, None),
                            ],
                            codec_idx,
                            card.available_width(),
                        ) {
                            settings.encoding = codec_presets[idx];
                            dirty = true;
                        }

                        card.add_space(12.0);

                        card.label(RichText::new("Bandwidth & Bitrate").size(12.0).color(TEXT_SECONDARY));
                        card.add_space(4.0);
                        let quality_presets = [
                            QualityPreset::Auto,
                            QualityPreset::DataSaver,
                            QualityPreset::Balanced,
                            QualityPreset::High,
                        ];
                        let quality_idx = quality_presets.iter().position(|&q| q == settings.quality);
                        if let Some(idx) = segmented_control(
                            card,
                            &[
                                ("Auto", Some("45 Mbps")),
                                ("Data Saver", Some("15 Mbps")),
                                ("Balanced", Some("45 Mbps")),
                                ("Ultra", Some("80 Mbps")),
                            ],
                            quality_idx,
                            card.available_width(),
                        ) {
                            settings.apply_quality_preset(quality_presets[idx]);
                            dirty = true;
                        }

                        card.add_space(8.0);
                        {
                            let avail_w = card.available_width().max(220.0);
                            let (_, br_rect) = card.allocate_space(vec2(avail_w, 24.0));
                            let cy = br_rect.center().y;
                            let val_w = 68.0;
                            let gap = 12.0;
                            let sl_w = (avail_w - val_w - gap).max(120.0);

                            let sl_rect = Rect::from_min_size(pos2(br_rect.left(), cy - 11.0), vec2(sl_w, 22.0));
                            let mut sl_ui = card.new_child(
                                UiBuilder::new()
                                    .id_salt("settings_bitrate_slider")
                                    .max_rect(sl_rect)
                                    .layout(Layout::left_to_right(Align::Center)),
                            );
                            sl_ui.spacing_mut().slider_width = sl_w;
                            let mut mbps = settings.max_bitrate_mbps;
                            if sl_ui
                                .add(
                                    egui::Slider::new(&mut mbps, MIN_STREAM_BITRATE_MBPS..=MAX_STREAM_BITRATE_MBPS)
                                        .show_value(false),
                                )
                                .changed()
                            {
                                settings.set_custom_bitrate(mbps);
                                dirty = true;
                            }
                            if card.is_rect_visible(br_rect) {
                                card.painter().text(
                                    pos2(br_rect.right(), cy),
                                    Align2::RIGHT_CENTER,
                                    format!("{} Mbps", settings.max_bitrate_mbps),
                                    FontId::new(12.0, FontFamily::Monospace),
                                    TEXT_PRIMARY,
                                );
                            }
                        }

                        card.add_space(8.0);
                        hairline_divider(card);
                        card.add_space(8.0);

                        if setting_toggle_row(
                            card,
                            "enable_vsync_sw",
                            "VSync",
                            "Enabling VSync decreases image tearing but increases input latency",
                            TEXT_SECONDARY,
                            &mut settings.vsync,
                        ) {
                            dirty = true;
                        }
                    });

                    col.add_space(18.0);

                    settings_section_header(col, col_w, "Audio & Microphone", |r| {
                        if icon_pill_button(
                            r,
                            icons::ARROWS_CLOCKWISE,
                            Some("Refresh"),
                            "Refresh audio devices",
                            false,
                        )
                        .clicked()
                        {
                            send(cmd_tx, Command::RefreshAudioDevices);
                        }
                    });
                    settings_group(col, col_w, |card| {
                        let col_gap = 14.0;
                        let half_w = ((card.available_width() - col_gap) * 0.5).floor();
                        card.horizontal_top(|row| {
                            row.spacing_mut().item_spacing.x = col_gap;
                            row.allocate_ui_with_layout(
                                vec2(half_w, 50.0),
                                Layout::top_down(Align::LEFT),
                                |out_col| {
                                    out_col.label(RichText::new("Output Device").size(12.0).color(TEXT_SECONDARY));
                                    out_col.add_space(4.0);
                                    let cur_label = settings
                                        .audio_output_device
                                        .as_deref()
                                        .and_then(|id| audio_outputs.iter().find(|d| d.id == id).map(|d| d.name.as_str()))
                                        .unwrap_or("System Default");
                                    egui::ComboBox::from_id_salt("audio_output_select")
                                        .selected_text(truncate_utf8(cur_label, 30))
                                        .width(half_w)
                                        .show_ui(out_col, |cb| {
                                            if cb
                                                .selectable_label(
                                                    settings.audio_output_device.is_none(),
                                                    "System Default",
                                                )
                                                .clicked()
                                            {
                                                settings.audio_output_device = None;
                                                dirty = true;
                                            }
                                            for dev in &audio_outputs {
                                                let selected =
                                                    settings.audio_output_device.as_deref() == Some(dev.id.as_str());
                                                if cb.selectable_label(selected, &dev.name).clicked() {
                                                    settings.audio_output_device = Some(dev.id.clone());
                                                    dirty = true;
                                                }
                                            }
                                        });
                                },
                            );

                            row.allocate_ui_with_layout(
                                vec2(half_w, 50.0),
                                Layout::top_down(Align::LEFT),
                                |in_col| {
                                    in_col.label(RichText::new("Input Device").size(12.0).color(TEXT_SECONDARY));
                                    in_col.add_space(4.0);
                                    let cur_label = settings
                                        .audio_input_device
                                        .as_deref()
                                        .and_then(|id| audio_inputs.iter().find(|d| d.id == id).map(|d| d.name.as_str()))
                                        .unwrap_or("System Default");
                                    egui::ComboBox::from_id_salt("audio_input_select")
                                        .selected_text(truncate_utf8(cur_label, 30))
                                        .width(half_w)
                                        .show_ui(in_col, |cb| {
                                            if cb
                                                .selectable_label(
                                                    settings.audio_input_device.is_none(),
                                                    "System Default",
                                                )
                                                .clicked()
                                            {
                                                settings.audio_input_device = None;
                                                dirty = true;
                                            }
                                            for dev in &audio_inputs {
                                                let selected =
                                                    settings.audio_input_device.as_deref() == Some(dev.id.as_str());
                                                if cb.selectable_label(selected, &dev.name).clicked() {
                                                    settings.audio_input_device = Some(dev.id.clone());
                                                    dirty = true;
                                                }
                                            }
                                        });
                                },
                            );
                        });

                        card.add_space(10.0);
                        hairline_divider(card);
                        card.add_space(8.0);

                        centered_row(card, 32.0, |mic_row| {
                            mic_row.label(semibold("Enable Microphone", 13.0).color(TEXT_PRIMARY));

                            mic_row.with_layout(Layout::right_to_left(Align::Center), |r| {
                                r.spacing_mut().item_spacing.x = 10.0;
                                let muted = settings.microphone_muted;
                                let btn_kind = if muted {
                                    ButtonKind::Danger
                                } else {
                                    ButtonKind::Subtle
                                };
                                let btn_icon = if muted {
                                    icons::MICROPHONE_SLASH
                                } else {
                                    icons::MICROPHONE
                                };
                                let btn_lbl = if muted { "Muted" } else { "Mute" };
                                if action_button(r, Some(btn_icon), btn_lbl, btn_kind, vec2(0.0, 28.0)).clicked() {
                                    settings.microphone_muted = !settings.microphone_muted;
                                    dirty = true;
                                    send(cmd_tx, Command::SetMicMuted(settings.microphone_muted));
                                }
                                if toggle_switch(r, "mic_enable_sw", &mut settings.microphone_enabled).changed() {
                                    dirty = true;
                                }
                            });
                        });
                    });

                    col.add_space(18.0);

                    settings_section_header(col, col_w, "HUD Overlay", |r| {
                        if toggle_switch(r, "hud_master_sw", &mut settings.show_hud).changed() {
                            dirty = true;
                        }
                    });
                    settings_group(col, col_w, |card| {
                        card.horizontal_wrapped(|wrap| {
                            wrap.spacing_mut().item_spacing = vec2(7.0, 7.0);
                            let items: [(&str, &mut bool); 10] = [
                                ("Resolution", &mut settings.hud_metrics.resolution),
                                ("Codec", &mut settings.hud_metrics.codec),
                                ("Bitrate", &mut settings.hud_metrics.bitrate),
                                ("Decode FPS", &mut settings.hud_metrics.decoded_fps),
                                ("Recv FPS", &mut settings.hud_metrics.received_fps),
                                ("Packet Loss", &mut settings.hud_metrics.packet_loss),
                                ("Ping", &mut settings.hud_metrics.ping),
                                ("Input RTT", &mut settings.hud_metrics.input_rtt),
                                ("Render Delay", &mut settings.hud_metrics.present_ms),
                                ("Dropped", &mut settings.hud_metrics.dropped),
                            ];
                            for (label, flag) in items {
                                if hud_metric_chip(wrap, label, *flag).clicked() {
                                    *flag = !*flag;
                                    dirty = true;
                                }
                            }
                        });
                    });

                    col.add_space(18.0);

                    settings_section_header(col, col_w, "Keybinds", |r| {
                        if icon_pill_button(
                            r,
                            icons::ARROWS_CLOCKWISE,
                            Some("Reset"),
                            "Reset all keybinds to defaults",
                            false,
                        )
                        .clicked()
                        {
                            settings.keybinds = crate::state::Keybinds::default();
                            ui.capturing_keybind = None;
                            dirty = true;
                        }
                        if ui.capturing_keybind.is_some() {
                            r.label(
                                RichText::new("Press keys to assign (Esc to cancel)")
                                    .size(11.5)
                                    .color(ACCENT_BRIGHT),
                            );
                        }
                    });
                    settings_group(col, col_w, |card| {
                        for (idx, action) in KeybindAction::ALL.iter().copied().enumerate() {
                            if idx > 0 {
                                card.add_space(6.0);
                                hairline_divider(card);
                                card.add_space(6.0);
                            }
                            let is_capturing = ui.capturing_keybind == Some(action);
                            let is_default = settings.keybinds.is_default_for(action);
                            let bind_label = if is_capturing {
                                "Press keys...".to_string()
                            } else {
                                settings.keybinds.get(action).display_label()
                            };
                            centered_row(card, 32.0, |row| {
                                row.vertical(|meta| {
                                    meta.spacing_mut().item_spacing.y = 2.0;
                                    meta.label(semibold(action.label(), 12.5).color(TEXT_PRIMARY));
                                    meta.label(RichText::new(action.description()).size(11.0).color(TEXT_MUTED));
                                });
                                row.with_layout(Layout::right_to_left(Align::Center), |r| {
                                    if !is_default
                                        && icon_pill_button(
                                            r,
                                            icons::ARROWS_CLOCKWISE,
                                            Some("Reset"),
                                            "Reset keybind to default",
                                            false,
                                        )
                                        .clicked()
                                    {
                                        settings.keybinds.reset_one(action);
                                        if is_capturing {
                                            ui.capturing_keybind = None;
                                        }
                                        dirty = true;
                                    }
                                    let btn_kind = if is_capturing {
                                        ButtonKind::Primary
                                    } else {
                                        ButtonKind::Subtle
                                    };
                                    if action_button(r, None, &bind_label, btn_kind, vec2(96.0, 26.0))
                                        .on_hover_text("Click and press a key combination")
                                        .clicked()
                                    {
                                        ui.capturing_keybind = if is_capturing { None } else { Some(action) };
                                    }
                                });
                            });
                        }
                    });

                    col.add_space(18.0);

                    settings_section_header(col, col_w, "Color Grading", |r| {
                        if icon_pill_button(r, icons::ARROWS_CLOCKWISE, Some("Reset"), "Reset color grading", false)
                            .clicked()
                        {
                            settings.brightness = 0.0;
                            settings.contrast = 1.0;
                            settings.saturation = 1.0;
                            dirty = true;
                        }
                    });
                    settings_group(col, col_w, |card| {
                        shader_color_preview(card, settings.brightness, settings.contrast, settings.saturation);
                        card.add_space(12.0);
                        let cg_font = FontId::new(12.5, FontFamily::Proportional);
                        let b_clean = if settings.brightness.abs() < 0.005 {
                            0.0
                        } else {
                            settings.brightness
                        };
                        let b_str = format!("{b_clean:+.2}");
                        if draw_aligned_f32_slider_row(
                            card,
                            "Brightness",
                            cg_font.clone(),
                            TEXT_SECONDARY,
                            96.0,
                            &mut settings.brightness,
                            -0.3..=0.3,
                            0.01,
                            &b_str,
                            48.0,
                            None,
                        )
                        .0
                        {
                            dirty = true;
                        }
                        card.add_space(6.0);
                        let c_str = format!("{:.2}", settings.contrast);
                        if draw_aligned_f32_slider_row(
                            card,
                            "Contrast",
                            cg_font.clone(),
                            TEXT_SECONDARY,
                            96.0,
                            &mut settings.contrast,
                            0.5..=1.8,
                            0.01,
                            &c_str,
                            48.0,
                            None,
                        )
                        .0
                        {
                            dirty = true;
                        }
                        card.add_space(6.0);
                        let s_str = format!("{:.2}", settings.saturation);
                        if draw_aligned_f32_slider_row(
                            card,
                            "Saturation",
                            cg_font,
                            TEXT_SECONDARY,
                            96.0,
                            &mut settings.saturation,
                            0.0..=1.8,
                            0.01,
                            &s_str,
                            48.0,
                            None,
                        )
                        .0
                        {
                            dirty = true;
                        }
                    });

                    col.add_space(18.0);

                    settings_section_header(col, col_w, "Matchmaker Routing", |r| {
                        if let Some(selected_srv) = &selected_server_title {
                            if icon_pill_button(r, icons::X, Some("Auto"), "Return to automatic server selection", false)
                                .clicked()
                            {
                                send(cmd_tx, Command::SetPreferredPlayground(0));
                            }
                            r.label(mono(truncate_utf8(selected_srv, 18), 11.0).color(TEXT_SECONDARY));
                        }
                    });
                    settings_group(col, col_w, |card| {
                        centered_row(card, 32.0, |reg| {
                            reg.label(semibold("Block Distant Regions", 13.0).color(TEXT_PRIMARY));
                            reg.with_layout(Layout::right_to_left(Align::Center), |r| {
                                if toggle_switch(r, "only_my_region_sw", &mut only_my_region).changed() {
                                    send(cmd_tx, Command::SetOnlyMyRegion(only_my_region));
                                }
                            });
                        });
                    });

                    col.add_space(18.0);

                    settings_section_header(col, col_w, "Advanced Settings", |_| {});
                    settings_group(col, col_w, |card| {
                        if setting_toggle_row(
                            card,
                            "adv_anti_idle",
                            "Auto-Prevent Inactivity Kick",
                            "Automatically keeps your session active so you won't be disconnected for inactivity",
                            TEXT_MUTED,
                            &mut settings.auto_prevent_inactivity,
                        ) {
                            dirty = true;
                            send(cmd_tx, Command::SetAutoPreventInactivity(settings.auto_prevent_inactivity));
                        }

                        card.add_space(8.0);
                        hairline_divider(card);
                        card.add_space(8.0);

                        if setting_toggle_row(
                            card,
                            "adv_awdl",
                            "Disable AWDL",
                            "Suppresses macOS AWDL Wi-Fi jitter spikes during streaming",
                            TEXT_MUTED,
                            &mut settings.auto_disable_awdl,
                        ) {
                            dirty = true;
                            send(cmd_tx, Command::SetAutoDisableAwdl(settings.auto_disable_awdl));
                        }

                        card.add_space(8.0);
                        hairline_divider(card);
                        card.add_space(8.0);

                        if setting_toggle_row(
                            card,
                            "adv_fullscreen",
                            "Fullscreen Scanout",
                            "Direct-to-Display Metal fullscreen presentation for minimum display latency",
                            TEXT_MUTED,
                            &mut settings.fullscreen,
                        ) {
                            dirty = true;
                        }

                        card.add_space(8.0);
                        hairline_divider(card);
                        card.add_space(8.0);

                        if setting_toggle_row(
                            card,
                            "adv_fsr",
                            "Server FSR Upscale",
                            "Enable AMD FidelityFX Super Resolution on the cloud host",
                            TEXT_MUTED,
                            &mut settings.fsr_enabled,
                        ) {
                            dirty = true;
                        }

                        card.add_space(8.0);
                        hairline_divider(card);
                        card.add_space(8.0);

                        if setting_toggle_row(
                            card,
                            "adv_filler",
                            "Filler NAL Padding",
                            "Keeps stream bitrate steady during low-motion scenes by sending extra padding data (uses more bandwidth)",
                            TEXT_MUTED,
                            &mut settings.filler_enabled,
                        ) {
                            dirty = true;
                        }

                        card.add_space(8.0);
                        hairline_divider(card);
                        card.add_space(10.0);

                        let ms_str = format!("{:.2}×", settings.mouse_sense);
                        let (ms_changed, ms_reset) = draw_aligned_f32_slider_row(
                            card,
                            "Mouse Sensitivity",
                            FontId::new(13.0, semibold_family()),
                            TEXT_PRIMARY,
                            132.0,
                            &mut settings.mouse_sense,
                            0.2..=3.0,
                            0.05,
                            &ms_str,
                            46.0,
                            Some("Reset mouse sensitivity to 1.0×"),
                        );
                        if ms_changed {
                            dirty = true;
                        }
                        if ms_reset {
                            settings.mouse_sense = 1.0;
                            dirty = true;
                        }
                    });
                });
            });
                });
        });

    if dirty {
        g.settings_dirty_from_ui = true;
    }
}

fn paint_throttled_spinner(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let center = rect.center();
    let radius = (size * 0.5 - 1.5).max(2.0);
    let time = ui.ctx().input(|i| i.time) as f32;
    let start_angle = time * std::f32::consts::TAU * 0.85;
    let sweep = std::f32::consts::TAU * 0.72;
    let steps = 16usize;
    let points: Vec<egui::Pos2> = (0..=steps)
        .map(|i| {
            let angle = start_angle + sweep * (i as f32 / steps as f32);
            pos2(center.x + radius * angle.cos(), center.y + radius * angle.sin())
        })
        .collect();
    ui.painter()
        .add(egui::Shape::line(points, Stroke::new(1.75, color)));
}

fn draw_launch_splash(
    root: &mut egui::Ui,
    g: &mut Shared,
    cmd_tx: &CmdSender,
    ui: &mut UiState,
    launch_w: u32,
    launch_h: u32,
) {
    let ctx = root.ctx().clone();
    let queue_info = g.launch_queue.clone();
    // WHY: throttle spinner repaints to 10 Hz during long queue waits to keep CPU/GPU idle.
    ctx.request_repaint_after(if queue_info.is_some() {
        Duration::from_millis(100)
    } else {
        Duration::from_millis(32)
    });

    let stage_text = g.launch_stage.as_deref().unwrap_or("Preparing session...").to_string();
    let stage_step: usize = if stage_text.contains("first video frame") {
        4
    } else if stage_text.contains("WebRTC")
        || stage_text.contains("encrypted")
        || stage_text.contains("gateway")
        || stage_text.contains("Syncing")
        || stage_text.contains("Resuming")
    {
        3
    } else if stage_text.contains("Starting") || stage_text.contains("starting session") {
        2
    } else if queue_info.as_ref().is_some_and(|q| q.position == Some(0))
        || stage_text.contains("Looking for next")
        || stage_text.contains("Waiting for a machine")
    {
        1
    } else {
        0
    };

    let elapsed_secs = g.launch_started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
    let elapsed_text = format_elapsed_duration(elapsed_secs);
    let header_title = if queue_info.is_some() {
        "Waiting in Queue"
    } else {
        "Launching Session"
    };
    let cancel_label = if queue_info.is_some() {
        "Leave Queue"
    } else {
        "Cancel Launch"
    };
    let launching_game = g.launching_game.clone();
    let platform_label = launching_game
        .as_ref()
        .and_then(|gm| resolve_platform_label(gm, &g.platform_names).map(str::to_string));
    let platform_tex_id = launching_game.as_ref().zip(platform_label.as_deref()).map(|(gm, plat)| {
        ensure_platform_icon_id(&ctx, g, ui, cmd_tx, gm.platform_id, plat)
    });
    let active_server_name = best_server_entry(g).map(|p| p.title.clone());
    let settings = g.settings.clone().unwrap_or_default();
    let opt = option_for_preset(settings.resolution);
    let (dw, dh) = if opt.width > 0 {
        (opt.width, opt.height)
    } else {
        snap_auto_resolution(launch_w, launch_h)
    };
    let codec_label = match settings.encoding {
        EncodingPreset::Auto => "Auto Codec",
        EncodingPreset::Av1 => "AV1",
        EncodingPreset::Hevc => "H.265",
        EncodingPreset::H264 => "H.264",
    };

    egui::CentralPanel::default()
        .frame(Frame::NONE.fill(BG_VOID))
        .show(root, |ui_ed| {
            let full = ui_ed.max_rect();
            draw_ambient_glow(ui_ed.painter(), full.center(), full.width().min(full.height()) * 0.44);
            let card_w = 468.0_f32.min(full.width() - 48.0).max(340.0);
            let inner_w = card_w - 48.0;

            let default_est_h = if queue_info.is_some() { 568.0 } else { 496.0 };
            let card_h = if ui.last_splash_h > 100.0 {
                ui.last_splash_h
            } else {
                default_est_h
            };
            let left_pad = ((full.width() - card_w) * 0.5).max(16.0);
            let top_pad = ((full.height() - card_h) * 0.5).max(16.0);
            let card_box = Rect::from_min_size(
                pos2(full.left() + left_pad, full.top() + top_pad),
                vec2(card_w, (full.height() - top_pad).max(320.0)),
            );

            ui_ed.scope_builder(UiBuilder::new().max_rect(card_box), |slot| {
                let frame_resp = Frame::new()
                    .fill(BG_SURFACE)
                    .corner_radius(CornerRadius::same(12))
                    .stroke(Stroke::new(1.0, BORDER_DEFAULT))
                    .inner_margin(Margin::same(24))
                    .shadow(Shadow {
                        offset: [0, 12],
                        blur: 28,
                        spread: 0,
                        color: Color32::from_black_alpha(120),
                    })
                    .show(slot, |card| {
                        card.set_width(inner_w);
                        card.vertical_centered(|m| {
                            centered_row(m, 24.0, |top| {
                                let (emblem_r, _) = top.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                                draw_brand_emblem(top, emblem_r);
                                top.label(semibold(header_title, 13.0).color(TEXT_SECONDARY));
                                top.with_layout(Layout::right_to_left(Align::Center), |r| {
                                    r.label(mono(&elapsed_text, 11.5).color(TEXT_MUTED));
                                });
                            });
                            m.add_space(16.0);

                            let art_size = vec2(204.0, 204.0);
                            let (art_rect, _) = m.allocate_exact_size(art_size, Sense::hover());
                            let mut painted = false;
                            if let Some(game) = &launching_game {
                                if let Some(url) = &game.image_url {
                                    request_visible_image(g, cmd_tx, url);
                                    if let Some(handle) = ensure_game_texture(&ctx, g, ui, url) {
                                        egui::Image::new(egui::load::SizedTexture::new(
                                            handle.id(),
                                            art_rect.size(),
                                        ))
                                        .corner_radius(CornerRadius::same(12))
                                        .paint_at(m, art_rect);
                                        painted = true;
                                    }
                                }
                            }
                            if !painted {
                                m.painter().rect_filled(art_rect, CornerRadius::same(12), BG_ELEVATED);
                                m.painter().text(
                                    art_rect.center(),
                                    Align2::CENTER_CENTER,
                                    icons::GAME_CONTROLLER,
                                    FontId::new(36.0, FontFamily::Proportional),
                                    TEXT_MUTED,
                                );
                            }
                            m.painter().rect_stroke(
                                art_rect,
                                CornerRadius::same(12),
                                Stroke::new(1.0, BORDER_DEFAULT),
                                StrokeKind::Inside,
                            );

                            m.add_space(16.0);
                            if let Some(game) = &launching_game {
                                m.label(semibold(&game.name, 19.0).color(TEXT_PRIMARY));
                                if let (Some(plat), Some(tex_id)) = (&platform_label, platform_tex_id) {
                                    m.add_space(6.0);
                                    m.add(
                                        egui::Image::new(egui::load::SizedTexture::new(tex_id, vec2(18.0, 18.0)))
                                            .sense(Sense::hover()),
                                    )
                                    .on_hover_text(plat.as_str());
                                }
                            } else {
                                m.label(semibold("Starting Cloud Machine", 19.0).color(TEXT_PRIMARY));
                            }

                            m.add_space(18.0);

                            let (prog_rect, _) = m.allocate_exact_size(vec2(inner_w, 3.0), Sense::hover());
                            m.painter().rect_filled(prog_rect, CornerRadius::same(2), BG_INTERACTIVE);
                            let frac = ((stage_step as f32 + 0.5) / 5.0).clamp(0.10, 0.96);
                            m.painter().rect_filled(
                                Rect::from_min_size(prog_rect.min, vec2(prog_rect.width() * frac, 3.0)),
                                CornerRadius::same(2),
                                ACCENT,
                            );

                            m.add_space(8.0);
                            let labels = ["Queue", "Machine", "Boot", "Connect", "Stream"];
                            let (step_rect, _) = m.allocate_exact_size(vec2(inner_w, 16.0), Sense::hover());
                            let sp = m.painter();
                            let col_w = inner_w / labels.len() as f32;
                            for (i, lbl) in labels.iter().enumerate() {
                                let x = step_rect.left() + col_w * (i as f32 + 0.5);
                                let col = if i == stage_step {
                                    TEXT_PRIMARY
                                } else if i < stage_step {
                                    TEXT_SECONDARY
                                } else {
                                    TEXT_MUTED
                                };
                                sp.text(
                                    pos2(x, step_rect.center().y),
                                    Align2::CENTER_CENTER,
                                    *lbl,
                                    FontId::new(
                                        10.5,
                                        if i == stage_step {
                                            semibold_family()
                                        } else {
                                            FontFamily::Proportional
                                        },
                                    ),
                                    col,
                                );
                            }

                            if let Some(q) = &queue_info {
                                m.add_space(14.0);
                                Frame::new()
                                    .fill(BG_VOID)
                                    .corner_radius(CornerRadius::same(8))
                                    .stroke(Stroke::new(
                                        1.0,
                                        if q.reconnecting { BRAND_AMBER } else { BORDER_SUBTLE },
                                    ))
                                    .inner_margin(Margin::symmetric(14, 10))
                                    .show(m, |box_ui| {
                                        let panel_w = (inner_w - 28.0).max(200.0);
                                        box_ui.set_width(panel_w);
                                        match q.position {
                                            Some(pos) if pos > 0 => {
                                                let eta_label = q
                                                    .eta_secs
                                                    .map(format_queue_eta)
                                                    .unwrap_or_else(|| "Calculating...".into());
                                                let (metrics_rect, _) =
                                                    box_ui.allocate_exact_size(vec2(panel_w, 42.0), Sense::hover());
                                                let half_w = panel_w * 0.5;
                                                let left_cx = metrics_rect.left() + half_w * 0.5;
                                                let right_cx = metrics_rect.left() + half_w + half_w * 0.5;
                                                let div_x = (metrics_rect.left() + half_w).round();
                                                let p = box_ui.painter();
                                                p.text(
                                                    pos2(left_cx, metrics_rect.top() + 8.0),
                                                    Align2::CENTER_CENTER,
                                                    "POSITION IN QUEUE",
                                                    FontId::new(9.5, semibold_family()),
                                                    TEXT_MUTED,
                                                );
                                                p.text(
                                                    pos2(left_cx, metrics_rect.top() + 29.0),
                                                    Align2::CENTER_CENTER,
                                                    format!("#{pos}"),
                                                    FontId::new(19.0, FontFamily::Monospace),
                                                    ACCENT_BRIGHT,
                                                );
                                                p.line_segment(
                                                    [
                                                        pos2(div_x, metrics_rect.top() + 4.0),
                                                        pos2(div_x, metrics_rect.bottom() - 4.0),
                                                    ],
                                                    Stroke::new(1.0, BORDER_SUBTLE),
                                                );
                                                p.text(
                                                    pos2(right_cx, metrics_rect.top() + 8.0),
                                                    Align2::CENTER_CENTER,
                                                    "ESTIMATED WAIT",
                                                    FontId::new(9.5, semibold_family()),
                                                    TEXT_MUTED,
                                                );
                                                p.text(
                                                    pos2(right_cx, metrics_rect.top() + 29.0),
                                                    Align2::CENTER_CENTER,
                                                    eta_label,
                                                    FontId::new(19.0, FontFamily::Monospace),
                                                    TEXT_PRIMARY,
                                                );
                                            }
                                            Some(0) => {
                                                box_ui.vertical_centered(|v| {
                                                    v.label(semibold("NEXT IN LINE", 9.5).color(TEXT_MUTED));
                                                    v.add_space(2.0);
                                                    v.label(
                                                        semibold("Looking for next available machine", 13.0)
                                                            .color(ACCENT_BRIGHT),
                                                    );
                                                });
                                            }
                                            _ => {
                                                box_ui.vertical_centered(|v| {
                                                    v.label(semibold("IN QUEUE", 9.5).color(TEXT_MUTED));
                                                    v.add_space(2.0);
                                                    v.label(
                                                        semibold("Waiting for queue position...", 12.5)
                                                            .color(TEXT_SECONDARY),
                                                    );
                                                });
                                            }
                                        }
                                        if q.reconnecting {
                                            box_ui.add_space(6.0);
                                            box_ui.vertical_centered(|v| {
                                                v.label(
                                                    RichText::new(
                                                        "Connection interrupted - reconnecting without losing your spot",
                                                    )
                                                    .size(11.0)
                                                    .color(BRAND_AMBER),
                                                );
                                            });
                                        }
                                    });
                            }

                            m.add_space(14.0);
                            m.horizontal(|row| {
                                let g_txt = row.painter().layout_no_wrap(
                                    stage_text.clone(),
                                    FontId::new(12.5, semibold_family()),
                                    TEXT_PRIMARY,
                                );
                                let pad = ((inner_w - g_txt.size().x - 22.0) * 0.5).max(0.0);
                                row.add_space(pad);
                                paint_throttled_spinner(row, 14.0, TEXT_SECONDARY);
                                row.label(semibold(&stage_text, 12.5).color(TEXT_PRIMARY));
                            });

                            m.add_space(10.0);
                            let mut spec = format!(
                                "{dw}×{dh}  |  {} Hz  |  {codec_label}  |  {} Mbps",
                                settings.max_framerate, settings.max_bitrate_mbps
                            );
                            if let Some(srv) = &active_server_name {
                                spec.push_str(&format!("  |  {}", truncate_utf8(srv, 16)));
                            }
                            m.label(mono(spec, 11.0).color(TEXT_MUTED));

                            m.add_space(18.0);
                            if action_button(
                                m,
                                Some(icons::X),
                                cancel_label,
                                ButtonKind::Danger,
                                vec2(0.0, 34.0),
                            )
                            .clicked()
                            {
                                send(cmd_tx, Command::CancelLaunch);
                            }
                        });
                    })
                    .response;
                ui.last_splash_h = frame_resp.rect.height();
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{classify_region, country_to_iso2, GamePageState, GatewayProbe};
    use crate::widgets::latency_bar_fraction;

    fn sample_game(id: u64, name: &str, image_url: Option<&str>, is_free: bool) -> GameSummary {
        GameSummary {
            id,
            name: name.to_string(),
            image_url: image_url.map(str::to_string),
            platform_id: Some(6),
            platform_ids: vec![6],
            platform_name: Some("Steam".to_string()),
            genre_ids: vec![8],
            is_free,
            controller: id % 2 == 1,
        }
    }

    fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, f32)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, f32)>) {
            match shape {
                egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos.x)),
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for c in shapes {
            walk(&c.shape, &mut out);
        }
        out
    }

    #[test]
    fn all_tabs_settle_to_zero_idle_repaints() {
        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx);
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();

        let mut png_bytes = Vec::new();
        let img = image::DynamicImage::ImageRgba8(image::ImageBuffer::from_pixel(
            2,
            2,
            image::Rgba([0, 200, 255, 255]),
        ));
        img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode sample png");

        let mut images = HashMap::new();
        images.insert("https://example.invalid/valid.png".to_string(), png_bytes);
        images.insert(
            "https://example.invalid/corrupt.png".to_string(),
            b"not-an-image".to_vec(),
        );

        let image_for = |i: u64| match i % 3 {
            0 => Some("https://example.invalid/valid.png"),
            1 => Some("https://example.invalid/corrupt.png"),
            _ => Some("https://example.invalid/missing.png"),
        };

        let shared = Arc::new(Mutex::new(Shared {
            phase: Phase::Library,
            user_name: Some("Tester".into()),
            user_email: Some("tester@example.com".into()),
            user_is_premium: true,
            installed: (1..=8)
                .map(|i| sample_game(i, &format!("Installed Game {i}"), image_for(i), i % 2 == 0))
                .collect(),
            installed_loaded: true,
            library: GamePageState {
                games: (10..=20)
                    .map(|i| sample_game(i, &format!("Library Game {i}"), image_for(i), i % 2 == 0))
                    .collect(),
                current_page: 1,
                last_page: 2,
                total: 20,
                loading: false,
                loaded_once: true,
            },
            install_catalog: GamePageState {
                games: (30..=36)
                    .map(|i| sample_game(i, &format!("Install Game {i}"), image_for(i), false))
                    .collect(),
                current_page: 1,
                last_page: 1,
                total: 7,
                loading: false,
                loaded_once: true,
            },
            images,
            playgrounds: vec![
                PlaygroundEntry {
                    id: 1,
                    title: "Frankfurt".into(),
                    country: "Germany".into(),
                    country_code: country_to_iso2("Germany"),
                    region_group: classify_region("Germany"),
                    available: true,
                    ping_ms: Some(14.2),
                    jitter_ms: Some(0.8),
                    gateway_hosts: vec!["de4.boosteroid.com".into()],
                    gateway_probes: vec![GatewayProbe {
                        host: "de4.boosteroid.com".into(),
                        rtt_ms: Some(14.2),
                    }],
                    probing: false,
                },
                PlaygroundEntry {
                    id: 2,
                    title: "Allen".into(),
                    country: "United States".into(),
                    country_code: country_to_iso2("United States"),
                    region_group: classify_region("United States"),
                    available: true,
                    ping_ms: Some(155.0),
                    jitter_ms: Some(1.4),
                    gateway_hosts: vec!["al0.cloud.boosteroid.com".into()],
                    gateway_probes: vec![],
                    probing: false,
                },
            ],
            settings: Some(SettingsFile::default()),
            hw_av1: true,
            hw_hevc: true,
            ..Shared::default()
        }));

        let mut ui_state = UiState::default();
        let mut time = 0.0_f64;

        for (tab, sec) in [
            (Tab::Games, GamesSection::MyGames),
            (Tab::Games, GamesSection::Library),
            (Tab::Games, GamesSection::Install),
            (Tab::Servers, GamesSection::MyGames),
            (Tab::Account, GamesSection::MyGames),
            (Tab::Settings, GamesSection::MyGames),
        ] {
            ui_state.tab = tab;
            ui_state.games_section = sec;
            let mut last_delay = Duration::ZERO;
            for _pass in 0..4 {
                time += 0.5;
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1360.0, 860.0))),
                    time: Some(time),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |root| {
                    draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
                });
                last_delay = out
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .unwrap_or(Duration::MAX);
                out.textures_delta.clear();
            }
            if last_delay < Duration::from_secs(1) {
                time += 0.5;
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1360.0, 860.0))),
                    time: Some(time),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |root| {
                    draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
                });
                out.textures_delta.clear();
                let causes = ctx.repaint_causes();
                panic!(
                    "Tab {tab:?}/{sec:?} did not settle to idle (repaint_delay={last_delay:?}), causes={causes:?}"
                );
            }
        }
        assert!(ui_state.textures.contains_key("https://example.invalid/valid.png"));
        assert!(ui_state
            .failed_textures
            .contains("https://example.invalid/corrupt.png"));
    }

    #[test]
    fn library_game_cards_align_in_clean_grid_without_horizontal_drift() {
        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx);
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let shared = Arc::new(Mutex::new(Shared {
            phase: Phase::Library,
            user_name: Some("Tester".into()),
            installed_loaded: true,
            installed: (1..=4)
                .map(|i| sample_game(i, &format!("CardTitle{i}"), None, true))
                .collect(),
            settings: Some(SettingsFile::default()),
            ..Shared::default()
        }));

        let mut ui_state = UiState::default();
        let mut texts = Vec::new();
        for pass in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1360.0, 860.0))),
                time: Some(pass as f64 * 0.5),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            if pass == 1 {
                texts = collect_texts(&out.shapes);
            }
            out.textures_delta.clear();
        }
        let xs: Vec<f32> = (1..=4)
            .map(|i| {
                let needle = format!("CardTitle{i}");
                texts
                    .iter()
                    .find(|(t, _)| t == &needle)
                    .map(|(_, x)| *x)
                    .unwrap_or_else(|| panic!("missing {needle} in {texts:#?}"))
            })
            .collect();
        assert!(xs[3] < 1300.0, "card 4 drifted offscreen: xs={xs:?}");
        let d01 = xs[1] - xs[0];
        let d12 = xs[2] - xs[1];
        let d23 = xs[3] - xs[2];
        assert!(
            (d01 - d12).abs() < 2.0 && (d12 - d23).abs() < 2.0,
            "uneven card columns: xs={xs:?}"
        );
    }

    #[test]
    fn high_ping_latency_bars_scale_proportionally() {
        let f15 = latency_bar_fraction(15.0, 350.0);
        let f150 = latency_bar_fraction(150.0, 350.0);
        let f300 = latency_bar_fraction(300.0, 350.0);
        assert!(f15 < f150);
        assert!(
            f150 + 0.25 < f300,
            "150ms ({f150}) and 300ms ({f300}) must be clearly distinct"
        );
        let f300_high = latency_bar_fraction(300.0, 450.0);
        let f450_high = latency_bar_fraction(450.0, 450.0);
        assert!(f300_high + 0.15 < f450_high);
    }

    #[test]
    fn settings_servers_games_and_launch_splash_match_overhaul() {
        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx);
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let shared = Arc::new(Mutex::new(Shared {
            phase: Phase::Library,
            user_name: Some("Tester".into()),
            settings: Some(SettingsFile::default()),
            installed_loaded: true,
            installed: vec![
                sample_game(1, "Free Game", None, true),
                sample_game(2, "Paid Game", None, false),
            ],
            playgrounds: vec![PlaygroundEntry {
                id: 1,
                title: "Allen".into(),
                country: "United States".into(),
                country_code: country_to_iso2("United States"),
                region_group: classify_region("United States"),
                available: true,
                ping_ms: Some(152.0),
                jitter_ms: Some(1.2),
                gateway_hosts: vec!["al0.cloud.boosteroid.com".into()],
                gateway_probes: vec![],
                probing: false,
            }],
            hw_av1: true,
            hw_hevc: true,
            ..Shared::default()
        }));

        let mut ui_state = UiState {
            tab: Tab::Settings,
            ..UiState::default()
        };
        let mut texts = Vec::new();
        for pass in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 2600.0))),
                time: Some(pass as f64 * 0.5),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            if pass == 1 {
                texts = collect_texts(&out.shapes);
            }
            out.textures_delta.clear();
        }
        let has = |needle: &str| texts.iter().any(|(t, x)| t.contains(needle) && *x >= 0.0 && *x < 1190.0);
        assert!(
            !texts.iter().any(|(t, _)| t.contains("🔥")),
            "duplicate egui widget ID detected in settings: {texts:#?}"
        );
        for needle in [
            "SETTINGS",
            "Quasar",
            concat!("v", env!("CARGO_PKG_VERSION")),
            "© 2026 Nocte (nocte.dev)",
            "GitHub",
            "Check for Updates",
            "Stream & Display",
            "60 FPS",
            "120 FPS",
            "45 Mbps",
            "VSync",
            "Enabling VSync decreases image tearing but increases input latency",
            "Audio & Microphone",
            "Enable Microphone",
            "Mute",
            "HUD Overlay",
            "Render Delay",
            "Keybinds",
            "Reset",
            "Session Overlay",
            "Color Grading",
            "Matchmaker Routing",
            "Advanced Settings",
            "Auto-Prevent Inactivity Kick",
            "Disable AWDL",
            "Keeps stream bitrate steady during low-motion scenes",
            "Servers",
            "Account",
            "Games",
        ] {
            assert!(
                has(needle),
                "missing or clipped '{needle}' in settings texts: {texts:#?}"
            );
        }
        for forbidden in [
            "Enable VSync",
            "Disable VSync",
            "Reset Defaults",
            "Pad constant-bitrate video frames with filler NAL units",
            "MIN LATENCY",
            "Microphone Uplink",
            "Wi-Fi AWDL Shield",
            "AWDL Off (sudo)",
            "Restore AWDL",
            "Servers & Ping",
            "New Releases",
            "Catalog",
            "Store Sync",
            "Hardware decode:",
            "Auto Closest",
            "·",
        ] {
            assert!(
                !has(forbidden),
                "obsolete or forbidden text '{forbidden}' must not appear"
            );
        }
        assert!(
            !texts.iter().any(|(t, _)| t == "Present"),
            "HUD metric 'Present' must be renamed to 'Render Delay'"
        );

        {
            let mut g = shared.lock().unwrap();
            let s = g.settings.as_mut().unwrap();
            s.resolution = ResolutionPreset::P2160;
            s.set_custom_bitrate(62);
        }
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 2600.0))),
            time: Some(1.25),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |root| {
            draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
        });
        let custom_texts = collect_texts(&out.shapes);
        out.textures_delta.clear();
        assert!(custom_texts.iter().any(|(t, _)| t == "3840×2160"));
        assert!(custom_texts.iter().any(|(t, _)| t == "4K"));
        assert!(!custom_texts.iter().any(|(t, _)| t == "Custom"));

        ui_state.tab = Tab::Servers;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0))),
            time: Some(1.5),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |root| {
            draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
        });
        let srv_texts = collect_texts(&out.shapes);
        out.textures_delta.clear();
        assert!(srv_texts.iter().any(|(t, _)| t == "SERVERS"));
        assert!(srv_texts.iter().any(|(t, _)| t == "All Regions"));
        assert!(srv_texts.iter().any(|(t, _)| t == "North America"));
        assert!(srv_texts.iter().any(|(t, _)| t == "South America"));
        assert!(!srv_texts.iter().any(|(t, _)| t == "NA" || t == "SA"));
        assert!(srv_texts.iter().any(|(t, _)| t == "UNITED STATES"));
        assert!(srv_texts.iter().any(|(t, _)| t.contains("Allen")));
        assert!(srv_texts.iter().any(|(t, _)| t == "Test Connection"));
        assert!(srv_texts.iter().any(|(t, _)| t == "Reload"));
        assert!(srv_texts.iter().any(|(t, _)| t == "STATUS"));
        let status_x = srv_texts.iter().find(|(t, _)| t == "STATUS").map(|(_, x)| *x).unwrap();
        let country_x = srv_texts.iter().find(|(t, _)| t == "COUNTRY").map(|(_, x)| *x).unwrap();
        assert!(status_x < country_x, "STATUS ({status_x}) must appear before COUNTRY ({country_x})");
        assert!(srv_texts.iter().any(|(t, _)| t == "Select"));
        assert!(!srv_texts.iter().any(|(t, _)| t == "Pin" || t == "Pinned"));
        assert!(!srv_texts.iter().any(|(t, _)| t == "Ping Servers"));
        assert!(!srv_texts.iter().any(|(t, _)| t == "Online"));
        assert!(!srv_texts.iter().any(|(t, _)| t == "Name"));
        assert!(!srv_texts.iter().any(|(t, _)| t.contains("online")));
        assert!(!srv_texts.iter().any(|(t, _)| t.contains('·')));

        {
            let mut g = shared.lock().unwrap();
            g.user_email = Some("tester@example.com".into());
            g.user_birthdate = Some("1995-04-12".into());
            g.user_gender = Some("Male".into());
            g.user_can_play = true;
            g.subscription = Some(quasar_api::auth::SubscriptionInfo {
                plan_name: "Ultra".into(),
                status: "ACTIVE".into(),
                next_payment_datetime: Some("2099-05-12 00:00:00".into()),
                has_expiration: true,
                is_auto_renewal: false,
                is_cancelled: false,
            });
        }
        ui_state.tab = Tab::Account;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0))),
            time: Some(1.75),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |root| {
            draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
        });
        let acct_texts = collect_texts(&out.shapes);
        out.textures_delta.clear();
        for needle in [
            "ACCOUNT",
            "Refresh Details",
            "Nickname",
            "Email",
            "Birthdate",
            "Gender",
            "1995-04-12",
            "Male",
            "My Subscription",
            "You can play",
            "You have an active subscription",
            "Ultra",
            "May 12, 2099",
        ] {
            assert!(
                acct_texts.iter().any(|(t, _)| t.contains(needle)),
                "missing '{needle}' in Account panel: {acct_texts:#?}"
            );
        }
        assert!(!acct_texts.iter().any(|(t, _)| t.contains("cleared for cloud gaming")));
        assert!(!acct_texts.iter().any(|(t, _)| t.contains('·')));

        ui_state.tab = Tab::Games;
        ui_state.games_section = GamesSection::MyGames;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0))),
            time: Some(2.0),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |root| {
            draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
        });
        let game_texts = collect_texts(&out.shapes);
        out.textures_delta.clear();
        for needle in [
            "GAMES",
            "My Games",
            "Library",
            "Install",
            "Free",
            "Controller",
            "Platforms",
            "Genres",
            "Sort by",
        ] {
            assert!(
                game_texts.iter().any(|(t, _)| t.contains(needle)),
                "missing '{needle}' in Games panel: {game_texts:#?}"
            );
        }
        assert!(
            !game_texts.iter().any(|(t, _)| t == "Steam"),
            "platform badge on game cards must be icon-only (no text next to icon)"
        );
        assert!(!game_texts.iter().any(|(t, _)| t == "Search"));
        assert!(!game_texts.iter().any(|(t, _)| t.contains('·')));

        {
            let mut g = shared.lock().unwrap();
            g.phase = Phase::Launching;
            g.launching_game = Some(sample_game(1, "Free Game", None, true));
            g.launch_stage = Some("Waiting for first video frame...".into());
            g.launch_started_at = Some(Instant::now());
        }
        let mut splash_texts = Vec::new();
        for pass in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0))),
                time: Some(2.5 + pass as f64 * 0.1),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            splash_texts = collect_texts(&out.shapes);
            out.textures_delta.clear();
        }
        assert!(splash_texts.iter().any(|(t, _)| t.contains("Launching Session")));
        assert!(splash_texts.iter().any(|(t, _)| t.contains("Waiting for first video frame...")));
        assert!(splash_texts.iter().any(|(t, _)| t.contains("Cancel Launch")));
        assert!(!splash_texts.iter().any(|(t, _)| t == "My Games"));
        assert!(!splash_texts.iter().any(|(t, _)| t.contains('·')));
        let launch_x = splash_texts
            .iter()
            .find(|(t, _)| t.contains("Launching Session"))
            .map(|(_, x)| *x)
            .unwrap();
        assert!(
            launch_x > 360.0 && launch_x < 560.0,
            "Launch splash card must be horizontally centered (Launching Session x={launch_x})"
        );

        {
            let mut g = shared.lock().unwrap();
            g.phase = Phase::Library;
            g.push_toast(ToastKind::Info, "Toast Header", Some("Toast body detail".into()));
        }
        ui_state.tab = Tab::Games;
        let mut toast_title_y: Option<f32> = None;
        let mut toast_x_pos: Option<egui::Pos2> = None;
        let mut toast_bar_y: Option<f32> = None;
        fn walk_toast(
            shape: &egui::Shape,
            toast_title_y: &mut Option<f32>,
            toast_x_pos: &mut Option<egui::Pos2>,
            toast_bar_y: &mut Option<f32>,
        ) {
            match shape {
                egui::Shape::Text(t) => {
                    let s = t.galley.text();
                    if s == "Toast Header" {
                        *toast_title_y = Some(t.pos.y);
                    } else if s == icons::X && t.pos.x > 1100.0 && t.pos.y > 750.0 {
                        *toast_x_pos = Some(t.pos);
                    }
                }
                egui::Shape::Rect(r) => {
                    if (r.rect.height() - 3.0).abs() < 0.5 && r.rect.width() > 100.0 && r.rect.left() > 800.0 {
                        *toast_bar_y = Some(r.rect.top());
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk_toast(s, toast_title_y, toast_x_pos, toast_bar_y);
                    }
                }
                _ => {}
            }
        }
        for pass in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0))),
                time: Some(3.0 + pass as f64 * 0.05),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            if pass == 1 {
                for c in &out.shapes {
                    walk_toast(&c.shape, &mut toast_title_y, &mut toast_x_pos, &mut toast_bar_y);
                }
            }
            out.textures_delta.clear();
        }
        let ty = toast_title_y.expect("toast title rendered");
        let xp = toast_x_pos.expect("toast close X rendered at top-right");
        let by = toast_bar_y.expect("toast duration progress bar rendered");
        assert!(
            (xp.y - ty).abs() < 12.0,
            "toast X (y={}) must align with top-right near title (y={ty})",
            xp.y
        );
        assert!(
            by > ty + 16.0,
            "toast progress bar (y={by}) must sit at the bottom below title (y={ty})"
        );
    }

    #[test]
    fn login_screen_qr_and_browser_only_with_timeout_and_idle_discipline() {
        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx);
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let sample_url =
            "https://cloud.boosteroid.com/api/v1/auth/login/qr-code/validate?auth-code=550e8400-e29b-41d4-a716-446655440000";

        let qr_img = build_qr_color_image(sample_url).expect("qr color image");
        let [w, h] = qr_img.resolution();
        assert_eq!(w, h);
        assert_eq!(qr_img.pixels()[0].a(), 0, "outer rounded plate corners must be transparent");
        let dark_count = qr_img
            .pixels()
            .iter()
            .filter(|c| c.a() == 255 && c.r() < 40 && c.g() < 80)
            .count();
        let light_count = qr_img
            .pixels()
            .iter()
            .filter(|c| c.a() == 255 && c.r() > 235 && c.g() > 235 && c.b() > 235)
            .count();
        assert!(dark_count > 0 && light_count > 0);
        let dark_ratio = dark_count as f32 / (w * h) as f32;
        assert!(
            dark_ratio > 0.32 && dark_ratio < 0.65,
            "unexpected dark module fill ratio {dark_ratio:.3}"
        );

        let shared = Arc::new(Mutex::new(Shared {
            phase: Phase::LoggedOut,
            qr_state: QrAuthState::Active {
                url: sample_url.to_string(),
                expires_at: Instant::now() + Duration::from_secs(125),
            },
            ..Shared::default()
        }));
        let mut ui_state = UiState::default();
        let mut last_delay = Duration::ZERO;
        let mut texts = Vec::new();
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                time: Some(pass as f64 * 0.25),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            last_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX);
            texts = collect_texts(&out.shapes);
            out.textures_delta.clear();
        }
        assert!(ui_state.qr_handle.is_some(), "QR texture must be created once");
        assert!(
            last_delay >= Duration::from_millis(50),
            "Active login countdown must throttle to ~1 Hz, not spin every frame (delay={last_delay:?})"
        );
        for required in [
            "Quasar",
            "Scan the QR code with your phone to sign in",
            "Expires in",
            "New QR",
            "Click here to log in using your browser",
            "Supports Google, Steam, Apple & Email accounts",
        ] {
            assert!(
                texts.iter().any(|(t, _)| t.contains(required)),
                "missing '{required}' in login screen texts: {texts:#?}"
            );
        }
        for removed in ["Email address", "Password", "Import Session", "Session", "Cancel"] {
            assert!(
                !texts.iter().any(|(t, _)| t == removed),
                "removed login option '{removed}' should no longer appear"
            );
        }
        assert!(cmd_rx.try_recv().is_err(), "active QR should not re-trigger QrLogin");

        shared.lock().unwrap().qr_state = QrAuthState::Expired;
        let mut exp_delay = Duration::ZERO;
        let mut exp_texts = Vec::new();
        for pass in 0..4 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                time: Some(1.0 + pass as f64 * 0.5),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            exp_delay = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|v| v.repaint_delay)
                .unwrap_or(Duration::MAX);
            exp_texts = collect_texts(&out.shapes);
            out.textures_delta.clear();
        }
        assert!(ui_state.qr_handle.is_none(), "expired QR must release GPU texture");
        assert!(
            exp_delay >= Duration::from_secs(1),
            "expired login screen must settle to zero idle repaints (delay={exp_delay:?})"
        );
        assert!(exp_texts.iter().any(|(t, _)| t.contains("QR code expired")));
        assert!(exp_texts.iter().any(|(t, _)| t.contains("Generate New QR")));
        assert!(exp_texts
            .iter()
            .any(|(t, _)| t.contains("Click here to log in using your browser")));

        shared.lock().unwrap().qr_state = QrAuthState::Active {
            url: sample_url.to_string(),
            expires_at: Instant::now() + Duration::from_secs(60),
        };
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            time: Some(4.0),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |root| {
            draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
        });
        out.textures_delta.clear();
        assert!(ui_state.qr_handle.is_some());

        {
            let mut g = shared.lock().unwrap();
            g.phase = Phase::Library;
            g.settings = Some(SettingsFile::default());
        }
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            time: Some(4.5),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |root| {
            draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
        });
        out.textures_delta.clear();
        assert!(
            ui_state.qr_handle.is_none(),
            "QR GPU texture must be evicted once signed in"
        );

        shared.lock().unwrap().phase = Phase::Restoring;
        let mut rest_pos: Option<egui::Pos2> = None;
        fn find_text_pos(shape: &egui::Shape, needle: &str, out: &mut Option<egui::Pos2>) {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == needle => {
                    *out = Some(t.pos);
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        find_text_pos(s, needle, out);
                    }
                }
                _ => {}
            }
        }
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                time: Some(5.0 + pass as f64 * 0.05),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |root| {
                draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
            });
            if pass == 2 {
                for c in &out.shapes {
                    find_text_pos(&c.shape, "Restoring session...", &mut rest_pos);
                }
            }
            out.textures_delta.clear();
        }
        let rp = rest_pos.expect("Restoring session text rendered");
        assert!(
            rp.x > 480.0 && rp.x < 720.0 && rp.y > 330.0 && rp.y < 510.0,
            "Restoring session panel must be centered horizontally & vertically (pos={rp:?})"
        );
    }

    #[test]
    fn launch_splash_displays_live_queue_position_eta_next_in_line_and_reconnect() {
        use quasar_api::launch::QueueStateInfo;

        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx);
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let shared = Arc::new(Mutex::new(Shared {
            phase: Phase::Launching,
            launching_game: Some(sample_game(1, "Cyberpunk 2077", None, false)),
            launch_stage: Some("Waiting in queue...".into()),
            launch_queue: Some(QueueStateInfo {
                position: Some(42),
                eta_secs: Some(900),
                reconnecting: false,
            }),
            launch_started_at: Some(Instant::now()),
            settings: Some(SettingsFile::default()),
            ..Shared::default()
        }));
        let mut ui_state = UiState::default();

        let mut render = |t: f64| -> (Vec<(String, f32)>, Duration) {
            let mut texts = Vec::new();
            let mut delay = Duration::ZERO;
            for pass in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 900.0))),
                    time: Some(t + pass as f64 * 0.1),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |root| {
                    draw(root, &shared, &cmd_tx, &mut ui_state, 2560, 1600);
                });
                delay = out
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .unwrap_or(Duration::MAX);
                texts = collect_texts(&out.shapes);
                out.textures_delta.clear();
            }
            (texts, delay)
        };

        let (queued_texts, queued_delay) = render(1.0);
        for needle in [
            "Waiting in Queue",
            "POSITION IN QUEUE",
            "#42",
            "ESTIMATED WAIT",
            "~15 min",
            "Leave Queue",
        ] {
            assert!(
                queued_texts.iter().any(|(t, _)| t == needle),
                "missing '{needle}' in queued splash: {queued_texts:#?}"
            );
        }
        assert!(!queued_texts.iter().any(|(t, _)| t.contains('·')));
        assert!(
            queued_delay >= Duration::from_millis(80),
            "queued splash should throttle spinner repaints to ~10 Hz (delay={queued_delay:?})"
        );
        let header_x = queued_texts
            .iter()
            .find(|(t, _)| t == "Waiting in Queue")
            .map(|(_, x)| *x)
            .unwrap();
        assert!(
            header_x > 360.0 && header_x < 560.0,
            "Queued splash card must stay centered (header_x={header_x})"
        );

        {
            let mut g = shared.lock().unwrap();
            g.launch_queue = Some(QueueStateInfo {
                position: Some(42),
                eta_secs: Some(900),
                reconnecting: true,
            });
            g.launch_stage = Some("Reconnecting to queue...".into());
        }
        let (reconn_texts, _) = render(2.0);
        assert!(reconn_texts.iter().any(|(t, _)| t == "#42"));
        assert!(reconn_texts
            .iter()
            .any(|(t, _)| t.contains("reconnecting without losing your spot")));

        {
            let mut g = shared.lock().unwrap();
            g.launch_queue = Some(QueueStateInfo {
                position: Some(0),
                eta_secs: Some(0),
                reconnecting: false,
            });
            g.launch_stage = Some("Looking for next available machine...".into());
        }
        let (next_texts, _) = render(3.0);
        assert!(next_texts.iter().any(|(t, _)| t == "NEXT IN LINE"));
        assert!(next_texts
            .iter()
            .any(|(t, _)| t == "Looking for next available machine"));
        assert!(!next_texts.iter().any(|(t, _)| t == "#0"));
    }
}
