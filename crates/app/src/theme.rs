use egui::epaint::text::{Blob, VariationCoords};
use egui::{
    Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Margin, RichText,
    Shadow, Stroke, TextStyle,
};
use std::sync::Arc;

egui_phosphor::subset! {
    #[allow(dead_code)]
    pub mod icon_subset {
        use regular::{
            PLAY, GAME_CONTROLLER, SPEEDOMETER, MAGNIFYING_GLASS, ARROWS_CLOCKWISE,
            CLOUD_ARROW_DOWN, TRASH, MICROPHONE, MICROPHONE_SLASH, QR_CODE, SIGN_OUT,
            CHECK, CARET_RIGHT, CARET_DOWN, PULSE, PLUS, EYE, EYE_SLASH, BROWSER,
            USER_CIRCLE, GEAR, ARROW_SQUARE_OUT, TAG, X
        };
        use fill::{
            PLAY, GAME_CONTROLLER, SPEEDOMETER, GEAR, USER_CIRCLE
        };
    }
}

#[allow(dead_code)]
pub mod icons {
    pub use super::icon_subset::fill;
    pub use super::icon_subset::regular;
    pub use super::icon_subset::regular::*;
}

pub const BG_VOID: Color32 = Color32::from_rgb(10, 9, 10);
pub const BG_RAIL: Color32 = Color32::from_rgb(14, 12, 13);
pub const BG_SURFACE: Color32 = Color32::from_rgb(19, 17, 18);
pub const BG_ELEVATED: Color32 = Color32::from_rgb(27, 24, 26);
pub const BG_INTERACTIVE: Color32 = Color32::from_rgb(38, 34, 36);

pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 34, 36);
pub const BORDER_DEFAULT: Color32 = Color32::from_rgb(54, 48, 51);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(82, 74, 78);

pub const ACCENT: Color32 = Color32::from_rgb(255, 90, 31);
pub const ACCENT_BRIGHT: Color32 = Color32::from_rgb(255, 117, 63);
pub const BRAND_AMBER: Color32 = Color32::from_rgb(255, 153, 36);
pub const BRAND_CRIMSON: Color32 = Color32::from_rgb(212, 30, 43);
pub const BRAND_GLOW: Color32 = Color32::from_rgb(74, 4, 24);

pub const SELECTED_BG: Color32 = Color32::from_rgb(50, 22, 15);
pub const SELECTED_BG_HOVER: Color32 = Color32::from_rgb(66, 29, 19);
pub const SELECTED_BORDER: Color32 = Color32::from_rgb(255, 117, 63);
pub const SELECTED_FG: Color32 = TEXT_PRIMARY;
pub const SELECTED_SUB_FG: Color32 = Color32::from_rgb(255, 196, 170);
pub const DISABLED_FG: Color32 = Color32::from_rgb(86, 80, 82);

pub const PLAY_GREEN_BRIGHT: Color32 = Color32::from_rgb(62, 207, 124);

pub const PING_EXCELLENT: Color32 = Color32::from_rgb(62, 207, 124);
pub const PING_GOOD: Color32 = Color32::from_rgb(154, 212, 92);
pub const PING_FAIR: Color32 = BRAND_AMBER;
pub const PING_HIGH: Color32 = Color32::from_rgb(236, 66, 76);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(247, 245, 244);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(184, 176, 178);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(154, 146, 148);

const SPACE_GROTESK_TTF: &[u8] = include_bytes!("../assets/fonts/SpaceGrotesk.ttf");

pub fn brand_family() -> FontFamily {
    FontFamily::Name("brand".into())
}

pub fn brand_text(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, brand_family()))
}

pub fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn bold_family() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn display_family() -> FontFamily {
    FontFamily::Name("display".into())
}

pub fn semibold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, semibold_family()))
}

pub fn display(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, display_family()))
}

pub fn mono(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, FontFamily::Monospace))
}

pub fn ping_color(ms: Option<f64>) -> Color32 {
    match ms {
        Some(v) if v < 22.0 => PING_EXCELLENT,
        Some(v) if v < 42.0 => PING_GOOD,
        Some(v) if v < 75.0 => PING_FAIR,
        Some(_) => PING_HIGH,
        None => TEXT_MUTED,
    }
}

pub fn install_fonts_and_theme(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    #[cfg(target_os = "macos")]
    let has_sf_pro = if let Ok(bytes) = std::fs::read("/System/Library/Fonts/SFNS.ttf") {
        let blob: Blob = Arc::new(bytes);
        let regular = FontData::from_blob(blob.clone(), 0).tweak(FontTweak {
            coords: VariationCoords::new([(b"wght", 420.0)]),
            ..Default::default()
        });
        let medium = FontData::from_blob(blob.clone(), 0).tweak(FontTweak {
            coords: VariationCoords::new([(b"wght", 520.0)]),
            ..Default::default()
        });
        let semi = FontData::from_blob(blob.clone(), 0).tweak(FontTweak {
            coords: VariationCoords::new([(b"wght", 590.0)]),
            ..Default::default()
        });
        let bold_face = FontData::from_blob(blob, 0).tweak(FontTweak {
            coords: VariationCoords::new([(b"wght", 720.0)]),
            ..Default::default()
        });
        fonts.font_data.insert("sf_regular".into(), Arc::new(regular));
        fonts.font_data.insert("sf_medium".into(), Arc::new(medium));
        fonts.font_data.insert("sf_semibold".into(), Arc::new(semi));
        fonts.font_data.insert("sf_bold".into(), Arc::new(bold_face));
        if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
            prop.insert(0, "sf_regular".into());
        }
        true
    } else {
        false
    };
    #[cfg(not(target_os = "macos"))]
    let has_sf_pro = false;

    // WHY: Avenir Next face 0 = Bold (titles/CTAs), face 5 = Medium (numeric readouts).
    #[cfg(target_os = "macos")]
    let has_avenir_next = if let Ok(bytes) = std::fs::read("/System/Library/Fonts/Avenir Next.ttc") {
        let blob: Blob = Arc::new(bytes);
        let avenir_bold = FontData::from_blob(blob.clone(), 0);
        let avenir_medium = FontData::from_blob(blob, 5);
        fonts.font_data.insert("avenir_bold".into(), Arc::new(avenir_bold));
        fonts.font_data.insert("avenir_medium".into(), Arc::new(avenir_medium));
        true
    } else {
        false
    };
    #[cfg(not(target_os = "macos"))]
    let has_avenir_next = false;

    let sg_blob: Blob = Arc::new(SPACE_GROTESK_TTF.to_vec());
    let sg_semibold = FontData::from_blob(sg_blob, 0).tweak(FontTweak {
        coords: VariationCoords::new([(b"wght", 600.0)]),
        ..Default::default()
    });
    fonts.font_data.insert("space_grotesk_semibold".into(), Arc::new(sg_semibold));

    icons::regular::add_to_fonts(&mut fonts);
    icons::fill::add_as_family(&mut fonts);

    let prop_base = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let mut brand_keys = prop_base.clone();
    brand_keys.insert(0, "space_grotesk_semibold".into());
    fonts.families.insert(brand_family(), brand_keys);

    let mut semi_keys = prop_base.clone();
    if has_sf_pro {
        semi_keys.insert(0, "sf_semibold".into());
    }
    fonts.families.insert(semibold_family(), semi_keys);

    let mut bold_keys = prop_base.clone();
    if has_sf_pro {
        bold_keys.insert(0, "sf_bold".into());
    }
    fonts.families.insert(bold_family(), bold_keys);

    let mut display_keys = prop_base.clone();
    if has_sf_pro {
        display_keys.insert(0, "sf_bold".into());
    }
    if has_avenir_next {
        display_keys.insert(0, "avenir_bold".into());
    }
    fonts.families.insert(display_family(), display_keys);

    let mut numeric_keys = prop_base;
    if has_sf_pro {
        numeric_keys.insert(0, "sf_medium".into());
    }
    if has_avenir_next {
        numeric_keys.insert(0, "avenir_medium".into());
    }
    fonts.families.insert(FontFamily::Monospace, numeric_keys);

    ctx.set_fonts(fonts);
    ctx.set_theme(egui::Theme::Dark);

    ctx.all_styles_mut(|style| {
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::new(20.0, display_family()));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(13.0, FontFamily::Proportional));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::new(13.0, semibold_family()));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::new(11.0, FontFamily::Proportional));

        style.interaction.tooltip_delay = 0.08;
        style.interaction.tooltip_grace_time = 0.25;
        style.interaction.show_tooltips_only_when_still = false;

        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
        style.spacing.window_margin = Margin::same(14);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.scroll.bar_width = 6.0;
        style.spacing.scroll.bar_outer_margin = 2.0;
        style.spacing.scroll.bar_inner_margin = 4.0;
        style.spacing.scroll.handle_min_length = 28.0;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = BG_VOID;
        v.window_fill = BG_SURFACE;
        v.window_corner_radius = CornerRadius::same(10);
        v.window_stroke = Stroke::new(1.0, BORDER_DEFAULT);
        v.window_shadow = Shadow {
            offset: [0, 8],
            blur: 20,
            spread: 0,
            color: Color32::from_black_alpha(120),
        };
        v.popup_shadow = Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(115),
        };
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = BG_VOID;
        v.faint_bg_color = BG_SURFACE;
        v.text_edit_bg_color = Some(BG_VOID);
        v.weak_text_color = Some(TEXT_SECONDARY);
        v.hyperlink_color = ACCENT_BRIGHT;
        v.warn_fg_color = PING_FAIR;
        v.error_fg_color = PING_HIGH;
        v.slider_trailing_fill = true;
        v.interact_cursor = Some(CursorIcon::PointingHand);

        v.selection.bg_fill = SELECTED_BG;
        v.selection.stroke = Stroke::new(1.0, SELECTED_BORDER);

        v.widgets.noninteractive.bg_fill = BG_SURFACE;
        v.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        v.widgets.noninteractive.corner_radius = CornerRadius::same(6);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);

        v.widgets.inactive.bg_fill = BG_ELEVATED;
        v.widgets.inactive.weak_bg_fill = BG_ELEVATED;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
        v.widgets.inactive.corner_radius = CornerRadius::same(6);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);

        v.widgets.hovered.bg_fill = BG_INTERACTIVE;
        v.widgets.hovered.weak_bg_fill = BG_INTERACTIVE;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_DEFAULT);
        v.widgets.hovered.corner_radius = CornerRadius::same(6);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        v.widgets.hovered.expansion = 0.0;

        v.widgets.active.bg_fill = BG_INTERACTIVE;
        v.widgets.active.weak_bg_fill = BG_INTERACTIVE;
        v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.active.corner_radius = CornerRadius::same(6);
        v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        v.widgets.active.expansion = 0.0;

        v.widgets.open.bg_fill = BG_INTERACTIVE;
        v.widgets.open.weak_bg_fill = BG_INTERACTIVE;
        v.widgets.open.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.widgets.open.corner_radius = CornerRadius::same(6);
        v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    });
}
