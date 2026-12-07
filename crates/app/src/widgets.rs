use crate::theme::*;
use egui::{
    Align, Align2, Color32, ColorImage, CornerRadius, CursorIcon, FontFamily, FontId, Id, Layout, Pos2, Rect,
    Response, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2,
};

const QUASAR_MARK_WHITE_PNG: &[u8] = include_bytes!("../assets/brand/quasar-mark-white-128.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Play,
    Subtle,
    Danger,
}

pub fn quasar_mark_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let key = Id::unique("quasar_mark_white_tex");
    if let Some(existing) = ctx.data(|d| d.get_temp::<TextureHandle>(key)) {
        return Some(existing);
    }
    let dyn_img = image::load_from_memory(QUASAR_MARK_WHITE_PNG).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let color = ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw());
    let handle = ctx.load_texture("quasar-mark-white", color, TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(key, handle.clone()));
    Some(handle)
}

pub fn draw_brand_emblem(ui: &mut Ui, rect: Rect) {
    if let Some(handle) = quasar_mark_texture(ui.ctx()) {
        egui::Image::new(egui::load::SizedTexture::new(handle.id(), rect.size()))
            .tint(TEXT_PRIMARY)
            .paint_at(ui, rect);
    }
}

pub fn draw_ambient_glow(painter: &egui::Painter, center: Pos2, radius: f32) {
    let rings = [
        (1.00_f32, 12u8),
        (0.78_f32, 16u8),
        (0.56_f32, 20u8),
        (0.36_f32, 18u8),
    ];
    for (scale, alpha) in rings {
        painter.circle_filled(
            center,
            radius * scale,
            Color32::from_rgba_unmultiplied(BRAND_GLOW.r(), BRAND_GLOW.g(), BRAND_GLOW.b(), alpha),
        );
    }
}

pub fn nav_rail_button(
    ui: &mut Ui,
    id_salt: &str,
    reg_icon: &str,
    fill_icon_glyph: &str,
    label: &str,
    badge: Option<(&str, Color32)>,
    selected: bool,
) -> Response {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 34.0), Sense::click());
    let hover_t = ui.ctx().animate_bool_responsive(Id::unique(("nav", id_salt)), resp.hovered());

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if selected {
            SELECTED_BG
        } else if hover_t > 0.01 {
            Color32::from_rgba_unmultiplied(247, 245, 244, (hover_t * 11.0) as u8)
        } else {
            Color32::TRANSPARENT
        };
        let border = if selected {
            Stroke::new(1.0, SELECTED_BORDER)
        } else {
            Stroke::NONE
        };
        p.rect(rect, CornerRadius::same(7), bg, border, StrokeKind::Inside);

        let icon_color = if selected {
            SELECTED_FG
        } else if resp.hovered() {
            TEXT_PRIMARY
        } else {
            TEXT_MUTED
        };
        let (glyph, icon_family) = if selected {
            (fill_icon_glyph, icons::fill::family())
        } else {
            (reg_icon, FontFamily::Proportional)
        };
        p.text(
            pos2(rect.left() + 11.0, rect.center().y),
            Align2::LEFT_CENTER,
            glyph,
            FontId::new(15.0, icon_family),
            icon_color,
        );

        let text_color = if selected {
            SELECTED_FG
        } else if resp.hovered() {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };
        p.text(
            pos2(rect.left() + 34.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::new(13.0, if selected { semibold_family() } else { FontFamily::Proportional }),
            text_color,
        );

        if let Some((badge_text, badge_col)) = badge {
            p.text(
                pos2(rect.right() - 10.0, rect.center().y),
                Align2::RIGHT_CENTER,
                badge_text,
                FontId::new(11.0, FontFamily::Monospace),
                if selected { TEXT_SECONDARY } else { badge_col },
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

pub fn action_button(
    ui: &mut Ui,
    icon: Option<&str>,
    label: &str,
    kind: ButtonKind,
    min_size: Vec2,
) -> Response {
    let (base_bg, hover_bg, border_col, fg) = button_palette(kind);
    let p = ui.painter();
    let label_galley = p.layout_no_wrap(label.to_string(), FontId::new(12.5, semibold_family()), fg);
    let icon_galley = icon.map(|ic| {
        p.layout_no_wrap(ic.to_string(), FontId::new(13.5, FontFamily::Proportional), fg)
    });
    let icon_gap = if icon_galley.is_some() { 5.5 } else { 0.0 };
    let icon_w = icon_galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
    let content_w = label_galley.size().x + icon_w + icon_gap;
    let desired_w = (content_w + 18.0).max(min_size.x);
    let desired_h = min_size.y.max(28.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(desired_w, desired_h), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_responsive(resp.id.with("btn"), resp.hovered());

    if ui.is_rect_visible(rect) {
        let fill = lerp_color(base_bg, hover_bg, hover_t);
        ui.painter()
            .rect(rect, CornerRadius::same(7), fill, Stroke::new(1.0, border_col), StrokeKind::Inside);

        let mut cursor_x = rect.center().x - content_w * 0.5;
        if let Some(ig) = icon_galley {
            let iy = rect.center().y - ig.size().y * 0.5;
            ui.painter().galley(pos2(cursor_x, iy), ig, fg);
            cursor_x += icon_w + icon_gap;
        }
        let ly = rect.center().y - label_galley.size().y * 0.5;
        ui.painter().galley(pos2(cursor_x, ly), label_galley, fg);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

pub fn card_cta_button(
    ui: &mut Ui,
    icon: &str,
    use_fill_icon: bool,
    label: &str,
    kind: ButtonKind,
) -> Response {
    let (base_bg, hover_bg, border_col, fg) = button_palette(kind);
    let p = ui.painter();
    let label_font = FontId::new(14.0, display_family());
    let icon_font = FontId::new(
        15.5,
        if use_fill_icon {
            icons::fill::family()
        } else {
            FontFamily::Proportional
        },
    );
    let label_galley = p.layout_no_wrap(label.to_string(), label_font, fg);
    let icon_galley = p.layout_no_wrap(icon.to_string(), icon_font, fg);
    let icon_gap = 6.5;
    let content_w = icon_galley.size().x + icon_gap + label_galley.size().x;
    let desired_w = (content_w + 22.0).round();
    let desired_h = 36.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(desired_w, desired_h), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_responsive(resp.id.with("cta"), resp.hovered());

    if ui.is_rect_visible(rect) {
        let fill = lerp_color(base_bg, hover_bg, hover_t);
        ui.painter()
            .rect(rect, CornerRadius::same(7), fill, Stroke::new(1.0, border_col), StrokeKind::Inside);

        let start_x = rect.center().x - content_w * 0.5;
        let iy = rect.center().y - icon_galley.size().y * 0.5;
        let icon_w = icon_galley.size().x;
        ui.painter().galley(pos2(start_x, iy), icon_galley, fg);
        let ly = rect.center().y - label_galley.size().y * 0.5 + 0.5;
        ui.painter()
            .galley(pos2(start_x + icon_w + icon_gap, ly), label_galley, fg);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn button_palette(kind: ButtonKind) -> (Color32, Color32, Color32, Color32) {
    match kind {
        ButtonKind::Primary | ButtonKind::Play => (
            ACCENT,
            ACCENT_BRIGHT,
            Color32::from_rgba_unmultiplied(255, 192, 156, 60),
            Color32::from_rgb(16, 10, 9),
        ),
        ButtonKind::Subtle => (BG_ELEVATED, BG_INTERACTIVE, BORDER_DEFAULT, TEXT_PRIMARY),
        ButtonKind::Danger => (
            Color32::from_rgba_unmultiplied(BRAND_CRIMSON.r(), BRAND_CRIMSON.g(), BRAND_CRIMSON.b(), 26),
            Color32::from_rgba_unmultiplied(BRAND_CRIMSON.r(), BRAND_CRIMSON.g(), BRAND_CRIMSON.b(), 56),
            Color32::from_rgba_unmultiplied(BRAND_CRIMSON.r(), BRAND_CRIMSON.g(), BRAND_CRIMSON.b(), 108),
            PING_HIGH,
        ),
    }
}

pub fn icon_pill_button(ui: &mut Ui, icon: &str, label: Option<&str>, tooltip: &str, active: bool) -> Response {
    let icon_font = FontId::new(if label.is_some() { 13.0 } else { 14.0 }, FontFamily::Proportional);
    let icon_galley = ui
        .painter()
        .layout_no_wrap(icon.to_string(), icon_font, Color32::PLACEHOLDER);
    let label_galley = label.map(|lbl| {
        ui.painter().layout_no_wrap(
            lbl.to_string(),
            FontId::new(12.0, semibold_family()),
            Color32::PLACEHOLDER,
        )
    });
    let gap = 5.0;
    let width = if let Some(ref lg) = label_galley {
        (icon_galley.size().x + gap + lg.size().x + 16.0).round()
    } else {
        28.0
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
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
            Color32::TRANSPARENT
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
        if let Some(lg) = label_galley {
            let content_w = icon_galley.size().x + gap + lg.size().x;
            let start_x = rect.center().x - content_w * 0.5;
            let iw = icon_galley.size().x;
            let iy = rect.center().y - icon_galley.size().y * 0.5;
            let ly = rect.center().y - lg.size().y * 0.5;
            ui.painter().galley(pos2(start_x, iy), icon_galley, fg);
            ui.painter().galley(pos2(start_x + iw + gap, ly), lg, fg);
        } else {
            let pos = pos2(
                rect.center().x - icon_galley.size().x * 0.5,
                rect.center().y - icon_galley.size().y * 0.5,
            );
            ui.painter().galley(pos, icon_galley, fg);
        }
    }
    resp.on_hover_text(tooltip).on_hover_cursor(CursorIcon::PointingHand)
}

pub fn paint_switch(ui: &Ui, id: Id, rect: Rect, on: bool) {
    let t = ui.ctx().animate_bool_responsive(id, on);
    let track_bg = lerp_color(BG_INTERACTIVE, ACCENT, t);
    let border = lerp_color(BORDER_DEFAULT, ACCENT, t);
    ui.painter().rect(
        rect,
        CornerRadius::same(99),
        track_bg,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let knob_r = (rect.height() - 6.0) * 0.5;
    let travel = (rect.width() - rect.height()).max(0.0);
    let knob_cx = rect.left() + rect.height() * 0.5 + travel * t;
    ui.painter().circle_filled(
        pos2(knob_cx, rect.center().y),
        knob_r,
        lerp_color(TEXT_SECONDARY, TEXT_PRIMARY, t),
    );
}

pub fn toggle_switch(ui: &mut Ui, id_salt: impl std::hash::Hash + std::fmt::Debug, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        paint_switch(ui, Id::unique(id_salt), rect, *on);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

pub fn setting_toggle_row(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    subtitle: &str,
    subtitle_color: Color32,
    value: &mut bool,
) -> bool {
    let w = ui.available_width().max(160.0);
    let text_w = (w - 56.0).max(110.0);
    let mut changed = false;
    ui.horizontal(|row| {
        row.set_width(w);
        row.spacing_mut().item_spacing.x = 12.0;
        row.allocate_ui_with_layout(vec2(text_w, 38.0), Layout::top_down(Align::LEFT), |col| {
            col.set_width(text_w);
            col.spacing_mut().item_spacing.y = 3.0;
            col.label(semibold(title, 13.0).color(TEXT_PRIMARY));
            col.add(
                egui::Label::new(egui::RichText::new(subtitle).size(11.5).color(subtitle_color)).wrap(),
            );
        });
        row.with_layout(Layout::right_to_left(Align::Center), |r| {
            if toggle_switch(r, id_salt, value).changed() {
                changed = true;
            }
        });
    });
    changed
}

pub fn segmented_control(
    ui: &mut Ui,
    items: &[(&str, Option<&str>)],
    selected_idx: Option<usize>,
    total_width: f32,
) -> Option<usize> {
    let expanded: Vec<(&str, Option<&str>, bool, Option<&str>)> =
        items.iter().map(|&(l, s)| (l, s, true, None)).collect();
    segmented_control_with_enabled(ui, &expanded, selected_idx, total_width)
}

pub fn segmented_control_with_enabled(
    ui: &mut Ui,
    items: &[(&str, Option<&str>, bool, Option<&str>)],
    selected_idx: Option<usize>,
    total_width: f32,
) -> Option<usize> {
    let has_sub = items.iter().any(|(_, sub, _, _)| sub.is_some());
    let h = if has_sub { 42.0 } else { 30.0 };
    let (track_rect, track_resp) = ui.allocate_exact_size(vec2(total_width, h), Sense::hover());

    if ui.is_rect_visible(track_rect) {
        ui.painter().rect(
            track_rect,
            CornerRadius::same(7),
            BG_VOID,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );
    }

    let inner = track_rect.shrink(2.0);
    let count = items.len().max(1) as f32;
    let seg_w = inner.width() / count;
    let mut clicked_idx = None;

    for (i, &(label, sub, enabled, disabled_tip)) in items.iter().enumerate() {
        let seg_rect = Rect::from_min_size(
            pos2(inner.left() + i as f32 * seg_w, inner.top()),
            vec2(seg_w, inner.height()),
        );
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let mut resp = ui.interact(seg_rect, track_resp.id.with(("seg", i, label)), sense);
        if enabled {
            resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        } else {
            resp = resp.on_hover_cursor(CursorIcon::NotAllowed);
            if let Some(tip) = disabled_tip {
                resp = resp.on_hover_text(tip);
            }
        }
        let selected = enabled && selected_idx == Some(i);

        if ui.is_rect_visible(seg_rect) {
            let p = ui.painter();
            if selected {
                p.rect(
                    seg_rect,
                    CornerRadius::same(5),
                    if resp.hovered() {
                        SELECTED_BG_HOVER
                    } else {
                        SELECTED_BG
                    },
                    Stroke::new(1.0, SELECTED_BORDER),
                    StrokeKind::Inside,
                );
            } else if !enabled {
                p.rect(
                    seg_rect,
                    CornerRadius::same(5),
                    Color32::from_rgb(14, 12, 13),
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(247, 245, 244, 9)),
                    StrokeKind::Inside,
                );
                let clip_p = p.with_clip_rect(seg_rect.shrink(1.5));
                let hatch = Stroke::new(1.0, Color32::from_rgba_unmultiplied(247, 245, 244, 10));
                let step = 9.0;
                let span = seg_rect.width() + seg_rect.height();
                let mut d = -seg_rect.height();
                while d < span {
                    let x0 = seg_rect.left() + d;
                    let y0 = seg_rect.bottom();
                    let x1 = x0 + seg_rect.height();
                    let y1 = seg_rect.top();
                    clip_p.line_segment([pos2(x0, y0), pos2(x1, y1)], hatch);
                    d += step;
                }
            } else if resp.hovered() {
                p.rect_filled(
                    seg_rect,
                    CornerRadius::same(5),
                    Color32::from_rgba_unmultiplied(247, 245, 244, 11),
                );
            }

            let fg = if !enabled {
                DISABLED_FG
            } else if selected {
                SELECTED_FG
            } else if resp.hovered() {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            };

            if let Some(sub_txt) = sub {
                let lbl_galley = p.layout_no_wrap(label.to_string(), FontId::new(12.0, semibold_family()), fg);
                let lbl_pos = pos2(
                    seg_rect.center().x - lbl_galley.size().x * 0.5,
                    seg_rect.top() + 13.0 - lbl_galley.size().y * 0.5,
                );
                p.galley(lbl_pos, lbl_galley, fg);
                p.text(
                    pos2(seg_rect.center().x, seg_rect.bottom() - 10.5),
                    Align2::CENTER_CENTER,
                    sub_txt,
                    FontId::new(10.0, FontFamily::Monospace),
                    if !enabled {
                        DISABLED_FG
                    } else if selected {
                        SELECTED_SUB_FG
                    } else {
                        TEXT_MUTED
                    },
                );
            } else {
                let font = FontId::new(
                    12.0,
                    if selected {
                        semibold_family()
                    } else {
                        FontFamily::Proportional
                    },
                );
                let lbl_galley = p.layout_no_wrap(label.to_string(), font, fg);
                let lbl_pos = pos2(
                    seg_rect.center().x - lbl_galley.size().x * 0.5,
                    seg_rect.center().y - lbl_galley.size().y * 0.5,
                );
                p.galley(lbl_pos, lbl_galley, fg);
            }
        }
        if enabled && resp.clicked() {
            clicked_idx = Some(i);
        }
    }
    clicked_idx
}

pub fn segmented_control_auto(ui: &mut Ui, labels: &[&str], selected_idx: Option<usize>) -> Option<usize> {
    let pad_x = 11.0;
    let widths: Vec<f32> = labels
        .iter()
        .map(|&lbl| {
            let g = ui
                .painter()
                .layout_no_wrap(lbl.to_string(), FontId::new(12.0, semibold_family()), TEXT_PRIMARY);
            (g.size().x + pad_x * 2.0).round()
        })
        .collect();
    let total_w: f32 = widths.iter().sum::<f32>() + 4.0;
    let (track_rect, track_resp) = ui.allocate_exact_size(vec2(total_w, 30.0), Sense::hover());

    if ui.is_rect_visible(track_rect) {
        ui.painter().rect(
            track_rect,
            CornerRadius::same(7),
            BG_VOID,
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );
    }

    let inner = track_rect.shrink(2.0);
    let mut cursor_x = inner.left();
    let mut clicked_idx = None;
    for (i, (&label, &seg_w)) in labels.iter().zip(widths.iter()).enumerate() {
        let seg_rect = Rect::from_min_size(pos2(cursor_x, inner.top()), vec2(seg_w, inner.height()));
        cursor_x += seg_w;

        let resp = ui
            .interact(seg_rect, track_resp.id.with(("seg_auto", i, label)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let selected = selected_idx == Some(i);

        if ui.is_rect_visible(seg_rect) {
            let p = ui.painter();
            if selected {
                p.rect(
                    seg_rect,
                    CornerRadius::same(5),
                    if resp.hovered() {
                        SELECTED_BG_HOVER
                    } else {
                        SELECTED_BG
                    },
                    Stroke::new(1.0, SELECTED_BORDER),
                    StrokeKind::Inside,
                );
            } else if resp.hovered() {
                p.rect_filled(
                    seg_rect,
                    CornerRadius::same(5),
                    Color32::from_rgba_unmultiplied(247, 245, 244, 11),
                );
            }
            let fg = if selected {
                SELECTED_FG
            } else if resp.hovered() {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            };
            p.text(
                seg_rect.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::new(
                    12.0,
                    if selected {
                        semibold_family()
                    } else {
                        FontFamily::Proportional
                    },
                ),
                fg,
            );
        }
        if resp.clicked() {
            clicked_idx = Some(i);
        }
    }
    clicked_idx
}

pub fn hairline_divider(ui: &mut Ui) {
    let w = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let y = rect.center().y;
        ui.painter()
            .line_segment([pos2(rect.left(), y), pos2(rect.right(), y)], Stroke::new(1.0, BORDER_SUBTLE));
    }
}

pub fn latency_bar_fraction(ms: f64, max_ping_ms: f64) -> f32 {
    let scale = max_ping_ms.max(350.0) as f32;
    let ratio = (ms.max(0.0) as f32 / scale).clamp(0.0, 1.0);
    ratio.powf(0.75).clamp(0.06, 1.0)
}

pub fn latency_bar(ui: &mut Ui, ping_ms: Option<f64>, max_ping_ms: f64, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 16.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let color = ping_color(ping_ms);
    let bar_rect = Rect::from_min_size(pos2(rect.left(), rect.center().y - 2.0), vec2(width, 4.0));
    p.rect_filled(bar_rect, CornerRadius::same(2), Color32::from_rgba_unmultiplied(247, 245, 244, 16));

    if let Some(ms) = ping_ms {
        let frac = latency_bar_fraction(ms, max_ping_ms);
        let fill_rect = Rect::from_min_size(bar_rect.min, vec2((width * frac).max(5.0), 4.0));
        p.rect_filled(fill_rect, CornerRadius::same(2), color);
    }
}

pub fn shader_color_preview(ui: &mut Ui, brightness: f32, contrast: f32, saturation: f32) {
    let width = ui.available_width().max(200.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 20.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let stops: &[[f32; 3]] = &[
        [0.06, 0.06, 0.08],
        [0.18, 0.19, 0.22],
        [0.35, 0.36, 0.40],
        [0.62, 0.42, 0.32],
        [0.85, 0.62, 0.48],
        [0.92, 0.72, 0.28],
        [0.24, 0.72, 0.44],
        [0.10, 0.65, 0.56],
        [0.10, 0.65, 0.90],
        [0.28, 0.46, 0.95],
        [0.64, 0.36, 0.92],
        [0.92, 0.30, 0.54],
        [0.78, 0.80, 0.84],
        [0.95, 0.96, 0.98],
    ];
    let n = stops.len();
    let seg_w = rect.width() / n as f32;
    for (i, base) in stops.iter().enumerate() {
        let mut r = (base[0] - 0.5) * contrast + 0.5 + brightness;
        let mut g = (base[1] - 0.5) * contrast + 0.5 + brightness;
        let mut b = (base[2] - 0.5) * contrast + 0.5 + brightness;
        let luma = r * 0.2126 + g * 0.7152 + b * 0.0722;
        r = (luma + (r - luma) * saturation).clamp(0.0, 1.0);
        g = (luma + (g - luma) * saturation).clamp(0.0, 1.0);
        b = (luma + (b - luma) * saturation).clamp(0.0, 1.0);
        let col = Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8);
        let x0 = rect.left() + i as f32 * seg_w;
        let seg_rect = Rect::from_min_max(
            pos2(x0, rect.top()),
            pos2((x0 + seg_w + 0.5).min(rect.right()), rect.bottom()),
        );
        let cr = CornerRadius {
            nw: if i == 0 { 5 } else { 0 },
            sw: if i == 0 { 5 } else { 0 },
            ne: if i + 1 == n { 5 } else { 0 },
            se: if i + 1 == n { 5 } else { 0 },
        };
        p.rect_filled(seg_rect, cr, col);
    }
    p.rect_stroke(rect, CornerRadius::same(5), Stroke::new(1.0, BORDER_DEFAULT), StrokeKind::Inside);
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { ((x as f32) + ((y as f32) - (x as f32)) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}
