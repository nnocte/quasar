use crate::awdl::{AwdlHelperStatus, AwdlManager};
use crate::updater::{self, UpdateState};
use quasar_api::auth::*;
use quasar_api::client::*;
use quasar_api::launch::*;
use quasar_media::audio::{list_input_devices, list_output_devices, AudioDeviceInfo};
use quasar_protocol::stream_options::{
    clamp_bitrate_mbps, normalize_valid_framerate, EncodingPreset, QualityPreset, ResolutionPreset, StreamSettings,
};
use quasar_stream::session::{StreamConfig, StreamHandle};
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use winit::keyboard::{KeyCode, ModifiersState};

pub const COLLECTION_LIBRARY: &str = "1";
pub const COLLECTION_INSTALL: &str = "5";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GamesSection {
    #[default]
    MyGames,
    Library,
    Install,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GamesFilter {
    pub free_only: bool,
    pub controller_only: bool,
    pub platform: String,
    pub genre: String,
    pub order_by: String,
    pub search: String,
}

impl GamesFilter {
    pub fn is_empty(&self) -> bool {
        !self.free_only
            && !self.controller_only
            && self.platform.is_empty()
            && self.genre.is_empty()
            && self.order_by.is_empty()
            && self.search.trim().is_empty()
    }

    pub fn to_api_query(&self, collection: Option<&str>, page: u32) -> Vec<(String, String)> {
        let mut q = Vec::new();
        if let Some(c) = collection {
            q.push(("collection".to_string(), c.to_string()));
        }
        if self.free_only {
            q.push(("monetizeType".to_string(), "free".to_string()));
        }
        if self.controller_only {
            q.push(("controller".to_string(), "true".to_string()));
        }
        if !self.platform.is_empty() {
            q.push(("platform".to_string(), self.platform.clone()));
        }
        if !self.genre.is_empty() {
            q.push(("genre".to_string(), self.genre.clone()));
        }
        if !self.order_by.is_empty() {
            q.push(("orderBy".to_string(), self.order_by.clone()));
        }
        let search = self.search.trim();
        if !search.is_empty() {
            q.push(("name".to_string(), search.to_string()));
        }
        if page > 1 && search.is_empty() {
            q.push(("page".to_string(), page.to_string()));
        }
        q
    }
}

#[derive(Debug, Clone, Default)]
pub struct GamePageState {
    pub games: Vec<GameSummary>,
    pub current_page: u32,
    pub last_page: u32,
    pub total: u64,
    pub loading: bool,
    pub loaded_once: bool,
}

#[derive(Debug, Clone)]
pub struct GameSummary {
    pub id: u64,
    pub name: String,
    pub image_url: Option<String>,
    pub platform_id: Option<u64>,
    pub platform_ids: Vec<u64>,
    pub platform_name: Option<String>,
    pub genre_ids: Vec<u64>,
    pub is_free: bool,
    pub controller: bool,
}

fn parse_platform_info(v: &Value) -> (Option<u64>, Vec<u64>, Option<String>) {
    fn from_item(item: &Value) -> (Option<u64>, Option<String>) {
        match item {
            Value::Number(n) => (n.as_u64(), None),
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    (None, None)
                } else if let Ok(id) = t.parse::<u64>() {
                    (Some(id), None)
                } else {
                    (None, Some(t.to_string()))
                }
            }
            Value::Object(map) => {
                let id = ["id", "platformId", "platform_id"].iter().find_map(|k| match map.get(*k) {
                    Some(Value::Number(n)) => n.as_u64(),
                    Some(Value::String(s)) => s.trim().parse().ok(),
                    _ => None,
                });
                let name = ["name", "title", "label"]
                    .iter()
                    .find_map(|k| map.get(*k).and_then(|x| x.as_str()).map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                (id, name)
            }
            _ => (None, None),
        }
    }

    let mut ids = Vec::new();
    let mut first_name = None;
    for key in ["platform", "platforms", "platformId", "platform_id", "store", "stores"] {
        if let Some(val) = v.get(key) {
            match val {
                Value::Array(arr) => {
                    for item in arr {
                        let (id, name) = from_item(item);
                        if let Some(i) = id {
                            if !ids.contains(&i) {
                                ids.push(i);
                            }
                        }
                        if first_name.is_none() && name.is_some() {
                            first_name = name;
                        }
                    }
                }
                other => {
                    let (id, name) = from_item(other);
                    if let Some(i) = id {
                        if !ids.contains(&i) {
                            ids.push(i);
                        }
                    }
                    if first_name.is_none() && name.is_some() {
                        first_name = name;
                    }
                }
            }
            if !ids.is_empty() || first_name.is_some() {
                break;
            }
        }
    }
    (ids.first().copied(), ids, first_name)
}

fn parse_u64_list(v: &Value, keys: &[&str]) -> Vec<u64> {
    let mut out = Vec::new();
    for key in keys {
        if let Some(val) = v.get(*key) {
            match val {
                Value::Array(arr) => {
                    for item in arr {
                        let id = match item {
                            Value::Number(n) => n.as_u64(),
                            Value::String(s) => s.trim().parse().ok(),
                            Value::Object(m) => m.get("id").and_then(|x| x.as_u64()),
                            _ => None,
                        };
                        if let Some(i) = id {
                            if !out.contains(&i) {
                                out.push(i);
                            }
                        }
                    }
                }
                Value::Number(n) => {
                    if let Some(i) = n.as_u64() {
                        out.push(i);
                    }
                }
                Value::String(s) => {
                    if let Ok(i) = s.trim().parse::<u64>() {
                        out.push(i);
                    }
                }
                _ => {}
            }
            if !out.is_empty() {
                break;
            }
        }
    }
    out
}

fn parse_is_free(v: &Value) -> bool {
    for key in ["monetizeType", "monetization", "monetize_type", "priceType", "price_type"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            return s.trim().eq_ignore_ascii_case("free");
        }
    }
    for key in ["isFree", "is_free", "free", "freeToPlay", "free_to_play"] {
        if let Some(b) = v.get(key).and_then(|x| x.as_bool()) {
            return b;
        }
    }
    false
}

fn parse_controller(v: &Value) -> bool {
    for key in ["controller", "gamepad", "hasController", "controllerSupport"] {
        if let Some(b) = v.get(key).and_then(|x| x.as_bool()) {
            return b;
        }
    }
    false
}

const PLATFORM_SUFFIXES: &[&str] = &[
    "steam",
    "epic",
    "epic games",
    "epic games store",
    "egs",
    "battle.net",
    "battlenet",
    "blizzard",
    "origin",
    "ea",
    "ea app",
    "ea play",
    "ubisoft",
    "ubisoft connect",
    "uplay",
    "rockstar",
    "rockstar games",
    "rockstar games launcher",
    "xbox",
    "microsoft",
    "microsoft store",
    "game pass",
    "pc game pass",
    "xbox game pass",
    "gog",
    "gog.com",
    "gog galaxy",
    "riot",
    "riot games",
    "wargaming",
    "wargaming.net",
    "gaijin",
    "gaijin.net",
    "vk play",
    "lesta",
    "mail.ru",
    "bethesda",
    "bethesda.net",
    "arc",
    "itch.io",
];

fn strip_platform_suffix(raw: &str, platform_name: Option<&str>) -> String {
    let mut name = raw.trim();
    loop {
        let Some(close) = name.chars().last().filter(|c| matches!(c, ')' | ']')) else { break };
        let open = if close == ')' { '(' } else { '[' };
        let Some(start) = name.rfind(open) else { break };
        let inner = name[start + 1..name.len() - 1].trim();
        let head = name[..start].trim_end();
        let is_platform = PLATFORM_SUFFIXES.iter().any(|p| inner.eq_ignore_ascii_case(p))
            || platform_name.is_some_and(|p| !p.trim().is_empty() && inner.eq_ignore_ascii_case(p.trim()));
        let stripped =
            head.trim_end_matches(|c: char| c == '-' || c == '\u{2013}' || c == '\u{2014}' || c.is_whitespace());
        if !is_platform || stripped.is_empty() {
            break;
        }
        name = stripped;
    }
    name.to_string()
}

pub fn parse_game(v: &Value) -> Option<GameSummary> {
    let id = match v.get("id").or_else(|| v.get("appId")) {
        Some(Value::Number(n)) => n.as_u64()?,
        Some(Value::String(s)) => s.parse().ok()?,
        _ => return None,
    };
    let (platform_id, platform_ids, platform_name) = parse_platform_info(v);
    let name = strip_platform_suffix(
        ["name", "title"]
            .iter()
            .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
            .unwrap_or("Unknown"),
        platform_name.as_deref(),
    );
    let image_url = find_image_url(v);
    let genre_ids = parse_u64_list(v, &["genre", "genres"]);
    let is_free = parse_is_free(v);
    let controller = parse_controller(v);
    Some(GameSummary {
        id,
        name,
        image_url,
        platform_id,
        platform_ids,
        platform_name,
        genre_ids,
        is_free,
        controller,
    })
}

pub fn filter_and_sort_games_local(games: &[GameSummary], filter: &GamesFilter) -> Vec<GameSummary> {
    let search_lc = filter.search.trim().to_ascii_lowercase();
    let plat_filter: Option<u64> = filter.platform.trim().parse().ok();
    let genre_filter: Option<u64> = filter.genre.trim().parse().ok();

    let mut out: Vec<GameSummary> = games
        .iter()
        .filter(|gm| {
            if !search_lc.is_empty() && !gm.name.to_ascii_lowercase().contains(&search_lc) {
                return false;
            }
            if filter.free_only && !gm.is_free {
                return false;
            }
            if filter.controller_only && !gm.controller {
                return false;
            }
            if let Some(pid) = plat_filter {
                if !gm.platform_ids.contains(&pid) && gm.platform_id != Some(pid) {
                    return false;
                }
            }
            if let Some(gid) = genre_filter {
                if !gm.genre_ids.contains(&gid) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    match filter.order_by.as_str() {
        "az" => out.sort_by_key(|a| a.name.to_ascii_lowercase()),
        "za" => out.sort_by_key(|a| std::cmp::Reverse(a.name.to_ascii_lowercase())),
        "new" => out.sort_by_key(|a| std::cmp::Reverse(a.id)),
        _ => {}
    }
    out
}

pub fn parse_platform_map(items: &[Value]) -> HashMap<u64, String> {
    let mut map = HashMap::new();
    for item in items {
        let id = ["id", "platformId", "value"].iter().find_map(|k| match item.get(*k) {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        });
        let name = ["name", "title", "label"]
            .iter()
            .find_map(|k| item.get(*k).and_then(|x| x.as_str()).map(str::trim))
            .filter(|s| !s.is_empty());
        if let (Some(id), Some(name)) = (id, name) {
            map.insert(id, name.to_string());
        }
    }
    map
}

pub fn resolve_platform_label<'a>(game: &'a GameSummary, platform_names: &'a HashMap<u64, String>) -> Option<&'a str> {
    if let Some(name) = game.platform_name.as_deref().filter(|s| !s.is_empty()) {
        return Some(name);
    }
    if let Some(pid) = game.platform_id {
        if let Some(name) = platform_names.get(&pid).filter(|s| !s.is_empty()) {
            return Some(name.as_str());
        }
    }
    None
}

pub fn parse_platform_icons(items: &[Value]) -> HashMap<u64, String> {
    let mut map = HashMap::new();
    for item in items {
        let id = ["id", "platformId", "value"].iter().find_map(|k| match item.get(*k) {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        });
        let icon = ["icon", "logo", "image", "iconUrl", "icon_url"]
            .iter()
            .find_map(|k| item.get(*k).and_then(|x| x.as_str()).map(str::trim))
            .filter(|s| !s.is_empty());
        if let (Some(id), Some(raw)) = (id, icon) {
            let url = if raw.starts_with("http://") || raw.starts_with("https://") {
                raw.to_string()
            } else if raw.starts_with("//") {
                format!("https:{raw}")
            } else {
                continue;
            };
            map.insert(id, url);
        }
    }
    map
}

pub fn is_raster_image_url(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    !path.ends_with(".svg")
}

pub fn avatar_fetch_url(url: &str) -> String {
    let no_frag = url.split('#').next().unwrap_or(url);
    if let Some((base, query)) = no_frag.split_once('?') {
        if query.split('&').any(|pair| pair.starts_with("crop=")) {
            return base.to_string();
        }
    }
    no_frag.to_string()
}

pub fn parse_avatar_crop(url: &str) -> Option<(u32, u32, u32, u32)> {
    let no_frag = url.split('#').next().unwrap_or(url);
    let query = no_frag.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("crop=") {
            let nums: Vec<u32> = val
                .split(',')
                .filter_map(|p| p.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0))
                .map(|v| v.round() as u32)
                .collect();
            if nums.len() == 4 && nums[0] > 0 && nums[1] > 0 {
                return Some((nums[0], nums[1], nums[2], nums[3]));
            }
        }
    }
    None
}

fn optimize_boosteroid_cdn_square(url: &str) -> String {
    if url.contains("cdn.boosteroid.com/media/boostore/") {
        let base = url.split('?').next().unwrap_or(url);
        return format!("{base}?width=512&height=512&fit=cover&progressive=1&quality=92");
    }
    url.to_string()
}

fn find_image_url(v: &Value) -> Option<String> {
    // WHY: prefer uncropped 1:1 icon cover art so 16:9 crops never slice off game logos.
    for key in [
        "icon",
        "cover",
        "poster",
        "image",
        "artwork",
        "thumbnail",
        "bannerImage",
        "banner_image",
        "header_image",
    ] {
        if let Some(Value::String(s)) = v.get(key) {
            if s.starts_with("http") {
                return Some(optimize_boosteroid_cdn_square(s));
            }
        }
    }
    let Some(Value::Object(map)) = v.get("images").or_else(|| v.get("media")) else {
        return None;
    };
    for val in map.values() {
        let found = match val {
            Value::String(s) if s.starts_with("http") => Some(optimize_boosteroid_cdn_square(s)),
            Value::Object(inner) => inner
                .values()
                .find_map(|x| x.as_str().filter(|s| s.starts_with("http")).map(optimize_boosteroid_cdn_square)),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct Facets {
    pub collections: Vec<(String, String)>,
    pub genres: Vec<(String, String)>,
    pub platforms: Vec<(String, String)>,
    pub order_by: Vec<(String, String)>,
}

impl Facets {
    pub fn collection_id_for(&self, section: GamesSection) -> String {
        let (needle, fallback) = match section {
            GamesSection::Library => ("library", COLLECTION_LIBRARY),
            GamesSection::Install => ("install", COLLECTION_INSTALL),
            GamesSection::MyGames => return String::new(),
        };
        self.collections
            .iter()
            .find(|(_, label)| label.trim().eq_ignore_ascii_case(needle))
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| fallback.to_string())
    }
}

fn format_order_by_label(key: &str) -> String {
    match key.trim().to_ascii_lowercase().as_str() {
        "popularity" => "Popularity".to_string(),
        "new" | "newest" => "Newest".to_string(),
        "az" => "A -> Z".to_string(),
        "za" => "Z -> A".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

fn parse_facets(items: Vec<Value>, is_order_by: bool) -> Vec<(String, String)> {
    items
        .iter()
        .filter_map(|v| match v {
            Value::String(s) => {
                let key = s.trim();
                if key.is_empty() {
                    None
                } else {
                    let label = if is_order_by {
                        format_order_by_label(key)
                    } else {
                        key.to_string()
                    };
                    Some((key.to_string(), label))
                }
            }
            Value::Object(_) => {
                let key = ["id", "key", "value"]
                    .iter()
                    .find_map(|k| match v.get(*k) {
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(Value::Number(n)) => Some(n.to_string()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let label = ["name", "title", "label"]
                    .iter()
                    .find_map(|k| v.get(*k).and_then(|x| x.as_str()))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        if is_order_by {
                            format_order_by_label(&key)
                        } else {
                            key.clone()
                        }
                    });
                if key.is_empty() {
                    None
                } else {
                    Some((key, label))
                }
            }
            _ => None,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Phase {
    #[default]
    LoggedOut,
    Restoring,
    Library,
    Launching,
    Streaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub title: String,
    pub detail: Option<String>,
    pub created_at: Instant,
    pub duration: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct HudMetrics {
    pub resolution: bool,
    pub codec: bool,
    pub bitrate: bool,
    pub decoded_fps: bool,
    pub received_fps: bool,
    pub packet_loss: bool,
    pub ping: bool,
    pub input_rtt: bool,
    pub present_ms: bool,
    pub dropped: bool,
}

impl Default for HudMetrics {
    fn default() -> Self {
        Self {
            resolution: true,
            codec: true,
            bitrate: true,
            decoded_fps: true,
            received_fps: true,
            packet_loss: true,
            ping: true,
            input_rtt: true,
            present_ms: true,
            dropped: true,
        }
    }
}

impl HudMetrics {
    pub fn any_enabled(&self) -> bool {
        self.resolution
            || self.codec
            || self.bitrate
            || self.decoded_fps
            || self.received_fps
            || self.packet_loss
            || self.ping
            || self.input_rtt
            || self.present_ms
            || self.dropped
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeybindAction {
    SessionOverlay,
    ToggleHud,
    ToggleMicMute,
    ToggleAntiIdle,
}

impl KeybindAction {
    pub const ALL: [KeybindAction; 4] = [
        KeybindAction::SessionOverlay,
        KeybindAction::ToggleHud,
        KeybindAction::ToggleMicMute,
        KeybindAction::ToggleAntiIdle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            KeybindAction::SessionOverlay => "Session Overlay",
            KeybindAction::ToggleHud => "Toggle HUD",
            KeybindAction::ToggleMicMute => "Mute Microphone",
            KeybindAction::ToggleAntiIdle => "Toggle Anti-Idle",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            KeybindAction::SessionOverlay => "Open or close the in-game control menu",
            KeybindAction::ToggleHud => "Show or hide the live telemetry overlay",
            KeybindAction::ToggleMicMute => "Mute or unmute microphone during stream",
            KeybindAction::ToggleAntiIdle => "Toggle automatic inactivity prevention",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Keybind {
    pub key: String,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub cmd: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompiledKeybind {
    pub code: Option<KeyCode>,
    pub ctrl: bool,
    pub cmd: bool,
    pub alt: bool,
    pub shift: bool,
}

impl CompiledKeybind {
    #[inline]
    pub fn matches(self, code: KeyCode, mods: ModifiersState) -> bool {
        self.code == Some(code)
            && mods.control_key() == self.ctrl
            && mods.super_key() == self.cmd
            && mods.alt_key() == self.alt
            && mods.shift_key() == self.shift
    }
}

pub fn keycode_to_name(code: KeyCode) -> Option<&'static str> {
    Some(match code {
        KeyCode::Escape => "Escape",
        KeyCode::Tab => "Tab",
        KeyCode::Space => "Space",
        KeyCode::Enter => "Enter",
        KeyCode::Backspace => "Backspace",
        KeyCode::Delete => "Delete",
        KeyCode::Insert => "Insert",
        KeyCode::Home => "Home",
        KeyCode::End => "End",
        KeyCode::PageUp => "PageUp",
        KeyCode::PageDown => "PageDown",
        KeyCode::ArrowUp => "ArrowUp",
        KeyCode::ArrowDown => "ArrowDown",
        KeyCode::ArrowLeft => "ArrowLeft",
        KeyCode::ArrowRight => "ArrowRight",
        KeyCode::Backquote => "Backquote",
        KeyCode::Minus => "Minus",
        KeyCode::Equal => "Equal",
        KeyCode::BracketLeft => "BracketLeft",
        KeyCode::BracketRight => "BracketRight",
        KeyCode::Backslash => "Backslash",
        KeyCode::Semicolon => "Semicolon",
        KeyCode::Quote => "Quote",
        KeyCode::Comma => "Comma",
        KeyCode::Period => "Period",
        KeyCode::Slash => "Slash",
        KeyCode::Digit0 => "Digit0",
        KeyCode::Digit1 => "Digit1",
        KeyCode::Digit2 => "Digit2",
        KeyCode::Digit3 => "Digit3",
        KeyCode::Digit4 => "Digit4",
        KeyCode::Digit5 => "Digit5",
        KeyCode::Digit6 => "Digit6",
        KeyCode::Digit7 => "Digit7",
        KeyCode::Digit8 => "Digit8",
        KeyCode::Digit9 => "Digit9",
        KeyCode::KeyA => "KeyA",
        KeyCode::KeyB => "KeyB",
        KeyCode::KeyC => "KeyC",
        KeyCode::KeyD => "KeyD",
        KeyCode::KeyE => "KeyE",
        KeyCode::KeyF => "KeyF",
        KeyCode::KeyG => "KeyG",
        KeyCode::KeyH => "KeyH",
        KeyCode::KeyI => "KeyI",
        KeyCode::KeyJ => "KeyJ",
        KeyCode::KeyK => "KeyK",
        KeyCode::KeyL => "KeyL",
        KeyCode::KeyM => "KeyM",
        KeyCode::KeyN => "KeyN",
        KeyCode::KeyO => "KeyO",
        KeyCode::KeyP => "KeyP",
        KeyCode::KeyQ => "KeyQ",
        KeyCode::KeyR => "KeyR",
        KeyCode::KeyS => "KeyS",
        KeyCode::KeyT => "KeyT",
        KeyCode::KeyU => "KeyU",
        KeyCode::KeyV => "KeyV",
        KeyCode::KeyW => "KeyW",
        KeyCode::KeyX => "KeyX",
        KeyCode::KeyY => "KeyY",
        KeyCode::KeyZ => "KeyZ",
        KeyCode::F1 => "F1",
        KeyCode::F2 => "F2",
        KeyCode::F3 => "F3",
        KeyCode::F4 => "F4",
        KeyCode::F5 => "F5",
        KeyCode::F6 => "F6",
        KeyCode::F7 => "F7",
        KeyCode::F8 => "F8",
        KeyCode::F9 => "F9",
        KeyCode::F10 => "F10",
        KeyCode::F11 => "F11",
        KeyCode::F12 => "F12",
        KeyCode::F13 => "F13",
        KeyCode::F14 => "F14",
        KeyCode::F15 => "F15",
        KeyCode::F16 => "F16",
        KeyCode::F17 => "F17",
        KeyCode::F18 => "F18",
        KeyCode::F19 => "F19",
        KeyCode::F20 => "F20",
        KeyCode::Numpad0 => "Numpad0",
        KeyCode::Numpad1 => "Numpad1",
        KeyCode::Numpad2 => "Numpad2",
        KeyCode::Numpad3 => "Numpad3",
        KeyCode::Numpad4 => "Numpad4",
        KeyCode::Numpad5 => "Numpad5",
        KeyCode::Numpad6 => "Numpad6",
        KeyCode::Numpad7 => "Numpad7",
        KeyCode::Numpad8 => "Numpad8",
        KeyCode::Numpad9 => "Numpad9",
        _ => return None,
    })
}

pub fn name_to_keycode(name: &str) -> Option<KeyCode> {
    Some(match name {
        "Escape" => KeyCode::Escape,
        "Tab" => KeyCode::Tab,
        "Space" => KeyCode::Space,
        "Enter" => KeyCode::Enter,
        "Backspace" => KeyCode::Backspace,
        "Delete" => KeyCode::Delete,
        "Insert" => KeyCode::Insert,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "ArrowUp" => KeyCode::ArrowUp,
        "ArrowDown" => KeyCode::ArrowDown,
        "ArrowLeft" => KeyCode::ArrowLeft,
        "ArrowRight" => KeyCode::ArrowRight,
        "Backquote" => KeyCode::Backquote,
        "Minus" => KeyCode::Minus,
        "Equal" => KeyCode::Equal,
        "BracketLeft" => KeyCode::BracketLeft,
        "BracketRight" => KeyCode::BracketRight,
        "Backslash" => KeyCode::Backslash,
        "Semicolon" => KeyCode::Semicolon,
        "Quote" => KeyCode::Quote,
        "Comma" => KeyCode::Comma,
        "Period" => KeyCode::Period,
        "Slash" => KeyCode::Slash,
        "Digit0" => KeyCode::Digit0,
        "Digit1" => KeyCode::Digit1,
        "Digit2" => KeyCode::Digit2,
        "Digit3" => KeyCode::Digit3,
        "Digit4" => KeyCode::Digit4,
        "Digit5" => KeyCode::Digit5,
        "Digit6" => KeyCode::Digit6,
        "Digit7" => KeyCode::Digit7,
        "Digit8" => KeyCode::Digit8,
        "Digit9" => KeyCode::Digit9,
        "KeyA" => KeyCode::KeyA,
        "KeyB" => KeyCode::KeyB,
        "KeyC" => KeyCode::KeyC,
        "KeyD" => KeyCode::KeyD,
        "KeyE" => KeyCode::KeyE,
        "KeyF" => KeyCode::KeyF,
        "KeyG" => KeyCode::KeyG,
        "KeyH" => KeyCode::KeyH,
        "KeyI" => KeyCode::KeyI,
        "KeyJ" => KeyCode::KeyJ,
        "KeyK" => KeyCode::KeyK,
        "KeyL" => KeyCode::KeyL,
        "KeyM" => KeyCode::KeyM,
        "KeyN" => KeyCode::KeyN,
        "KeyO" => KeyCode::KeyO,
        "KeyP" => KeyCode::KeyP,
        "KeyQ" => KeyCode::KeyQ,
        "KeyR" => KeyCode::KeyR,
        "KeyS" => KeyCode::KeyS,
        "KeyT" => KeyCode::KeyT,
        "KeyU" => KeyCode::KeyU,
        "KeyV" => KeyCode::KeyV,
        "KeyW" => KeyCode::KeyW,
        "KeyX" => KeyCode::KeyX,
        "KeyY" => KeyCode::KeyY,
        "KeyZ" => KeyCode::KeyZ,
        "F1" => KeyCode::F1,
        "F2" => KeyCode::F2,
        "F3" => KeyCode::F3,
        "F4" => KeyCode::F4,
        "F5" => KeyCode::F5,
        "F6" => KeyCode::F6,
        "F7" => KeyCode::F7,
        "F8" => KeyCode::F8,
        "F9" => KeyCode::F9,
        "F10" => KeyCode::F10,
        "F11" => KeyCode::F11,
        "F12" => KeyCode::F12,
        "F13" => KeyCode::F13,
        "F14" => KeyCode::F14,
        "F15" => KeyCode::F15,
        "F16" => KeyCode::F16,
        "F17" => KeyCode::F17,
        "F18" => KeyCode::F18,
        "F19" => KeyCode::F19,
        "F20" => KeyCode::F20,
        "Numpad0" => KeyCode::Numpad0,
        "Numpad1" => KeyCode::Numpad1,
        "Numpad2" => KeyCode::Numpad2,
        "Numpad3" => KeyCode::Numpad3,
        "Numpad4" => KeyCode::Numpad4,
        "Numpad5" => KeyCode::Numpad5,
        "Numpad6" => KeyCode::Numpad6,
        "Numpad7" => KeyCode::Numpad7,
        "Numpad8" => KeyCode::Numpad8,
        "Numpad9" => KeyCode::Numpad9,
        _ => return None,
    })
}

pub fn keycode_short_label(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("Key") {
        return rest.to_string();
    }
    if let Some(rest) = name.strip_prefix("Digit") {
        return rest.to_string();
    }
    if let Some(rest) = name.strip_prefix("Numpad") {
        return format!("Num{rest}");
    }
    match name {
        "Escape" => "Esc".into(),
        "Backquote" => "`".into(),
        "Minus" => "-".into(),
        "Equal" => "=".into(),
        "BracketLeft" => "[".into(),
        "BracketRight" => "]".into(),
        "Backslash" => "\\".into(),
        "Semicolon" => ";".into(),
        "Quote" => "'".into(),
        "Comma" => ",".into(),
        "Period" => ".".into(),
        "Slash" => "/".into(),
        "ArrowUp" => "Up".into(),
        "ArrowDown" => "Down".into(),
        "ArrowLeft" => "Left".into(),
        "ArrowRight" => "Right".into(),
        other => other.to_string(),
    }
}

impl Keybind {
    pub fn from_winit(code: KeyCode, mods: ModifiersState) -> Option<Self> {
        let key = keycode_to_name(code)?.to_string();
        Some(Self {
            key,
            ctrl: mods.control_key(),
            cmd: mods.super_key(),
            alt: mods.alt_key(),
            shift: mods.shift_key(),
        })
    }

    pub fn compile(&self) -> CompiledKeybind {
        CompiledKeybind {
            code: name_to_keycode(&self.key),
            ctrl: self.ctrl,
            cmd: self.cmd,
            alt: self.alt,
            shift: self.shift,
        }
    }

    pub fn display_label(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            #[cfg(target_os = "macos")]
            parts.push("Option".into());
            #[cfg(not(target_os = "macos"))]
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.cmd {
            #[cfg(target_os = "macos")]
            parts.push("Cmd".into());
            #[cfg(not(target_os = "macos"))]
            parts.push("Super".into());
        }
        parts.push(keycode_short_label(&self.key));
        parts.join(" + ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Keybinds {
    pub session_overlay: Keybind,
    pub toggle_hud: Keybind,
    pub toggle_mic_mute: Keybind,
    pub toggle_anti_idle: Keybind,
}

impl Default for Keybinds {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let (use_cmd, use_ctrl) = (true, false);
        #[cfg(not(target_os = "macos"))]
        let (use_cmd, use_ctrl) = (false, true);

        Self {
            session_overlay: Keybind {
                key: "Escape".into(),
                ctrl: true,
                cmd: false,
                alt: false,
                shift: false,
            },
            toggle_hud: Keybind {
                key: "F3".into(),
                ctrl: use_ctrl,
                cmd: use_cmd,
                alt: false,
                shift: false,
            },
            toggle_mic_mute: Keybind {
                key: "KeyM".into(),
                ctrl: use_ctrl,
                cmd: use_cmd,
                alt: false,
                shift: true,
            },
            toggle_anti_idle: Keybind {
                key: "KeyI".into(),
                ctrl: use_ctrl,
                cmd: use_cmd,
                alt: false,
                shift: true,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CompiledKeybinds {
    pub session_overlay: CompiledKeybind,
    pub toggle_hud: CompiledKeybind,
    pub toggle_mic_mute: CompiledKeybind,
    pub toggle_anti_idle: CompiledKeybind,
}

impl Keybinds {
    pub fn get(&self, action: KeybindAction) -> &Keybind {
        match action {
            KeybindAction::SessionOverlay => &self.session_overlay,
            KeybindAction::ToggleHud => &self.toggle_hud,
            KeybindAction::ToggleMicMute => &self.toggle_mic_mute,
            KeybindAction::ToggleAntiIdle => &self.toggle_anti_idle,
        }
    }

    pub fn set(&mut self, action: KeybindAction, bind: Keybind) {
        match action {
            KeybindAction::SessionOverlay => self.session_overlay = bind,
            KeybindAction::ToggleHud => self.toggle_hud = bind,
            KeybindAction::ToggleMicMute => self.toggle_mic_mute = bind,
            KeybindAction::ToggleAntiIdle => self.toggle_anti_idle = bind,
        }
    }

    pub fn reset_one(&mut self, action: KeybindAction) {
        let def = Self::default();
        self.set(action, def.get(action).clone());
    }

    pub fn is_default_for(&self, action: KeybindAction) -> bool {
        let def = Self::default();
        self.get(action) == def.get(action)
    }

    pub fn compile(&self) -> CompiledKeybinds {
        CompiledKeybinds {
            session_overlay: self.session_overlay.compile(),
            toggle_hud: self.toggle_hud.compile(),
            toggle_mic_mute: self.toggle_mic_mute.compile(),
            toggle_anti_idle: self.toggle_anti_idle.compile(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SettingsFile {
    pub max_bitrate_mbps: u32,
    pub max_framerate: u32,
    pub resolution: ResolutionPreset,
    pub encoding: EncodingPreset,
    pub quality: QualityPreset,
    pub fsr_enabled: bool,
    pub filler_enabled: bool,
    pub microphone_enabled: bool,
    pub microphone_muted: bool,
    pub audio_output_device: Option<String>,
    pub audio_input_device: Option<String>,
    pub fullscreen: bool,
    pub vsync: bool,
    pub show_hud: bool,
    pub hud_metrics: HudMetrics,
    pub keybinds: Keybinds,
    pub auto_prevent_inactivity: bool,
    pub auto_disable_awdl: bool,
    pub mouse_sense: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            max_bitrate_mbps: 45,
            max_framerate: 120,
            resolution: ResolutionPreset::Auto,
            encoding: EncodingPreset::Auto,
            quality: QualityPreset::Auto,
            fsr_enabled: false,
            filler_enabled: false,
            microphone_enabled: false,
            microphone_muted: false,
            audio_output_device: None,
            audio_input_device: None,
            fullscreen: true,
            vsync: false,
            show_hud: true,
            hud_metrics: HudMetrics::default(),
            keybinds: Keybinds::default(),
            auto_prevent_inactivity: false,
            auto_disable_awdl: false,
            mouse_sense: 1.0,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_bitrate() -> u32 {
    45
}

fn default_framerate() -> u32 {
    120
}

fn default_auto_str() -> String {
    "Auto".to_string()
}

fn default_one() -> f32 {
    1.0
}

fn quasar_home_dir() -> std::path::PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return std::path::PathBuf::from(h);
    }
    #[cfg(unix)]
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let cstr = std::ffi::CStr::from_ptr((*pw).pw_dir);
            if let Ok(s) = cstr.to_str() {
                if !s.is_empty() {
                    return std::path::PathBuf::from(s);
                }
            }
        }
    }
    std::path::PathBuf::new()
}

impl SettingsFile {
    pub fn to_stream_settings(&self) -> StreamSettings {
        StreamSettings {
            max_bitrate_mbps: self.max_bitrate_mbps,
            max_framerate: self.max_framerate,
            resolution: self.resolution,
            encoding: self.encoding,
            fsr_enabled: self.fsr_enabled,
            microphone_enabled: self.microphone_enabled,
            filler_enabled: self.filler_enabled,
            quality: self.quality,
        }
    }

    pub fn apply_quality_preset(&mut self, preset: QualityPreset) {
        self.quality = preset;
        match preset {
            QualityPreset::Auto => self.max_bitrate_mbps = 45,
            QualityPreset::High => self.max_bitrate_mbps = 80,
            QualityPreset::Balanced => self.max_bitrate_mbps = 45,
            QualityPreset::DataSaver => self.max_bitrate_mbps = 15,
            QualityPreset::Custom => {}
        }
    }

    pub fn set_custom_bitrate(&mut self, mbps: u32) {
        self.max_bitrate_mbps = clamp_bitrate_mbps(mbps);
        self.quality = QualityPreset::Custom;
    }

    pub fn path() -> std::path::PathBuf {
        // WHY: anchor to the user's real HOME so relaunches via LaunchServices/updater never diverge from terminal XDG_DATA_HOME.
        quasar_home_dir()
            .join(".local")
            .join("share")
            .join("quasar")
            .join("settings.json")
    }

    fn candidate_paths() -> Vec<std::path::PathBuf> {
        let canonical = Self::path();
        let mut paths = vec![canonical.clone(), canonical.with_extension("json.bak")];
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            let xdg_path = std::path::PathBuf::from(xdg).join("quasar").join("settings.json");
            if xdg_path != canonical {
                paths.push(xdg_path.clone());
                paths.push(xdg_path.with_extension("json.bak"));
            }
        }
        paths
    }

    fn parse_lenient(text: &str) -> Option<Self> {
        if let Ok(parsed) = serde_json::from_str::<SettingsJson>(text) {
            return Some(Self::from_json(&parsed));
        }
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(text) else {
            return None;
        };
        let mut s = Self::default();
        if let Some(v) = map.get("max_bitrate_mbps").and_then(|v| v.as_u64()) {
            s.max_bitrate_mbps = clamp_bitrate_mbps(v as u32);
        }
        if let Some(v) = map.get("max_framerate").and_then(|v| v.as_u64()) {
            s.max_framerate = normalize_valid_framerate(v as u32);
        }
        if let Some(v) = map.get("resolution").and_then(|v| v.as_str()) {
            s.resolution = parse_resolution(v);
        }
        if let Some(v) = map.get("encoding").and_then(|v| v.as_str()) {
            s.encoding = parse_encoding(v);
        }
        if let Some(v) = map.get("quality").and_then(|v| v.as_str()) {
            let raw = parse_quality(v);
            s.quality = match raw {
                QualityPreset::Auto if s.max_bitrate_mbps == 45 => QualityPreset::Auto,
                QualityPreset::High if s.max_bitrate_mbps == 80 => QualityPreset::High,
                QualityPreset::Balanced if s.max_bitrate_mbps == 45 => QualityPreset::Balanced,
                QualityPreset::DataSaver if s.max_bitrate_mbps == 15 => QualityPreset::DataSaver,
                _ => QualityPreset::Custom,
            };
        }
        if let Some(v) = map.get("fsr_enabled").and_then(|v| v.as_bool()) {
            s.fsr_enabled = v;
        }
        if let Some(v) = map.get("filler_enabled").and_then(|v| v.as_bool()) {
            s.filler_enabled = v;
        }
        if let Some(v) = map.get("microphone_enabled").and_then(|v| v.as_bool()) {
            s.microphone_enabled = v;
        }
        if let Some(v) = map.get("microphone_muted").and_then(|v| v.as_bool()) {
            s.microphone_muted = v;
        }
        if let Some(v) = map.get("audio_output_device").and_then(|v| v.as_str()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                s.audio_output_device = Some(trimmed.to_string());
            }
        }
        if let Some(v) = map.get("audio_input_device").and_then(|v| v.as_str()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                s.audio_input_device = Some(trimmed.to_string());
            }
        }
        if let Some(v) = map.get("fullscreen").and_then(|v| v.as_bool()) {
            s.fullscreen = v;
        }
        if let Some(v) = map.get("vsync").and_then(|v| v.as_bool()) {
            s.vsync = v;
        }
        if let Some(v) = map.get("show_hud").and_then(|v| v.as_bool()) {
            s.show_hud = v;
        }
        if let Some(v) = map.get("hud_metrics") {
            s.hud_metrics = parse_hud_metrics_lenient(v);
        }
        if let Some(v) = map.get("keybinds") {
            s.keybinds = parse_keybinds_lenient(v);
        }
        if let Some(v) = map.get("auto_prevent_inactivity").and_then(|v| v.as_bool()) {
            s.auto_prevent_inactivity = v;
        }
        if let Some(v) = map.get("auto_disable_awdl").and_then(|v| v.as_bool()) {
            s.auto_disable_awdl = v;
        }
        if let Some(v) = map.get("mouse_sense").and_then(|v| v.as_f64()) {
            s.mouse_sense = (v as f32).clamp(0.2, 3.0);
        }
        if let Some(v) = map.get("brightness").and_then(|v| v.as_f64()) {
            s.brightness = (v as f32).clamp(-0.5, 0.5);
        }
        if let Some(v) = map.get("contrast").and_then(|v| v.as_f64()) {
            s.contrast = (v as f32).clamp(0.5, 1.5);
        }
        if let Some(v) = map.get("saturation").and_then(|v| v.as_f64()) {
            s.saturation = (v as f32).clamp(0.0, 2.0);
        }
        Some(s)
    }

    pub fn load() -> Self {
        let canonical = Self::path();
        for p in Self::candidate_paths() {
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Some(loaded) = Self::parse_lenient(&text) {
                    if p != canonical {
                        loaded.save();
                    }
                    return loaded;
                }
            }
        }
        Self::default()
    }

    fn save_to_path_unlocked(&self, path: &std::path::Path) {
        if let Ok(text) = serde_json::to_string_pretty(&SettingsJson::from_file(self)) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &text).is_ok() && std::fs::rename(&tmp, path).is_ok() {
                let bak = path.with_extension("json.bak");
                let bak_tmp = path.with_extension("json.bak.tmp");
                if std::fs::write(&bak_tmp, &text).is_ok() {
                    let _ = std::fs::rename(&bak_tmp, &bak);
                }
            }
        }
    }

    fn save_to_path(&self, path: &std::path::Path) {
        let _guard = SETTINGS_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.save_to_path_unlocked(path);
    }

    pub fn save(&self) {
        self.save_to_path(&Self::path());
    }

    pub fn save_latest_from_shared(shared: &Arc<Mutex<Shared>>) {
        // WHY: serialize disk writes and read the newest snapshot under SETTINGS_SAVE_LOCK so rapid HUD toggles cannot overwrite each other out of order.
        let _guard = SETTINGS_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let latest = shared
            .lock()
            .ok()
            .and_then(|g| g.settings.clone());
        if let Some(sf) = latest {
            sf.save_to_path_unlocked(&Self::path());
        }
    }

    fn from_json(j: &SettingsJson) -> Self {
        let max_bitrate_mbps = clamp_bitrate_mbps(j.max_bitrate_mbps);
        let raw_quality = parse_quality(&j.quality);
        let quality = match raw_quality {
            QualityPreset::Auto if max_bitrate_mbps == 45 => QualityPreset::Auto,
            QualityPreset::High if max_bitrate_mbps == 80 => QualityPreset::High,
            QualityPreset::Balanced if max_bitrate_mbps == 45 => QualityPreset::Balanced,
            QualityPreset::DataSaver if max_bitrate_mbps == 15 => QualityPreset::DataSaver,
            _ => QualityPreset::Custom,
        };
        Self {
            max_bitrate_mbps,
            max_framerate: normalize_valid_framerate(j.max_framerate),
            resolution: parse_resolution(&j.resolution),
            encoding: parse_encoding(&j.encoding),
            quality,
            fsr_enabled: j.fsr_enabled,
            filler_enabled: j.filler_enabled,
            microphone_enabled: j.microphone_enabled,
            microphone_muted: j.microphone_muted,
            audio_output_device: j.audio_output_device.clone().filter(|s| !s.trim().is_empty()),
            audio_input_device: j.audio_input_device.clone().filter(|s| !s.trim().is_empty()),
            fullscreen: j.fullscreen,
            vsync: j.vsync,
            show_hud: j.show_hud,
            hud_metrics: j.hud_metrics.clone(),
            keybinds: j.keybinds.clone(),
            auto_prevent_inactivity: j.auto_prevent_inactivity,
            auto_disable_awdl: j.auto_disable_awdl,
            mouse_sense: j.mouse_sense,
            brightness: j.brightness,
            contrast: j.contrast,
            saturation: j.saturation,
        }
    }
}

static SETTINGS_SAVE_LOCK: Mutex<()> = Mutex::new(());

fn parse_hud_metrics_lenient(v: &serde_json::Value) -> HudMetrics {
    let mut hm = HudMetrics::default();
    let Some(obj) = v.as_object() else { return hm };
    if let Some(b) = obj.get("resolution").and_then(|v| v.as_bool()) {
        hm.resolution = b;
    }
    if let Some(b) = obj.get("codec").and_then(|v| v.as_bool()) {
        hm.codec = b;
    }
    if let Some(b) = obj.get("bitrate").and_then(|v| v.as_bool()) {
        hm.bitrate = b;
    }
    if let Some(b) = obj.get("decoded_fps").and_then(|v| v.as_bool()) {
        hm.decoded_fps = b;
    }
    if let Some(b) = obj.get("received_fps").and_then(|v| v.as_bool()) {
        hm.received_fps = b;
    }
    if let Some(b) = obj.get("packet_loss").and_then(|v| v.as_bool()) {
        hm.packet_loss = b;
    }
    if let Some(b) = obj.get("ping").and_then(|v| v.as_bool()) {
        hm.ping = b;
    }
    if let Some(b) = obj.get("input_rtt").and_then(|v| v.as_bool()) {
        hm.input_rtt = b;
    }
    if let Some(b) = obj.get("present_ms").and_then(|v| v.as_bool()) {
        hm.present_ms = b;
    }
    if let Some(b) = obj.get("dropped").and_then(|v| v.as_bool()) {
        hm.dropped = b;
    }
    hm
}

fn parse_keybinds_lenient(v: &serde_json::Value) -> Keybinds {
    let mut kb = Keybinds::default();
    let Some(obj) = v.as_object() else { return kb };
    if let Some(b) = obj.get("session_overlay").and_then(|v| serde_json::from_value::<Keybind>(v.clone()).ok()) {
        kb.session_overlay = b;
    }
    if let Some(b) = obj.get("toggle_hud").and_then(|v| serde_json::from_value::<Keybind>(v.clone()).ok()) {
        kb.toggle_hud = b;
    }
    if let Some(b) = obj.get("toggle_mic_mute").and_then(|v| serde_json::from_value::<Keybind>(v.clone()).ok()) {
        kb.toggle_mic_mute = b;
    }
    if let Some(b) = obj.get("toggle_anti_idle").and_then(|v| serde_json::from_value::<Keybind>(v.clone()).ok()) {
        kb.toggle_anti_idle = b;
    }
    kb
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SettingsJson {
    #[serde(default = "default_bitrate")]
    max_bitrate_mbps: u32,
    #[serde(default = "default_framerate")]
    max_framerate: u32,
    #[serde(default = "default_auto_str")]
    resolution: String,
    #[serde(default = "default_auto_str")]
    encoding: String,
    #[serde(default = "default_auto_str")]
    quality: String,
    #[serde(default)]
    fsr_enabled: bool,
    #[serde(default)]
    filler_enabled: bool,
    #[serde(default)]
    microphone_enabled: bool,
    #[serde(default)]
    microphone_muted: bool,
    #[serde(default)]
    audio_output_device: Option<String>,
    #[serde(default)]
    audio_input_device: Option<String>,
    #[serde(default = "default_true")]
    fullscreen: bool,
    #[serde(default)]
    vsync: bool,
    #[serde(default = "default_true")]
    show_hud: bool,
    #[serde(default)]
    hud_metrics: HudMetrics,
    #[serde(default)]
    keybinds: Keybinds,
    #[serde(default)]
    auto_prevent_inactivity: bool,
    #[serde(default)]
    auto_disable_awdl: bool,
    #[serde(default = "default_one")]
    mouse_sense: f32,
    #[serde(default)]
    brightness: f32,
    #[serde(default = "default_one")]
    contrast: f32,
    #[serde(default = "default_one")]
    saturation: f32,
}

impl SettingsJson {
    fn from_file(s: &SettingsFile) -> Self {
        Self {
            max_bitrate_mbps: clamp_bitrate_mbps(s.max_bitrate_mbps),
            max_framerate: normalize_valid_framerate(s.max_framerate),
            resolution: format!("{:?}", s.resolution),
            encoding: format!("{:?}", s.encoding),
            quality: format!("{:?}", s.quality),
            fsr_enabled: s.fsr_enabled,
            filler_enabled: s.filler_enabled,
            microphone_enabled: s.microphone_enabled,
            microphone_muted: s.microphone_muted,
            audio_output_device: s.audio_output_device.clone(),
            audio_input_device: s.audio_input_device.clone(),
            fullscreen: s.fullscreen,
            vsync: s.vsync,
            show_hud: s.show_hud,
            hud_metrics: s.hud_metrics.clone(),
            keybinds: s.keybinds.clone(),
            auto_prevent_inactivity: s.auto_prevent_inactivity,
            auto_disable_awdl: s.auto_disable_awdl,
            mouse_sense: s.mouse_sense,
            brightness: s.brightness,
            contrast: s.contrast,
            saturation: s.saturation,
        }
    }
}

fn parse_resolution(s: &str) -> ResolutionPreset {
    match s {
        "P720" => ResolutionPreset::P720,
        "P1080" => ResolutionPreset::P1080,
        "P1440" => ResolutionPreset::P1440,
        "P2160" => ResolutionPreset::P2160,
        "W800" => ResolutionPreset::W800,
        "W1200" => ResolutionPreset::W1200,
        "W1600" => ResolutionPreset::W1600,
        "W2400" => ResolutionPreset::W2400,
        _ => ResolutionPreset::Auto,
    }
}

fn parse_encoding(s: &str) -> EncodingPreset {
    match s {
        "H264" => EncodingPreset::H264,
        "Av1" => EncodingPreset::Av1,
        "Hevc" => EncodingPreset::Hevc,
        _ => EncodingPreset::Auto,
    }
}

fn parse_quality(s: &str) -> QualityPreset {
    match s {
        "High" => QualityPreset::High,
        "Balanced" => QualityPreset::Balanced,
        "DataSaver" => QualityPreset::DataSaver,
        "Custom" => QualityPreset::Custom,
        _ => QualityPreset::Auto,
    }
}

#[derive(Debug, Clone)]
pub struct GatewayProbe {
    pub host: String,
    pub rtt_ms: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct PlaygroundEntry {
    pub id: u64,
    pub title: String,
    pub country: String,
    pub country_code: String,
    pub region_group: &'static str,
    pub available: bool,
    pub ping_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub gateway_hosts: Vec<String>,
    pub gateway_probes: Vec<GatewayProbe>,
    pub probing: bool,
}

pub fn country_to_iso2(country: &str) -> String {
    let trimmed = country.trim();
    if trimmed.is_empty() {
        return "--".to_string();
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.len() == 2 && upper.chars().all(|c| c.is_ascii_alphabetic()) {
        return if upper == "UK" { "GB".to_string() } else { upper };
    }
    match upper.as_str() {
        "UNITED STATES" | "UNITED STATES OF AMERICA" | "USA" => "US",
        "CANADA" => "CA",
        "MEXICO" => "MX",
        "BRAZIL" | "BRASIL" => "BR",
        "ARGENTINA" => "AR",
        "CHILE" => "CL",
        "COLOMBIA" => "CO",
        "PERU" => "PE",
        "GERMANY" | "DEUTSCHLAND" => "DE",
        "FRANCE" => "FR",
        "UNITED KINGDOM" | "GREAT BRITAIN" | "ENGLAND" => "GB",
        "NETHERLANDS" | "THE NETHERLANDS" => "NL",
        "ITALY" => "IT",
        "SPAIN" => "ES",
        "POLAND" => "PL",
        "ROMANIA" => "RO",
        "SWEDEN" => "SE",
        "UKRAINE" => "UA",
        "SERBIA" => "RS",
        "SLOVAKIA" => "SK",
        "CZECHIA" | "CZECH REPUBLIC" => "CZ",
        "AUSTRIA" => "AT",
        "SWITZERLAND" => "CH",
        "BELGIUM" => "BE",
        "IRELAND" => "IE",
        "FINLAND" => "FI",
        "NORWAY" => "NO",
        "DENMARK" => "DK",
        "HUNGARY" => "HU",
        "BULGARIA" => "BG",
        "PORTUGAL" => "PT",
        "GREECE" => "GR",
        "TURKEY" | "TÜRKIYE" => "TR",
        "JAPAN" => "JP",
        "SOUTH KOREA" | "KOREA" => "KR",
        "SINGAPORE" => "SG",
        "AUSTRALIA" => "AU",
        _ => {
            let mut letters: String = upper.chars().filter(|c| c.is_ascii_alphabetic()).take(2).collect();
            if letters.is_empty() {
                letters.push_str("--");
            }
            return letters;
        }
    }
    .to_string()
}

pub fn classify_region(country: &str) -> &'static str {
    let iso = country_to_iso2(country);
    match iso.as_str() {
        "US" | "CA" | "MX" => "North America",
        "BR" | "AR" | "CL" | "CO" | "PE" => "South America",
        "DE" | "FR" | "GB" | "UK" | "NL" | "IT" | "ES" | "PL" | "RO" | "SE" | "UA" | "RS" | "SK"
        | "CZ" | "AT" | "CH" | "BE" | "IE" | "FI" | "NO" | "DK" | "HU" | "BG" | "PT" | "GR"
        | "TR" => "Europe",
        _ => "Other",
    }
}

pub struct StreamParts {
    pub slot: Arc<quasar_media::vt_decoder::FrameSlot>,
    pub stats: Arc<quasar_stream::session::SharedStats>,
    pub cursor: Arc<std::sync::Mutex<quasar_stream::session::CursorShared>>,
    pub cursor_visible: Arc<AtomicBool>,
    pub cursor_generation: Arc<AtomicU64>,
    pub cursor_notify: quasar_stream::session::CursorNotifySlot,
    pub input: quasar_stream::session::InputSender,
    pub controller_ids: Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum QrAuthState {
    #[default]
    Idle,
    Active {
        url: String,
        expires_at: Instant,
    },
    Expired,
}

#[derive(Default)]
pub struct Shared {
    pub phase: Phase,
    pub qr_state: QrAuthState,
    pub user_email: Option<String>,
    pub user_name: Option<String>,
    pub user_avatar: Option<String>,
    pub user_birthdate: Option<String>,
    pub user_gender: Option<String>,
    pub user_possibility: bool,
    pub user_can_play: bool,
    pub user_free_time: Option<String>,
    pub user_is_premium: bool,
    pub subscription: Option<SubscriptionInfo>,
    pub account_refreshing: bool,
    pub playgrounds: Vec<PlaygroundEntry>,
    pub only_my_region: bool,
    pub preferred_playground_id: u64,
    pub pinging_playgrounds: bool,
    pub ping_progress: (usize, usize),
    pub installed: Vec<GameSummary>,
    pub installed_loaded: bool,
    pub library: GamePageState,
    pub install_catalog: GamePageState,
    pub platform_names: HashMap<u64, String>,
    pub platform_icons: HashMap<u64, String>,
    pub facets: Facets,
    pub subscriptions_count: usize,
    pub launch_stage: Option<String>,
    pub launch_queue: Option<QueueStateInfo>,
    pub launching_game: Option<GameSummary>,
    pub launch_started_at: Option<Instant>,
    pub toasts: Vec<Toast>,
    pub next_toast_id: u64,
    pub images: HashMap<String, Vec<u8>>,
    pub queued_images: HashSet<String>,
    pub settings: Option<SettingsFile>,
    pub settings_dirty_from_ui: bool,
    pub stream_parts: Option<StreamParts>,
    pub active_session: Option<ActiveSessionInfo>,
    pub audio_outputs: Vec<AudioDeviceInfo>,
    pub audio_inputs: Vec<AudioDeviceInfo>,
    pub hw_av1: bool,
    pub hw_hevc: bool,
    pub bg_pause: Arc<AtomicBool>,
    pub update_state: UpdateState,
    pub quit_for_update: Arc<AtomicBool>,
}

impl Shared {
    pub fn find_game(&self, app_id: u64) -> Option<GameSummary> {
        self.installed
            .iter()
            .chain(self.library.games.iter())
            .chain(self.install_catalog.games.iter())
            .find(|gm| gm.id == app_id)
            .cloned()
    }

    pub fn subscription_plan_label(&self) -> &str {
        if let Some(sub) = self.subscription.as_ref() {
            if !sub.plan_name.trim().is_empty() {
                return sub.plan_name.as_str();
            }
        }
        if self.user_is_premium {
            "Ultra"
        } else if self.user_can_play {
            "Active Plan"
        } else {
            "No Plan"
        }
    }

    pub fn resolve_server_name_for_gateway(&self, gateway_host: &str) -> String {
        let gw = gateway_host.trim().to_ascii_lowercase();
        if !gw.is_empty() {
            if let Some(pg) = self
                .playgrounds
                .iter()
                .find(|p| p.gateway_hosts.iter().any(|h| h.eq_ignore_ascii_case(&gw)))
            {
                return pg.title.clone();
            }
            if let Some(gw_prefix) = gw.split('.').next() {
                if let Some(pg) = self.playgrounds.iter().find(|p| {
                    p.gateway_hosts
                        .iter()
                        .any(|h| h.split('.').next().map(|x| x.eq_ignore_ascii_case(gw_prefix)).unwrap_or(false))
                }) {
                    return pg.title.clone();
                }
            }
        }
        if self.preferred_playground_id != 0 {
            if let Some(pg) = self.playgrounds.iter().find(|p| p.id == self.preferred_playground_id) {
                return pg.title.clone();
            }
        }
        if !gw.is_empty() {
            return gw
                .trim_end_matches(".cloud.boosteroid.com")
                .trim_end_matches(".boosteroid.com")
                .to_string();
        }
        self.playgrounds
            .iter()
            .find(|p| p.ping_ms.is_some())
            .map(|p| p.title.clone())
            .unwrap_or_else(|| "Auto".to_string())
    }

    pub fn push_toast(&mut self, kind: ToastKind, title: impl Into<String>, detail: Option<String>) {
        let title = title.into();
        let detail = detail.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let duration = match kind {
            ToastKind::Info | ToastKind::Success => Duration::from_millis(4500),
            ToastKind::Warning | ToastKind::Error => Duration::from_millis(6500),
        };
        let now = Instant::now();
        if let Some(existing) = self
            .toasts
            .iter_mut()
            .find(|t| t.kind == kind && t.title == title && t.detail == detail)
        {
            existing.created_at = now;
            existing.duration = duration;
            return;
        }
        self.next_toast_id = self.next_toast_id.wrapping_add(1).max(1);
        self.toasts.push(Toast {
            id: self.next_toast_id,
            kind,
            title,
            detail,
            created_at: now,
            duration,
        });
        if self.toasts.len() > 4 {
            let excess = self.toasts.len() - 4;
            self.toasts.drain(0..excess);
        }
    }
}

pub enum Command {
    Restore,
    QrLogin,
    QrRefresh,
    QrCancel,
    Logout,
    LoadInstalled,
    GamesQuery {
        section: GamesSection,
        filter: GamesFilter,
        page: u32,
        append: bool,
    },
    LoadFacets,
    Install(u64),
    Uninstall(u64),
    RefreshAccount,
    SetOnlyMyRegion(bool),
    SetPreferredPlayground(u64),
    PingPlaygrounds,
    RefreshPlaygrounds,
    RefreshAudioDevices,
    FetchImages(Vec<String>),
    Launch { app_id: u64, width: u32, height: u32, force_new: bool },
    ResumeActiveSession { session_id: String, app_id: u64, width: u32, height: u32 },
    FinishActiveSession(String),
    CancelLaunch,
    DetachStream,
    CleanupEndedStream,
    TerminateStream,
    ConfirmActivity,
    SetAutoPreventInactivity(bool),
    SetLiveBitrate(u32),
    SetMicMuted(bool),
    SetLiveMicEnabled(bool),
    SetLiveAudioOutput(Option<String>),
    SetLiveAudioInput(Option<String>),
    SaveSettings(Box<SettingsFile>),
    SetAutoDisableAwdl(bool),
    RefreshAwdlStatus,
    ShutdownAwdl,
    CheckForUpdates,
    InstallUpdate,
    InternalSessionReady(Box<AuthSession>),
    InternalLaunchFinished {
        launch_gen: u64,
        session: Option<Box<AuthSession>>,
        handle: Option<Box<StreamHandle>>,
    },
}

pub type CmdSender = mpsc::UnboundedSender<Command>;

pub fn spawn_worker(
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    shared: Arc<Mutex<Shared>>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
) {
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<Command>();
    tokio::spawn(async move {
        let client = BoosteroidClient::new();
        let mut img_headers = reqwest::header::HeaderMap::new();
        if let Ok(ua) = reqwest::header::HeaderValue::from_str(DESKTOP_MAC_USER_AGENT) {
            img_headers.insert(reqwest::header::USER_AGENT, ua);
        }
        img_headers.insert(
            reqwest::header::REFERER,
            reqwest::header::HeaderValue::from_static("https://cloud.boosteroid.com/"),
        );
        let image_http = reqwest::Client::builder()
            .default_headers(img_headers)
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        let mut session: Option<AuthSession> = None;
        let mut stream_handle: Option<StreamHandle> = None;
        let mut qr_cancel: Option<tokio::sync::watch::Sender<bool>> = None;
        let qr_gen = Arc::new(AtomicU64::new(0));
        let mut launch_cancel: Option<tokio::sync::watch::Sender<bool>> = None;
        let launch_gen = Arc::new(AtomicU64::new(0));
        let awdl_mgr = Arc::new(AwdlManager::new());
        let library_req_seq = Arc::new(AtomicU64::new(0));
        let install_req_seq = Arc::new(AtomicU64::new(0));

        {
            let initial_auto = shared
                .lock()
                .unwrap()
                .settings
                .as_ref()
                .map(|s| s.auto_disable_awdl)
                .unwrap_or(false);
            let mgr_init = awdl_mgr.clone();
            let shared_init = shared.clone();
            let wake_init = ui_wake.clone();
            tokio::spawn(async move {
                let (snap, outs, ins) = tokio::task::spawn_blocking(move || {
                    let s = if initial_auto {
                        mgr_init.set_suppress(true, false)
                    } else {
                        mgr_init.snapshot(None)
                    };
                    (s, list_output_devices(), list_input_devices())
                })
                .await
                .unwrap_or_default();
                {
                    let mut g = shared_init.lock().unwrap();
                    if initial_auto && !snap.suppressed {
                        if let Some(sf) = g.settings.as_mut() {
                            sf.auto_disable_awdl = false;
                        }
                    } else if snap.suppressed {
                        if let Some(sf) = g.settings.as_mut() {
                            sf.auto_disable_awdl = true;
                        }
                    }
                    g.audio_outputs = outs;
                    g.audio_inputs = ins;
                }
                wake_init();
            });
        }

        loop {
            let cmd = tokio::select! {
                biased;
                Some(ic) = internal_rx.recv() => ic,
                maybe_c = cmd_rx.recv() => {
                    let Some(c) = maybe_c else { break };
                    c
                }
            };

            match cmd {
                Command::InternalSessionReady(sess) => {
                    session = Some(*sess);
                }
                Command::InternalLaunchFinished {
                    launch_gen: finished_gen,
                    session: ret_sess,
                    handle,
                } => {
                    if finished_gen == launch_gen.load(Ordering::Acquire) {
                        launch_cancel = None;
                        if let Some(s) = ret_sess {
                            session = Some(*s);
                        }
                        if let Some(h) = handle {
                            if let Some(prev) = stream_handle.take() {
                                prev.detach().await;
                            }
                            stream_handle = Some(*h);
                        }
                        publish_stream_parts(&shared, &mut stream_handle);
                        ui_wake();
                    } else if let Some(h) = handle {
                        h.detach().await;
                    }
                }
                Command::Restore => {
                    set_phase(&shared, Phase::Restoring);
                    ui_wake();
                    let mut restored: Option<AuthSession> = None;
                    if let Some(mut stored) = TokenStore::load() {
                        let valid_access = !stored.access_token.is_empty()
                            && stored.expires_at.is_some()
                            && !stored.is_expired();
                        if valid_access
                            || (!stored.refresh_token.is_empty()
                                && client.refresh_session(&mut stored).await.is_ok())
                        {
                            restored = Some(stored);
                        }
                    }
                    match restored {
                        Some(mut stored) => {
                            if let Ok(user_val) = client.get_user(&mut stored).await {
                                stored.user = User::from_value(&user_val);
                            }
                            session = Some(finish_login(&client, &image_http, &shared, &ui_wake, stored).await);
                        }
                        None => set_phase(&shared, Phase::LoggedOut),
                    }
                    ui_wake();
                }
                Command::QrLogin | Command::QrRefresh => {
                    let force_new = matches!(cmd, Command::QrRefresh);
                    if qr_cancel.as_ref().map(|tx| tx.is_closed()).unwrap_or(false) {
                        qr_cancel = None;
                    }
                    if !force_new && qr_cancel.is_some() {
                        continue;
                    }
                    if let Some(prev) = qr_cancel.take() {
                        let _ = prev.send(true);
                    }
                    let my_gen = qr_gen.fetch_add(1, Ordering::AcqRel) + 1;
                    let (tx, rx) = tokio::sync::watch::channel(false);
                    qr_cancel = Some(tx);
                    let shared2 = shared.clone();
                    let client2 = client.clone();
                    let img2 = image_http.clone();
                    let wake2 = ui_wake.clone();
                    let internal_tx_qr = internal_tx.clone();
                    let qr_gen2 = qr_gen.clone();
                    tokio::spawn(async move {
                        let shared_url = shared2.clone();
                        let wake_url = wake2.clone();
                        let gen_url = qr_gen2.clone();
                        let result = client2
                            .qr_login(
                                move |url| {
                                    if gen_url.load(Ordering::Acquire) == my_gen {
                                        shared_url.lock().unwrap().qr_state = QrAuthState::Active {
                                            url,
                                            expires_at: Instant::now() + QR_LOGIN_TIMEOUT,
                                        };
                                        wake_url();
                                    }
                                },
                                rx,
                            )
                            .await;
                        if qr_gen2.load(Ordering::Acquire) != my_gen {
                            return;
                        }
                        match result {
                            Ok(sess) => {
                                let sess = finish_login(&client2, &img2, &shared2, &wake2, sess).await;
                                let _ = internal_tx_qr.send(Command::InternalSessionReady(Box::new(sess)));
                            }
                            Err(QrLoginError::Expired) => {
                                shared2.lock().unwrap().qr_state = QrAuthState::Expired;
                            }
                            Err(QrLoginError::Cancelled) => {}
                        }
                        wake2();
                    });
                }
                Command::QrCancel => {
                    qr_gen.fetch_add(1, Ordering::AcqRel);
                    if let Some(tx) = qr_cancel.take() {
                        let _ = tx.send(true);
                    }
                    {
                        let mut g = shared.lock().unwrap();
                        g.qr_state = QrAuthState::Idle;
                    }
                    ui_wake();
                }
                Command::Logout => {
                    qr_gen.fetch_add(1, Ordering::AcqRel);
                    if let Some(tx) = qr_cancel.take() {
                        let _ = tx.send(true);
                    }
                    if let Some(tx) = launch_cancel.take() {
                        launch_gen.fetch_add(1, Ordering::AcqRel);
                        let _ = tx.send(true);
                    }
                    if let Some(mut s) = session.take() {
                        client.logout(&mut s).await;
                    }
                    if let Some(h) = stream_handle.take() {
                        h.detach().await;
                    }
                    {
                        let mut g = shared.lock().unwrap();
                        g.bg_pause.store(false, Ordering::Release);
                        g.phase = Phase::LoggedOut;
                        g.qr_state = QrAuthState::Idle;
                        g.user_email = None;
                        g.user_name = None;
                        g.user_avatar = None;
                        g.user_birthdate = None;
                        g.user_gender = None;
                        g.user_possibility = false;
                        g.user_can_play = false;
                        g.user_free_time = None;
                        g.user_is_premium = false;
                        g.subscription = None;
                        g.account_refreshing = false;
                        g.subscriptions_count = 0;
                        g.playgrounds.clear();
                        g.only_my_region = false;
                        g.preferred_playground_id = 0;
                        g.pinging_playgrounds = false;
                        g.ping_progress = (0, 0);
                        g.installed.clear();
                        g.installed_loaded = false;
                        g.library = GamePageState::default();
                        g.install_catalog = GamePageState::default();
                        g.platform_names.clear();
                        g.platform_icons.clear();
                        g.queued_images.clear();
                        g.launching_game = None;
                        g.launch_stage = None;
                        g.launch_queue = None;
                        g.launch_started_at = None;
                        g.stream_parts = None;
                        g.active_session = None;
                        g.toasts.clear();
                    }
                    ui_wake();
                }
                Command::LoadInstalled => {
                    if let Some(s) = session.as_mut() {
                        load_installed(&client, &image_http, &shared, &ui_wake, s).await;
                    }
                }
                Command::GamesQuery {
                    section,
                    filter,
                    page,
                    append,
                } => {
                    if section == GamesSection::MyGames {
                        if let Some(s) = session.as_mut() {
                            load_installed(&client, &image_http, &shared, &ui_wake, s).await;
                        }
                        continue;
                    }
                    let Some(mut sess) = session.clone() else { continue };
                    let seq_counter = match section {
                        GamesSection::Library => library_req_seq.clone(),
                        GamesSection::Install => install_req_seq.clone(),
                        GamesSection::MyGames => unreachable!(),
                    };
                    let my_seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
                    {
                        let mut g = shared.lock().unwrap();
                        let state = match section {
                            GamesSection::Library => &mut g.library,
                            GamesSection::Install => &mut g.install_catalog,
                            GamesSection::MyGames => unreachable!(),
                        };
                        state.loading = true;
                    }
                    ui_wake();
                    let client2 = client.clone();
                    let img2 = image_http.clone();
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    tokio::spawn(async move {
                        let collection = shared2.lock().unwrap().facets.collection_id_for(section);
                        let search = filter.search.trim().to_string();
                        let result = if !search.is_empty() {
                            let q = filter.to_api_query(Some(&collection), 1);
                            client2.search_catalog(&mut sess, &q).await.map(|items| {
                                let raw: Vec<GameSummary> = items.iter().filter_map(parse_game).collect();
                                let filtered = filter_and_sort_games_local(&raw, &filter);
                                let total = filtered.len() as u64;
                                (filtered, 1u32, 1u32, total)
                            })
                        } else {
                            let q = filter.to_api_query(Some(&collection), page.max(1));
                            client2.get_catalog_page(&mut sess, &q).await.map(|pg| {
                                let games: Vec<GameSummary> = pg.items.iter().filter_map(parse_game).collect();
                                (games, pg.current_page, pg.last_page, pg.total)
                            })
                        };
                        if seq_counter.load(Ordering::Acquire) != my_seq {
                            return;
                        }
                        match result {
                            Ok((games, cur_page, last_page, total)) => {
                                spawn_image_fetches(
                                    img2,
                                    shared2.clone(),
                                    wake2.clone(),
                                    &games[..games.len().min(24)],
                                );
                                let mut g = shared2.lock().unwrap();
                                let state = match section {
                                    GamesSection::Library => &mut g.library,
                                    GamesSection::Install => &mut g.install_catalog,
                                    GamesSection::MyGames => unreachable!(),
                                };
                                if append && cur_page > 1 {
                                    let existing: HashSet<u64> = state.games.iter().map(|gm| gm.id).collect();
                                    for gm in games {
                                        if !existing.contains(&gm.id) {
                                            state.games.push(gm);
                                        }
                                    }
                                } else {
                                    state.games = games;
                                }
                                state.current_page = cur_page;
                                state.last_page = last_page;
                                state.total = total;
                                state.loading = false;
                                state.loaded_once = true;
                            }
                            Err(e) => {
                                let mut g = shared2.lock().unwrap();
                                let state = match section {
                                    GamesSection::Library => &mut g.library,
                                    GamesSection::Install => &mut g.install_catalog,
                                    GamesSection::MyGames => unreachable!(),
                                };
                                state.loading = false;
                                state.loaded_once = true;
                                g.push_toast(ToastKind::Error, "Games Load Failed", Some(e.to_string()));
                            }
                        }
                        wake2();
                    });
                }
                Command::LoadFacets => {
                    if let Some(s) = session.as_mut() {
                        let _ = client.ensure_valid_token(s).await;
                        let mut s1 = s.clone();
                        let mut s2 = s.clone();
                        let mut s3 = s.clone();
                        let mut s4 = s.clone();
                        let (c_res, g_res, p_res, o_res) = tokio::join!(
                            client.get_collections(&mut s1),
                            client.get_genres(&mut s2),
                            client.get_platforms(&mut s3),
                            client.get_order_by(&mut s4),
                        );
                        {
                            let p_vals = p_res.unwrap_or_default();
                            let p_map = parse_platform_map(&p_vals);
                            let p_icons = parse_platform_icons(&p_vals);
                            let icon_urls: Vec<String> = p_icons
                                .values()
                                .filter(|u| is_raster_image_url(u))
                                .cloned()
                                .collect();
                            {
                                let mut g = shared.lock().unwrap();
                                if !p_map.is_empty() {
                                    g.platform_names = p_map;
                                }
                                if !p_icons.is_empty() {
                                    g.platform_icons = p_icons;
                                }
                                g.facets = Facets {
                                    collections: parse_facets(c_res.unwrap_or_default(), false),
                                    genres: parse_facets(g_res.unwrap_or_default(), false),
                                    platforms: parse_facets(p_vals, false),
                                    order_by: parse_facets(o_res.unwrap_or_default(), true),
                                };
                            }
                            if !icon_urls.is_empty() {
                                spawn_image_fetches_urls(
                                    image_http.clone(),
                                    shared.clone(),
                                    ui_wake.clone(),
                                    icon_urls,
                                );
                            }
                        }
                        ui_wake();
                    }
                }
                Command::Install(app_id) => {
                    if let Some(s) = session.as_mut() {
                        match client.install(s, app_id).await {
                            Ok(_) => {
                                push_success(&shared, "Added to Library", None);
                                load_installed(&client, &image_http, &shared, &ui_wake, s).await;
                            }
                            Err(e) => push_error(&shared, "Install Failed", e.to_string()),
                        }
                        ui_wake();
                    }
                }
                Command::Uninstall(app_id) => {
                    if let Some(s) = session.as_mut() {
                        match client.uninstall(s, app_id).await {
                            Ok(_) => {
                                push_info(&shared, "Removed from Library", None);
                                load_installed(&client, &image_http, &shared, &ui_wake, s).await;
                            }
                            Err(e) => push_error(&shared, "Remove Failed", e.to_string()),
                        }
                        ui_wake();
                    }
                }
                Command::RefreshAccount => {
                    let Some(sess) = session.clone() else { continue };
                    {
                        let mut g = shared.lock().unwrap();
                        if g.account_refreshing {
                            continue;
                        }
                        g.account_refreshing = true;
                    }
                    ui_wake();
                    let client2 = client.clone();
                    let img2 = image_http.clone();
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    tokio::spawn(async move {
                        let mut s1 = sess.clone();
                        let mut s2 = sess;
                        let (user_res, sub_res) = tokio::join!(
                            client2.get_user(&mut s1),
                            client2.get_active_subscriptions(&mut s2),
                        );
                        let mut fetch_avatar: Option<String> = None;
                        {
                            let mut g = shared2.lock().unwrap();
                            g.account_refreshing = false;
                            let parsed_user = user_res.as_ref().ok().and_then(User::from_value);
                            let subs_slice = sub_res.as_ref().ok().map(|v| v.as_slice());
                            apply_user_profile(&mut g, parsed_user.as_ref(), subs_slice);
                            if let Some(av) = g.user_avatar.as_deref() {
                                let av_url = avatar_fetch_url(av);
                                g.queued_images.remove(&av_url);
                                fetch_avatar = Some(av_url);
                            }
                            if let (Err(eu), Err(_)) = (&user_res, &sub_res) {
                                g.push_toast(ToastKind::Error, "Account Refresh Failed", Some(eu.to_string()));
                            }
                        }
                        if let Some(av_url) = fetch_avatar {
                            spawn_image_fetches_urls(img2, shared2, wake2.clone(), vec![av_url]);
                        }
                        wake2();
                    });
                }
                Command::SetOnlyMyRegion(only_local) => {
                    if let Some(s) = session.as_mut() {
                        let prev = shared.lock().unwrap().only_my_region;
                        shared.lock().unwrap().only_my_region = only_local;
                        ui_wake();
                        if let Err(e) = client.update_streaming_regions(s, only_local).await {
                            let mut g = shared.lock().unwrap();
                            g.only_my_region = prev;
                            g.push_toast(ToastKind::Error, "Region Update Failed", Some(e.to_string()));
                        }
                        ui_wake();
                    }
                }
                Command::SetPreferredPlayground(pg_id) => {
                    if let Some(s) = session.as_mut() {
                        let prev = shared.lock().unwrap().preferred_playground_id;
                        shared.lock().unwrap().preferred_playground_id = pg_id;
                        ui_wake();
                        let ids: Vec<u64> = if pg_id == 0 { Vec::new() } else { vec![pg_id] };
                        if let Err(e) = client.update_preferred_playgrounds(s, &ids).await {
                            let mut g = shared.lock().unwrap();
                            g.preferred_playground_id = prev;
                            g.push_toast(ToastKind::Error, "Server Selection Failed", Some(e.to_string()));
                        }
                        ui_wake();
                    }
                }
                Command::PingPlaygrounds => {
                    spawn_playground_pings(shared.clone(), ui_wake.clone());
                }
                Command::RefreshAudioDevices => {
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    tokio::spawn(async move {
                        let (outs, ins) = tokio::task::spawn_blocking(|| {
                            (list_output_devices(), list_input_devices())
                        })
                        .await
                        .unwrap_or_default();
                        {
                            let mut g = shared2.lock().unwrap();
                            g.audio_outputs = outs;
                            g.audio_inputs = ins;
                        }
                        wake2();
                    });
                }
                Command::FetchImages(urls) => {
                    spawn_image_fetches_urls(image_http.clone(), shared.clone(), ui_wake.clone(), urls);
                }
                Command::RefreshPlaygrounds => {
                    if let Some(s) = session.as_mut() {
                        match client.get_playgrounds(s).await {
                            Ok(pgs) => {
                                {
                                    let mut g = shared.lock().unwrap();
                                    let prev_by_id: HashMap<u64, PlaygroundEntry> =
                                        g.playgrounds.iter().cloned().map(|p| (p.id, p)).collect();
                                    g.playgrounds = pgs
                                        .into_iter()
                                        .map(|p| {
                                            let prev = prev_by_id.get(&p.id);
                                            PlaygroundEntry {
                                                id: p.id,
                                                title: p.title,
                                                country_code: country_to_iso2(&p.country),
                                                country: p.country.clone(),
                                                region_group: classify_region(&p.country),
                                                available: p.active && p.up,
                                                ping_ms: prev.and_then(|e| e.ping_ms),
                                                jitter_ms: prev.and_then(|e| e.jitter_ms),
                                                gateway_hosts: p.gateway_hosts,
                                                gateway_probes: prev
                                                    .map(|e| e.gateway_probes.clone())
                                                    .unwrap_or_default(),
                                                probing: false,
                                            }
                                        })
                                        .collect();
                                }
                                spawn_playground_pings(shared.clone(), ui_wake.clone());
                            }
                            Err(e) => push_error(&shared, "Server Refresh Failed", e.to_string()),
                        }
                        ui_wake();
                    }
                }
                Command::Launch { app_id, width, height, force_new } => {
                    let Some(mut sess) = session.clone() else {
                        if let Ok(mut g) = shared.lock() {
                            g.push_toast(ToastKind::Error, "Not Logged In", Some("Sign in again to launch.".into()));
                        }
                        ui_wake();
                        continue;
                    };
                    if let Some(prev_tx) = launch_cancel.take() {
                        let _ = prev_tx.send(true);
                    }
                    if let Some(prev) = stream_handle.take() {
                        prev.detach().await;
                    }
                    let this_gen = launch_gen.fetch_add(1, Ordering::AcqRel) + 1;
                    {
                        let mut g = shared.lock().unwrap();
                        let game = g.find_game(app_id);
                        g.phase = Phase::Launching;
                        g.launch_started_at = Some(Instant::now());
                        g.launch_queue = None;
                        g.launch_stage = Some(if force_new {
                            "Ending previous session...".into()
                        } else {
                            "Checking for warm session...".into()
                        });
                        g.launching_game = game;
                        g.bg_pause.store(true, Ordering::Release);
                    }
                    ui_wake();
                    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                    launch_cancel = Some(cancel_tx);
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    let client2 = client.clone();
                    let internal_tx_l = internal_tx.clone();
                    let launch_gen_l = launch_gen.clone();
                    tokio::spawn(async move {
                        let mut cancel_rx_phase1 = cancel_rx.clone();
                        let shared_stage = shared2.clone();
                        let wake_stage = wake2.clone();
                        let gen_stage = launch_gen_l.clone();
                        let launch_fut = launch_streaming_session_with_options(
                            &client2,
                            &mut sess,
                            app_id,
                            force_new,
                            move |stage| {
                                if gen_stage.load(Ordering::Acquire) != this_gen {
                                    return;
                                }
                                let (queue_info, text) = match stage {
                                    LaunchStage::TerminatingPrevious => (None, "Terminating previous session..."),
                                    LaunchStage::Resuming => (None, "Resuming warm machine..."),
                                    LaunchStage::ConnectingRealtime => (None, "Connecting to queue..."),
                                    LaunchStage::Enqueued => (None, "Joining queue..."),
                                    LaunchStage::Queued(info) => {
                                        let label = if info.reconnecting {
                                            "Reconnecting to queue..."
                                        } else if info.position == Some(0) {
                                            "Looking for next available machine..."
                                        } else if info.position.is_some() {
                                            "Waiting in queue..."
                                        } else {
                                            "Queued - waiting for a machine..."
                                        };
                                        (Some(info), label)
                                    }
                                    LaunchStage::WaitingForMachine => (None, "Waiting for a machine..."),
                                    LaunchStage::Starting => (None, "Machine found - starting session..."),
                                    LaunchStage::FetchingDetails => (None, "Syncing stream..."),
                                };
                                {
                                    let mut g = shared_stage.lock().unwrap();
                                    g.launch_queue = queue_info;
                                    g.launch_stage = Some(text.to_string());
                                }
                                wake_stage();
                            },
                        );
                        let outcome = tokio::select! {
                            result = launch_fut => Some(result),
                            _ = wait_cancel(&mut cancel_rx_phase1) => None,
                        };
                        let mut new_handle: Option<StreamHandle> = None;
                        match outcome {
                            Some(result) => {
                                if launch_gen_l.load(Ordering::Acquire) == this_gen {
                                    connect_launched_session(
                                        result,
                                        app_id,
                                        width,
                                        height,
                                        &shared2,
                                        &wake2,
                                        &mut new_handle,
                                        cancel_rx,
                                    )
                                    .await;
                                }
                            }
                            None => {
                                let was_queued = shared2.lock().unwrap().launch_queue.is_some();
                                let _ = client2.dequeue(&mut sess).await;
                                if launch_gen_l.load(Ordering::Acquire) == this_gen {
                                    let mut g = shared2.lock().unwrap();
                                    g.phase = Phase::Library;
                                    g.launch_stage = None;
                                    g.launch_queue = None;
                                    g.launching_game = None;
                                    g.launch_started_at = None;
                                    g.bg_pause.store(false, Ordering::Release);
                                    g.push_toast(
                                        ToastKind::Info,
                                        if was_queued { "Left Queue" } else { "Launch Cancelled" },
                                        None,
                                    );
                                }
                            }
                        }
                        let _ = internal_tx_l.send(Command::InternalLaunchFinished {
                            launch_gen: this_gen,
                            session: Some(Box::new(sess)),
                            handle: new_handle.map(Box::new),
                        });
                    });
                }
                Command::ResumeActiveSession { session_id, app_id, width, height } => {
                    let Some(mut sess) = session.clone() else {
                        if let Ok(mut g) = shared.lock() {
                            g.push_toast(ToastKind::Error, "Not Logged In", Some("Sign in again to reconnect.".into()));
                        }
                        ui_wake();
                        continue;
                    };
                    if let Some(prev_tx) = launch_cancel.take() {
                        let _ = prev_tx.send(true);
                    }
                    if let Some(prev) = stream_handle.take() {
                        prev.detach().await;
                    }
                    let this_gen = launch_gen.fetch_add(1, Ordering::AcqRel) + 1;
                    {
                        let mut g = shared.lock().unwrap();
                        let game = g.find_game(app_id);
                        g.phase = Phase::Launching;
                        g.launch_started_at = Some(Instant::now());
                        g.launch_queue = None;
                        g.launch_stage = Some("Resuming warm machine...".into());
                        g.launching_game = game;
                        g.bg_pause.store(true, Ordering::Release);
                    }
                    ui_wake();
                    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                    launch_cancel = Some(cancel_tx);
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    let client2 = client.clone();
                    let internal_tx_r = internal_tx.clone();
                    let launch_gen_r = launch_gen.clone();
                    tokio::spawn(async move {
                        let mut cancel_rx_phase1 = cancel_rx.clone();
                        let shared_stage = shared2.clone();
                        let wake_stage = wake2.clone();
                        let gen_stage = launch_gen_r.clone();
                        let resume_fut = resume_active_session(&client2, &mut sess, &session_id, move |_| {
                            if gen_stage.load(Ordering::Acquire) != this_gen {
                                return;
                            }
                            let mut g = shared_stage.lock().unwrap();
                            g.launch_queue = None;
                            g.launch_stage = Some("Resuming warm machine...".into());
                            drop(g);
                            wake_stage();
                        });
                        let outcome = tokio::select! {
                            res = resume_fut => Some(res),
                            _ = wait_cancel(&mut cancel_rx_phase1) => None,
                        };
                        let mut new_handle: Option<StreamHandle> = None;
                        match outcome {
                            Some(res) => {
                                if launch_gen_r.load(Ordering::Acquire) == this_gen {
                                    if res.is_err() {
                                        let refreshed = client2.check_active_session(&mut sess).await;
                                        shared2.lock().unwrap().active_session = refreshed;
                                    }
                                    connect_launched_session(
                                        res,
                                        app_id,
                                        width,
                                        height,
                                        &shared2,
                                        &wake2,
                                        &mut new_handle,
                                        cancel_rx,
                                    )
                                    .await;
                                }
                            }
                            None => {
                                if launch_gen_r.load(Ordering::Acquire) == this_gen {
                                    let mut g = shared2.lock().unwrap();
                                    g.phase = Phase::Library;
                                    g.launch_stage = None;
                                    g.launch_queue = None;
                                    g.launching_game = None;
                                    g.launch_started_at = None;
                                    g.bg_pause.store(false, Ordering::Release);
                                    g.push_toast(ToastKind::Info, "Launch Cancelled", None);
                                }
                            }
                        }
                        let _ = internal_tx_r.send(Command::InternalLaunchFinished {
                            launch_gen: this_gen,
                            session: Some(Box::new(sess)),
                            handle: new_handle.map(Box::new),
                        });
                    });
                }
                Command::FinishActiveSession(session_id) => {
                    if let Some(s) = session.as_mut() {
                        match client.finish_session(s, &session_id).await {
                            Ok(_) => {
                                let _ = client.dequeue(s).await;
                                let mut g = shared.lock().unwrap();
                                g.active_session = None;
                                g.push_toast(ToastKind::Success, "Session Ended", None);
                            }
                            Err(e) => {
                                let refreshed = client.check_active_session(s).await;
                                let mut g = shared.lock().unwrap();
                                g.active_session = refreshed;
                                g.push_toast(ToastKind::Error, "End Session Failed", Some(e.to_string()));
                            }
                        }
                        ui_wake();
                    }
                }
                Command::CancelLaunch => {
                    if let Some(tx) = launch_cancel.take() {
                        {
                            let mut g = shared.lock().unwrap();
                            g.launch_stage = Some(if g.launch_queue.is_some() {
                                "Leaving queue...".into()
                            } else {
                                "Cancelling launch...".into()
                            });
                        }
                        ui_wake();
                        let _ = tx.send(true);
                    }
                }
                Command::DetachStream => {
                    if let Some(h) = stream_handle.take() {
                        h.detach().await;
                    }
                    {
                        let mut g = shared.lock().unwrap();
                        g.phase = Phase::Library;
                        g.stream_parts = None;
                        g.launching_game = None;
                        g.bg_pause.store(false, Ordering::Release);
                    }
                    ui_wake();
                    if let Some(s) = session.as_mut() {
                        let active = client.check_active_session(s).await;
                        shared.lock().unwrap().active_session = active;
                        ui_wake();
                    }
                }
                Command::CleanupEndedStream => {
                    if let Some(h) = stream_handle.take() {
                        h.detach().await;
                    }
                    {
                        let mut g = shared.lock().unwrap();
                        g.phase = Phase::Library;
                        g.stream_parts = None;
                        g.launching_game = None;
                        g.active_session = None;
                        g.bg_pause.store(false, Ordering::Release);
                    }
                    ui_wake();
                }
                Command::TerminateStream => {
                    let sid = stream_handle.as_ref().map(|h| h.session_id().to_string());
                    if let Some(h) = stream_handle.take() {
                        h.terminate().await;
                    }
                    if let (Some(s), Some(sid)) = (session.as_mut(), sid) {
                        let _ = client.finish_session(s, &sid).await;
                        let _ = client.dequeue(s).await;
                    }
                    {
                        let mut g = shared.lock().unwrap();
                        g.phase = Phase::Library;
                        g.stream_parts = None;
                        g.launching_game = None;
                        g.active_session = None;
                        g.bg_pause.store(false, Ordering::Release);
                        g.push_toast(ToastKind::Success, "Session Ended", None);
                    }
                    ui_wake();
                }
                Command::ConfirmActivity => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.confirm_activity();
                    }
                }
                Command::SetAutoPreventInactivity(enabled) => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.set_auto_prevent_inactivity(enabled);
                    }
                }
                Command::SetLiveBitrate(mbps) => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.set_max_bitrate_mbps(mbps);
                    }
                }
                Command::SetMicMuted(muted) => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.set_mic_muted(muted);
                    }
                }
                Command::SetLiveMicEnabled(enabled) => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.set_mic_enabled(enabled);
                    }
                }
                Command::SetLiveAudioOutput(device_id) => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.set_audio_output_device(device_id);
                    }
                }
                Command::SetLiveAudioInput(device_id) => {
                    if let Some(h) = stream_handle.as_ref() {
                        h.set_audio_input_device(device_id);
                    }
                }
                Command::SaveSettings(sf) => {
                    let shared2 = shared.clone();
                    tokio::task::spawn_blocking(move || {
                        let _guard = SETTINGS_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        let latest = shared2
                            .lock()
                            .ok()
                            .and_then(|g| g.settings.clone())
                            .unwrap_or(*sf);
                        latest.save_to_path_unlocked(&SettingsFile::path());
                    });
                }
                Command::SetAutoDisableAwdl(enabled) => {
                    let mgr = awdl_mgr.clone();
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    tokio::spawn(async move {
                        let snap = tokio::task::spawn_blocking(move || mgr.set_suppress(enabled, true))
                            .await
                            .unwrap_or_default();
                        let mut need_save = false;
                        {
                            let mut g = shared2.lock().unwrap();
                            if !snap.applied {
                                if let Some(sf) = g.settings.as_mut() {
                                    sf.auto_disable_awdl = snap.suppressed;
                                    need_save = true;
                                }
                            }
                            if let Some(msg) = snap.message.clone() {
                                let kind = if snap.applied {
                                    ToastKind::Success
                                } else {
                                    ToastKind::Warning
                                };
                                g.push_toast(kind, "Disable AWDL", Some(msg));
                            }
                        }
                        if need_save {
                            let shared_save = shared2.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                SettingsFile::save_latest_from_shared(&shared_save);
                            })
                            .await;
                        }
                        wake2();
                    });
                }
                Command::RefreshAwdlStatus => {
                    let want_suppress = shared
                        .lock()
                        .unwrap()
                        .settings
                        .as_ref()
                        .map(|s| s.auto_disable_awdl)
                        .unwrap_or(false);
                    let mgr = awdl_mgr.clone();
                    tokio::spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            let cur = mgr.snapshot(None);
                            if want_suppress && !cur.suppressed && cur.helper_status == AwdlHelperStatus::Enabled {
                                let _ = mgr.set_suppress(true, false);
                            }
                        })
                        .await;
                    });
                }
                Command::ShutdownAwdl => {
                    // WHY: restore AWDL immediately inside the 40ms exit grace window before any network teardown.
                    awdl_mgr.stop_suppression();
                    if let Some(tx) = launch_cancel.take() {
                        launch_gen.fetch_add(1, Ordering::AcqRel);
                        let _ = tx.send(true);
                    }
                }
                Command::CheckForUpdates => {
                    {
                        let mut g = shared.lock().unwrap();
                        if matches!(
                            g.update_state,
                            UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Installing { .. }
                        ) {
                            continue;
                        }
                        g.update_state = UpdateState::Checking;
                    }
                    ui_wake();
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    tokio::spawn(async move {
                        let res = updater::check_for_updates().await;
                        {
                            let mut g = shared2.lock().unwrap();
                            match res {
                                Ok(None) => {
                                    g.update_state = UpdateState::UpToDate;
                                    g.push_toast(
                                        ToastKind::Info,
                                        "Up to Date",
                                        Some(format!("Quasar v{} is the latest version", updater::CURRENT_VERSION)),
                                    );
                                }
                                Ok(Some(info)) => {
                                    let ver = info.version.clone();
                                    g.update_state = UpdateState::Available(Box::new(info));
                                    g.push_toast(
                                        ToastKind::Success,
                                        "Update Available",
                                        Some(format!("Quasar v{ver} is ready to install")),
                                    );
                                }
                                Err(err) => {
                                    g.update_state = UpdateState::Error(err.clone());
                                    g.push_toast(ToastKind::Warning, "Update Check Failed", Some(err));
                                }
                            }
                        }
                        wake2();
                    });
                }
                Command::InstallUpdate => {
                    let release = {
                        let mut g = shared.lock().unwrap();
                        let UpdateState::Available(info) = g.update_state.clone() else {
                            continue;
                        };
                        if info.asset.is_none() {
                            #[cfg(target_os = "macos")]
                            let opener = "open";
                            #[cfg(not(target_os = "macos"))]
                            let opener = "xdg-open";
                            let _ = std::process::Command::new(opener).arg(&info.html_url).spawn();
                            g.push_toast(
                                ToastKind::Info,
                                "Open Release Page",
                                Some(format!("Download Quasar v{} from GitHub Releases", info.version)),
                            );
                            ui_wake();
                            continue;
                        }
                        let total = info.asset.as_ref().and_then(|a| (a.size > 0).then_some(a.size));
                        g.update_state = UpdateState::Downloading {
                            version: info.version.clone(),
                            downloaded: 0,
                            total,
                        };
                        info
                    };
                    ui_wake();
                    let shared2 = shared.clone();
                    let wake2 = ui_wake.clone();
                    let mgr2 = awdl_mgr.clone();
                    tokio::spawn(async move {
                        let ver = release.version.clone();
                        let shared_prog = shared2.clone();
                        let wake_prog = wake2.clone();
                        let ver_prog = ver.clone();
                        let res = updater::download_and_stage_update(&release, move |downloaded, total| {
                            {
                                let mut g = shared_prog.lock().unwrap();
                                g.update_state = UpdateState::Downloading {
                                    version: ver_prog.clone(),
                                    downloaded,
                                    total,
                                };
                            }
                            wake_prog();
                        })
                        .await;
                        match res {
                            Ok(()) => {
                                let shared_save = shared2.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    SettingsFile::save_latest_from_shared(&shared_save);
                                    mgr2.stop_suppression();
                                })
                                .await;
                                {
                                    let mut g = shared2.lock().unwrap();
                                    g.update_state = UpdateState::Installing { version: ver };
                                    g.quit_for_update.store(true, Ordering::Release);
                                }
                                wake2();
                            }
                            Err(err) => {
                                {
                                    let mut g = shared2.lock().unwrap();
                                    g.update_state = UpdateState::Available(release);
                                    g.push_toast(ToastKind::Error, "Update Failed", Some(err));
                                }
                                wake2();
                            }
                        }
                    });
                }
            }
            publish_stream_parts(&shared, &mut stream_handle);
        }
    });
}

fn session_log_path() -> std::path::PathBuf {
    quasar_home_dir()
        .join(".local")
        .join("share")
        .join("quasar")
        .join("last-session.log")
}

const MAX_SESSION_LOG_BYTES: usize = 64 * 1024;

fn make_session_logger(path: std::path::PathBuf) -> quasar_stream::session::LogFn {
    let started = Instant::now();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
    tokio::spawn(async move {
        let mut initialized = false;
        let mut written: usize = 0;
        while let Some(first) = rx.recv().await {
            let mut batch = String::with_capacity(first.len() + 1);
            batch.push_str(&first);
            batch.push('\n');
            while let Ok(more) = rx.try_recv() {
                if written + batch.len() + more.len() + 1 > MAX_SESSION_LOG_BYTES {
                    break;
                }
                batch.push_str(&more);
                batch.push('\n');
            }
            if written >= MAX_SESSION_LOG_BYTES {
                continue;
            }
            let remaining = MAX_SESSION_LOG_BYTES.saturating_sub(written);
            if batch.len() > remaining {
                let mut cut = remaining;
                while cut > 0 && !batch.is_char_boundary(cut) {
                    cut -= 1;
                }
                batch.truncate(cut);
            }
            if batch.is_empty() {
                continue;
            }
            let path_clone = path.clone();
            let truncate = !initialized;
            initialized = true;
            written += batch.len();
            let _ = tokio::task::spawn_blocking(move || {
                use std::io::Write;
                if let Some(parent) = path_clone.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let mut opts = std::fs::OpenOptions::new();
                opts.create(true).write(true);
                if truncate {
                    opts.truncate(true);
                } else {
                    opts.append(true);
                }
                if let Ok(mut f) = opts.open(&path_clone) {
                    let _ = f.write_all(batch.as_bytes());
                }
            })
            .await;
        }
    });
    Arc::new(move |msg: String| {
        log::info!("{msg}");
        let secs = started.elapsed().as_secs_f64();
        let _ = tx.try_send(format!("[+{secs:.1}s] {msg}"));
    })
}

#[allow(clippy::too_many_arguments)]
async fn connect_launched_session(
    result: Result<LaunchResult, ApiError>,
    app_id: u64,
    width: u32,
    height: u32,
    shared: &Arc<Mutex<Shared>>,
    ui_wake: &Arc<dyn Fn() + Send + Sync>,
    stream_handle: &mut Option<StreamHandle>,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    match result {
        Ok(launch) => {
            if *cancel_rx.borrow() {
                let mut g = shared.lock().unwrap();
                g.phase = Phase::Library;
                g.launch_stage = None;
                g.launch_queue = None;
                g.launching_game = None;
                g.launch_started_at = None;
                g.bg_pause.store(false, Ordering::Release);
                g.push_toast(ToastKind::Info, "Launch Cancelled", None);
                return;
            }
            {
                let mut g = shared.lock().unwrap();
                g.launch_queue = None;
                g.launch_stage = Some("Connecting to streaming gateway...".into());
            }
            ui_wake();

            let sf = {
                let g = shared.lock().unwrap();
                g.settings.clone().unwrap_or_default()
            };
            let cfg = StreamConfig {
                session_id: launch.session_id.clone(),
                session_query: launch.session_queries.first().cloned().unwrap_or_default(),
                preferred_gateway: launch.preferred_gateway.clone(),
                gateways: launch.gateways.clone(),
                home_url: quasar_api::auth::UPSTREAM_BASE_URL.to_string(),
                settings: sf.to_stream_settings(),
                window_width: width,
                window_height: height,
                auto_prevent_inactivity: sf.auto_prevent_inactivity,
                audio_output_device: sf.audio_output_device.clone(),
                audio_input_device: sf.audio_input_device.clone(),
                microphone_muted: sf.microphone_muted,
            };
            let log_fn = make_session_logger(session_log_path());

            let connect_res = tokio::select! {
                res = quasar_stream::session::connect_stream(cfg, log_fn) => Some(res),
                _ = wait_cancel(&mut cancel_rx) => None,
            };

            let handle = match connect_res {
                None => {
                    let mut g = shared.lock().unwrap();
                    g.phase = Phase::Library;
                    g.launch_stage = None;
                    g.launch_queue = None;
                    g.launching_game = None;
                    g.launch_started_at = None;
                    g.bg_pause.store(false, Ordering::Release);
                    g.push_toast(ToastKind::Info, "Launch Cancelled", None);
                    return;
                }
                Some(Ok(h)) => h,
                Some(Err(e)) => {
                    let mut g = shared.lock().unwrap();
                    g.phase = Phase::Library;
                    g.launch_stage = None;
                    g.launch_queue = None;
                    g.launching_game = None;
                    g.launch_started_at = None;
                    g.bg_pause.store(false, Ordering::Release);
                    g.push_toast(ToastKind::Error, "Stream Error", Some(e));
                    return;
                }
            };

            // WHY: hold launch splash until FrameSlot has the first decoded frame to avoid a black flash.
            {
                let mut g = shared.lock().unwrap();
                g.launch_stage = Some("Establishing WebRTC stream...".into());
            }
            ui_wake();

            let first_frame_notify = Arc::new(Notify::new());
            {
                let n = first_frame_notify.clone();
                handle.slot.set_notify(Arc::new(move || {
                    n.notify_one();
                }));
            }

            let wait_started = Instant::now();
            let mut connected_at: Option<Instant> = None;
            let mut last_stage_text = String::from("Establishing WebRTC stream...");
            let mut cancelled = false;
            let mut fatal_err: Option<(ToastKind, &'static str, String)> = None;

            loop {
                if handle.slot.decoded.load(Ordering::Acquire) > 0 {
                    break;
                }
                let snap = handle.stats.snapshot();
                if let Some(err) = snap.setup_error {
                    fatal_err = Some((ToastKind::Error, "WebRTC Setup Failed", err));
                    break;
                }
                if let Some(reason) = snap.end_reason {
                    fatal_err = Some((ToastKind::Info, "Session Ended", reason));
                    break;
                }
                let stage_text = if snap.pc_state.eq_ignore_ascii_case("Connected") {
                    if connected_at.is_none() {
                        connected_at = Some(Instant::now());
                    }
                    "Waiting for first video frame..."
                } else if snap.pc_state.eq_ignore_ascii_case("Connecting") {
                    "Negotiating encrypted stream..."
                } else {
                    "Establishing WebRTC stream..."
                };
                if stage_text != last_stage_text {
                    last_stage_text = stage_text.to_string();
                    shared.lock().unwrap().launch_stage = Some(last_stage_text.clone());
                    ui_wake();
                }

                if connected_at.map(|t| t.elapsed() >= Duration::from_secs(10)).unwrap_or(false)
                    || wait_started.elapsed() >= Duration::from_secs(20)
                {
                    break;
                }

                tokio::select! {
                    biased;
                    _ = first_frame_notify.notified() => {
                        if handle.slot.decoded.load(Ordering::Acquire) > 0 {
                            break;
                        }
                    }
                    _ = wait_cancel(&mut cancel_rx) => {
                        cancelled = true;
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                }
            }

            if cancelled {
                handle.detach().await;
                let mut g = shared.lock().unwrap();
                g.phase = Phase::Library;
                g.launch_stage = None;
                g.launch_queue = None;
                g.launching_game = None;
                g.launch_started_at = None;
                g.bg_pause.store(false, Ordering::Release);
                g.push_toast(ToastKind::Info, "Launch Cancelled", None);
                return;
            }
            if let Some((kind, title, detail)) = fatal_err {
                handle.detach().await;
                let mut g = shared.lock().unwrap();
                g.phase = Phase::Library;
                g.launch_stage = None;
                g.launch_queue = None;
                g.launching_game = None;
                g.launch_started_at = None;
                g.bg_pause.store(false, Ordering::Release);
                g.push_toast(kind, title, Some(detail));
                return;
            }

            *stream_handle = Some(handle);
            let mut g = shared.lock().unwrap();
            g.phase = Phase::Streaming;
            g.launch_stage = None;
            g.launch_queue = None;
            g.launching_game = None;
            g.launch_started_at = None;
            g.active_session = Some(ActiveSessionInfo {
                session_id: launch.session_id,
                app_id: Some(app_id),
                status: "LI".to_string(),
            });
        }
        Err(e) => {
            let mut g = shared.lock().unwrap();
            g.phase = Phase::Library;
            g.launch_stage = None;
            g.launch_queue = None;
            g.launching_game = None;
            g.launch_started_at = None;
            g.bg_pause.store(false, Ordering::Release);
            let detail = if e.message.is_empty() { e.to_string() } else { e.message };
            g.push_toast(ToastKind::Error, "Launch Failed", Some(detail));
        }
    }
}

async fn wait_cancel(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn publish_stream_parts(shared: &Arc<Mutex<Shared>>, handle: &mut Option<StreamHandle>) {
    let mut g = shared.lock().unwrap();
    if g.stream_parts.is_some() {
        return;
    }
    let Some(h) = handle.as_ref() else { return };
    g.stream_parts = Some(StreamParts {
        slot: h.slot.clone(),
        stats: h.stats.clone(),
        cursor: h.cursor.clone(),
        cursor_visible: h.cursor_visible.clone(),
        cursor_generation: h.cursor_generation.clone(),
        cursor_notify: h.cursor_notify.clone(),
        input: h.input.clone(),
        controller_ids: h.controller_ids.clone(),
    });
}

fn set_phase(shared: &Arc<Mutex<Shared>>, phase: Phase) {
    shared.lock().unwrap().phase = phase;
}

fn push_info(shared: &Arc<Mutex<Shared>>, title: impl Into<String>, detail: Option<String>) {
    shared.lock().unwrap().push_toast(ToastKind::Info, title, detail);
}

fn push_success(shared: &Arc<Mutex<Shared>>, title: impl Into<String>, detail: Option<String>) {
    shared.lock().unwrap().push_toast(ToastKind::Success, title, detail);
}

fn push_error(shared: &Arc<Mutex<Shared>>, title: impl Into<String>, detail: String) {
    shared
        .lock()
        .unwrap()
        .push_toast(ToastKind::Error, title, Some(detail));
}

fn apply_user_profile(g: &mut Shared, user: Option<&User>, subs: Option<&[Value]>) {
    if let Some(u) = user {
        g.user_email = u.email.clone();
        g.user_name = u.name.clone();
        g.user_avatar = u.avatar.clone();
        g.user_birthdate = u.formatted_birthdate();
        g.user_gender = u.formatted_gender();
        g.user_possibility = u.possibility;
        g.user_free_time = u.time_left.clone();
        g.user_is_premium = u.has_type_premium;
        if let Some(omr) = u.only_my_region {
            g.only_my_region = omr;
        }
        if let Some(pg) = u.preferred_playgrounds.first().copied() {
            g.preferred_playground_id = pg;
        }
    }
    if let Some(list) = subs {
        g.subscriptions_count = list.len();
        g.subscription = SubscriptionInfo::from_active_list(list);
    }
    g.user_can_play = g.user_possibility || g.subscriptions_count > 0 || g.subscription.is_some();
}

async fn finish_login(
    client: &BoosteroidClient,
    image_http: &reqwest::Client,
    shared: &Arc<Mutex<Shared>>,
    ui_wake: &Arc<dyn Fn() + Send + Sync>,
    mut session: AuthSession,
) -> AuthSession {
    let needs_profile = session.user.as_ref().is_none_or(|u| {
        u.avatar.is_none() && u.formatted_birthdate().is_none() && u.gender.is_none()
    });
    if needs_profile {
        if let Ok(user_val) = client.get_user(&mut session).await {
            if let Some(parsed) = User::from_value(&user_val) {
                session.user = Some(parsed);
            }
        }
    }
    let avatar_url_to_fetch = {
        let mut g = shared.lock().unwrap();
        g.qr_state = QrAuthState::Idle;
        apply_user_profile(&mut g, session.user.as_ref(), None);
        g.phase = Phase::Library;
        g.user_avatar.as_deref().map(avatar_fetch_url)
    };
    if let Some(av) = avatar_url_to_fetch {
        spawn_image_fetches_urls(image_http.clone(), shared.clone(), ui_wake.clone(), vec![av]);
    }
    ui_wake();

    let mut scratch = session.clone();
    load_installed(client, image_http, shared, ui_wake, &mut scratch).await;
    let _ = client.ensure_valid_token(&mut scratch).await;
    let mut s_lib = scratch.clone();
    let mut s_inst = scratch.clone();
    let mut s_sub = scratch.clone();
    let mut s_pg = scratch.clone();
    let mut s_act = scratch.clone();
    let mut s_plat = scratch.clone();
    let mut s_gen = scratch.clone();
    let mut s_ord = scratch.clone();
    let lib_q = vec![("collection".to_string(), COLLECTION_LIBRARY.to_string())];
    let inst_q = vec![("collection".to_string(), COLLECTION_INSTALL.to_string())];
    let (lib_res, inst_res, sub_res, pg_res, active_res, plat_res, gen_res, ord_res) = tokio::join!(
        client.get_catalog_page(&mut s_lib, &lib_q),
        client.get_catalog_page(&mut s_inst, &inst_q),
        client.get_active_subscriptions(&mut s_sub),
        client.get_playgrounds(&mut s_pg),
        client.check_active_session(&mut s_act),
        client.get_platforms(&mut s_plat),
        client.get_genres(&mut s_gen),
        client.get_order_by(&mut s_ord),
    );
    let mut platform_icon_urls = Vec::new();
    {
        let mut g = shared.lock().unwrap();
        g.active_session = active_res;
        if let Ok(plat_items) = plat_res {
            let p_map = parse_platform_map(&plat_items);
            let p_icons = parse_platform_icons(&plat_items);
            platform_icon_urls = p_icons
                .values()
                .filter(|u| is_raster_image_url(u))
                .cloned()
                .collect();
            if !p_map.is_empty() {
                g.platform_names = p_map;
            }
            if !p_icons.is_empty() {
                g.platform_icons = p_icons;
            }
            g.facets.platforms = parse_facets(plat_items, false);
        }
        if let Ok(gen_items) = gen_res {
            g.facets.genres = parse_facets(gen_items, false);
        }
        if let Ok(ord_items) = ord_res {
            g.facets.order_by = parse_facets(ord_items, true);
        }
    }
    if !platform_icon_urls.is_empty() {
        spawn_image_fetches_urls(image_http.clone(), shared.clone(), ui_wake.clone(), platform_icon_urls);
    }
    if let Ok(pg) = lib_res {
        let games: Vec<GameSummary> = pg.items.iter().filter_map(parse_game).collect();
        spawn_image_fetches(
            image_http.clone(),
            shared.clone(),
            ui_wake.clone(),
            &games[..games.len().min(20)],
        );
        let mut g = shared.lock().unwrap();
        g.library = GamePageState {
            games,
            current_page: pg.current_page,
            last_page: pg.last_page,
            total: pg.total,
            loading: false,
            loaded_once: true,
        };
    }
    if let Ok(pg) = inst_res {
        let games: Vec<GameSummary> = pg.items.iter().filter_map(parse_game).collect();
        spawn_image_fetches(
            image_http.clone(),
            shared.clone(),
            ui_wake.clone(),
            &games[..games.len().min(12)],
        );
        let mut g = shared.lock().unwrap();
        g.install_catalog = GamePageState {
            games,
            current_page: pg.current_page,
            last_page: pg.last_page,
            total: pg.total,
            loading: false,
            loaded_once: true,
        };
    }
    if let Ok(subs) = sub_res {
        let mut g = shared.lock().unwrap();
        apply_user_profile(&mut g, None, Some(&subs));
    }
    if let Ok(pgs) = pg_res {
        let entries: Vec<PlaygroundEntry> = pgs
            .into_iter()
            .map(|p| PlaygroundEntry {
                id: p.id,
                title: p.title,
                country_code: country_to_iso2(&p.country),
                country: p.country.clone(),
                region_group: classify_region(&p.country),
                available: p.active && p.up,
                ping_ms: None,
                jitter_ms: None,
                gateway_hosts: p.gateway_hosts,
                gateway_probes: Vec::new(),
                probing: false,
            })
            .collect();
        shared.lock().unwrap().playgrounds = entries;
        spawn_playground_pings(shared.clone(), ui_wake.clone());
    }
    ui_wake();
    scratch
}

fn spawn_playground_pings(shared: Arc<Mutex<Shared>>, ui_wake: Arc<dyn Fn() + Send + Sync>) {
    let (targets, bg_pause): (Vec<(u64, Vec<String>)>, Arc<AtomicBool>) = {
        let mut g = shared.lock().unwrap();
        if g.bg_pause.load(Ordering::Acquire) || g.pinging_playgrounds || g.playgrounds.is_empty() {
            return;
        }
        g.pinging_playgrounds = true;
        g.ping_progress = (0, g.playgrounds.len());
        for p in &mut g.playgrounds {
            p.probing = true;
        }
        let targets = g
            .playgrounds
            .iter()
            .map(|p| (p.id, p.gateway_hosts.iter().take(3).cloned().collect()))
            .collect();
        (targets, g.bg_pause.clone())
    };
    ui_wake();
    tokio::spawn(async move {
        let sem = Arc::new(tokio::sync::Semaphore::new(6));
        let mut tasks = Vec::with_capacity(targets.len());
        for (id, hosts) in targets {
            let sem = sem.clone();
            let shared = shared.clone();
            let ui_wake = ui_wake.clone();
            let bg_pause = bg_pause.clone();
            tasks.push(tokio::spawn(async move {
                let Ok(_permit) = sem.acquire().await else {
                    return;
                };
                if bg_pause.load(Ordering::Acquire) {
                    return;
                }
                let mut probes: Vec<GatewayProbe> = Vec::with_capacity(hosts.len());
                let mut fastest_host: Option<(String, f64)> = None;
                for h in hosts {
                    if bg_pause.load(Ordering::Acquire) {
                        return;
                    }
                    let rtt_ms = quasar_stream::gateway::probe_gateway_rtt(&h, Duration::from_millis(950))
                        .await
                        .map(|d| d.as_secs_f64() * 1000.0);
                    if let Some(ms) = rtt_ms {
                        let replace = fastest_host.as_ref().map(|(_, best)| ms < *best).unwrap_or(true);
                        if replace {
                            fastest_host = Some((h.clone(), ms));
                        }
                    }
                    probes.push(GatewayProbe { host: h, rtt_ms });
                }

                let mut samples: Vec<f64> = Vec::with_capacity(3);
                if let Some((best_host, first_ms)) = fastest_host {
                    samples.push(first_ms);
                    for _ in 0..2 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        if bg_pause.load(Ordering::Acquire) {
                            return;
                        }
                        if let Some(rtt) =
                            quasar_stream::gateway::probe_gateway_rtt(&best_host, Duration::from_millis(950)).await
                        {
                            samples.push(rtt.as_secs_f64() * 1000.0);
                        }
                    }
                }

                let best = samples.iter().copied().reduce(f64::min);
                let jitter = if samples.len() >= 2 {
                    let diffs: f64 = samples.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
                    Some(diffs / (samples.len() - 1) as f64)
                } else if samples.len() == 1 {
                    Some(0.0)
                } else {
                    None
                };

                {
                    let mut g = shared.lock().unwrap();
                    if let Some(p) = g.playgrounds.iter_mut().find(|p| p.id == id) {
                        p.ping_ms = best;
                        p.jitter_ms = jitter;
                        p.gateway_probes = probes;
                        p.probing = false;
                    }
                    g.ping_progress.0 = g.ping_progress.0.saturating_add(1);
                    g.playgrounds.sort_by(|a, b| match (a.ping_ms, b.ping_ms) {
                        (Some(pa), Some(pb)) => pa
                            .partial_cmp(&pb)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| a.title.cmp(&b.title)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => a.title.cmp(&b.title),
                    });
                }
                ui_wake();
            }));
        }
        for t in tasks {
            let _ = t.await;
        }
        {
            let mut g = shared.lock().unwrap();
            for p in &mut g.playgrounds {
                p.probing = false;
            }
            g.pinging_playgrounds = false;
        }
        ui_wake();
    });
}

async fn load_installed(
    client: &BoosteroidClient,
    image_http: &reqwest::Client,
    shared: &Arc<Mutex<Shared>>,
    ui_wake: &Arc<dyn Fn() + Send + Sync>,
    session: &mut AuthSession,
) {
    match client.get_installed(session, &[]).await {
        Ok(items) => {
            let games: Vec<GameSummary> = items.iter().filter_map(parse_game).collect();
            spawn_image_fetches(
                image_http.clone(),
                shared.clone(),
                ui_wake.clone(),
                &games[..games.len().min(48)],
            );
            let mut g = shared.lock().unwrap();
            g.installed = games;
            g.installed_loaded = true;
        }
        Err(e) => {
            shared.lock().unwrap().installed_loaded = true;
            push_error(shared, "My Games Load Failed", e.to_string());
        }
    }
    ui_wake();
}

fn spawn_image_fetches(
    client: reqwest::Client,
    shared: Arc<Mutex<Shared>>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
    games: &[GameSummary],
) {
    let urls: Vec<String> = {
        let mut g = shared.lock().unwrap();
        if g.bg_pause.load(Ordering::Acquire) {
            return;
        }
        let mut out = Vec::new();
        for gm in games {
            if let Some(u) = &gm.image_url {
                if !g.images.contains_key(u) && g.queued_images.insert(u.clone()) {
                    out.push(u.clone());
                }
            }
        }
        out
    };
    spawn_image_fetches_urls(client, shared, ui_wake, urls);
}

fn spawn_image_fetches_urls(
    client: reqwest::Client,
    shared: Arc<Mutex<Shared>>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
    urls: Vec<String>,
) {
    if urls.is_empty() {
        return;
    }
    let (filtered, bg_pause): (Vec<String>, Arc<AtomicBool>) = {
        let mut g = shared.lock().unwrap();
        if g.bg_pause.load(Ordering::Acquire) {
            for u in &urls {
                g.queued_images.remove(u);
            }
            return;
        }
        let out = urls
            .into_iter()
            .filter(|u| {
                if g.images.contains_key(u) {
                    false
                } else {
                    g.queued_images.insert(u.clone());
                    true
                }
            })
            .collect();
        (out, g.bg_pause.clone())
    };
    if filtered.is_empty() {
        return;
    }
    tokio::spawn(async move {
        futures_util::stream::iter(filtered)
            .for_each_concurrent(8, |url| {
                let client = client.clone();
                let shared = shared.clone();
                let ui_wake = ui_wake.clone();
                let bg_pause = bg_pause.clone();
                async move {
                    if bg_pause.load(Ordering::Acquire) {
                        shared.lock().unwrap().queued_images.remove(&url);
                        return;
                    }
                    if shared.lock().unwrap().images.contains_key(&url) {
                        return;
                    }
                    let mut fetched: Option<Vec<u8>> = None;
                    if let Ok(resp) = client.get(&url).send().await {
                        if resp.status().is_success() {
                            if let Ok(bytes) = resp.bytes().await {
                                if !bytes.is_empty() && bytes.len() < 8_000_000 {
                                    fetched = Some(bytes.to_vec());
                                }
                            }
                        }
                    }
                    if fetched.is_none() && url.contains('?') {
                        let bare = url.split('?').next().unwrap_or(&url);
                        if let Ok(resp) = client.get(bare).send().await {
                            if resp.status().is_success() {
                                if let Ok(bytes) = resp.bytes().await {
                                    if !bytes.is_empty() && bytes.len() < 8_000_000 {
                                        fetched = Some(bytes.to_vec());
                                    }
                                }
                            }
                        }
                    }
                    if let Some(bytes) = fetched {
                        shared.lock().unwrap().images.insert(url, bytes);
                        ui_wake();
                    }
                }
            })
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_roundtrip_all_presets() {
        for opt in quasar_protocol::stream_options::RESOLUTION_OPTIONS {
            let encoded = format!("{:?}", opt.value);
            assert_eq!(parse_resolution(&encoded), opt.value);
        }
        assert_eq!(parse_resolution("UnknownValue"), ResolutionPreset::Auto);
    }

    #[test]
    fn region_classification_and_iso2_handle_full_country_names() {
        assert_eq!(country_to_iso2("United States"), "US");
        assert_eq!(country_to_iso2("Germany"), "DE");
        assert_eq!(country_to_iso2("Czechia"), "CZ");
        assert_eq!(country_to_iso2("Bulgaria"), "BG");
        assert_eq!(country_to_iso2("Brazil"), "BR");
        assert_eq!(country_to_iso2("de"), "DE");

        assert_eq!(classify_region("de"), "Europe");
        assert_eq!(classify_region("GB"), "Europe");
        assert_eq!(classify_region("Germany"), "Europe");
        assert_eq!(classify_region("Bulgaria"), "Europe");
        assert_eq!(classify_region("United States"), "North America");
        assert_eq!(classify_region("us"), "North America");
        assert_eq!(classify_region("Brazil"), "South America");
        assert_eq!(classify_region("br"), "South America");
        assert_eq!(classify_region("jp"), "Other");
    }

    #[test]
    fn game_name_drops_trailing_platform_tag() {
        assert_eq!(strip_platform_suffix("Cyberpunk 2077 (Steam)", None), "Cyberpunk 2077");
        assert_eq!(strip_platform_suffix("Fortnite [Epic Games]", None), "Fortnite");
        assert_eq!(strip_platform_suffix("Diablo IV (Battle.net) (Steam)", None), "Diablo IV");
        assert_eq!(strip_platform_suffix("Halo - (Xbox)", None), "Halo");
        assert_eq!(strip_platform_suffix("Some Game (Custom Store)", Some("Custom Store")), "Some Game");
        assert_eq!(strip_platform_suffix("Doom (1993)", None), "Doom (1993)");
        assert_eq!(strip_platform_suffix("Foo (Remastered)", Some("Steam")), "Foo (Remastered)");
        assert_eq!(strip_platform_suffix("(Steam)", None), "(Steam)");
        let gm = parse_game(&serde_json::json!({"id": 7, "name": "Witcher 3 (GOG)", "platform": [3]})).unwrap();
        assert_eq!(gm.name, "Witcher 3");
    }

    #[test]
    fn game_summary_parses_platform_genres_and_controller() {
        let free_game = parse_game(&serde_json::json!({
            "id": 101,
            "name": "Apex Legends",
            "monetizeType": "free",
            "controller": true,
            "platform": [1],
            "genre": [8, 19],
            "bannerImage": "https://cdn.boosteroid.com/media/boostore/abc.jpg",
            "icon": "https://cdn.boosteroid.com/media/boostore/icon.jpg?width=200&height=200"
        }))
        .expect("free game");
        assert!(free_game.is_free);
        assert!(free_game.controller);
        assert_eq!(free_game.platform_id, Some(1));
        assert_eq!(free_game.genre_ids, vec![8, 19]);
        assert!(free_game
            .image_url
            .as_deref()
            .unwrap()
            .contains("icon.jpg?width=512&height=512"));

        let paid_game = parse_game(&serde_json::json!({
            "id": 202,
            "name": "Cyberpunk 2077",
            "monetizeType": "paid",
            "controller": false,
            "platform": [{"id": 2, "name": "Epic Games"}]
        }))
        .expect("paid game");
        assert!(!paid_game.is_free);
        assert!(!paid_game.controller);
        assert_eq!(paid_game.platform_id, Some(2));
        assert_eq!(paid_game.platform_name.as_deref(), Some("Epic Games"));

        let map = parse_platform_map(&[
            serde_json::json!({"id": 1, "name": "Steam", "icon": "https://cdn.boosteroid.com/steam.png"}),
            serde_json::json!({"id": 2, "name": "Epic Games", "icon": "https://cdn.boosteroid.com/epic.svg"}),
        ]);
        let icons = parse_platform_icons(&[
            serde_json::json!({"id": 1, "name": "Steam", "icon": "https://cdn.boosteroid.com/steam.png"}),
            serde_json::json!({"id": 2, "name": "Epic Games", "icon": "https://cdn.boosteroid.com/epic.svg"}),
        ]);
        assert_eq!(resolve_platform_label(&free_game, &map), Some("Steam"));
        assert_eq!(resolve_platform_label(&paid_game, &map), Some("Epic Games"));
        assert!(is_raster_image_url(icons.get(&1).unwrap()));
        assert!(!is_raster_image_url(icons.get(&2).unwrap()));
        assert_eq!(
            avatar_fetch_url("https://cdn.boosteroid.com/avatar.jpg?crop=120,120,10,20"),
            "https://cdn.boosteroid.com/avatar.jpg"
        );
        assert_eq!(
            avatar_fetch_url("https://cdn.boosteroid.com/avatar.jpg?token=abc#frag"),
            "https://cdn.boosteroid.com/avatar.jpg?token=abc"
        );
        assert_eq!(
            parse_avatar_crop("https://cdn.boosteroid.com/avatar.jpg?crop=120.4,120.6,10.2,20.8"),
            Some((120, 121, 10, 21))
        );

        let order_facets = parse_facets(
            vec![
                serde_json::json!("popularity"),
                serde_json::json!("new"),
                serde_json::json!("az"),
                serde_json::json!("za"),
            ],
            true,
        );
        assert_eq!(order_facets[0], ("popularity".into(), "Popularity".into()));
        assert_eq!(order_facets[1], ("new".into(), "Newest".into()));
        assert_eq!(order_facets[2], ("az".into(), "A -> Z".into()));
    }

    #[test]
    fn settings_json_backward_compatible_and_normalizes_custom_bitrate() {
        let legacy = serde_json::json!({
            "max_bitrate_mbps": 60,
            "max_framerate": 120,
            "resolution": "W1600",
            "encoding": "Hevc",
            "quality": "Auto",
            "fsr_enabled": false,
            "filler_enabled": false,
            "microphone_enabled": true,
            "fullscreen": true,
            "mouse_sense": 1.0,
            "brightness": 0.0,
            "contrast": 1.0,
            "saturation": 1.0
        });
        let parsed: SettingsJson = serde_json::from_value(legacy).expect("legacy settings");
        let sf = SettingsFile::from_json(&parsed);
        assert_eq!(sf.max_bitrate_mbps, 60);
        assert_eq!(sf.quality, QualityPreset::Custom);
        assert_eq!(sf.audio_output_device, None);
        assert_eq!(sf.audio_input_device, None);
        assert!(!sf.microphone_muted);
        assert!(sf.hud_metrics.ping);
        assert!(sf.hud_metrics.decoded_fps);
        assert_eq!(sf.keybinds.session_overlay.key, "Escape");
        assert!(sf.keybinds.session_overlay.ctrl);
    }

    #[test]
    fn keybind_matching_is_exact_and_fast() {
        let kb = Keybind::from_winit(KeyCode::Escape, ModifiersState::CONTROL).expect("ctrl+esc");
        assert_eq!(kb.display_label(), "Ctrl + Esc");
        let compiled = kb.compile();
        assert!(compiled.matches(KeyCode::Escape, ModifiersState::CONTROL));
        assert!(!compiled.matches(KeyCode::Escape, ModifiersState::empty()));
        assert!(!compiled.matches(KeyCode::Escape, ModifiersState::CONTROL | ModifiersState::SHIFT));
    }

    #[test]
    fn settings_lenient_loader_preserves_valid_fields_across_schema_changes() {
        let partial = r#"{"max_bitrate_mbps": 75, "vsync": true, "auto_disable_awdl": true, "unknown_future_field": [1,2,3]}"#;
        let sf = SettingsFile::parse_lenient(partial).expect("partial settings");
        assert_eq!(sf.max_bitrate_mbps, 75);
        assert!(sf.vsync);
        assert!(sf.auto_disable_awdl);
        assert!(sf.fullscreen);
        assert_eq!(sf.max_framerate, 120);

        let corrupted_one_field = r#"{"max_bitrate_mbps": 55, "max_framerate": "bad-type", "resolution": "W1600", "vsync": true}"#;
        let sf2 = SettingsFile::parse_lenient(corrupted_one_field).expect("recovered settings");
        assert_eq!(sf2.max_bitrate_mbps, 55);
        assert_eq!(sf2.resolution, ResolutionPreset::W1600);
        assert!(sf2.vsync);
        assert_eq!(sf2.max_framerate, 120);
    }

    #[test]
    fn hud_metrics_lenient_recovery_preserves_hidden_flags() {
        let partial_hud = r#"{
            "show_hud": true,
            "hud_metrics": {
                "resolution": false,
                "codec": false,
                "bitrate": true,
                "ping": "corrupt-future-type",
                "dropped": false
            }
        }"#;
        let sf = SettingsFile::parse_lenient(partial_hud).expect("hud lenient recovery");
        assert!(sf.show_hud);
        assert!(!sf.hud_metrics.resolution);
        assert!(!sf.hud_metrics.codec);
        assert!(sf.hud_metrics.bitrate);
        assert!(sf.hud_metrics.ping);
        assert!(!sf.hud_metrics.dropped);
        assert!(sf.hud_metrics.decoded_fps);
        assert!(sf.hud_metrics.present_ms);
    }

    #[test]
    fn settings_concurrent_saves_never_corrupt_hud_metrics() {
        let dir = std::env::temp_dir().join(format!("quasar-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");

        let handles: Vec<_> = (0..12)
            .map(|i| {
                let p = path.clone();
                std::thread::spawn(move || {
                    for j in 0..8 {
                        let sf = SettingsFile {
                            max_bitrate_mbps: 25 + ((i + j) % 40) as u32,
                            hud_metrics: HudMetrics {
                                resolution: (i % 2) == 0,
                                codec: false,
                                dropped: false,
                                ..HudMetrics::default()
                            },
                            ..SettingsFile::default()
                        };
                        sf.save_to_path(&p);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let main_txt = std::fs::read_to_string(&path).expect("settings.json readable");
        let bak_txt = std::fs::read_to_string(path.with_extension("json.bak")).expect("settings.json.bak readable");
        let loaded = SettingsFile::parse_lenient(&main_txt).expect("valid settings.json");
        let loaded_bak = SettingsFile::parse_lenient(&bak_txt).expect("valid settings.json.bak");
        assert!(!loaded.hud_metrics.codec);
        assert!(!loaded.hud_metrics.dropped);
        assert_eq!(loaded.hud_metrics, loaded_bak.hud_metrics);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_logger_persists_lines_off_hot_path_and_truncates_per_session() {
        let dir = std::env::temp_dir().join(format!("quasar-session-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("last-session.log");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let log1 = make_session_logger(path.clone());
            log1("[stream] old-session-line".to_string());
            drop(log1);
            tokio::time::sleep(Duration::from_millis(80)).await;

            let log2 = make_session_logger(path.clone());
            log2("[audio] negotiated opus_pt=111 red_pt=63".to_string());
            log2("[audio-loop] ended after 500 packets".to_string());
            drop(log2);
            tokio::time::sleep(Duration::from_millis(80)).await;
        });

        let txt = std::fs::read_to_string(&path).expect("last-session.log written");
        assert!(!txt.contains("old-session-line"), "new session should truncate prior log");
        assert!(txt.contains("[audio] negotiated opus_pt=111 red_pt=63"));
        assert!(txt.contains("[audio-loop] ended after 500 packets"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
