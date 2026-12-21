mod awdl;
mod input;
mod live_probe;
mod platform_icons;
mod state;
mod theme;
mod ui;
mod updater;
mod widgets;

use quasar_media::audio::AudioDeviceInfo;
use quasar_media::metal_renderer::{ColorAdjust, ImmediatePresenter, MetalRenderer, VsyncPresenter};
use quasar_media::vt_decoder::FrameSlot;
use quasar_protocol::input::{cursor_missed, keyboard_connected, mouse_connected};
use quasar_protocol::stream_options::{
    clamp_bitrate_mbps, QualityPreset, MAX_STREAM_BITRATE_MBPS, MIN_STREAM_BITRATE_MBPS,
};
use state::{
    CmdSender, Command, CompiledKeybinds, HudMetrics, Keybind, KeybindAction, Keybinds, Phase, SettingsFile, Shared,
    ToastKind,
};
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

const OVERLAY_QUALITY_PRESETS: [(QualityPreset, &str, u32); 4] = [
    (QualityPreset::Auto, "Auto", 45),
    (QualityPreset::DataSaver, "Data Saver", 15),
    (QualityPreset::Balanced, "Balanced", 45),
    (QualityPreset::High, "Ultra", 80),
];
const MAX_AUDIO_DROPDOWN_ITEMS: usize = 9;
const CUSTOM_CURSOR_CACHE_CAPACITY: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CustomCursorKey {
    name: String,
    content_hash: u64,
}

impl CustomCursorKey {
    fn from_cursor_image(name: &str, img: &quasar_protocol::cursor::CursorImage) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match &img.data {
            quasar_protocol::cursor::CursorImageData::Rgba { width, height, pixels } => {
                0u8.hash(&mut hasher);
                width.hash(&mut hasher);
                height.hash(&mut hasher);
                img.hotspot_x.min(width.saturating_sub(1)).hash(&mut hasher);
                img.hotspot_y.min(height.saturating_sub(1)).hash(&mut hasher);
                pixels.hash(&mut hasher);
            }
            quasar_protocol::cursor::CursorImageData::Png(bytes) => {
                1u8.hash(&mut hasher);
                img.width.hash(&mut hasher);
                img.height.hash(&mut hasher);
                img.hotspot_x.hash(&mut hasher);
                img.hotspot_y.hash(&mut hasher);
                bytes.hash(&mut hasher);
            }
        }
        Self {
            name: name.to_string(),
            content_hash: hasher.finish(),
        }
    }
}

struct CustomCursorCache<T> {
    capacity: usize,
    entries: HashMap<CustomCursorKey, T>,
    order: VecDeque<CustomCursorKey>,
}

impl<T: Clone> CustomCursorCache<T> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CustomCursorKey) -> Option<T> {
        let value = self.entries.get(key)?.clone();
        self.touch(key);
        Some(value)
    }

    fn insert(&mut self, key: CustomCursorKey, value: T) {
        if self.entries.contains_key(&key) {
            self.entries.insert(key.clone(), value);
            self.touch(&key);
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn touch(&mut self, key: &CustomCursorKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn build_custom_cursor_source(
    img: &quasar_protocol::cursor::CursorImage,
) -> Option<winit::window::CustomCursorSource> {
    let (w, h, pixels) = match &img.data {
        quasar_protocol::cursor::CursorImageData::Rgba { width, height, pixels } => {
            (*width, *height, pixels.clone())
        }
        quasar_protocol::cursor::CursorImageData::Png(bytes) => {
            let decoded = image::load_from_memory(bytes).ok()?.to_rgba8();
            (decoded.width(), decoded.height(), decoded.into_raw())
        }
    };
    if w == 0 || h == 0 || w > u16::MAX as u32 || h > u16::MAX as u32 {
        return None;
    }
    let hx = img.hotspot_x.min(w.saturating_sub(1)) as u16;
    let hy = img.hotspot_y.min(h.saturating_sub(1)) as u16;
    winit::window::CustomCursor::from_rgba(pixels, w as u16, h as u16, hx, hy).ok()
}

fn format_elapsed_duration(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(target_os = "macos")]
fn copy_to_clipboard(text: &str) {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let ns = NSString::from_str(text);
    let _ = pb.setString_forType(&ns, unsafe { NSPasteboardTypeString });
}

#[cfg(not(target_os = "macos"))]
fn copy_to_clipboard(_text: &str) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopMode {
    Detach,
    Terminate,
    RemoteEnded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudMetricKind {
    Resolution,
    Codec,
    Bitrate,
    DecodedFps,
    ReceivedFps,
    PacketLoss,
    Ping,
    InputRtt,
    PresentMs,
    Dropped,
}

impl HudMetricKind {
    const ALL: [HudMetricKind; 10] = [
        HudMetricKind::Resolution,
        HudMetricKind::Codec,
        HudMetricKind::Bitrate,
        HudMetricKind::DecodedFps,
        HudMetricKind::ReceivedFps,
        HudMetricKind::PacketLoss,
        HudMetricKind::Ping,
        HudMetricKind::InputRtt,
        HudMetricKind::PresentMs,
        HudMetricKind::Dropped,
    ];

    fn index(self) -> usize {
        match self {
            HudMetricKind::Resolution => 0,
            HudMetricKind::Codec => 1,
            HudMetricKind::Bitrate => 2,
            HudMetricKind::DecodedFps => 3,
            HudMetricKind::ReceivedFps => 4,
            HudMetricKind::PacketLoss => 5,
            HudMetricKind::Ping => 6,
            HudMetricKind::InputRtt => 7,
            HudMetricKind::PresentMs => 8,
            HudMetricKind::Dropped => 9,
        }
    }

    fn label(self) -> &'static str {
        match self {
            HudMetricKind::Resolution => "Res",
            HudMetricKind::Codec => "Codec",
            HudMetricKind::Bitrate => "Bitrate",
            HudMetricKind::DecodedFps => "Dec FPS",
            HudMetricKind::ReceivedFps => "Recv FPS",
            HudMetricKind::PacketLoss => "Loss",
            HudMetricKind::Ping => "Ping",
            HudMetricKind::InputRtt => "Input",
            HudMetricKind::PresentMs => "Render",
            HudMetricKind::Dropped => "Dropped",
        }
    }

    fn get(self, m: &HudMetrics) -> bool {
        match self {
            HudMetricKind::Resolution => m.resolution,
            HudMetricKind::Codec => m.codec,
            HudMetricKind::Bitrate => m.bitrate,
            HudMetricKind::DecodedFps => m.decoded_fps,
            HudMetricKind::ReceivedFps => m.received_fps,
            HudMetricKind::PacketLoss => m.packet_loss,
            HudMetricKind::Ping => m.ping,
            HudMetricKind::InputRtt => m.input_rtt,
            HudMetricKind::PresentMs => m.present_ms,
            HudMetricKind::Dropped => m.dropped,
        }
    }

    fn toggle(self, m: &mut HudMetrics) -> bool {
        let slot = match self {
            HudMetricKind::Resolution => &mut m.resolution,
            HudMetricKind::Codec => &mut m.codec,
            HudMetricKind::Bitrate => &mut m.bitrate,
            HudMetricKind::DecodedFps => &mut m.decoded_fps,
            HudMetricKind::ReceivedFps => &mut m.received_fps,
            HudMetricKind::PacketLoss => &mut m.packet_loss,
            HudMetricKind::Ping => &mut m.ping,
            HudMetricKind::InputRtt => &mut m.input_rtt,
            HudMetricKind::PresentMs => &mut m.present_ms,
            HudMetricKind::Dropped => &mut m.dropped,
        };
        *slot = !*slot;
        *slot
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioDropdownKind {
    Output,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct OverlayLayoutState {
    hud_expanded: bool,
    keybinds_expanded: bool,
    audio_dropdown: Option<AudioDropdownKind>,
    dropdown_item_count: usize,
    confirm_end: bool,
    session_label_w: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOverlayAction {
    Resume,
    Detach,
    RequestEndSession,
    ConfirmEndSession,
    CancelEndSession,
    ToggleHud,
    ToggleHudElementsPanel,
    ToggleAutoAntiIdle,
    ToggleMicEnabled,
    ToggleMicMute,
    ToggleAudioDropdown(AudioDropdownKind),
    SelectAudioDevice(AudioDropdownKind, usize),
    RefreshAudioDevices,
    ToggleHudMetric(HudMetricKind),
    ToggleKeybindsPanel,
    StartCaptureKeybind(KeybindAction),
    ResetKeybind(KeybindAction),
    ResetAllKeybinds,
    BitrateDec,
    BitrateInc,
    BitratePreset(usize),
    BitrateTrack,
    CopySessionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InactivityOverlayAction {
    ImHere,
    EndSession,
}

#[derive(Debug, Clone, Copy, Default)]
struct LogicalRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl LogicalRect {
    fn contains(self, px: f64, py: f64) -> bool {
        self.w > 0.0 && self.h > 0.0 && px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

struct OverlayLayout {
    state: OverlayLayoutState,
    session_card: LogicalRect,
    bitrate_panel: LogicalRect,
    bitrate_dec: LogicalRect,
    bitrate_track: LogicalRect,
    bitrate_inc: LogicalRect,
    bitrate_presets: [(usize, LogicalRect); 4],
    controls_panel: LogicalRect,
    hud_edit_btn: LogicalRect,
    hud_toggle_btn: LogicalRect,
    idle_toggle_btn: LogicalRect,
    hud_metrics_panel: LogicalRect,
    hud_metric_buttons: [(HudMetricKind, LogicalRect); 10],
    audio_panel: LogicalRect,
    audio_refresh_btn: LogicalRect,
    audio_output_btn: LogicalRect,
    audio_input_btn: LogicalRect,
    mic_enable_btn: LogicalRect,
    mic_mute_btn: LogicalRect,
    audio_dropdown_panel: LogicalRect,
    audio_dropdown_items: [LogicalRect; MAX_AUDIO_DROPDOWN_ITEMS],
    keybinds_panel: LogicalRect,
    keybinds_toggle_btn: LogicalRect,
    keybinds_reset_all_btn: LogicalRect,
    keybind_capture_btns: [(KeybindAction, LogicalRect); 4],
    keybind_reset_btns: [(KeybindAction, LogicalRect); 4],
    action_buttons: [(SessionOverlayAction, LogicalRect); 3],
    bottom_divider_y: f64,
    bottom_stats_rect: LogicalRect,
    bottom_session_rect: LogicalRect,
    copy_session_btn: LogicalRect,
    confirm_card: LogicalRect,
    confirm_cancel_btn: LogicalRect,
    confirm_end_btn: LogicalRect,
    inactivity_card: LogicalRect,
    inactivity_buttons: [(InactivityOverlayAction, LogicalRect); 2],
}

impl OverlayLayout {
    fn compute(win_w: f64, win_h: f64, state: OverlayLayoutState) -> Self {
        let sw = 448.0;
        let pad = 20.0;
        let inner_w = sw - pad * 2.0;

        let bp_h = 108.0;
        let ctrl_h = 78.0;
        let hp_h = if state.hud_expanded { 86.0 } else { 0.0 };
        let audio_h = 106.0;
        let kb_h = if state.keybinds_expanded { 166.0 } else { 40.0 };
        let resume_h = 36.0;
        let sec_h = 34.0;
        let bottom_h = 48.0;

        let mut content_h = 50.0 + bp_h + 10.0 + ctrl_h;
        if state.hud_expanded {
            content_h += 10.0 + hp_h;
        }
        content_h += 10.0 + audio_h + 10.0 + kb_h + 12.0 + resume_h + 8.0 + sec_h + 12.0 + bottom_h + 14.0;

        let sh = content_h;
        let sx = ((win_w - sw) * 0.5).max(16.0);
        let sy = ((win_h - sh) * 0.5).max(12.0);
        let x_in = sx + pad;

        let mut cursor_y = sy + 50.0;
        let bitrate_panel = LogicalRect { x: x_in, y: cursor_y, w: inner_w, h: bp_h };
        let step_w = 30.0;
        let step_h = 26.0;
        let track_y = cursor_y + 36.0;
        let bitrate_dec = LogicalRect { x: x_in + 12.0, y: track_y, w: step_w, h: step_h };
        let bitrate_inc = LogicalRect {
            x: x_in + inner_w - 12.0 - step_w,
            y: track_y,
            w: step_w,
            h: step_h,
        };
        let track_x = bitrate_dec.x + step_w + 10.0;
        let track_w = (bitrate_inc.x - 10.0 - track_x).max(80.0);
        let bitrate_track = LogicalRect { x: track_x, y: track_y, w: track_w, h: step_h };

        let preset_y = cursor_y + 72.0;
        let preset_h = 26.0;
        let preset_gap = 6.0;
        let preset_w = (inner_w - 24.0 - preset_gap * 3.0) / 4.0;
        let bitrate_presets = std::array::from_fn(|i| {
            (
                i,
                LogicalRect {
                    x: x_in + 12.0 + (preset_w + preset_gap) * i as f64,
                    y: preset_y,
                    w: preset_w,
                    h: preset_h,
                },
            )
        });
        cursor_y += bp_h + 10.0;

        let controls_panel = LogicalRect { x: x_in, y: cursor_y, w: inner_w, h: ctrl_h };
        let pill_w = 66.0;
        let pill_h = 24.0;
        let edit_w = 26.0;
        let hud_toggle_btn = LogicalRect {
            x: x_in + inner_w - 12.0 - pill_w,
            y: cursor_y + 7.5,
            w: pill_w,
            h: pill_h,
        };
        let hud_edit_btn = LogicalRect {
            x: hud_toggle_btn.x - 8.0 - edit_w,
            y: cursor_y + 7.5,
            w: edit_w,
            h: pill_h,
        };
        let idle_toggle_btn = LogicalRect {
            x: x_in + inner_w - 12.0 - pill_w,
            y: cursor_y + 46.5,
            w: pill_w,
            h: pill_h,
        };
        cursor_y += ctrl_h;

        let (hud_metrics_panel, hud_metric_buttons) = if state.hud_expanded {
            cursor_y += 10.0;
            let hp = LogicalRect { x: x_in, y: cursor_y, w: inner_w, h: hp_h };
            let hm_pad = 10.0;
            let hm_gap_x = 5.0;
            let hm_gap_y = 5.0;
            let hm_h = 24.0;
            let hm_w = (inner_w - hm_pad * 2.0 - hm_gap_x * 4.0) / 5.0;
            let btns = std::array::from_fn(|i| {
                let row = i / 5;
                let col = i % 5;
                let kind = HudMetricKind::ALL[i];
                (
                    kind,
                    LogicalRect {
                        x: x_in + hm_pad + (hm_w + hm_gap_x) * col as f64,
                        y: cursor_y + 27.0 + (hm_h + hm_gap_y) * row as f64,
                        w: hm_w,
                        h: hm_h,
                    },
                )
            });
            cursor_y += hp_h;
            (hp, btns)
        } else {
            let btns = std::array::from_fn(|i| (HudMetricKind::ALL[i], LogicalRect::default()));
            (LogicalRect::default(), btns)
        };

        cursor_y += 10.0;
        let audio_panel = LogicalRect { x: x_in, y: cursor_y, w: inner_w, h: audio_h };
        let audio_refresh_btn = LogicalRect {
            x: x_in + inner_w - 12.0 - 24.0,
            y: cursor_y + 6.0,
            w: 24.0,
            h: 22.0,
        };
        let dev_gap = 8.0;
        let dev_w = (inner_w - 24.0 - dev_gap) * 0.5;
        let dev_y = cursor_y + 34.0;
        let audio_output_btn = LogicalRect { x: x_in + 12.0, y: dev_y, w: dev_w, h: 28.0 };
        let audio_input_btn = LogicalRect {
            x: x_in + 12.0 + dev_w + dev_gap,
            y: dev_y,
            w: dev_w,
            h: 28.0,
        };
        let mic_row_cy = cursor_y + 84.0;
        let mute_w = 64.0;
        let mute_h = 24.0;
        let mic_sw_w = 36.0;
        let mic_sw_h = 20.0;
        let mic_mute_btn = LogicalRect {
            x: x_in + inner_w - 12.0 - mute_w,
            y: mic_row_cy - mute_h * 0.5,
            w: mute_w,
            h: mute_h,
        };
        let mic_enable_btn = LogicalRect {
            x: mic_mute_btn.x - 10.0 - mic_sw_w,
            y: mic_row_cy - mic_sw_h * 0.5,
            w: mic_sw_w,
            h: mic_sw_h,
        };
        cursor_y += audio_h;

        let mut audio_dropdown_panel = LogicalRect::default();
        let mut audio_dropdown_items = [LogicalRect::default(); MAX_AUDIO_DROPDOWN_ITEMS];
        if let Some(kind) = state.audio_dropdown {
            let count = state.dropdown_item_count.clamp(1, MAX_AUDIO_DROPDOWN_ITEMS);
            let anchor = match kind {
                AudioDropdownKind::Output => audio_output_btn,
                AudioDropdownKind::Input => audio_input_btn,
            };
            let item_h = 28.0;
            let item_gap = 4.0;
            let dd_pad = 6.0;
            let dd_w = anchor.w.max(224.0);
            let dd_h = dd_pad * 2.0 + item_h * count as f64 + item_gap * count.saturating_sub(1) as f64;
            let dd_x = anchor.x.min(sx + sw - pad - dd_w).max(x_in);
            let dd_y = (anchor.y + anchor.h + 5.0).min((win_h - dd_h - 12.0).max(12.0));
            audio_dropdown_panel = LogicalRect { x: dd_x, y: dd_y, w: dd_w, h: dd_h };
            for (i, slot) in audio_dropdown_items.iter_mut().enumerate().take(count) {
                *slot = LogicalRect {
                    x: dd_x + dd_pad,
                    y: dd_y + dd_pad + (item_h + item_gap) * i as f64,
                    w: dd_w - dd_pad * 2.0,
                    h: item_h,
                };
            }
        }

        cursor_y += 10.0;
        let keybinds_panel = LogicalRect { x: x_in, y: cursor_y, w: inner_w, h: kb_h };
        let kb_toggle_w = if state.keybinds_expanded { 52.0 } else { 76.0 };
        let keybinds_toggle_btn = LogicalRect {
            x: x_in + inner_w - 12.0 - kb_toggle_w,
            y: cursor_y + 8.0,
            w: kb_toggle_w,
            h: 24.0,
        };
        let keybinds_reset_all_btn = if state.keybinds_expanded {
            let rst_all_w = 54.0;
            LogicalRect {
                x: keybinds_toggle_btn.x - 8.0 - rst_all_w,
                y: cursor_y + 8.0,
                w: rst_all_w,
                h: 24.0,
            }
        } else {
            LogicalRect::default()
        };
        let (keybind_capture_btns, keybind_reset_btns) = if state.keybinds_expanded {
            let cap_w = 106.0;
            let rst_w = 24.0;
            let cap_btns = std::array::from_fn(|i| {
                let act = KeybindAction::ALL[i];
                let ry = cursor_y + 38.0 + i as f64 * 30.0;
                (
                    act,
                    LogicalRect {
                        x: x_in + inner_w - 12.0 - rst_w - 6.0 - cap_w,
                        y: ry,
                        w: cap_w,
                        h: 24.0,
                    },
                )
            });
            let rst_btns = std::array::from_fn(|i| {
                let act = KeybindAction::ALL[i];
                let ry = cursor_y + 38.0 + i as f64 * 30.0;
                (
                    act,
                    LogicalRect {
                        x: x_in + inner_w - 12.0 - rst_w,
                        y: ry,
                        w: rst_w,
                        h: 24.0,
                    },
                )
            });
            (cap_btns, rst_btns)
        } else {
            let empty_cap = std::array::from_fn(|i| (KeybindAction::ALL[i], LogicalRect::default()));
            let empty_rst = std::array::from_fn(|i| (KeybindAction::ALL[i], LogicalRect::default()));
            (empty_cap, empty_rst)
        };
        cursor_y += kb_h + 12.0;

        let resume_y = cursor_y;
        let sec_y = resume_y + resume_h + 8.0;
        let sec_gap = 10.0;
        let sec_w = (inner_w - sec_gap) * 0.5;
        let action_buttons = [
            (
                SessionOverlayAction::Resume,
                LogicalRect { x: x_in, y: resume_y, w: inner_w, h: resume_h },
            ),
            (
                SessionOverlayAction::Detach,
                LogicalRect { x: x_in, y: sec_y, w: sec_w, h: sec_h },
            ),
            (
                SessionOverlayAction::RequestEndSession,
                LogicalRect { x: x_in + sec_w + sec_gap, y: sec_y, w: sec_w, h: sec_h },
            ),
        ];
        cursor_y = sec_y + sec_h + 12.0;

        let bottom_divider_y = cursor_y;
        let bottom_stats_rect = LogicalRect { x: x_in, y: cursor_y + 9.0, w: inner_w, h: 16.0 };
        let copy_w = 24.0;
        let copy_h = 22.0;
        let copy_gap = 6.0;
        let sid_w = if state.session_label_w > 0 {
            (state.session_label_w as f64).min(inner_w - copy_w - copy_gap)
        } else {
            168.0_f64.min(inner_w - copy_w - copy_gap)
        };
        let sid_row_w = sid_w + copy_gap + copy_w;
        let sid_start_x = x_in + ((inner_w - sid_row_w) * 0.5).max(0.0);
        let sid_row_cy = cursor_y + 39.0;
        let bottom_session_rect = LogicalRect {
            x: sid_start_x,
            y: sid_row_cy - 9.0,
            w: sid_w,
            h: 18.0,
        };
        let copy_session_btn = LogicalRect {
            x: sid_start_x + sid_w + copy_gap,
            y: sid_row_cy - copy_h * 0.5,
            w: copy_w,
            h: copy_h,
        };

        let cw = 368.0;
        let ch = 162.0;
        let cx = ((win_w - cw) * 0.5).max(16.0);
        let cy = ((win_h - ch) * 0.5).max(16.0);
        let cbw = (cw - 48.0 - 10.0) * 0.5;
        let cby = cy + ch - 22.0 - 34.0;
        let confirm_card = LogicalRect { x: cx, y: cy, w: cw, h: ch };
        let confirm_cancel_btn = LogicalRect { x: cx + 24.0, y: cby, w: cbw, h: 34.0 };
        let confirm_end_btn = LogicalRect { x: cx + 24.0 + cbw + 10.0, y: cby, w: cbw, h: 34.0 };

        let iw = 412.0;
        let ih = 186.0;
        let ix = ((win_w - iw) * 0.5).max(16.0);
        let iy = ((win_h - ih) * 0.5).max(16.0);
        let ibw = (iw - 44.0 - 10.0) * 0.5;
        let iby = iy + ih - 22.0 - 38.0;

        Self {
            state,
            session_card: LogicalRect { x: sx, y: sy, w: sw, h: sh },
            bitrate_panel,
            bitrate_dec,
            bitrate_track,
            bitrate_inc,
            bitrate_presets,
            controls_panel,
            hud_edit_btn,
            hud_toggle_btn,
            idle_toggle_btn,
            hud_metrics_panel,
            hud_metric_buttons,
            audio_panel,
            audio_refresh_btn,
            audio_output_btn,
            audio_input_btn,
            mic_enable_btn,
            mic_mute_btn,
            audio_dropdown_panel,
            audio_dropdown_items,
            keybinds_panel,
            keybinds_toggle_btn,
            keybinds_reset_all_btn,
            keybind_capture_btns,
            keybind_reset_btns,
            action_buttons,
            bottom_divider_y,
            bottom_stats_rect,
            bottom_session_rect,
            copy_session_btn,
            confirm_card,
            confirm_cancel_btn,
            confirm_end_btn,
            inactivity_card: LogicalRect { x: ix, y: iy, w: iw, h: ih },
            inactivity_buttons: [
                (InactivityOverlayAction::ImHere, LogicalRect { x: ix + 22.0, y: iby, w: ibw, h: 38.0 }),
                (
                    InactivityOverlayAction::EndSession,
                    LogicalRect { x: ix + 22.0 + ibw + 10.0, y: iby, w: ibw, h: 38.0 },
                ),
            ],
        }
    }

    fn bitrate_from_track_x(&self, lx: f64) -> u32 {
        let t = ((lx - self.bitrate_track.x) / self.bitrate_track.w.max(1.0)).clamp(0.0, 1.0);
        let span = (MAX_STREAM_BITRATE_MBPS - MIN_STREAM_BITRATE_MBPS) as f64;
        clamp_bitrate_mbps((MIN_STREAM_BITRATE_MBPS as f64 + t * span).round() as u32)
    }

    fn hit_session(&self, lx: f64, ly: f64) -> Option<SessionOverlayAction> {
        if self.state.confirm_end {
            if self.confirm_cancel_btn.contains(lx, ly) {
                return Some(SessionOverlayAction::CancelEndSession);
            }
            if self.confirm_end_btn.contains(lx, ly) {
                return Some(SessionOverlayAction::ConfirmEndSession);
            }
            return None;
        }
        if let Some(kind) = self.state.audio_dropdown {
            let count = self.state.dropdown_item_count.clamp(1, MAX_AUDIO_DROPDOWN_ITEMS);
            for (i, item) in self.audio_dropdown_items.iter().enumerate().take(count) {
                if item.contains(lx, ly) {
                    return Some(SessionOverlayAction::SelectAudioDevice(kind, i));
                }
            }
            if self.audio_dropdown_panel.contains(lx, ly) {
                return None;
            }
            if self.audio_output_btn.contains(lx, ly) {
                return Some(SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Output));
            }
            if self.audio_input_btn.contains(lx, ly) {
                return Some(SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Input));
            }
            return None;
        }
        if self.bitrate_dec.contains(lx, ly) {
            return Some(SessionOverlayAction::BitrateDec);
        }
        if self.bitrate_inc.contains(lx, ly) {
            return Some(SessionOverlayAction::BitrateInc);
        }
        if self.bitrate_track.contains(lx, ly) {
            return Some(SessionOverlayAction::BitrateTrack);
        }
        for (idx, rect) in &self.bitrate_presets {
            if rect.contains(lx, ly) {
                return Some(SessionOverlayAction::BitratePreset(*idx));
            }
        }
        if self.hud_edit_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleHudElementsPanel);
        }
        if self.hud_toggle_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleHud);
        }
        if self.idle_toggle_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleAutoAntiIdle);
        }
        if self.state.hud_expanded {
            for (kind, rect) in &self.hud_metric_buttons {
                if rect.contains(lx, ly) {
                    return Some(SessionOverlayAction::ToggleHudMetric(*kind));
                }
            }
        }
        if self.audio_refresh_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::RefreshAudioDevices);
        }
        if self.audio_output_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Output));
        }
        if self.audio_input_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Input));
        }
        if self.mic_enable_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleMicEnabled);
        }
        if self.mic_mute_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleMicMute);
        }
        if self.keybinds_toggle_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::ToggleKeybindsPanel);
        }
        if self.state.keybinds_expanded {
            if self.keybinds_reset_all_btn.contains(lx, ly) {
                return Some(SessionOverlayAction::ResetAllKeybinds);
            }
            for (act, rect) in &self.keybind_capture_btns {
                if rect.contains(lx, ly) {
                    return Some(SessionOverlayAction::StartCaptureKeybind(*act));
                }
            }
            for (act, rect) in &self.keybind_reset_btns {
                if rect.contains(lx, ly) {
                    return Some(SessionOverlayAction::ResetKeybind(*act));
                }
            }
        }
        for (act, rect) in &self.action_buttons {
            if rect.contains(lx, ly) {
                return Some(*act);
            }
        }
        if self.copy_session_btn.contains(lx, ly) {
            return Some(SessionOverlayAction::CopySessionId);
        }
        None
    }

    fn hit_inactivity(&self, lx: f64, ly: f64) -> Option<InactivityOverlayAction> {
        self.inactivity_buttons
            .iter()
            .find(|(_, r)| r.contains(lx, ly))
            .map(|(a, _)| *a)
    }
}

pub fn format_hud_text(
    stats: &quasar_stream::session::StatsSnapshot,
    metrics: &HudMetrics,
    present_ms: Option<f64>,
    dropped_stale: u64,
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(10);
    if metrics.resolution {
        parts.push(format!("{}x{}", stats.width, stats.height));
    }
    if metrics.codec && !stats.codec.is_empty() {
        let short_codec = stats
            .codec
            .strip_prefix("video/")
            .unwrap_or(&stats.codec);
        parts.push(short_codec.to_string());
    }
    if metrics.bitrate {
        parts.push(format!("{:.1} Mbps", stats.bitrate_bps as f64 / 1e6));
    }
    if metrics.decoded_fps {
        parts.push(format!("dec {} fps", stats.decoded_fps));
    }
    if metrics.received_fps {
        parts.push(format!("recv {} fps", stats.received_fps));
    }
    if metrics.packet_loss {
        parts.push(format!("loss {:.2}%", stats.packet_loss_pct));
    }
    if metrics.ping {
        let ping = stats.gateway_rtt_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into());
        parts.push(format!("ping {ping} ms"));
    }
    if metrics.input_rtt {
        let rtt = stats.input_rtt_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into());
        parts.push(format!("input {rtt} ms"));
    }
    if metrics.present_ms {
        let present = present_ms.map(|v| format!("{v:.2}")).unwrap_or_else(|| "-".into());
        parts.push(format!("render {present} ms"));
    }
    if metrics.dropped {
        parts.push(format!("dropped {dropped_stale}"));
    }
    parts.join(" | ")
}

#[cfg(target_os = "macos")]
fn compute_initial_window_geometry(event_loop: &ActiveEventLoop) -> (LogicalSize<f64>, Option<LogicalPosition<f64>>) {
    use objc2_app_kit::NSScreen;
    use objc2_foundation::MainThreadMarker;

    if let Some(mtm) = MainThreadMarker::new() {
        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let full = screen.frame();
            let vis = screen.visibleFrame();
            let vis_w = vis.size.width.max(960.0);
            let vis_h = (vis.size.height - 28.0).max(600.0);
            let vis_top_from_top = full.size.height - (vis.origin.y + vis.size.height);
            return (
                LogicalSize::new(vis_w, vis_h),
                Some(LogicalPosition::new(vis.origin.x, vis_top_from_top)),
            );
        }
    }
    if let Some(mon) = event_loop.primary_monitor() {
        let scale = mon.scale_factor().max(1.0);
        let lw = (mon.size().width as f64 / scale).max(960.0);
        let lh = ((mon.size().height as f64 / scale) - 64.0).max(600.0);
        return (LogicalSize::new(lw, lh), Some(LogicalPosition::new(0.0, 28.0)));
    }
    (LogicalSize::new(1440.0, 900.0), None)
}

#[cfg(target_os = "macos")]
fn apply_full_visible_window_frame(window: &Window) {
    use objc2_app_kit::{NSScreen, NSView};
    use objc2_foundation::MainThreadMarker;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Some(mtm) = MainThreadMarker::new() else { return };
    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return };
    let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
    if let Some(ns_win) = content_view.window() {
        if let Some(screen) = ns_win.screen().or_else(|| NSScreen::mainScreen(mtm)) {
            let vis = screen.visibleFrame();
            if vis.size.width >= 600.0 && vis.size.height >= 400.0 {
                ns_win.setFrame_display(vis, true);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn compute_initial_window_geometry(event_loop: &ActiveEventLoop) -> (LogicalSize<f64>, Option<LogicalPosition<f64>>) {
    if let Some(mon) = event_loop.primary_monitor() {
        let scale = mon.scale_factor().max(1.0);
        let lw = (mon.size().width as f64 / scale).max(960.0);
        let lh = ((mon.size().height as f64 / scale) - 48.0).max(600.0);
        return (LogicalSize::new(lw, lh), None);
    }
    (LogicalSize::new(1440.0, 900.0), None)
}

#[cfg(not(target_os = "macos"))]
fn apply_full_visible_window_frame(window: &Window) {
    window.set_maximized(true);
}

#[cfg(target_os = "macos")]
fn window_restorable_frame(window: &Window) -> Option<[f64; 4]> {
    use objc2_app_kit::NSView;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return None };
    let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
    let f = content_view.window()?.frame();
    Some([f.origin.x, f.origin.y, f.size.width, f.size.height])
}

#[cfg(target_os = "macos")]
fn apply_window_restorable_frame(window: &Window, frame: [f64; 4]) {
    use objc2_app_kit::NSView;
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return };
    let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
    if let Some(ns_win) = content_view.window() {
        let rect = NSRect::new(NSPoint::new(frame[0], frame[1]), NSSize::new(frame[2], frame[3]));
        ns_win.setFrame_display(rect, true);
    }
}

#[cfg(not(target_os = "macos"))]
fn window_restorable_frame(_window: &Window) -> Option<[f64; 4]> {
    None
}

#[cfg(not(target_os = "macos"))]
fn apply_window_restorable_frame(_window: &Window, _frame: [f64; 4]) {}

fn frames_match(a: [f64; 4], b: [f64; 4]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() < 0.5)
}

#[cfg(target_os = "macos")]
fn window_ns_window_ptr(window: &Window) -> Option<*mut std::ffi::c_void> {
    use objc2::rc::Retained;
    use objc2_app_kit::NSView;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    window.window_handle().ok().and_then(|h| match h.as_raw() {
        RawWindowHandle::AppKit(appkit) => {
            let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
            content_view.window().map(|w| Retained::as_ptr(&w) as *mut std::ffi::c_void)
        }
        _ => None,
    })
}

#[cfg(target_os = "macos")]
fn window_is_occluded(window: &Window) -> bool {
    use objc2_app_kit::{NSView, NSWindowOcclusionState};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    window
        .window_handle()
        .ok()
        .and_then(|h| match h.as_raw() {
            RawWindowHandle::AppKit(appkit) => {
                let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
                content_view
                    .window()
                    .map(|w| !w.occlusionState().contains(NSWindowOcclusionState::Visible))
            }
            _ => None,
        })
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn screen_max_refresh_hz(window: &Window) -> f32 {
    use objc2_app_kit::{NSScreen, NSView};
    use objc2_foundation::MainThreadMarker;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Some(mtm) = MainThreadMarker::new() else { return 60.0 };
    let screen = window
        .window_handle()
        .ok()
        .and_then(|h| match h.as_raw() {
            RawWindowHandle::AppKit(appkit) => {
                let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
                content_view.window().and_then(|w| w.screen())
            }
            _ => None,
        })
        .or_else(|| NSScreen::mainScreen(mtm));
    screen
        .map(|s| (s.maximumFramesPerSecond() as f32).clamp(60.0, 360.0))
        .unwrap_or(60.0)
}

#[cfg(target_os = "macos")]
static STREAM_FULLSCREEN_GAME_OPTS: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
static ORIG_WILL_USE_FS_OPTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(target_os = "macos")]
fn game_presentation_options(include_fullscreen: bool) -> objc2_app_kit::NSApplicationPresentationOptions {
    use objc2_app_kit::NSApplicationPresentationOptions;
    use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};

    let mut opts = NSApplicationPresentationOptions::HideDock
        | NSApplicationPresentationOptions::HideMenuBar
        | NSApplicationPresentationOptions::DisableCursorLocationAssistance;
    if include_fullscreen {
        opts |= NSApplicationPresentationOptions::FullScreen;
    }
    let os27 = NSOperatingSystemVersion {
        majorVersion: 27,
        minorVersion: 0,
        patchVersion: 0,
    };
    if NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(os27) {
        // WHY: NSApplicationPresentationDisableScreenCornerInteractions (1 << 15) blocks Hot Corners on macOS 27+.
        opts = NSApplicationPresentationOptions::from_bits_retain(opts.bits() | (1 << 15));
    }
    opts
}

#[cfg(target_os = "macos")]
unsafe extern "C-unwind" fn hooked_will_use_fs_presentation_options(
    this: *mut objc2::runtime::AnyObject,
    cmd: objc2::runtime::Sel,
    win: *mut objc2::runtime::AnyObject,
    proposed: usize,
) -> usize {
    if STREAM_FULLSCREEN_GAME_OPTS.load(Ordering::Acquire) {
        return game_presentation_options(true).bits();
    }
    let orig_addr = ORIG_WILL_USE_FS_OPTS.load(Ordering::Acquire);
    if orig_addr != 0 {
        let orig: unsafe extern "C-unwind" fn(
            *mut objc2::runtime::AnyObject,
            objc2::runtime::Sel,
            *mut objc2::runtime::AnyObject,
            usize,
        ) -> usize = std::mem::transmute(orig_addr);
        return orig(this, cmd, win, proposed);
    }
    proposed
}

#[cfg(target_os = "macos")]
fn install_fullscreen_presentation_hook(window: &Window) {
    use objc2::ffi::{class_getInstanceMethod, method_getImplementation, method_setImplementation, object_getClass};
    use objc2::runtime::{AnyObject, Imp, Sel};
    use objc2::sel;
    use objc2_app_kit::NSView;
    use std::sync::Once;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    static HOOK_ONCE: Once = Once::new();
    HOOK_ONCE.call_once(|| {
        let Ok(handle) = window.window_handle() else { return };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return };
        let content_view: &NSView = unsafe { &*(appkit.ns_view.as_ptr().cast::<NSView>()) };
        let Some(ns_win) = content_view.window() else { return };
        let Some(delegate) = ns_win.delegate() else { return };
        let del_ptr: *const AnyObject = objc2::rc::Retained::as_ptr(&delegate).cast();
        unsafe {
            let cls = object_getClass(del_ptr);
            if cls.is_null() {
                return;
            }
            let method = class_getInstanceMethod(cls, sel!(window:willUseFullScreenPresentationOptions:));
            if method.is_null() {
                return;
            }
            let Some(orig) = method_getImplementation(method) else {
                return;
            };
            ORIG_WILL_USE_FS_OPTS.store(orig as usize, Ordering::Release);
            let new_imp: Imp = std::mem::transmute::<
                unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, usize) -> usize,
                Imp,
            >(hooked_will_use_fs_presentation_options);
            method_setImplementation(method, new_imp);
            log::info!("[window] native fullscreen game presentation hook installed");
        }
    });
}

#[cfg(target_os = "macos")]
const K_UI_MODE_NORMAL: u32 = 0;
#[cfg(target_os = "macos")]
const K_UI_MODE_ALL_HIDDEN: u32 = 3;

#[cfg(target_os = "macos")]
#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn SetSystemUIMode(in_mode: u32, in_options: u32) -> i32;
}

#[cfg(target_os = "macos")]
fn apply_game_presentation_options(active: bool) -> bool {
    use objc2_app_kit::{NSApplication, NSApplicationPresentationOptions};
    use objc2_foundation::MainThreadMarker;

    let Some(mtm) = MainThreadMarker::new() else { return false };
    let app = NSApplication::sharedApplication(mtm);
    if !active {
        if !app.presentationOptions().contains(NSApplicationPresentationOptions::FullScreen) {
            unsafe {
                let _ = SetSystemUIMode(K_UI_MODE_NORMAL, 0);
            }
            app.setPresentationOptions(NSApplicationPresentationOptions::Default);
            return true;
        }
        return false;
    }
    // WHY: AppKit clears LaunchServices UIPresentationMode on Alt-Tab activation and ignores NSApp.setPresentationOptions once FullScreen is active; SetSystemUIMode restores Dock-hidden mode (UI mode 2).
    unsafe {
        let _ = SetSystemUIMode(K_UI_MODE_ALL_HIDDEN, 0);
    }
    let has_fs = app.presentationOptions().contains(NSApplicationPresentationOptions::FullScreen);
    app.setPresentationOptions(game_presentation_options(has_fs));
    true
}

#[cfg(target_os = "macos")]
fn ensure_game_presentation_options_active() {
    use objc2_app_kit::{NSApplication, NSApplicationPresentationOptions};
    use objc2_foundation::MainThreadMarker;

    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    if !app.isActive() {
        return;
    }
    let required = NSApplicationPresentationOptions::HideDock
        | NSApplicationPresentationOptions::HideMenuBar;
    if !app.currentSystemPresentationOptions().contains(required) {
        apply_game_presentation_options(true);
    }
}

#[cfg(target_os = "macos")]
fn enter_stream_fullscreen(window: &Window) -> bool {
    use objc2_app_kit::NSApplication;
    use objc2_foundation::MainThreadMarker;

    install_fullscreen_presentation_hook(window);
    STREAM_FULLSCREEN_GAME_OPTS.store(true, Ordering::Release);
    if window.fullscreen().is_some() {
        apply_game_presentation_options(true);
        return true;
    }
    // WHY: macOS drops HideDock/HideMenuBar from currentSystemPresentationOptions unless applied BEFORE toggleFullScreen.
    unsafe {
        let _ = SetSystemUIMode(K_UI_MODE_ALL_HIDDEN, 0);
    }
    if let Some(mtm) = MainThreadMarker::new() {
        NSApplication::sharedApplication(mtm).setPresentationOptions(game_presentation_options(false));
    }
    let monitor = window.current_monitor();
    window.set_fullscreen(Some(Fullscreen::Borderless(monitor)));
    true
}

#[cfg(target_os = "macos")]
fn exit_stream_fullscreen(window: &Window) -> bool {
    STREAM_FULLSCREEN_GAME_OPTS.store(false, Ordering::Release);
    if window.fullscreen().is_some() {
        window.set_fullscreen(None);
    }
    apply_game_presentation_options(false)
}

#[cfg(not(target_os = "macos"))]
fn window_ns_window_ptr(_window: &Window) -> Option<*mut std::ffi::c_void> {
    None
}

#[cfg(not(target_os = "macos"))]
fn window_is_occluded(_window: &Window) -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
fn screen_max_refresh_hz(_window: &Window) -> f32 {
    60.0
}

#[cfg(not(target_os = "macos"))]
fn apply_game_presentation_options(_active: bool) -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
fn ensure_game_presentation_options_active() {}

#[cfg(not(target_os = "macos"))]
fn enter_stream_fullscreen(window: &Window) -> bool {
    let monitor = window.current_monitor();
    window.set_fullscreen(Some(Fullscreen::Borderless(monitor)));
    true
}

#[cfg(not(target_os = "macos"))]
fn exit_stream_fullscreen(window: &Window) -> bool {
    window.set_fullscreen(None);
    true
}

#[derive(Debug, Clone, Copy)]
pub enum UserEvent {
    CursorChanged,
    UiDirty,
}

#[cfg(target_os = "macos")]
mod platform_view {
    use super::{
        AudioDropdownKind, HudMetricKind, HudMetrics, InactivityOverlayAction, KeybindAction, Keybinds, LogicalRect,
        OverlayLayout, OverlayLayoutState, SessionOverlayAction, MAX_AUDIO_DROPDOWN_ITEMS, OVERLAY_QUALITY_PRESETS,
    };
    use quasar_protocol::launch::truncate_utf8;
    use quasar_protocol::stream_options::{QualityPreset, MAX_STREAM_BITRATE_MBPS, MIN_STREAM_BITRATE_MBPS};
    use objc2::msg_send;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
    use objc2_app_kit::{
        NSApplication, NSColor, NSFont, NSImage, NSImageView, NSRequestUserAttentionType,
        NSTextAlignment, NSTextField, NSView,
    };
    use objc2_foundation::{MainThreadMarker, NSActivityOptions, NSPoint, NSProcessInfo, NSRect, NSSize, NSString};
    use objc2_quartz_core::{CALayer, CATransaction};
    use std::sync::Arc;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    fn to_nsrect(r: LogicalRect, parent_h: f64) -> NSRect {
        NSRect::new(NSPoint::new(r.x, (parent_h - r.y - r.h).max(0.0)), NSSize::new(r.w, r.h))
    }

    fn style_layer(
        view: &NSView,
        r: f64,
        g: f64,
        b: f64,
        a: f64,
        radius: f64,
        border_rgba: Option<(f64, f64, f64, f64)>,
    ) {
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            let bg = NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a);
            unsafe {
                let cg_bg: *const AnyObject = msg_send![&*bg, CGColor];
                let _: () = msg_send![&*layer, setBackgroundColor: cg_bg];
                let _: () = msg_send![&*layer, setCornerRadius: radius];
                let _: () = msg_send![&*layer, setMasksToBounds: true];
                if let Some((br, bg_c, bb, ba)) = border_rgba {
                    let bc = NSColor::colorWithSRGBRed_green_blue_alpha(br, bg_c, bb, ba);
                    let cg_bc: *const AnyObject = msg_send![&*bc, CGColor];
                    let _: () = msg_send![&*layer, setBorderWidth: 1.0f64];
                    let _: () = msg_send![&*layer, setBorderColor: cg_bc];
                } else {
                    let _: () = msg_send![&*layer, setBorderWidth: 0.0f64];
                }
            }
        }
    }

    fn make_display_font(font_size: f64) -> Retained<NSFont> {
        let name = NSString::from_str("AvenirNext-Bold");
        NSFont::fontWithName_size(&name, font_size).unwrap_or_else(|| NSFont::boldSystemFontOfSize(font_size))
    }

    fn make_numeric_font(font_size: f64, bold: bool) -> Retained<NSFont> {
        let name = NSString::from_str(if bold {
            "AvenirNext-DemiBold"
        } else {
            "AvenirNext-Medium"
        });
        NSFont::fontWithName_size(&name, font_size).unwrap_or_else(|| {
            NSFont::monospacedDigitSystemFontOfSize_weight(font_size, if bold { 0.25 } else { 0.0 })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn make_label(
        mtm: MainThreadMarker,
        frame: NSRect,
        text: &str,
        font_size: f64,
        bold: bool,
        mono: bool,
        color: &NSColor,
        align: NSTextAlignment,
    ) -> Retained<NSTextField> {
        let tf = NSTextField::new(mtm);
        tf.setFrame(frame);
        tf.setDrawsBackground(false);
        tf.setBezeled(false);
        tf.setEditable(false);
        tf.setSelectable(false);
        tf.setTextColor(Some(color));
        let font = if mono {
            make_numeric_font(font_size, bold)
        } else if bold {
            NSFont::boldSystemFontOfSize(font_size)
        } else {
            NSFont::systemFontOfSize(font_size)
        };
        tf.setFont(Some(&font));
        tf.setAlignment(align);
        tf.setStringValue(&NSString::from_str(text));
        tf
    }

    fn make_display_label(
        mtm: MainThreadMarker,
        frame: NSRect,
        text: &str,
        font_size: f64,
        color: &NSColor,
        align: NSTextAlignment,
    ) -> Retained<NSTextField> {
        let tf = NSTextField::new(mtm);
        tf.setFrame(frame);
        tf.setDrawsBackground(false);
        tf.setBezeled(false);
        tf.setEditable(false);
        tf.setSelectable(false);
        tf.setTextColor(Some(color));
        let font = make_display_font(font_size);
        tf.setFont(Some(&font));
        tf.setAlignment(align);
        tf.setStringValue(&NSString::from_str(text));
        tf
    }

    fn place_label_centered_y(tf: &NSTextField, x: f64, center_y: f64, width: f64, parent_h: f64) {
        let fit = tf.sizeThatFits(NSSize::new(width.max(16.0), 48.0));
        let h = fit.height.clamp(12.0, 32.0);
        tf.setFrame(to_nsrect(
            LogicalRect {
                x,
                y: (center_y - h * 0.5).round(),
                w: width,
                h,
            },
            parent_h,
        ));
    }

    fn make_symbol_view(mtm: MainThreadMarker, symbol: &str, tint: &NSColor) -> Retained<NSImageView> {
        let iv = NSImageView::new(mtm);
        let name = NSString::from_str(symbol);
        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&name, None) {
            iv.setImage(Some(&img));
        }
        iv.setContentTintColor(Some(tint));
        iv
    }

    struct NativeToggleSwitch {
        container: Retained<NSView>,
        knob: Retained<NSView>,
        on: bool,
        hovered: bool,
        size: (f64, f64),
    }

    impl NativeToggleSwitch {
        fn new(mtm: MainThreadMarker, on: bool) -> Self {
            let container = NSView::new(mtm);
            let knob = NSView::new(mtm);
            container.addSubview(&knob);
            let sw = Self {
                container,
                knob,
                on,
                hovered: false,
                size: (36.0, 20.0),
            };
            sw.refresh_visuals();
            sw
        }

        fn set_frame_in_parent(&mut self, local_r: LogicalRect, parent_h: f64) {
            self.size = (local_r.w, local_r.h);
            self.container.setFrame(to_nsrect(local_r, parent_h));
            self.refresh_visuals();
        }

        fn set_on(&mut self, on: bool) {
            self.on = on;
            self.refresh_visuals();
        }

        fn set_hovered(&mut self, hovered: bool) {
            self.hovered = hovered;
            self.refresh_visuals();
        }

        fn refresh_visuals(&self) {
            let (w, h) = self.size;
            let radius = h * 0.5;
            let (bg, border, knob_col) = if self.on {
                let bg = if self.hovered {
                    (1.00, 0.459, 0.247, 1.0)
                } else {
                    (1.00, 0.353, 0.122, 1.0)
                };
                (bg, (1.00, 0.459, 0.247, 0.90), (0.969, 0.961, 0.957, 1.0))
            } else {
                let bg = if self.hovered {
                    (0.20, 0.18, 0.19, 1.0)
                } else {
                    (0.149, 0.133, 0.141, 1.0)
                };
                (bg, (0.969, 0.961, 0.957, 0.14), (0.72, 0.69, 0.70, 1.0))
            };
            style_layer(&self.container, bg.0, bg.1, bg.2, bg.3, radius, Some(border));
            let knob_d = (h - 6.0).max(10.0);
            let pad = (h - knob_d) * 0.5;
            let knob_x = if self.on { (w - pad - knob_d).max(pad) } else { pad };
            self.knob.setFrame(NSRect::new(
                NSPoint::new(knob_x, pad),
                NSSize::new(knob_d, knob_d),
            ));
            style_layer(
                &self.knob,
                knob_col.0,
                knob_col.1,
                knob_col.2,
                knob_col.3,
                knob_d * 0.5,
                None,
            );
        }
    }

    struct NativePillButton {
        container: Retained<NSView>,
        label: Retained<NSTextField>,
        icon: Option<Retained<NSImageView>>,
        trailing_chevron: Option<Retained<NSTextField>>,
        icon_only: bool,
        left_aligned: bool,
        base_rgba: (f64, f64, f64, f64),
        hover_rgba: (f64, f64, f64, f64),
        border_rgba: (f64, f64, f64, f64),
        radius: f64,
        last_size: (f64, f64),
    }

    impl NativePillButton {
        #[allow(clippy::too_many_arguments)]
        fn new(
            mtm: MainThreadMarker,
            title: &str,
            font_size: f64,
            mono: bool,
            text_color: &NSColor,
            base_rgba: (f64, f64, f64, f64),
            hover_rgba: (f64, f64, f64, f64),
            border_rgba: (f64, f64, f64, f64),
            radius: f64,
        ) -> Self {
            Self::build(
                mtm,
                title,
                None,
                false,
                false,
                false,
                font_size,
                mono,
                text_color,
                base_rgba,
                hover_rgba,
                border_rgba,
                radius,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn new_with_symbol(
            mtm: MainThreadMarker,
            title: &str,
            symbol: &str,
            icon_only: bool,
            font_size: f64,
            text_color: &NSColor,
            base_rgba: (f64, f64, f64, f64),
            hover_rgba: (f64, f64, f64, f64),
            border_rgba: (f64, f64, f64, f64),
            radius: f64,
        ) -> Self {
            Self::build(
                mtm,
                title,
                Some(symbol),
                icon_only,
                false,
                false,
                font_size,
                false,
                text_color,
                base_rgba,
                hover_rgba,
                border_rgba,
                radius,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn new_left_aligned(
            mtm: MainThreadMarker,
            title: &str,
            font_size: f64,
            text_color: &NSColor,
            base_rgba: (f64, f64, f64, f64),
            hover_rgba: (f64, f64, f64, f64),
            border_rgba: (f64, f64, f64, f64),
            radius: f64,
        ) -> Self {
            Self::build(
                mtm,
                title,
                None,
                false,
                true,
                false,
                font_size,
                false,
                text_color,
                base_rgba,
                hover_rgba,
                border_rgba,
                radius,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn new_dropdown(
            mtm: MainThreadMarker,
            title: &str,
            font_size: f64,
            text_color: &NSColor,
            base_rgba: (f64, f64, f64, f64),
            hover_rgba: (f64, f64, f64, f64),
            border_rgba: (f64, f64, f64, f64),
            radius: f64,
        ) -> Self {
            Self::build(
                mtm,
                title,
                None,
                false,
                true,
                true,
                font_size,
                false,
                text_color,
                base_rgba,
                hover_rgba,
                border_rgba,
                radius,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn build(
            mtm: MainThreadMarker,
            title: &str,
            symbol: Option<&str>,
            icon_only: bool,
            left_aligned: bool,
            with_chevron: bool,
            font_size: f64,
            mono: bool,
            text_color: &NSColor,
            base_rgba: (f64, f64, f64, f64),
            hover_rgba: (f64, f64, f64, f64),
            border_rgba: (f64, f64, f64, f64),
            radius: f64,
        ) -> Self {
            let container = NSView::new(mtm);
            style_layer(
                &container,
                base_rgba.0,
                base_rgba.1,
                base_rgba.2,
                base_rgba.3,
                radius,
                Some(border_rgba),
            );
            let align = if left_aligned || (symbol.is_some() && !icon_only) {
                NSTextAlignment::Left
            } else {
                NSTextAlignment::Center
            };
            let label = make_label(
                mtm,
                NSRect::new(NSPoint::new(4.0, 4.0), NSSize::new(100.0, 16.0)),
                title,
                font_size,
                !left_aligned,
                mono,
                text_color,
                align,
            );
            label.setUsesSingleLineMode(true);
            if icon_only {
                label.setHidden(true);
            }
            container.addSubview(&label);
            let icon = symbol.map(|sym| {
                let iv = make_symbol_view(mtm, sym, text_color);
                container.addSubview(&iv);
                iv
            });
            let trailing_chevron = if with_chevron {
                let chev_col = NSColor::colorWithSRGBRed_green_blue_alpha(0.68, 0.68, 0.74, 1.0);
                let chev = make_label(
                    mtm,
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(12.0, 14.0)),
                    "▾",
                    11.0,
                    false,
                    false,
                    &chev_col,
                    NSTextAlignment::Right,
                );
                chev.setUsesSingleLineMode(true);
                container.addSubview(&chev);
                Some(chev)
            } else {
                None
            };
            Self {
                container,
                label,
                icon,
                trailing_chevron,
                icon_only,
                left_aligned,
                base_rgba,
                hover_rgba,
                border_rgba,
                radius,
                last_size: (0.0, 0.0),
            }
        }

        fn recenter_contents(&self) {
            let (w, h) = self.last_size;
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let fit = self.label.sizeThatFits(NSSize::new(500.0, 40.0));
            let label_h = fit.height.clamp(12.0, (h - 2.0).max(12.0));
            let label_y = ((h - label_h) * 0.5).floor().max(0.0);

            if let Some(iv) = &self.icon {
                let icon_sz = if self.icon_only { 13.5 } else { 11.5 };
                let iy = ((h - icon_sz) * 0.5).round().max(0.0);
                if self.icon_only {
                    let ix = ((w - icon_sz) * 0.5).round().max(0.0);
                    iv.setFrame(NSRect::new(NSPoint::new(ix, iy), NSSize::new(icon_sz, icon_sz)));
                } else {
                    let icon_gap = 4.0;
                    let max_text_w = (w - icon_sz - icon_gap - 8.0).max(12.0);
                    let text_w = fit.width.min(max_text_w);
                    let group_w = icon_sz + icon_gap + text_w;
                    let start_x = ((w - group_w) * 0.5).max(4.0);
                    iv.setFrame(NSRect::new(
                        NSPoint::new(start_x.round(), iy),
                        NSSize::new(icon_sz, icon_sz),
                    ));
                    self.label.setFrame(NSRect::new(
                        NSPoint::new((start_x + icon_sz + icon_gap).round(), label_y),
                        NSSize::new((text_w + 2.0).min(w - start_x - icon_sz - icon_gap), label_h),
                    ));
                }
            } else if let Some(chev) = &self.trailing_chevron {
                let chev_fit = chev.sizeThatFits(NSSize::new(24.0, 24.0));
                let chev_h = chev_fit.height.clamp(11.0, (h - 2.0).max(11.0));
                let chev_y = ((h - chev_h) * 0.5).floor().max(0.0);
                let chev_w = 12.0;
                chev.setFrame(NSRect::new(
                    NSPoint::new((w - 8.0 - chev_w).max(0.0), chev_y),
                    NSSize::new(chev_w, chev_h),
                ));
                self.label.setFrame(NSRect::new(
                    NSPoint::new(9.0, label_y),
                    NSSize::new((w - 9.0 - chev_w - 12.0).max(16.0), label_h),
                ));
            } else if self.left_aligned {
                self.label.setFrame(NSRect::new(
                    NSPoint::new(10.0, label_y),
                    NSSize::new((w - 20.0).max(16.0), label_h),
                ));
            } else {
                self.label.setFrame(NSRect::new(
                    NSPoint::new(2.0, label_y),
                    NSSize::new((w - 4.0).max(16.0), label_h),
                ));
            }
        }

        fn set_frame_in_parent(&mut self, local_r: LogicalRect, parent_h: f64) {
            self.last_size = (local_r.w, local_r.h);
            let ns = to_nsrect(local_r, parent_h);
            self.container.setFrame(ns);
            self.recenter_contents();
        }

        fn set_palette(
            &mut self,
            base_rgba: (f64, f64, f64, f64),
            hover_rgba: (f64, f64, f64, f64),
            border_rgba: (f64, f64, f64, f64),
            text_color: &NSColor,
            hovered: bool,
        ) {
            self.base_rgba = base_rgba;
            self.hover_rgba = hover_rgba;
            self.border_rgba = border_rgba;
            self.label.setTextColor(Some(text_color));
            if let Some(iv) = &self.icon {
                iv.setContentTintColor(Some(text_color));
            }
            self.set_hovered(hovered);
        }

        fn set_symbol(&self, symbol: &str, tint: &NSColor) {
            if let Some(iv) = &self.icon {
                let name = NSString::from_str(symbol);
                if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&name, None) {
                    iv.setImage(Some(&img));
                }
                iv.setContentTintColor(Some(tint));
            }
        }

        fn set_hovered(&self, hovered: bool) {
            let c = if hovered { self.hover_rgba } else { self.base_rgba };
            style_layer(&self.container, c.0, c.1, c.2, c.3, self.radius, Some(self.border_rgba));
        }

        fn set_title(&self, title: &str) {
            self.label.setStringValue(&NSString::from_str(title));
            self.recenter_contents();
        }

        fn set_hidden(&self, hidden: bool) {
            self.container.setHidden(hidden);
        }
    }

    pub struct PlatformStreamView {
        content_view: Retained<NSView>,
        overlay_stream_host: Retained<NSView>,
        overlay_mode_active: bool,
        saved_root_layer: Option<Retained<CALayer>>,
        saved_has_shadow: bool,
        session_backdrop: Retained<NSView>,
        session_card: Retained<NSView>,
        session_title: Retained<NSTextField>,
        session_elapsed: Retained<NSTextField>,

        bitrate_panel: Retained<NSView>,
        bitrate_title: Retained<NSTextField>,
        bitrate_value: Retained<NSTextField>,
        bitrate_dec_btn: NativePillButton,
        bitrate_inc_btn: NativePillButton,
        bitrate_track_bg: Retained<NSView>,
        bitrate_track_fill: Retained<NSView>,
        bitrate_thumb: Retained<NSView>,
        bitrate_preset_btns: [NativePillButton; 4],

        controls_panel: Retained<NSView>,
        controls_divider: Retained<NSView>,
        hud_row_label: Retained<NSTextField>,
        hud_edit_btn: NativePillButton,
        hud_toggle_btn: NativePillButton,
        idle_row_label: Retained<NSTextField>,
        idle_toggle_btn: NativePillButton,

        hud_metrics_panel: Retained<NSView>,
        hud_metrics_title: Retained<NSTextField>,
        hud_metric_btns: [NativePillButton; 10],

        audio_panel: Retained<NSView>,
        audio_title: Retained<NSTextField>,
        audio_refresh_btn: NativePillButton,
        audio_output_btn: NativePillButton,
        audio_input_btn: NativePillButton,
        mic_row_label: Retained<NSTextField>,
        mic_enable_switch: NativeToggleSwitch,
        mic_mute_btn: NativePillButton,

        audio_dropdown_panel: Retained<NSView>,
        audio_dropdown_item_btns: [NativePillButton; MAX_AUDIO_DROPDOWN_ITEMS],

        keybinds_panel: Retained<NSView>,
        keybinds_title: Retained<NSTextField>,
        keybinds_toggle_btn: NativePillButton,
        keybinds_reset_all_btn: NativePillButton,
        keybind_row_labels: [Retained<NSTextField>; 4],
        keybind_capture_btns: [NativePillButton; 4],
        keybind_reset_btns: [NativePillButton; 4],

        action_btns: [NativePillButton; 3],
        bottom_divider: Retained<NSView>,
        bottom_stats_label: Retained<NSTextField>,
        bottom_session_label: Retained<NSTextField>,
        copy_session_btn: NativePillButton,

        confirm_backdrop: Retained<NSView>,
        confirm_card: Retained<NSView>,
        confirm_title: Retained<NSTextField>,
        confirm_body: Retained<NSTextField>,
        confirm_cancel_btn: NativePillButton,
        confirm_end_btn: NativePillButton,

        inactivity_backdrop: Retained<NSView>,
        inactivity_card: Retained<NSView>,
        inactivity_title: Retained<NSTextField>,
        inactivity_countdown: Retained<NSTextField>,
        inactivity_hint: Retained<NSTextField>,
        inactivity_btns: [NativePillButton; 2],

        last_session_hover: Option<SessionOverlayAction>,
        last_inactivity_hover: Option<InactivityOverlayAction>,
        layout_state: OverlayLayoutState,
        last_win_size: (f64, f64),
        last_card_rect: LogicalRect,
        last_track_rect: LogicalRect,
        current_bitrate_mbps: u32,
        current_quality: QualityPreset,
        layer_ptr: usize,
        activity_token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    }

    impl PlatformStreamView {
        fn with_disabled_ca_actions(f: impl FnOnce()) {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            f();
            CATransaction::commit();
        }

        // WHY: AppKit requires wantsLayer == NO before setLayer: + setWantsLayer:YES to enter layer-hosting mode (needed for Direct-to-Display scanout).
        fn host_layer(view: &NSView, layer: &CALayer, bounds: NSRect, scale: f64) {
            view.setLayer(None);
            view.setWantsLayer(false);
            view.setLayer(Some(layer));
            view.setWantsLayer(true);
            layer.setFrame(bounds);
            layer.setContentsScale(scale);
        }

        #[allow(clippy::too_many_arguments)]
        pub fn attach(
            window: &Arc<Window>,
            layer_ptr: usize,
            show_hud: bool,
            hud_metrics: &HudMetrics,
            auto_anti_idle: bool,
            mic_enabled: bool,
            mic_muted: bool,
            bitrate_mbps: u32,
            quality_preset: QualityPreset,
            keybinds: &Keybinds,
            output_label: &str,
            input_label: &str,
            session_id: &str,
            server_name: &str,
        ) -> Self {
            quasar_media::ffi::retain(layer_ptr as *const _);
            let mtm = MainThreadMarker::new().expect("main thread");
            let window_handle = window.window_handle().expect("window handle");
            let RawWindowHandle::AppKit(appkit_handle) = window_handle.as_raw() else {
                panic!("expected AppKit window handle on macOS");
            };
            let content_view_ref: &NSView = unsafe { &*(appkit_handle.ns_view.as_ptr().cast::<NSView>()) };
            let content_view: Retained<NSView> =
                unsafe { Retained::retain(appkit_handle.ns_view.as_ptr().cast::<NSView>()) }
                    .expect("retain contentView");
            let saved_root_layer = content_view_ref.layer();
            let saved_has_shadow = content_view_ref
                .window()
                .map(|w| {
                    let prev = w.hasShadow();
                    w.setOpaque(true);
                    w.setHasShadow(false);
                    prev
                })
                .unwrap_or(true);

            // WHY: hosting CAMetalLayer directly as contentView's root layer (0 subviews) enables Apple Silicon Direct-to-Display scanout (~6-11 ms lower latency).
            let layer_retained: Retained<CALayer> =
                unsafe { Retained::from_raw(layer_ptr as *mut CALayer) }.expect("CAMetalLayer");
            let frame: NSRect = content_view_ref.bounds();
            let scale = window.scale_factor();
            let phys = window.inner_size();
            Self::with_disabled_ca_actions(|| {
                Self::host_layer(&content_view, &layer_retained, frame, scale);
                Self::apply_drawable_size(layer_ptr, phys.width, phys.height);
            });

            let overlay_stream_host = NSView::new(mtm);
            overlay_stream_host.setFrame(frame);

            let white = NSColor::colorWithSRGBRed_green_blue_alpha(0.969, 0.961, 0.957, 1.0);
            let dark_fg = NSColor::colorWithSRGBRed_green_blue_alpha(0.063, 0.039, 0.035, 1.0);
            let secondary = NSColor::colorWithSRGBRed_green_blue_alpha(0.722, 0.690, 0.698, 1.0);
            let muted_color = NSColor::colorWithSRGBRed_green_blue_alpha(0.604, 0.573, 0.580, 1.0);
            let rose_color = NSColor::colorWithSRGBRed_green_blue_alpha(0.925, 0.259, 0.298, 1.0);
            let amber_color = NSColor::colorWithSRGBRed_green_blue_alpha(1.00, 0.60, 0.141, 1.0);

            // WHY: keep overlay view detached during gameplay for zero GPU/CPU overhead.
            let session_backdrop = NSView::new(mtm);
            session_backdrop.setFrame(frame);
            style_layer(&session_backdrop, 0.039, 0.035, 0.039, 0.60, 0.0, None);
            session_backdrop.setHidden(true);

            let session_card = NSView::new(mtm);
            style_layer(
                &session_card,
                0.075,
                0.067,
                0.071,
                0.97,
                12.0,
                Some((0.969, 0.961, 0.957, 0.12)),
            );
            let session_title = make_display_label(
                mtm,
                NSRect::new(NSPoint::new(20.0, 500.0), NSSize::new(160.0, 24.0)),
                "SESSION",
                18.0,
                &white,
                NSTextAlignment::Left,
            );
            let session_elapsed = make_label(
                mtm,
                NSRect::new(NSPoint::new(220.0, 502.0), NSSize::new(200.0, 20.0)),
                "00:00:00",
                12.5,
                true,
                true,
                &secondary,
                NSTextAlignment::Right,
            );
            session_card.addSubview(&session_title);
            session_card.addSubview(&session_elapsed);

            let bitrate_panel = NSView::new(mtm);
            style_layer(&bitrate_panel, 0.055, 0.055, 0.066, 0.95, 8.0, Some((1.0, 1.0, 1.0, 0.06)));
            let bitrate_title = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 82.0), NSSize::new(120.0, 18.0)),
                "Bitrate",
                12.0,
                true,
                false,
                &secondary,
                NSTextAlignment::Left,
            );
            let bitrate_value = make_label(
                mtm,
                NSRect::new(NSPoint::new(140.0, 82.0), NSSize::new(180.0, 18.0)),
                &format!("{bitrate_mbps} Mbps"),
                13.0,
                true,
                true,
                &white,
                NSTextAlignment::Right,
            );
            bitrate_panel.addSubview(&bitrate_title);
            bitrate_panel.addSubview(&bitrate_value);

            let bitrate_dec_btn = NativePillButton::new(
                mtm,
                "−",
                15.0,
                false,
                &white,
                (0.11, 0.11, 0.14, 1.0),
                (0.17, 0.17, 0.21, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            let bitrate_inc_btn = NativePillButton::new(
                mtm,
                "+",
                15.0,
                false,
                &white,
                (0.11, 0.11, 0.14, 1.0),
                (0.17, 0.17, 0.21, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            let bitrate_track_bg = NSView::new(mtm);
            style_layer(&bitrate_track_bg, 0.149, 0.133, 0.141, 1.0, 2.0, None);
            let bitrate_track_fill = NSView::new(mtm);
            style_layer(&bitrate_track_fill, 1.00, 0.353, 0.122, 1.0, 2.0, None);
            let bitrate_thumb = NSView::new(mtm);
            style_layer(&bitrate_thumb, 0.969, 0.961, 0.957, 1.0, 7.0, Some((1.00, 0.459, 0.247, 0.45)));

            let bitrate_preset_btns = std::array::from_fn(|i| {
                let (_, label, _) = OVERLAY_QUALITY_PRESETS[i];
                NativePillButton::new(
                    mtm,
                    label,
                    11.5,
                    false,
                    &muted_color,
                    (0.10, 0.10, 0.12, 1.0),
                    (0.15, 0.15, 0.19, 1.0),
                    (1.0, 1.0, 1.0, 0.07),
                    6.0,
                )
            });

            session_card.addSubview(&bitrate_panel);
            session_card.addSubview(&bitrate_dec_btn.container);
            session_card.addSubview(&bitrate_inc_btn.container);
            session_card.addSubview(&bitrate_track_bg);
            session_card.addSubview(&bitrate_track_fill);
            session_card.addSubview(&bitrate_thumb);
            for b in &bitrate_preset_btns {
                session_card.addSubview(&b.container);
            }

            let controls_panel = NSView::new(mtm);
            style_layer(&controls_panel, 0.055, 0.055, 0.066, 0.95, 8.0, Some((1.0, 1.0, 1.0, 0.06)));
            let controls_divider = NSView::new(mtm);
            style_layer(&controls_divider, 1.0, 1.0, 1.0, 0.06, 0.0, None);
            let hud_row_label = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 48.0), NSSize::new(180.0, 18.0)),
                "Display HUD",
                12.5,
                true,
                false,
                &white,
                NSTextAlignment::Left,
            );
            let idle_row_label = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 10.0), NSSize::new(180.0, 18.0)),
                "Idle Protection",
                12.5,
                true,
                false,
                &white,
                NSTextAlignment::Left,
            );
            controls_panel.addSubview(&controls_divider);
            controls_panel.addSubview(&hud_row_label);
            controls_panel.addSubview(&idle_row_label);
            session_card.addSubview(&controls_panel);

            let hud_edit_btn = NativePillButton::new_with_symbol(
                mtm,
                "",
                "slider.horizontal.3",
                true,
                11.5,
                &secondary,
                (0.10, 0.10, 0.13, 1.0),
                (0.16, 0.16, 0.21, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            let hud_toggle_btn = NativePillButton::new(
                mtm,
                "Enabled",
                11.5,
                false,
                &white,
                (0.196, 0.086, 0.059, 1.0),
                (0.259, 0.114, 0.075, 1.0),
                (1.00, 0.459, 0.247, 0.85),
                12.0,
            );
            let idle_toggle_btn = NativePillButton::new(
                mtm,
                "Disabled",
                11.5,
                false,
                &muted_color,
                (0.10, 0.10, 0.13, 1.0),
                (0.15, 0.15, 0.19, 1.0),
                (1.0, 1.0, 1.0, 0.08),
                12.0,
            );
            session_card.addSubview(&hud_edit_btn.container);
            session_card.addSubview(&hud_toggle_btn.container);
            session_card.addSubview(&idle_toggle_btn.container);

            let hud_metrics_panel = NSView::new(mtm);
            style_layer(&hud_metrics_panel, 0.055, 0.055, 0.066, 0.95, 8.0, Some((1.0, 1.0, 1.0, 0.06)));
            let hud_metrics_title = make_label(
                mtm,
                NSRect::new(NSPoint::new(10.0, 62.0), NSSize::new(160.0, 16.0)),
                "HUD Elements",
                11.5,
                true,
                false,
                &secondary,
                NSTextAlignment::Left,
            );
            hud_metrics_panel.addSubview(&hud_metrics_title);
            hud_metrics_panel.setHidden(true);
            session_card.addSubview(&hud_metrics_panel);

            let hud_metric_btns = std::array::from_fn(|i| {
                let kind = HudMetricKind::ALL[i];
                let btn = NativePillButton::new_with_symbol(
                    mtm,
                    kind.label(),
                    "eye",
                    false,
                    10.5,
                    &muted_color,
                    (0.08, 0.08, 0.10, 1.0),
                    (0.14, 0.14, 0.18, 1.0),
                    (1.0, 1.0, 1.0, 0.07),
                    5.0,
                );
                btn.set_hidden(true);
                btn
            });
            for b in &hud_metric_btns {
                session_card.addSubview(&b.container);
            }

            let audio_panel = NSView::new(mtm);
            style_layer(&audio_panel, 0.055, 0.055, 0.066, 0.95, 8.0, Some((1.0, 1.0, 1.0, 0.06)));
            let audio_title = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 82.0), NSSize::new(180.0, 16.0)),
                "Audio",
                12.0,
                true,
                false,
                &secondary,
                NSTextAlignment::Left,
            );
            let mic_row_label = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 12.0), NSSize::new(140.0, 18.0)),
                "Microphone",
                12.0,
                true,
                false,
                &white,
                NSTextAlignment::Left,
            );
            audio_panel.addSubview(&audio_title);
            audio_panel.addSubview(&mic_row_label);
            session_card.addSubview(&audio_panel);

            let audio_refresh_btn = NativePillButton::new_with_symbol(
                mtm,
                "",
                "arrow.clockwise",
                true,
                11.0,
                &secondary,
                (0.10, 0.10, 0.13, 1.0),
                (0.16, 0.16, 0.21, 1.0),
                (1.0, 1.0, 1.0, 0.08),
                5.0,
            );
            let audio_output_btn = NativePillButton::new_dropdown(
                mtm,
                &format!("Out: {}", truncate_utf8(output_label, 18)),
                11.0,
                &white,
                (0.10, 0.10, 0.13, 1.0),
                (0.16, 0.16, 0.20, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            let audio_input_btn = NativePillButton::new_dropdown(
                mtm,
                &format!("In: {}", truncate_utf8(input_label, 19)),
                11.0,
                &white,
                (0.10, 0.10, 0.13, 1.0),
                (0.16, 0.16, 0.20, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            let mic_enable_switch = NativeToggleSwitch::new(mtm, mic_enabled);
            let mic_mute_btn = NativePillButton::new_with_symbol(
                mtm,
                "Mute",
                "mic",
                false,
                11.5,
                &white,
                (0.11, 0.11, 0.14, 1.0),
                (0.17, 0.17, 0.21, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            session_card.addSubview(&audio_refresh_btn.container);
            session_card.addSubview(&audio_output_btn.container);
            session_card.addSubview(&audio_input_btn.container);
            session_card.addSubview(&mic_enable_switch.container);
            session_card.addSubview(&mic_mute_btn.container);

            let keybinds_panel = NSView::new(mtm);
            style_layer(&keybinds_panel, 0.055, 0.055, 0.066, 0.95, 8.0, Some((1.0, 1.0, 1.0, 0.06)));
            let keybinds_title = make_label(
                mtm,
                NSRect::new(NSPoint::new(12.0, 12.0), NSSize::new(150.0, 18.0)),
                "Keybindings",
                12.5,
                true,
                false,
                &white,
                NSTextAlignment::Left,
            );
            keybinds_panel.addSubview(&keybinds_title);
            let keybind_row_labels = std::array::from_fn(|i| {
                let lbl = make_label(
                    mtm,
                    NSRect::new(NSPoint::new(12.0, 12.0), NSSize::new(170.0, 18.0)),
                    KeybindAction::ALL[i].label(),
                    11.5,
                    false,
                    false,
                    &secondary,
                    NSTextAlignment::Left,
                );
                lbl.setHidden(true);
                keybinds_panel.addSubview(&lbl);
                lbl
            });
            session_card.addSubview(&keybinds_panel);

            let keybinds_toggle_btn = NativePillButton::new(
                mtm,
                "Customize",
                11.5,
                false,
                &white,
                (0.11, 0.11, 0.14, 1.0),
                (0.17, 0.17, 0.21, 1.0),
                (1.0, 1.0, 1.0, 0.09),
                6.0,
            );
            let keybinds_reset_all_btn = NativePillButton::new(
                mtm,
                "Reset",
                11.0,
                false,
                &secondary,
                (0.10, 0.10, 0.13, 1.0),
                (0.16, 0.16, 0.20, 1.0),
                (1.0, 1.0, 1.0, 0.08),
                6.0,
            );
            keybinds_reset_all_btn.set_hidden(true);
            session_card.addSubview(&keybinds_toggle_btn.container);
            session_card.addSubview(&keybinds_reset_all_btn.container);

            let keybind_capture_btns = std::array::from_fn(|i| {
                let act = KeybindAction::ALL[i];
                let btn = NativePillButton::new(
                    mtm,
                    &keybinds.get(act).display_label(),
                    11.0,
                    true,
                    &white,
                    (0.11, 0.11, 0.14, 1.0),
                    (0.17, 0.17, 0.21, 1.0),
                    (1.0, 1.0, 1.0, 0.10),
                    6.0,
                );
                btn.set_hidden(true);
                btn
            });
            let keybind_reset_btns = std::array::from_fn(|_| {
                let btn = NativePillButton::new_with_symbol(
                    mtm,
                    "",
                    "arrow.counterclockwise",
                    true,
                    11.0,
                    &muted_color,
                    (0.10, 0.10, 0.13, 1.0),
                    (0.16, 0.16, 0.20, 1.0),
                    (1.0, 1.0, 1.0, 0.08),
                    6.0,
                );
                btn.set_hidden(true);
                btn
            });
            for b in &keybind_capture_btns {
                session_card.addSubview(&b.container);
            }
            for b in &keybind_reset_btns {
                session_card.addSubview(&b.container);
            }

            let action_btns = [
                NativePillButton::new(
                    mtm,
                    "Resume",
                    13.0,
                    false,
                    &dark_fg,
                    (1.00, 0.353, 0.122, 1.0),
                    (1.00, 0.459, 0.247, 1.0),
                    (1.00, 0.753, 0.612, 0.24),
                    7.0,
                ),
                NativePillButton::new(
                    mtm,
                    "Disconnect",
                    12.5,
                    false,
                    &white,
                    (0.106, 0.094, 0.102, 1.0),
                    (0.149, 0.133, 0.141, 1.0),
                    (0.969, 0.961, 0.957, 0.10),
                    7.0,
                ),
                NativePillButton::new(
                    mtm,
                    "End Session",
                    12.5,
                    false,
                    &rose_color,
                    (0.831, 0.118, 0.169, 0.14),
                    (0.831, 0.118, 0.169, 0.28),
                    (0.831, 0.118, 0.169, 0.42),
                    7.0,
                ),
            ];
            for b in &action_btns {
                session_card.addSubview(&b.container);
            }

            let bottom_divider = NSView::new(mtm);
            style_layer(&bottom_divider, 1.0, 1.0, 1.0, 0.08, 0.0, None);
            let bottom_stats_label = make_label(
                mtm,
                NSRect::new(NSPoint::new(20.0, 32.0), NSSize::new(408.0, 16.0)),
                &format!("{bitrate_mbps}.0 Mbps  |  --  |  {server_name}"),
                11.5,
                false,
                true,
                &secondary,
                NSTextAlignment::Center,
            );
            let sid_short = if session_id.is_empty() {
                "Session: —".to_string()
            } else {
                format!("Session: {}", truncate_utf8(session_id, 32))
            };
            let bottom_session_label = make_label(
                mtm,
                NSRect::new(NSPoint::new(20.0, 10.0), NSSize::new(374.0, 18.0)),
                &sid_short,
                11.0,
                false,
                true,
                &muted_color,
                NSTextAlignment::Left,
            );
            bottom_session_label.setUsesSingleLineMode(true);
            let measured_sid_w = bottom_session_label
                .sizeThatFits(NSSize::new(376.0, 24.0))
                .width
                .ceil()
                .clamp(40.0, 376.0) as u16;
            let copy_session_btn = NativePillButton::new_with_symbol(
                mtm,
                "",
                "doc.on.doc",
                true,
                11.0,
                &secondary,
                (0.11, 0.11, 0.14, 1.0),
                (0.17, 0.17, 0.22, 1.0),
                (1.0, 1.0, 1.0, 0.10),
                5.0,
            );
            session_card.addSubview(&bottom_divider);
            session_card.addSubview(&bottom_stats_label);
            session_card.addSubview(&bottom_session_label);
            session_card.addSubview(&copy_session_btn.container);

            session_backdrop.addSubview(&session_card);

            let audio_dropdown_panel = NSView::new(mtm);
            style_layer(
                &audio_dropdown_panel,
                0.095,
                0.095,
                0.115,
                0.99,
                8.0,
                Some((1.0, 1.0, 1.0, 0.18)),
            );
            audio_dropdown_panel.setHidden(true);
            let audio_dropdown_item_btns = std::array::from_fn(|_| {
                let btn = NativePillButton::new_left_aligned(
                    mtm,
                    "System Default",
                    11.5,
                    &white,
                    (0.0, 0.0, 0.0, 0.0),
                    (0.16, 0.16, 0.21, 1.0),
                    (0.0, 0.0, 0.0, 0.0),
                    5.0,
                );
                btn.set_hidden(true);
                audio_dropdown_panel.addSubview(&btn.container);
                btn
            });
            session_backdrop.addSubview(&audio_dropdown_panel);

            let confirm_backdrop = NSView::new(mtm);
            confirm_backdrop.setFrame(frame);
            style_layer(&confirm_backdrop, 0.01, 0.01, 0.015, 0.62, 0.0, None);
            confirm_backdrop.setHidden(true);

            let confirm_card = NSView::new(mtm);
            style_layer(
                &confirm_card,
                0.090,
                0.090,
                0.106,
                0.99,
                12.0,
                Some((0.92, 0.34, 0.38, 0.45)),
            );
            let confirm_title = make_display_label(
                mtm,
                NSRect::new(NSPoint::new(24.0, 116.0), NSSize::new(320.0, 22.0)),
                "END SESSION?",
                16.5,
                &white,
                NSTextAlignment::Center,
            );
            let confirm_body = make_label(
                mtm,
                NSRect::new(NSPoint::new(24.0, 64.0), NSSize::new(320.0, 40.0)),
                "Are you sure you want to end this session?\nUnsaved game progress may be lost.",
                12.5,
                false,
                false,
                &secondary,
                NSTextAlignment::Center,
            );
            confirm_body.setMaximumNumberOfLines(0);
            confirm_body.setPreferredMaxLayoutWidth(320.0);
            let confirm_cancel_btn = NativePillButton::new(
                mtm,
                "Cancel",
                12.5,
                false,
                &white,
                (0.13, 0.13, 0.16, 1.0),
                (0.19, 0.19, 0.23, 1.0),
                (1.0, 1.0, 1.0, 0.12),
                7.0,
            );
            let confirm_end_btn = NativePillButton::new(
                mtm,
                "End Session",
                12.5,
                false,
                &white,
                (0.82, 0.22, 0.27, 1.0),
                (0.92, 0.28, 0.33, 1.0),
                (1.0, 0.50, 0.54, 0.45),
                7.0,
            );
            confirm_card.addSubview(&confirm_title);
            confirm_card.addSubview(&confirm_body);
            confirm_card.addSubview(&confirm_cancel_btn.container);
            confirm_card.addSubview(&confirm_end_btn.container);
            confirm_backdrop.addSubview(&confirm_card);
            session_backdrop.addSubview(&confirm_backdrop);

            let inactivity_backdrop = NSView::new(mtm);
            inactivity_backdrop.setFrame(frame);
            style_layer(&inactivity_backdrop, 0.02, 0.02, 0.025, 0.66, 0.0, None);
            inactivity_backdrop.setHidden(true);

            let inactivity_card = NSView::new(mtm);
            style_layer(
                &inactivity_card,
                0.082,
                0.082,
                0.094,
                0.97,
                12.0,
                Some((0.92, 0.70, 0.22, 0.45)),
            );
            let inactivity_title = make_label(
                mtm,
                NSRect::new(NSPoint::new(22.0, 138.0), NSSize::new(368.0, 24.0)),
                "Inactivity Warning",
                17.0,
                true,
                false,
                &amber_color,
                NSTextAlignment::Center,
            );
            let inactivity_countdown = make_label(
                mtm,
                NSRect::new(NSPoint::new(22.0, 102.0), NSSize::new(368.0, 22.0)),
                "Closing in 60s",
                14.0,
                true,
                true,
                &white,
                NSTextAlignment::Center,
            );
            let inactivity_hint = make_label(
                mtm,
                NSRect::new(NSPoint::new(22.0, 74.0), NSSize::new(368.0, 18.0)),
                "Space / Enter to stay connected",
                11.0,
                false,
                false,
                &muted_color,
                NSTextAlignment::Center,
            );
            inactivity_card.addSubview(&inactivity_title);
            inactivity_card.addSubview(&inactivity_countdown);
            inactivity_card.addSubview(&inactivity_hint);

            let inactivity_btns = [
                NativePillButton::new(
                    mtm,
                    "I am here",
                    13.0,
                    false,
                    &dark_fg,
                    (1.00, 0.353, 0.122, 1.0),
                    (1.00, 0.459, 0.247, 1.0),
                    (1.00, 0.753, 0.612, 0.24),
                    7.0,
                ),
                NativePillButton::new(
                    mtm,
                    "End Session",
                    13.0,
                    false,
                    &rose_color,
                    (0.831, 0.118, 0.169, 0.14),
                    (0.831, 0.118, 0.169, 0.26),
                    (0.831, 0.118, 0.169, 0.40),
                    7.0,
                ),
            ];
            for b in &inactivity_btns {
                inactivity_card.addSubview(&b.container);
            }
            inactivity_backdrop.addSubview(&inactivity_card);

            let reason = NSString::from_str("Quasar low-latency real-time game stream");
            let activity_token = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInteractive | NSActivityOptions::IdleDisplaySleepDisabled,
                &reason,
            );

            let layout_state = OverlayLayoutState {
                session_label_w: measured_sid_w,
                ..OverlayLayoutState::default()
            };
            let layout = OverlayLayout::compute(frame.size.width, frame.size.height, layout_state);
            let mut this = Self {
                content_view,
                overlay_stream_host,
                overlay_mode_active: false,
                saved_root_layer,
                saved_has_shadow,
                session_backdrop,
                session_card,
                session_title,
                session_elapsed,
                bitrate_panel,
                bitrate_title,
                bitrate_value,
                bitrate_dec_btn,
                bitrate_inc_btn,
                bitrate_track_bg,
                bitrate_track_fill,
                bitrate_thumb,
                bitrate_preset_btns,
                controls_panel,
                controls_divider,
                hud_row_label,
                hud_edit_btn,
                hud_toggle_btn,
                idle_row_label,
                idle_toggle_btn,
                hud_metrics_panel,
                hud_metrics_title,
                hud_metric_btns,
                audio_panel,
                audio_title,
                audio_refresh_btn,
                audio_output_btn,
                audio_input_btn,
                mic_row_label,
                mic_enable_switch,
                mic_mute_btn,
                audio_dropdown_panel,
                audio_dropdown_item_btns,
                keybinds_panel,
                keybinds_title,
                keybinds_toggle_btn,
                keybinds_reset_all_btn,
                keybind_row_labels,
                keybind_capture_btns,
                keybind_reset_btns,
                action_btns,
                bottom_divider,
                bottom_stats_label,
                bottom_session_label,
                copy_session_btn,
                confirm_backdrop,
                confirm_card,
                confirm_title,
                confirm_body,
                confirm_cancel_btn,
                confirm_end_btn,
                inactivity_backdrop,
                inactivity_card,
                inactivity_title,
                inactivity_countdown,
                inactivity_hint,
                inactivity_btns,
                last_session_hover: None,
                last_inactivity_hover: None,
                layout_state,
                last_win_size: (frame.size.width, frame.size.height),
                last_card_rect: layout.session_card,
                last_track_rect: layout.bitrate_track,
                current_bitrate_mbps: bitrate_mbps,
                current_quality: quality_preset,
                layer_ptr,
                activity_token,
            };
            this.layout_overlays(frame.size.width, frame.size.height);
            this.set_hud_visible(show_hud);
            this.set_all_hud_metrics(hud_metrics);
            this.set_auto_anti_idle_label(auto_anti_idle);
            this.set_mic_state(mic_enabled, mic_muted);
            this.set_bitrate_display(bitrate_mbps, quality_preset);
            this.set_keybinds_state(keybinds, None);
            this
        }

        pub fn set_layout_state(&mut self, state: OverlayLayoutState) {
            self.layout_state = state;
            let (w, h) = self.last_win_size;
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    self.layout_overlays(w, h);
                    let bright = NSColor::colorWithSRGBRed_green_blue_alpha(0.969, 0.961, 0.957, 1.0);
                    let secondary = NSColor::colorWithSRGBRed_green_blue_alpha(0.722, 0.690, 0.698, 1.0);
                    let edit_hovered = self.last_session_hover == Some(SessionOverlayAction::ToggleHudElementsPanel);
                    if state.hud_expanded {
                        self.hud_edit_btn.set_palette(
                            (0.196, 0.086, 0.059, 1.0),
                            (0.259, 0.114, 0.075, 1.0),
                            (1.00, 0.459, 0.247, 0.90),
                            &bright,
                            edit_hovered,
                        );
                    } else {
                        self.hud_edit_btn.set_palette(
                            (0.106, 0.094, 0.102, 1.0),
                            (0.149, 0.133, 0.141, 1.0),
                            (0.969, 0.961, 0.957, 0.09),
                            &secondary,
                            edit_hovered,
                        );
                    }
                    self.keybinds_toggle_btn
                        .set_title(if state.keybinds_expanded { "Done" } else { "Customize" });
                    let kb_hovered = self.last_session_hover == Some(SessionOverlayAction::ToggleKeybindsPanel);
                    if state.keybinds_expanded {
                        self.keybinds_toggle_btn.set_palette(
                            (0.196, 0.086, 0.059, 1.0),
                            (0.259, 0.114, 0.075, 1.0),
                            (1.00, 0.459, 0.247, 0.90),
                            &bright,
                            kb_hovered,
                        );
                    } else {
                        self.keybinds_toggle_btn.set_palette(
                            (0.106, 0.094, 0.102, 1.0),
                            (0.149, 0.133, 0.141, 1.0),
                            (0.969, 0.961, 0.957, 0.09),
                            &bright,
                            kb_hovered,
                        );
                    }
                });
            });
        }

        pub fn measured_session_label_width(&self) -> u16 {
            self.layout_state.session_label_w
        }

        fn layout_overlays(&mut self, win_w: f64, win_h: f64) {
            self.last_win_size = (win_w, win_h);
            let full = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(win_w, win_h));
            let layout = OverlayLayout::compute(win_w, win_h, self.layout_state);
            self.last_card_rect = layout.session_card;
            self.last_track_rect = layout.bitrate_track;

            self.session_backdrop.setFrame(full);
            let sc = layout.session_card;
            self.session_card.setFrame(to_nsrect(sc, win_h));
            let header_cy = 27.0;
            place_label_centered_y(&self.session_title, 20.0, header_cy, 160.0, sc.h);
            place_label_centered_y(&self.session_elapsed, 180.0, header_cy, sc.w - 200.0, sc.h);

            let rel = |r: LogicalRect| LogicalRect {
                x: r.x - sc.x,
                y: r.y - sc.y,
                w: r.w,
                h: r.h,
            };

            let bp = rel(layout.bitrate_panel);
            self.bitrate_panel.setFrame(to_nsrect(bp, sc.h));
            let bp_hdr_cy = 19.0;
            place_label_centered_y(&self.bitrate_title, 12.0, bp_hdr_cy, 120.0, bp.h);
            place_label_centered_y(&self.bitrate_value, 132.0, bp_hdr_cy, bp.w - 144.0, bp.h);
            self.bitrate_dec_btn.set_frame_in_parent(rel(layout.bitrate_dec), sc.h);
            self.bitrate_inc_btn.set_frame_in_parent(rel(layout.bitrate_inc), sc.h);
            for (idx, (_, rect)) in layout.bitrate_presets.iter().enumerate() {
                self.bitrate_preset_btns[idx].set_frame_in_parent(rel(*rect), sc.h);
            }
            self.update_bitrate_slider_geometry();

            let cp = rel(layout.controls_panel);
            self.controls_panel.setFrame(to_nsrect(cp, sc.h));
            self.controls_divider.setFrame(to_nsrect(
                LogicalRect { x: 12.0, y: 39.0, w: cp.w - 24.0, h: 1.0 },
                cp.h,
            ));
            let hud_cy = (layout.hud_toggle_btn.y - layout.controls_panel.y) + layout.hud_toggle_btn.h * 0.5;
            let idle_cy = (layout.idle_toggle_btn.y - layout.controls_panel.y) + layout.idle_toggle_btn.h * 0.5;
            place_label_centered_y(&self.hud_row_label, 12.0, hud_cy, 180.0, cp.h);
            place_label_centered_y(&self.idle_row_label, 12.0, idle_cy, 180.0, cp.h);
            self.hud_edit_btn.set_frame_in_parent(rel(layout.hud_edit_btn), sc.h);
            self.hud_toggle_btn.set_frame_in_parent(rel(layout.hud_toggle_btn), sc.h);
            self.idle_toggle_btn.set_frame_in_parent(rel(layout.idle_toggle_btn), sc.h);

            let show_hud_drawer = self.layout_state.hud_expanded;
            self.hud_metrics_panel.setHidden(!show_hud_drawer);
            for b in &self.hud_metric_btns {
                b.set_hidden(!show_hud_drawer);
            }
            if show_hud_drawer {
                let hp = rel(layout.hud_metrics_panel);
                self.hud_metrics_panel.setFrame(to_nsrect(hp, sc.h));
                place_label_centered_y(&self.hud_metrics_title, 10.0, 14.5, hp.w - 20.0, hp.h);
                for (idx, (_, rect)) in layout.hud_metric_buttons.iter().enumerate() {
                    self.hud_metric_btns[idx].set_frame_in_parent(rel(*rect), sc.h);
                }
            }

            let ap = rel(layout.audio_panel);
            self.audio_panel.setFrame(to_nsrect(ap, sc.h));
            let audio_hdr_cy = (layout.audio_refresh_btn.y - layout.audio_panel.y) + layout.audio_refresh_btn.h * 0.5;
            let mic_cy = (layout.mic_mute_btn.y - layout.audio_panel.y) + layout.mic_mute_btn.h * 0.5;
            place_label_centered_y(&self.audio_title, 12.0, audio_hdr_cy, 200.0, ap.h);
            place_label_centered_y(&self.mic_row_label, 12.0, mic_cy, 160.0, ap.h);
            self.audio_refresh_btn
                .set_frame_in_parent(rel(layout.audio_refresh_btn), sc.h);
            self.audio_output_btn
                .set_frame_in_parent(rel(layout.audio_output_btn), sc.h);
            self.audio_input_btn
                .set_frame_in_parent(rel(layout.audio_input_btn), sc.h);
            self.mic_enable_switch
                .set_frame_in_parent(rel(layout.mic_enable_btn), sc.h);
            self.mic_mute_btn.set_frame_in_parent(rel(layout.mic_mute_btn), sc.h);

            let dd_open = self.layout_state.audio_dropdown.is_some();
            self.audio_dropdown_panel.setHidden(!dd_open);
            if dd_open {
                let ddp = layout.audio_dropdown_panel;
                self.audio_dropdown_panel.setFrame(to_nsrect(ddp, win_h));
                let count = self.layout_state.dropdown_item_count.clamp(1, MAX_AUDIO_DROPDOWN_ITEMS);
                for i in 0..MAX_AUDIO_DROPDOWN_ITEMS {
                    if i < count {
                        let r = layout.audio_dropdown_items[i];
                        let local = LogicalRect {
                            x: r.x - ddp.x,
                            y: r.y - ddp.y,
                            w: r.w,
                            h: r.h,
                        };
                        self.audio_dropdown_item_btns[i].set_frame_in_parent(local, ddp.h);
                        self.audio_dropdown_item_btns[i].set_hidden(false);
                    } else {
                        self.audio_dropdown_item_btns[i].set_hidden(true);
                    }
                }
            }

            let kbp = rel(layout.keybinds_panel);
            self.keybinds_panel.setFrame(to_nsrect(kbp, sc.h));
            let kb_hdr_cy = (layout.keybinds_toggle_btn.y - layout.keybinds_panel.y) + layout.keybinds_toggle_btn.h * 0.5;
            place_label_centered_y(&self.keybinds_title, 12.0, kb_hdr_cy, 150.0, kbp.h);
            self.keybinds_toggle_btn
                .set_frame_in_parent(rel(layout.keybinds_toggle_btn), sc.h);
            let show_kb = self.layout_state.keybinds_expanded;
            self.keybinds_reset_all_btn.set_hidden(!show_kb);
            if show_kb {
                self.keybinds_reset_all_btn
                    .set_frame_in_parent(rel(layout.keybinds_reset_all_btn), sc.h);
            }
            for i in 0..4 {
                self.keybind_row_labels[i].setHidden(!show_kb);
                self.keybind_capture_btns[i].set_hidden(!show_kb);
                self.keybind_reset_btns[i].set_hidden(!show_kb);
                if show_kb {
                    let cap_r = layout.keybind_capture_btns[i].1;
                    let row_cy = (cap_r.y - layout.keybinds_panel.y) + cap_r.h * 0.5;
                    place_label_centered_y(&self.keybind_row_labels[i], 12.0, row_cy, 196.0, kbp.h);
                    self.keybind_capture_btns[i].set_frame_in_parent(rel(cap_r), sc.h);
                    self.keybind_reset_btns[i].set_frame_in_parent(rel(layout.keybind_reset_btns[i].1), sc.h);
                }
            }

            for (idx, (_, rect)) in layout.action_buttons.iter().enumerate() {
                self.action_btns[idx].set_frame_in_parent(rel(*rect), sc.h);
            }

            self.bottom_divider.setFrame(to_nsrect(
                LogicalRect { x: 20.0, y: layout.bottom_divider_y - sc.y, w: sc.w - 40.0, h: 1.0 },
                sc.h,
            ));
            let stats_r = rel(layout.bottom_stats_rect);
            place_label_centered_y(
                &self.bottom_stats_label,
                stats_r.x,
                stats_r.y + stats_r.h * 0.5,
                stats_r.w,
                sc.h,
            );
            let sid_r = rel(layout.bottom_session_rect);
            let copy_r = rel(layout.copy_session_btn);
            let sid_cy = copy_r.y + copy_r.h * 0.5;
            place_label_centered_y(&self.bottom_session_label, sid_r.x, sid_cy, sid_r.w + 2.0, sc.h);
            self.copy_session_btn.set_frame_in_parent(copy_r, sc.h);

            self.confirm_backdrop.setFrame(full);
            self.confirm_backdrop.setHidden(!self.layout_state.confirm_end);
            let cc = layout.confirm_card;
            self.confirm_card.setFrame(to_nsrect(cc, win_h));
            let text_w = cc.w - 48.0;
            self.confirm_body.setPreferredMaxLayoutWidth(text_w);
            let title_fit = self.confirm_title.sizeThatFits(NSSize::new(text_w, 40.0));
            let title_h = title_fit.height.clamp(18.0, 28.0);
            let title_y = 22.0;
            self.confirm_title.setFrame(to_nsrect(
                LogicalRect { x: 24.0, y: title_y, w: text_w, h: title_h },
                cc.h,
            ));
            let c_rel = |r: LogicalRect| LogicalRect {
                x: r.x - cc.x,
                y: r.y - cc.y,
                w: r.w,
                h: r.h,
            };
            let cancel_rel = c_rel(layout.confirm_cancel_btn);
            let end_rel = c_rel(layout.confirm_end_btn);
            let body_fit = self.confirm_body.sizeThatFits(NSSize::new(text_w, 90.0));
            let body_h = body_fit.height.clamp(28.0, 56.0);
            let body_area_top = title_y + title_h + 4.0;
            let body_area_bottom = cancel_rel.y - 6.0;
            let body_y = (body_area_top + ((body_area_bottom - body_area_top - body_h) * 0.5).max(0.0)).round();
            self.confirm_body.setFrame(to_nsrect(
                LogicalRect { x: 24.0, y: body_y, w: text_w, h: body_h },
                cc.h,
            ));
            self.confirm_cancel_btn.set_frame_in_parent(cancel_rel, cc.h);
            self.confirm_end_btn.set_frame_in_parent(end_rel, cc.h);

            self.inactivity_backdrop.setFrame(full);
            let ic = layout.inactivity_card;
            self.inactivity_card.setFrame(to_nsrect(ic, win_h));
            place_label_centered_y(&self.inactivity_title, 22.0, 32.0, ic.w - 44.0, ic.h);
            place_label_centered_y(&self.inactivity_countdown, 22.0, 64.0, ic.w - 44.0, ic.h);
            place_label_centered_y(&self.inactivity_hint, 22.0, 92.0, ic.w - 44.0, ic.h);
            for (idx, (_, rect)) in layout.inactivity_buttons.iter().enumerate() {
                let local = LogicalRect {
                    x: rect.x - ic.x,
                    y: rect.y - ic.y,
                    w: rect.w,
                    h: rect.h,
                };
                self.inactivity_btns[idx].set_frame_in_parent(local, ic.h);
            }
        }

        fn update_bitrate_slider_geometry(&self) {
            let sc = self.last_card_rect;
            let tr = self.last_track_rect;
            let local_x = tr.x - sc.x;
            let local_cy = (tr.y - sc.y) + tr.h * 0.5;
            let bar_h = 6.0;
            let bar_y = local_cy - bar_h * 0.5;
            let span = (MAX_STREAM_BITRATE_MBPS - MIN_STREAM_BITRATE_MBPS) as f64;
            let frac = ((self.current_bitrate_mbps.saturating_sub(MIN_STREAM_BITRATE_MBPS)) as f64 / span)
                .clamp(0.0, 1.0);
            let fill_w = (tr.w * frac).max(6.0);
            let thumb_d = 14.0;
            let thumb_x = (local_x + tr.w * frac - thumb_d * 0.5).clamp(local_x, local_x + tr.w - thumb_d);

            self.bitrate_track_bg.setFrame(to_nsrect(
                LogicalRect { x: local_x, y: bar_y, w: tr.w, h: bar_h },
                sc.h,
            ));
            self.bitrate_track_fill.setFrame(to_nsrect(
                LogicalRect { x: local_x, y: bar_y, w: fill_w, h: bar_h },
                sc.h,
            ));
            self.bitrate_thumb.setFrame(to_nsrect(
                LogicalRect { x: thumb_x, y: local_cy - thumb_d * 0.5, w: thumb_d, h: thumb_d },
                sc.h,
            ));
        }

        fn apply_drawable_size(layer_ptr: usize, width: u32, height: u32) {
            let layer_obj: &AnyObject = unsafe { &*(layer_ptr as *mut AnyObject) };
            let sz = NSSize::new(width.max(1) as f64, height.max(1) as f64);
            unsafe {
                let _: () = msg_send![layer_obj, setDrawableSize: sz];
            }
        }

        fn set_overlay_host_mode(&mut self, active: bool) {
            if self.overlay_mode_active == active {
                return;
            }
            let bounds = self.content_view.bounds();
            quasar_media::ffi::retain(self.layer_ptr as *const _);
            let layer_ret: Retained<CALayer> =
                unsafe { Retained::from_raw(self.layer_ptr as *mut CALayer) }.expect("CAMetalLayer");
            let scale = layer_ret.contentsScale();
            if active {
                // WHY: AppKit skips layer-backed subview trees on layer-hosting views, so temporarily wrap CAMetalLayer in a subview only while an overlay is open.
                self.content_view.setLayer(None);
                self.content_view.setWantsLayer(false);
                self.content_view.setWantsLayer(true);
                self.overlay_stream_host.setFrame(bounds);
                Self::host_layer(&self.overlay_stream_host, &layer_ret, bounds, scale);
                self.content_view.addSubview(&self.overlay_stream_host);
            } else {
                self.overlay_stream_host.removeFromSuperview();
                self.overlay_stream_host.setLayer(None);
                self.overlay_stream_host.setWantsLayer(false);
                Self::host_layer(&self.content_view, &layer_ret, bounds, scale);
            }
            self.overlay_mode_active = active;
        }

        pub fn overlay_mode_active(&self) -> bool {
            self.overlay_mode_active
        }

        pub fn resize(&mut self, phys_width: u32, phys_height: u32, scale: f64) {
            let lw = phys_width as f64 / scale.max(0.5);
            let lh = phys_height as f64 / scale.max(0.5);
            let logical = NSSize::new(lw, lh);
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), logical);
            Self::with_disabled_ca_actions(|| {
                if self.overlay_mode_active {
                    self.overlay_stream_host.setFrame(frame);
                }
                let layer_obj: &AnyObject = unsafe { &*(self.layer_ptr as *mut AnyObject) };
                unsafe {
                    let _: () = msg_send![layer_obj, setFrame: frame];
                    let _: () = msg_send![layer_obj, setContentsScale: scale];
                }
                self.layout_overlays(lw, lh);
            });
        }

        pub fn set_hud_visible(&mut self, visible: bool) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    let (base, hover, border, fg) = if visible {
                        (
                            (0.196, 0.086, 0.059, 1.0),
                            (0.259, 0.114, 0.075, 1.0),
                            (1.00, 0.459, 0.247, 0.85),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.969, 0.961, 0.957, 1.0),
                        )
                    } else {
                        (
                            (0.106, 0.094, 0.102, 1.0),
                            (0.149, 0.133, 0.141, 1.0),
                            (0.969, 0.961, 0.957, 0.08),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.604, 0.573, 0.580, 1.0),
                        )
                    };
                    self.hud_toggle_btn.set_title(if visible { "Enabled" } else { "Disabled" });
                    let hovered = self.last_session_hover == Some(SessionOverlayAction::ToggleHud);
                    self.hud_toggle_btn.set_palette(base, hover, border, &fg, hovered);
                });
            });
        }

        pub fn set_hud_metric_state(&mut self, kind: HudMetricKind, enabled: bool) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    let (base, hover, border, fg, sym) = if enabled {
                        (
                            (0.196, 0.086, 0.059, 1.0),
                            (0.259, 0.114, 0.075, 1.0),
                            (1.00, 0.459, 0.247, 0.85),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.969, 0.961, 0.957, 1.0),
                            "eye",
                        )
                    } else {
                        (
                            (0.075, 0.067, 0.071, 1.0),
                            (0.125, 0.110, 0.118, 1.0),
                            (0.969, 0.961, 0.957, 0.07),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.48, 0.45, 0.46, 1.0),
                            "eye.slash",
                        )
                    };
                    let hovered = self.last_session_hover == Some(SessionOverlayAction::ToggleHudMetric(kind));
                    let btn = &mut self.hud_metric_btns[kind.index()];
                    btn.set_symbol(sym, &fg);
                    btn.set_palette(base, hover, border, &fg, hovered);
                });
            });
        }

        pub fn set_all_hud_metrics(&mut self, metrics: &HudMetrics) {
            for kind in HudMetricKind::ALL {
                self.set_hud_metric_state(kind, kind.get(metrics));
            }
        }

        pub fn set_auto_anti_idle_label(&mut self, enabled: bool) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    let (base, hover, border, fg) = if enabled {
                        (
                            (0.12, 0.42, 0.25, 1.0),
                            (0.16, 0.52, 0.31, 1.0),
                            (0.24, 0.81, 0.49, 0.75),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 1.0, 0.96, 1.0),
                        )
                    } else {
                        (
                            (0.10, 0.10, 0.13, 1.0),
                            (0.15, 0.15, 0.19, 1.0),
                            (1.0, 1.0, 1.0, 0.08),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.56, 0.56, 0.62, 1.0),
                        )
                    };
                    self.idle_toggle_btn.set_title(if enabled { "Enabled" } else { "Disabled" });
                    let hovered = self.last_session_hover == Some(SessionOverlayAction::ToggleAutoAntiIdle);
                    self.idle_toggle_btn.set_palette(base, hover, border, &fg, hovered);
                });
            });
        }

        pub fn set_mic_state(&mut self, enabled: bool, muted: bool) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    self.mic_enable_switch.set_on(enabled);
                    let en_hov = self.last_session_hover == Some(SessionOverlayAction::ToggleMicEnabled);
                    self.mic_enable_switch.set_hovered(en_hov);

                    let (m_title, m_sym, m_base, m_hover, m_border, m_fg) = if muted {
                        (
                            "Muted",
                            "mic.slash",
                            (0.91, 0.33, 0.36, 0.18),
                            (0.91, 0.33, 0.36, 0.30),
                            (0.91, 0.33, 0.36, 0.55),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.96, 0.44, 0.47, 1.0),
                        )
                    } else if enabled {
                        (
                            "Mute",
                            "mic",
                            (0.11, 0.11, 0.14, 1.0),
                            (0.17, 0.17, 0.21, 1.0),
                            (1.0, 1.0, 1.0, 0.12),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.95, 0.97, 1.0),
                        )
                    } else {
                        (
                            "Mute",
                            "mic",
                            (0.09, 0.09, 0.11, 0.8),
                            (0.13, 0.13, 0.16, 0.8),
                            (1.0, 1.0, 1.0, 0.06),
                            NSColor::colorWithSRGBRed_green_blue_alpha(0.45, 0.45, 0.50, 1.0),
                        )
                    };
                    self.mic_mute_btn.set_title(m_title);
                    self.mic_mute_btn.set_symbol(m_sym, &m_fg);
                    let m_hov = self.last_session_hover == Some(SessionOverlayAction::ToggleMicMute);
                    self.mic_mute_btn
                        .set_palette(m_base, m_hover, m_border, &m_fg, m_hov);
                });
            });
        }

        pub fn set_audio_device_labels(&self, output_name: &str, input_name: &str) {
            autoreleasepool(|_| {
                self.audio_output_btn
                    .set_title(&format!("Out: {}", truncate_utf8(output_name, 18)));
                self.audio_input_btn
                    .set_title(&format!("In: {}", truncate_utf8(input_name, 19)));
            });
        }

        pub fn set_audio_dropdown_items(&mut self, items: &[(String, bool)]) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    let bright = NSColor::colorWithSRGBRed_green_blue_alpha(0.969, 0.961, 0.957, 1.0);
                    let normal = NSColor::colorWithSRGBRed_green_blue_alpha(0.84, 0.82, 0.83, 1.0);
                    for (i, btn) in self.audio_dropdown_item_btns.iter_mut().enumerate() {
                        if let Some((name, selected)) = items.get(i) {
                            btn.set_title(truncate_utf8(name, 28));
                            let hovered = matches!(
                                self.last_session_hover,
                                Some(SessionOverlayAction::SelectAudioDevice(_, idx)) if idx == i
                            );
                            if *selected {
                                btn.set_palette(
                                    (0.196, 0.086, 0.059, 1.0),
                                    (0.259, 0.114, 0.075, 1.0),
                                    (1.00, 0.459, 0.247, 0.85),
                                    &bright,
                                    hovered,
                                );
                            } else {
                                btn.set_palette(
                                    (0.0, 0.0, 0.0, 0.0),
                                    (0.149, 0.133, 0.141, 1.0),
                                    (0.0, 0.0, 0.0, 0.0),
                                    &normal,
                                    hovered,
                                );
                            }
                        }
                    }
                });
            });
        }

        pub fn set_keybinds_state(&mut self, keybinds: &Keybinds, capturing: Option<KeybindAction>) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    let bright = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 1.0);
                    let secondary = NSColor::colorWithSRGBRed_green_blue_alpha(0.75, 0.75, 0.80, 1.0);
                    let muted = NSColor::colorWithSRGBRed_green_blue_alpha(0.42, 0.42, 0.48, 1.0);
                    for (i, act) in KeybindAction::ALL.iter().copied().enumerate() {
                        let is_cap = capturing == Some(act);
                        let is_def = keybinds.is_default_for(act);
                        let text = if is_cap {
                            "Press keys...".to_string()
                        } else {
                            keybinds.get(act).display_label()
                        };
                        self.keybind_capture_btns[i].set_title(&text);
                        let cap_hov = self.last_session_hover == Some(SessionOverlayAction::StartCaptureKeybind(act));
                        if is_cap {
                            self.keybind_capture_btns[i].set_palette(
                                (0.196, 0.086, 0.059, 1.0),
                                (0.259, 0.114, 0.075, 1.0),
                                (1.00, 0.459, 0.247, 0.95),
                                &bright,
                                cap_hov,
                            );
                        } else {
                            self.keybind_capture_btns[i].set_palette(
                                (0.106, 0.094, 0.102, 1.0),
                                (0.149, 0.133, 0.141, 1.0),
                                (0.969, 0.961, 0.957, 0.10),
                                &bright,
                                cap_hov,
                            );
                        }
                        let rst_hov = self.last_session_hover == Some(SessionOverlayAction::ResetKeybind(act));
                        let rst_fg = if is_def { &muted } else { &secondary };
                        self.keybind_reset_btns[i].set_palette(
                            (0.10, 0.10, 0.13, 1.0),
                            (0.16, 0.16, 0.20, 1.0),
                            (1.0, 1.0, 1.0, 0.08),
                            rst_fg,
                            rst_hov,
                        );
                    }
                });
            });
        }

        pub fn set_bitrate_display(&mut self, mbps: u32, quality: QualityPreset) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    self.current_bitrate_mbps = mbps;
                    self.current_quality = quality;
                    self.bitrate_value
                        .setStringValue(&NSString::from_str(&format!("{mbps} Mbps")));
                    let bright = NSColor::colorWithSRGBRed_green_blue_alpha(0.969, 0.961, 0.957, 1.0);
                    let muted = NSColor::colorWithSRGBRed_green_blue_alpha(0.604, 0.573, 0.580, 1.0);
                    for (idx, (preset, _, _)) in OVERLAY_QUALITY_PRESETS.iter().enumerate() {
                        let active = *preset == quality;
                        let hovered = self.last_session_hover == Some(SessionOverlayAction::BitratePreset(idx));
                        if active {
                            self.bitrate_preset_btns[idx].set_palette(
                                (0.196, 0.086, 0.059, 1.0),
                                (0.259, 0.114, 0.075, 1.0),
                                (1.00, 0.459, 0.247, 0.90),
                                &bright,
                                hovered,
                            );
                        } else {
                            self.bitrate_preset_btns[idx].set_palette(
                                (0.094, 0.082, 0.086, 1.0),
                                (0.149, 0.133, 0.141, 1.0),
                                (0.969, 0.961, 0.957, 0.07),
                                &muted,
                                hovered,
                            );
                        }
                    }
                    self.update_bitrate_slider_geometry();
                });
            });
        }

        pub fn set_elapsed_text(&self, text: &str) {
            autoreleasepool(|_| {
                self.session_elapsed.setStringValue(&NSString::from_str(text));
            });
        }

        pub fn set_bottom_telemetry(&self, bitrate_mbps: f64, ping_ms: Option<f64>, server: &str) {
            let ping_str = ping_ms.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "--".into());
            let line = format!("{bitrate_mbps:.1} Mbps  |  {ping_str}  |  {}", truncate_utf8(server, 22));
            autoreleasepool(|_| {
                self.bottom_stats_label.setStringValue(&NSString::from_str(&line));
            });
        }

        pub fn set_copy_feedback(&mut self, copied: bool) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    let hovered = self.last_session_hover == Some(SessionOverlayAction::CopySessionId);
                    if copied {
                        let green = NSColor::colorWithSRGBRed_green_blue_alpha(0.24, 0.81, 0.49, 1.0);
                        self.copy_session_btn.set_symbol("checkmark", &green);
                        self.copy_session_btn.set_palette(
                            (0.12, 0.38, 0.22, 1.0),
                            (0.15, 0.45, 0.27, 1.0),
                            (0.24, 0.81, 0.49, 0.75),
                            &green,
                            hovered,
                        );
                    } else {
                        let secondary = NSColor::colorWithSRGBRed_green_blue_alpha(0.72, 0.72, 0.76, 1.0);
                        self.copy_session_btn.set_symbol("doc.on.doc", &secondary);
                        self.copy_session_btn.set_palette(
                            (0.11, 0.11, 0.14, 1.0),
                            (0.17, 0.17, 0.22, 1.0),
                            (1.0, 1.0, 1.0, 0.10),
                            &secondary,
                            hovered,
                        );
                    }
                });
            });
        }

        pub fn set_session_overlay_visible(&mut self, visible: bool) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    if visible {
                        self.set_overlay_host_mode(true);
                        if unsafe { self.session_backdrop.superview() }.is_none() {
                            self.content_view.addSubview(&self.session_backdrop);
                        }
                        self.session_backdrop.setHidden(false);
                    } else {
                        self.session_backdrop.setHidden(true);
                        self.session_backdrop.removeFromSuperview();
                        if let Some(prev) = self.last_session_hover.take() {
                            self.apply_session_action_hover(prev, false);
                        }
                        if unsafe { self.inactivity_backdrop.superview() }.is_none() {
                            self.set_overlay_host_mode(false);
                        }
                    }
                });
            });
        }

        fn apply_session_action_hover(&mut self, action: SessionOverlayAction, hovered: bool) {
            match action {
                SessionOverlayAction::BitrateDec => self.bitrate_dec_btn.set_hovered(hovered),
                SessionOverlayAction::BitrateInc => self.bitrate_inc_btn.set_hovered(hovered),
                SessionOverlayAction::BitratePreset(idx) => {
                    if idx < self.bitrate_preset_btns.len() {
                        self.bitrate_preset_btns[idx].set_hovered(hovered);
                    }
                }
                SessionOverlayAction::ToggleHud => self.hud_toggle_btn.set_hovered(hovered),
                SessionOverlayAction::ToggleHudElementsPanel => self.hud_edit_btn.set_hovered(hovered),
                SessionOverlayAction::ToggleAutoAntiIdle => self.idle_toggle_btn.set_hovered(hovered),
                SessionOverlayAction::ToggleHudMetric(kind) => {
                    self.hud_metric_btns[kind.index()].set_hovered(hovered);
                }
                SessionOverlayAction::RefreshAudioDevices => self.audio_refresh_btn.set_hovered(hovered),
                SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Output) => {
                    self.audio_output_btn.set_hovered(hovered);
                }
                SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Input) => {
                    self.audio_input_btn.set_hovered(hovered);
                }
                SessionOverlayAction::SelectAudioDevice(_, idx) => {
                    if idx < self.audio_dropdown_item_btns.len() {
                        self.audio_dropdown_item_btns[idx].set_hovered(hovered);
                    }
                }
                SessionOverlayAction::ToggleMicEnabled => self.mic_enable_switch.set_hovered(hovered),
                SessionOverlayAction::ToggleMicMute => self.mic_mute_btn.set_hovered(hovered),
                SessionOverlayAction::ToggleKeybindsPanel => self.keybinds_toggle_btn.set_hovered(hovered),
                SessionOverlayAction::ResetAllKeybinds => self.keybinds_reset_all_btn.set_hovered(hovered),
                SessionOverlayAction::StartCaptureKeybind(act) => {
                    if let Some(idx) = KeybindAction::ALL.iter().position(|&a| a == act) {
                        self.keybind_capture_btns[idx].set_hovered(hovered);
                    }
                }
                SessionOverlayAction::ResetKeybind(act) => {
                    if let Some(idx) = KeybindAction::ALL.iter().position(|&a| a == act) {
                        self.keybind_reset_btns[idx].set_hovered(hovered);
                    }
                }
                SessionOverlayAction::Resume => self.action_btns[0].set_hovered(hovered),
                SessionOverlayAction::Detach => self.action_btns[1].set_hovered(hovered),
                SessionOverlayAction::RequestEndSession => self.action_btns[2].set_hovered(hovered),
                SessionOverlayAction::CopySessionId => self.copy_session_btn.set_hovered(hovered),
                SessionOverlayAction::CancelEndSession => self.confirm_cancel_btn.set_hovered(hovered),
                SessionOverlayAction::ConfirmEndSession => self.confirm_end_btn.set_hovered(hovered),
                SessionOverlayAction::BitrateTrack => {}
            }
        }

        pub fn set_session_hover(&mut self, hovered: Option<SessionOverlayAction>) {
            if self.last_session_hover == hovered {
                return;
            }
            let prev = std::mem::replace(&mut self.last_session_hover, hovered);
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    if let Some(p) = prev {
                        self.apply_session_action_hover(p, false);
                    }
                    if let Some(n) = hovered {
                        self.apply_session_action_hover(n, true);
                    }
                });
            });
        }

        pub fn set_inactivity_overlay(&mut self, remaining_secs: Option<u64>) {
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| match remaining_secs {
                    Some(secs) => {
                        self.set_overlay_host_mode(true);
                        if unsafe { self.inactivity_backdrop.superview() }.is_none() {
                            self.content_view.addSubview(&self.inactivity_backdrop);
                        }
                        let msg = format!("Closing in {secs}s");
                        self.inactivity_countdown.setStringValue(&NSString::from_str(&msg));
                        self.inactivity_backdrop.setHidden(false);
                    }
                    None => {
                        self.inactivity_backdrop.setHidden(true);
                        self.inactivity_backdrop.removeFromSuperview();
                        if let Some(prev) = self.last_inactivity_hover.take() {
                            let idx = match prev {
                                InactivityOverlayAction::ImHere => 0,
                                InactivityOverlayAction::EndSession => 1,
                            };
                            self.inactivity_btns[idx].set_hovered(false);
                        }
                        if unsafe { self.session_backdrop.superview() }.is_none() {
                            self.set_overlay_host_mode(false);
                        }
                    }
                });
            });
        }

        pub fn set_inactivity_hover(&mut self, hovered: Option<InactivityOverlayAction>) {
            if self.last_inactivity_hover == hovered {
                return;
            }
            let prev = std::mem::replace(&mut self.last_inactivity_hover, hovered);
            autoreleasepool(|_| {
                Self::with_disabled_ca_actions(|| {
                    if let Some(p) = prev {
                        let idx = match p {
                            InactivityOverlayAction::ImHere => 0,
                            InactivityOverlayAction::EndSession => 1,
                        };
                        self.inactivity_btns[idx].set_hovered(false);
                    }
                    if let Some(n) = hovered {
                        let idx = match n {
                            InactivityOverlayAction::ImHere => 0,
                            InactivityOverlayAction::EndSession => 1,
                        };
                        self.inactivity_btns[idx].set_hovered(true);
                    }
                });
            });
        }

        pub fn request_user_attention() {
            if let Some(mtm) = MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(mtm);
                let _ = app.requestUserAttention(NSRequestUserAttentionType::CriticalRequest);
            }
        }
    }

    impl Drop for PlatformStreamView {
        fn drop(&mut self) {
            unsafe {
                NSProcessInfo::processInfo().endActivity(&self.activity_token);
            }
            self.session_backdrop.removeFromSuperview();
            self.inactivity_backdrop.removeFromSuperview();
            self.overlay_stream_host.removeFromSuperview();
            Self::with_disabled_ca_actions(|| {
                self.overlay_stream_host.setLayer(None);
                self.overlay_stream_host.setWantsLayer(false);
                let bounds = self.content_view.bounds();
                self.content_view.setLayer(None);
                self.content_view.setWantsLayer(false);
                self.content_view.setLayer(self.saved_root_layer.as_deref());
                self.content_view.setWantsLayer(true);
                if let Some(root) = &self.saved_root_layer {
                    root.setFrame(bounds);
                }
                if let Some(w) = self.content_view.window() {
                    w.setHasShadow(self.saved_has_shadow);
                }
            });
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform_view {
    use super::{
        HudMetricKind, HudMetrics, InactivityOverlayAction, KeybindAction, Keybinds, OverlayLayoutState,
        SessionOverlayAction,
    };
    use quasar_protocol::stream_options::QualityPreset;
    use std::sync::Arc;
    use winit::window::Window;

    pub struct PlatformStreamView;

    impl PlatformStreamView {
        #[allow(clippy::too_many_arguments)]
        pub fn attach(
            _window: &Arc<Window>,
            _layer_ptr: usize,
            _show_hud: bool,
            _hud_metrics: &HudMetrics,
            _auto_anti_idle: bool,
            _mic_enabled: bool,
            _mic_muted: bool,
            _bitrate_mbps: u32,
            _quality_preset: QualityPreset,
            _keybinds: &Keybinds,
            _output_label: &str,
            _input_label: &str,
            _session_id: &str,
            _server_name: &str,
        ) -> Self {
            Self
        }

        pub fn measured_session_label_width(&self) -> u16 {
            0
        }

        pub fn overlay_mode_active(&self) -> bool {
            false
        }

        pub fn resize(&mut self, _phys_width: u32, _phys_height: u32, _scale: f64) {}

        pub fn set_layout_state(&mut self, _state: OverlayLayoutState) {}

        pub fn set_hud_visible(&mut self, _visible: bool) {}

        pub fn set_hud_metric_state(&mut self, _kind: HudMetricKind, _enabled: bool) {}

        pub fn set_auto_anti_idle_label(&mut self, _enabled: bool) {}

        pub fn set_mic_state(&mut self, _enabled: bool, _muted: bool) {}

        pub fn set_audio_device_labels(&self, _output_name: &str, _input_name: &str) {}

        pub fn set_audio_dropdown_items(&mut self, _items: &[(String, bool)]) {}

        pub fn set_keybinds_state(&mut self, _keybinds: &Keybinds, _capturing: Option<KeybindAction>) {}

        pub fn set_bitrate_display(&mut self, _mbps: u32, _quality: QualityPreset) {}

        pub fn set_elapsed_text(&self, _text: &str) {}

        pub fn set_bottom_telemetry(&self, _bitrate_mbps: f64, _ping_ms: Option<f64>, _server: &str) {}

        pub fn set_copy_feedback(&mut self, _copied: bool) {}

        pub fn set_session_overlay_visible(&mut self, _visible: bool) {}

        pub fn set_session_hover(&mut self, _hovered: Option<SessionOverlayAction>) {}

        pub fn set_inactivity_overlay(&mut self, _remaining_secs: Option<u64>) {}

        pub fn set_inactivity_hover(&mut self, _hovered: Option<InactivityOverlayAction>) {}

        pub fn request_user_attention() {}
    }
}

use platform_view::PlatformStreamView;

struct SurfaceState {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    egui_renderer: egui_wgpu::Renderer,
    size: (u32, u32),
}

enum StreamPresenter {
    Immediate(ImmediatePresenter),
    Vsync(VsyncPresenter),
}

impl StreamPresenter {
    fn set_hud_scale(&mut self, scale: f32) {
        match self {
            StreamPresenter::Immediate(p) => p.set_hud_scale(scale),
            StreamPresenter::Vsync(v) => v.set_hud_scale(scale),
        }
    }

    fn set_hud_text(&mut self, text: Option<&str>) {
        match self {
            StreamPresenter::Immediate(p) => p.set_hud_text(text),
            StreamPresenter::Vsync(v) => v.set_hud_text(text),
        }
    }

    fn set_preferred_hz(&self, hz: f32) {
        if let StreamPresenter::Vsync(v) = self {
            v.set_preferred_hz(hz);
        }
    }

    fn set_drawable_size(&self, width: u32, height: u32) {
        match self {
            StreamPresenter::Immediate(p) => p.set_drawable_size(width, height),
            StreamPresenter::Vsync(v) => v.set_drawable_size(width, height),
        }
    }

    fn with_layer_paused<R>(&self, f: impl FnOnce() -> R) -> R {
        match self {
            StreamPresenter::Immediate(p) => p.with_layer_paused(f),
            StreamPresenter::Vsync(v) => v.with_layer_paused(f),
        }
    }

    fn stream_dims(&self) -> Option<(u32, u32)> {
        match self {
            StreamPresenter::Immediate(p) => p.stream_dims(),
            StreamPresenter::Vsync(v) => v.stream_dims(),
        }
    }

    fn present_ms(&self) -> Option<f64> {
        match self {
            StreamPresenter::Immediate(p) => p.present_ms(),
            StreamPresenter::Vsync(v) => v.present_ms(),
        }
    }
}

struct StreamingUi {
    parts: state::StreamParts,
    // WHY: presenter drops before platform_view so the render thread joins before detaching CAMetalLayer.
    presenter: StreamPresenter,
    platform_view: PlatformStreamView,
    fullscreen_active: bool,
    session_started_at: Instant,
    session_id: String,
    server_name: String,
    last_health_check: Instant,
    last_hud_metrics: Instant,
    show_hud: bool,
    hud_metrics: HudMetrics,
    keybind_defs: Keybinds,
    keybinds: CompiledKeybinds,
    auto_anti_idle: bool,
    mic_enabled: bool,
    mic_muted: bool,
    audio_outputs: Vec<AudioDeviceInfo>,
    audio_inputs: Vec<AudioDeviceInfo>,
    selected_output_id: Option<String>,
    selected_input_id: Option<String>,
    bitrate_mbps: u32,
    quality_preset: QualityPreset,
    committed_bitrate_mbps: u32,
    bitrate_dragging: bool,
    last_bitrate_commit: Instant,
    session_overlay_open: bool,
    overlay_state: OverlayLayoutState,
    capturing_keybind: Option<KeybindAction>,
    copy_feedback_until: Option<Instant>,
    inactivity_overlay_visible: bool,
    last_inactivity_secs: Option<u64>,
    stream_dims: (u32, u32),
    gamepad: Option<input::GamepadThread>,
    kb_mouse: input::KeyboardMouseState,
    last_physical: (f64, f64),
    last_logical: (f64, f64),
    mouse_activated: bool,
    cursor_locked: bool,
    window_focused: bool,
    window_occluded: bool,
    sense: f32,
    last_cursor_gen: u64,
    cursor_name_applied: Option<String>,
    cursor_image_applied_key: Option<CustomCursorKey>,
    custom_cursor_cache: CustomCursorCache<winit::window::CustomCursor>,
    last_raw_motion: Instant,
    window_phys_size: (u32, u32),
    window_scale: f64,
}

impl StreamingUi {
    fn current_output_label(&self) -> &str {
        self.selected_output_id
            .as_deref()
            .and_then(|id| self.audio_outputs.iter().find(|d| d.id == id).map(|d| d.name.as_str()))
            .unwrap_or("System Default")
    }

    fn current_input_label(&self) -> &str {
        self.selected_input_id
            .as_deref()
            .and_then(|id| self.audio_inputs.iter().find(|d| d.id == id).map(|d| d.name.as_str()))
            .unwrap_or("System Default")
    }

    fn dropdown_items_for(&self, kind: AudioDropdownKind) -> Vec<(String, bool)> {
        let (list, selected) = match kind {
            AudioDropdownKind::Output => (&self.audio_outputs, self.selected_output_id.as_deref()),
            AudioDropdownKind::Input => (&self.audio_inputs, self.selected_input_id.as_deref()),
        };
        let mut out = Vec::with_capacity((list.len() + 1).min(MAX_AUDIO_DROPDOWN_ITEMS));
        out.push(("System Default".to_string(), selected.is_none()));
        for dev in list.iter().take(MAX_AUDIO_DROPDOWN_ITEMS - 1) {
            out.push((dev.name.clone(), selected == Some(dev.id.as_str())));
        }
        out
    }

    fn sync_audio_devices(&mut self, outputs: &[AudioDeviceInfo], inputs: &[AudioDeviceInfo]) {
        let changed = self.audio_outputs.len() != outputs.len()
            || self.audio_inputs.len() != inputs.len()
            || self
                .audio_outputs
                .iter()
                .zip(outputs.iter())
                .any(|(a, b)| a.id != b.id || a.name != b.name)
            || self
                .audio_inputs
                .iter()
                .zip(inputs.iter())
                .any(|(a, b)| a.id != b.id || a.name != b.name);
        if !changed {
            return;
        }
        self.audio_outputs = outputs.to_vec();
        self.audio_inputs = inputs.to_vec();
        let out_lbl = self.current_output_label().to_string();
        let in_lbl = self.current_input_label().to_string();
        self.platform_view.set_audio_device_labels(&out_lbl, &in_lbl);
        if let Some(kind) = self.overlay_state.audio_dropdown {
            let items = self.dropdown_items_for(kind);
            self.overlay_state.dropdown_item_count = items.len();
            self.platform_view.set_audio_dropdown_items(&items);
            self.platform_view.set_layout_state(self.overlay_state);
        }
    }

    fn set_session_overlay_visible(&mut self, visible: bool) {
        let target_overlay_mode = visible || self.inactivity_overlay_visible;
        if self.platform_view.overlay_mode_active() != target_overlay_mode {
            self.presenter.with_layer_paused(|| {
                self.platform_view.set_session_overlay_visible(visible);
            });
        } else {
            self.platform_view.set_session_overlay_visible(visible);
        }
    }

    fn set_inactivity_overlay(&mut self, remaining_secs: Option<u64>) {
        let target_overlay_mode = remaining_secs.is_some() || self.session_overlay_open;
        if self.platform_view.overlay_mode_active() != target_overlay_mode {
            self.presenter.with_layer_paused(|| {
                self.platform_view.set_inactivity_overlay(remaining_secs);
            });
        } else {
            self.platform_view.set_inactivity_overlay(remaining_secs);
        }
    }
}

struct App {
    proxy: Option<EventLoopProxy<UserEvent>>,
    ui_wake_pending: Arc<AtomicBool>,
    window: Option<Arc<Window>>,
    surface: Option<SurfaceState>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    next_ui_repaint: Option<Instant>,
    shared: Arc<Mutex<Shared>>,
    cmd_tx: CmdSender,
    ui_state: ui::UiState,
    streaming: Option<StreamingUi>,
    modifiers: ModifiersState,
    bg_pause: Arc<AtomicBool>,
    quit_for_update: Arc<AtomicBool>,
    smoke_enabled: bool,
    smoke_started: bool,
    last_control_flow_until: Option<Instant>,
    restore_presentation_opts_pending: bool,
    pre_stream_frame: Option<[f64; 4]>,
    restore_frame_deadline: Option<Instant>,
    _instance_lock: std::fs::File,
    _runtime: tokio::runtime::Runtime,
}

impl App {
    fn is_streaming(&self) -> bool {
        self.streaming.is_some()
    }

    fn window_logical_size(&self) -> (f64, f64) {
        match &self.window {
            Some(w) => {
                let s = w.inner_size();
                let scale = w.scale_factor();
                (s.width as f64 / scale, s.height as f64 / scale)
            }
            None => (1360.0, 860.0),
        }
    }

    fn launch_target_size(&self) -> (u32, u32) {
        let fullscreen = self
            .shared
            .lock()
            .ok()
            .and_then(|g| g.settings.as_ref().map(|s| s.fullscreen))
            .unwrap_or(true);
        match &self.window {
            Some(w) => {
                let phys = if fullscreen {
                    w.current_monitor().map(|m| m.size()).unwrap_or_else(|| w.inner_size())
                } else {
                    w.inner_size()
                };
                (phys.width.max(1280), phys.height.max(720))
            }
            None => (1920, 1080),
        }
    }

    fn persist_settings_async(&self, mutate: impl FnOnce(&mut SettingsFile)) {
        let updated = if let Ok(mut g) = self.shared.lock() {
            if let Some(sf) = g.settings.as_mut() {
                mutate(sf);
                Some(sf.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(sf) = updated {
            let _ = self.cmd_tx.send(Command::SaveSettings(Box::new(sf)));
        }
    }

    fn start_streaming(&mut self, parts: state::StreamParts) {
        self.bg_pause.store(true, Ordering::Release);
        self.next_ui_repaint = None;
        self.last_control_flow_until = None;
        self.restore_presentation_opts_pending = false;
        self.ui_state.capturing_keybind = None;
        let Some(window) = self.window.clone() else { return };
        let initial_snap = parts.stats.snapshot();
        let (settings, audio_outputs, audio_inputs, session_id, server_name) = {
            let g = self.shared.lock().unwrap();
            let sf = g.settings.clone().unwrap_or_default();
            let sid = g
                .active_session
                .as_ref()
                .map(|a| a.session_id.clone())
                .unwrap_or_default();
            let srv = g.resolve_server_name_for_gateway(&initial_snap.gateway_host);
            (sf, g.audio_outputs.clone(), g.audio_inputs.clone(), sid, srv)
        };
        let adjust = ColorAdjust {
            brightness: settings.brightness,
            contrast: settings.contrast,
            saturation: settings.saturation,
        };
        let sense = settings.mouse_sense;
        let keybind_defs = settings.keybinds.clone();
        let keybinds = keybind_defs.compile();

        window.set_ime_allowed(false);
        if let Some(egui_state) = self.egui_state.as_mut() {
            egui_state.set_allow_ime(false);
        }

        let mut renderer = match MetalRenderer::new_with_vsync(settings.vsync) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[present] renderer failed: {e}");
                return;
            }
        };
        let scale = window.scale_factor().max(0.5);
        renderer.set_hud_scale(scale as f32);
        let bitrate_mbps = clamp_bitrate_mbps(settings.max_bitrate_mbps);
        let quality_preset = settings.quality;
        let output_label = settings
            .audio_output_device
            .as_deref()
            .and_then(|id| audio_outputs.iter().find(|d| d.id == id).map(|d| d.name.as_str()))
            .unwrap_or("System Default")
            .to_string();
        let input_label = settings
            .audio_input_device
            .as_deref()
            .and_then(|id| audio_inputs.iter().find(|d| d.id == id).map(|d| d.name.as_str()))
            .unwrap_or("System Default")
            .to_string();
        let layer_ptr = renderer.layer_ptr() as usize;
        let platform_view = PlatformStreamView::attach(
            &window,
            layer_ptr,
            settings.show_hud,
            &settings.hud_metrics,
            settings.auto_prevent_inactivity,
            settings.microphone_enabled,
            settings.microphone_muted,
            bitrate_mbps,
            quality_preset,
            &keybind_defs,
            &output_label,
            &input_label,
            &session_id,
            &server_name,
        );
        let phys = window.inner_size();
        let pending_frame = self.pre_stream_frame.take();
        self.restore_frame_deadline = None;
        let fullscreen_active = if settings.fullscreen {
            self.pre_stream_frame = pending_frame.or_else(|| {
                window
                    .fullscreen()
                    .is_none()
                    .then(|| window_restorable_frame(&window))
                    .flatten()
            });
            enter_stream_fullscreen(&window)
        } else {
            false
        };
        let refresh_hz = screen_max_refresh_hz(&window);

        parts.input.send_event(cursor_missed());
        parts.input.send_event(mouse_connected(false, false, false));
        parts.input.send_event(keyboard_connected());
        if let Some(proxy) = self.proxy.clone() {
            *parts.cursor_notify.lock().unwrap() = Some(Arc::new(move || {
                let _ = proxy.send_event(UserEvent::CursorChanged);
            }));
        }
        let initially_occluded = window_is_occluded(&window);
        parts.slot.set_occluded(initially_occluded);
        parts.slot.set_focused(true);
        let presenter = if settings.vsync {
            StreamPresenter::Vsync(VsyncPresenter::start_for_window(
                renderer,
                parts.slot.clone(),
                adjust,
                scale as f32,
                refresh_hz,
                window_ns_window_ptr(&window),
            ))
        } else {
            StreamPresenter::Immediate(ImmediatePresenter::start(
                renderer,
                parts.slot.clone(),
                adjust,
                scale as f32,
            ))
        };
        let gamepad = input::spawn_gamepad_thread(
            parts.input.clone(),
            parts.controller_ids.clone(),
        );

        let initial_overlay_state = OverlayLayoutState {
            session_label_w: platform_view.measured_session_label_width(),
            ..OverlayLayoutState::default()
        };
        let now = Instant::now();
        self.streaming = Some(StreamingUi {
            parts,
            presenter,
            platform_view,
            fullscreen_active,
            session_started_at: now,
            session_id,
            server_name,
            last_health_check: now - Duration::from_secs(1),
            last_hud_metrics: now - Duration::from_secs(2),
            show_hud: settings.show_hud,
            hud_metrics: settings.hud_metrics,
            keybind_defs,
            keybinds,
            auto_anti_idle: settings.auto_prevent_inactivity,
            mic_enabled: settings.microphone_enabled,
            mic_muted: settings.microphone_muted,
            audio_outputs,
            audio_inputs,
            selected_output_id: settings.audio_output_device,
            selected_input_id: settings.audio_input_device,
            bitrate_mbps,
            quality_preset,
            committed_bitrate_mbps: bitrate_mbps,
            bitrate_dragging: false,
            last_bitrate_commit: now - Duration::from_secs(1),
            session_overlay_open: false,
            overlay_state: initial_overlay_state,
            capturing_keybind: None,
            copy_feedback_until: None,
            inactivity_overlay_visible: false,
            last_inactivity_secs: None,
            stream_dims: (1920, 1080),
            gamepad: Some(gamepad),
            kb_mouse: input::KeyboardMouseState::new(),
            last_physical: (phys.width as f64 / 2.0, phys.height as f64 / 2.0),
            last_logical: (phys.width as f64 / (2.0 * scale), phys.height as f64 / (2.0 * scale)),
            mouse_activated: false,
            cursor_locked: false,
            window_focused: true,
            window_occluded: initially_occluded,
            sense,
            last_cursor_gen: 0,
            cursor_name_applied: None,
            cursor_image_applied_key: None,
            custom_cursor_cache: CustomCursorCache::new(CUSTOM_CURSOR_CACHE_CAPACITY),
            last_raw_motion: now - Duration::from_secs(10),
            window_phys_size: (phys.width.max(1), phys.height.max(1)),
            window_scale: scale,
        });
    }

    fn stop_streaming(&mut self, mode: StopMode) {
        let Some(mut streaming) = self.streaming.take() else { return };
        self.last_control_flow_until = None;
        streaming.parts.slot.set_occluded(false);
        *streaming.parts.cursor_notify.lock().unwrap() = None;
        if let Some(window) = &self.window {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
            window.set_cursor(<winit::window::Cursor as Default>::default());
            streaming.kb_mouse.release_all(&streaming.parts.input);
        }
        if let Some(g) = streaming.gamepad.take() {
            g.stop();
        }
        drop(streaming);
        if let Some(window) = &self.window {
            self.restore_presentation_opts_pending = !exit_stream_fullscreen(window);
            if self.pre_stream_frame.is_some() {
                self.restore_frame_deadline = Some(Instant::now() + Duration::from_secs(5));
            }
            window.request_redraw();
        }
        self.bg_pause.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(match mode {
            StopMode::Detach => Command::DetachStream,
            StopMode::Terminate => Command::TerminateStream,
            StopMode::RemoteEnded => Command::CleanupEndedStream,
        });
        if let Ok(mut g) = self.shared.lock() {
            g.stream_parts = None;
            g.launching_game = None;
            g.launch_stage = None;
            if matches!(mode, StopMode::Terminate | StopMode::RemoteEnded) {
                g.active_session = None;
            }
            if g.phase == Phase::Streaming {
                g.phase = Phase::Library;
            }
        }
    }

    // WHY: winit re-applies its windowWillEnterFullScreen zoom state on exit; HideDock shifts visibleFrame mid-toggle so AppKit un-zooms to a stale smaller user frame.
    fn drive_window_frame_restore(&mut self) {
        let (Some(target), Some(deadline)) = (self.pre_stream_frame, self.restore_frame_deadline) else {
            return;
        };
        let Some(window) = self.window.clone() else { return };
        let now = Instant::now();
        if now >= deadline {
            self.pre_stream_frame = None;
            self.restore_frame_deadline = None;
            return;
        }
        if window.fullscreen().is_none() {
            match window_restorable_frame(&window) {
                Some(cur) if frames_match(cur, target) => {
                    if !self.restore_presentation_opts_pending {
                        self.pre_stream_frame = None;
                        self.restore_frame_deadline = None;
                        return;
                    }
                }
                Some(_) => apply_window_restorable_frame(&window, target),
                None => {
                    self.pre_stream_frame = None;
                    self.restore_frame_deadline = None;
                    return;
                }
            }
        }
        let retry = now + Duration::from_millis(100);
        self.next_ui_repaint = Some(self.next_ui_repaint.map_or(retry, |d| d.min(retry)));
    }

    fn commit_live_bitrate(&mut self, persist: bool) {
        let mbps_to_send = if let Some(st) = self.streaming.as_mut() {
            let target = clamp_bitrate_mbps(st.bitrate_mbps);
            st.bitrate_mbps = target;
            if target != st.committed_bitrate_mbps {
                st.committed_bitrate_mbps = target;
                st.last_bitrate_commit = Instant::now();
                Some(target)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(mbps) = mbps_to_send {
            let _ = self.cmd_tx.send(Command::SetLiveBitrate(mbps));
        }
        if persist {
            if let Some((mbps, quality)) = self.streaming.as_ref().map(|st| (st.bitrate_mbps, st.quality_preset)) {
                let mut changed = false;
                let updated = if let Ok(mut g) = self.shared.lock() {
                    if let Some(sf) = g.settings.as_mut() {
                        if sf.max_bitrate_mbps != mbps || sf.quality != quality {
                            if quality == QualityPreset::Custom {
                                sf.set_custom_bitrate(mbps);
                            } else {
                                sf.apply_quality_preset(quality);
                                sf.max_bitrate_mbps = mbps;
                            }
                            changed = true;
                            Some(sf.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if changed {
                    if let Some(sf) = updated {
                        let _ = self.cmd_tx.send(Command::SaveSettings(Box::new(sf)));
                    }
                }
            }
        }
    }

    fn set_session_overlay(&mut self, open: bool, event_loop: &ActiveEventLoop) {
        if !open {
            if let Some(st) = self.streaming.as_mut() {
                st.bitrate_dragging = false;
                st.overlay_state.audio_dropdown = None;
                st.overlay_state.confirm_end = false;
                st.capturing_keybind = None;
                st.platform_view.set_keybinds_state(&st.keybind_defs, None);
                st.platform_view.set_layout_state(st.overlay_state);
            }
            self.commit_live_bitrate(true);
        }
        let (outputs_snap, inputs_snap, srv_resolver_host) = if open {
            let gw_host = self
                .streaming
                .as_ref()
                .map(|st| st.parts.stats.snapshot().gateway_host)
                .unwrap_or_default();
            if let Ok(g) = self.shared.lock() {
                (
                    Some(g.audio_outputs.clone()),
                    Some(g.audio_inputs.clone()),
                    Some(g.resolve_server_name_for_gateway(&gw_host)),
                )
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };
        if let Some(st) = self.streaming.as_mut() {
            if st.session_overlay_open == open {
                return;
            }
            st.session_overlay_open = open;
            if open {
                st.kb_mouse.release_all(&st.parts.input);
                if let (Some(outs), Some(ins)) = (outputs_snap.as_deref(), inputs_snap.as_deref()) {
                    st.sync_audio_devices(outs, ins);
                }
                if let Some(srv) = srv_resolver_host {
                    st.server_name = srv;
                }
                let snap = st.parts.stats.snapshot();
                let elapsed = format_elapsed_duration(st.session_started_at.elapsed());
                st.platform_view.set_elapsed_text(&elapsed);
                st.platform_view.set_bottom_telemetry(
                    snap.bitrate_bps as f64 / 1e6,
                    snap.gateway_rtt_ms,
                    &st.server_name,
                );
                st.platform_view.set_layout_state(st.overlay_state);
            }
            st.set_session_overlay_visible(open);
        }
        self.sync_cursor_grab_and_shape(event_loop, true);
    }

    fn handle_session_overlay_action(&mut self, action: SessionOverlayAction, event_loop: &ActiveEventLoop) {
        match action {
            SessionOverlayAction::Resume => self.set_session_overlay(false, event_loop),
            SessionOverlayAction::Detach => self.stop_streaming(StopMode::Detach),
            SessionOverlayAction::RequestEndSession => {
                if let Some(st) = self.streaming.as_mut() {
                    st.overlay_state.audio_dropdown = None;
                    st.capturing_keybind = None;
                    st.overlay_state.confirm_end = true;
                    st.platform_view.set_session_hover(None);
                    st.platform_view.set_layout_state(st.overlay_state);
                }
            }
            SessionOverlayAction::CancelEndSession => {
                if let Some(st) = self.streaming.as_mut() {
                    st.overlay_state.confirm_end = false;
                    st.platform_view.set_session_hover(None);
                    st.platform_view.set_layout_state(st.overlay_state);
                }
            }
            SessionOverlayAction::ConfirmEndSession => self.stop_streaming(StopMode::Terminate),
            SessionOverlayAction::ToggleHud => {
                let mut new_show = None;
                if let Some(st) = self.streaming.as_mut() {
                    st.show_hud = !st.show_hud;
                    st.platform_view.set_hud_visible(st.show_hud);
                    if !st.show_hud || !st.hud_metrics.any_enabled() {
                        st.presenter.set_hud_text(None);
                    }
                    st.last_hud_metrics = Instant::now() - Duration::from_secs(2);
                    new_show = Some(st.show_hud);
                }
                if let Some(show) = new_show {
                    self.persist_settings_async(|sf| sf.show_hud = show);
                }
                self.refresh_hud_metrics();
            }
            SessionOverlayAction::ToggleHudElementsPanel => {
                if let Some(st) = self.streaming.as_mut() {
                    st.overlay_state.hud_expanded = !st.overlay_state.hud_expanded;
                    if st.overlay_state.hud_expanded {
                        st.overlay_state.keybinds_expanded = false;
                        st.capturing_keybind = None;
                    }
                    st.overlay_state.audio_dropdown = None;
                    st.platform_view.set_session_hover(None);
                    st.platform_view.set_layout_state(st.overlay_state);
                }
            }
            SessionOverlayAction::ToggleHudMetric(kind) => {
                let mut updated_metrics = None;
                if let Some(st) = self.streaming.as_mut() {
                    let enabled = kind.toggle(&mut st.hud_metrics);
                    st.platform_view.set_hud_metric_state(kind, enabled);
                    if !st.show_hud || !st.hud_metrics.any_enabled() {
                        st.presenter.set_hud_text(None);
                    }
                    st.last_hud_metrics = Instant::now() - Duration::from_secs(2);
                    updated_metrics = Some(st.hud_metrics.clone());
                }
                if let Some(metrics) = updated_metrics {
                    self.persist_settings_async(|sf| sf.hud_metrics = metrics);
                }
                self.refresh_hud_metrics();
            }
            SessionOverlayAction::ToggleAutoAntiIdle => {
                let mut new_enabled = None;
                if let Some(st) = self.streaming.as_mut() {
                    st.auto_anti_idle = !st.auto_anti_idle;
                    let enabled = st.auto_anti_idle;
                    st.platform_view.set_auto_anti_idle_label(enabled);
                    let _ = self.cmd_tx.send(Command::SetAutoPreventInactivity(enabled));
                    new_enabled = Some(enabled);
                }
                if let Some(enabled) = new_enabled {
                    self.persist_settings_async(|sf| sf.auto_prevent_inactivity = enabled);
                }
            }
            SessionOverlayAction::ToggleMicEnabled => {
                let mut new_enabled = None;
                if let Some(st) = self.streaming.as_mut() {
                    st.mic_enabled = !st.mic_enabled;
                    let enabled = st.mic_enabled;
                    st.platform_view.set_mic_state(enabled, st.mic_muted);
                    let _ = self.cmd_tx.send(Command::SetLiveMicEnabled(enabled));
                    new_enabled = Some(enabled);
                }
                if let Some(enabled) = new_enabled {
                    self.persist_settings_async(|sf| sf.microphone_enabled = enabled);
                }
            }
            SessionOverlayAction::ToggleMicMute => {
                let mut new_muted = None;
                if let Some(st) = self.streaming.as_mut() {
                    st.mic_muted = !st.mic_muted;
                    let muted = st.mic_muted;
                    st.platform_view.set_mic_state(st.mic_enabled, muted);
                    let _ = self.cmd_tx.send(Command::SetMicMuted(muted));
                    new_muted = Some(muted);
                }
                if let Some(muted) = new_muted {
                    self.persist_settings_async(|sf| sf.microphone_muted = muted);
                }
            }
            SessionOverlayAction::RefreshAudioDevices => {
                let _ = self.cmd_tx.send(Command::RefreshAudioDevices);
            }
            SessionOverlayAction::ToggleAudioDropdown(kind) => {
                if let Some(st) = self.streaming.as_mut() {
                    if st.overlay_state.audio_dropdown == Some(kind) {
                        st.overlay_state.audio_dropdown = None;
                    } else {
                        let items = st.dropdown_items_for(kind);
                        st.overlay_state.audio_dropdown = Some(kind);
                        st.overlay_state.dropdown_item_count = items.len();
                        st.platform_view.set_audio_dropdown_items(&items);
                    }
                    st.platform_view.set_session_hover(None);
                    st.platform_view.set_layout_state(st.overlay_state);
                }
            }
            SessionOverlayAction::SelectAudioDevice(kind, idx) => {
                let mut persist_out: Option<Option<String>> = None;
                let mut persist_in: Option<Option<String>> = None;
                if let Some(st) = self.streaming.as_mut() {
                    let chosen_id = if idx == 0 {
                        None
                    } else {
                        let list = match kind {
                            AudioDropdownKind::Output => &st.audio_outputs,
                            AudioDropdownKind::Input => &st.audio_inputs,
                        };
                        list.get(idx - 1).map(|d| d.id.clone())
                    };
                    match kind {
                        AudioDropdownKind::Output => {
                            st.selected_output_id = chosen_id.clone();
                            let _ = self.cmd_tx.send(Command::SetLiveAudioOutput(chosen_id.clone()));
                            persist_out = Some(chosen_id);
                        }
                        AudioDropdownKind::Input => {
                            st.selected_input_id = chosen_id.clone();
                            let _ = self.cmd_tx.send(Command::SetLiveAudioInput(chosen_id.clone()));
                            persist_in = Some(chosen_id);
                        }
                    }
                    st.overlay_state.audio_dropdown = None;
                    let out_lbl = st.current_output_label().to_string();
                    let in_lbl = st.current_input_label().to_string();
                    st.platform_view.set_audio_device_labels(&out_lbl, &in_lbl);
                    st.platform_view.set_session_hover(None);
                    st.platform_view.set_layout_state(st.overlay_state);
                }
                if let Some(out_id) = persist_out {
                    self.persist_settings_async(|sf| sf.audio_output_device = out_id);
                }
                if let Some(in_id) = persist_in {
                    self.persist_settings_async(|sf| sf.audio_input_device = in_id);
                }
            }
            SessionOverlayAction::ToggleKeybindsPanel => {
                if let Some(st) = self.streaming.as_mut() {
                    st.overlay_state.keybinds_expanded = !st.overlay_state.keybinds_expanded;
                    if st.overlay_state.keybinds_expanded {
                        st.overlay_state.hud_expanded = false;
                    } else {
                        st.capturing_keybind = None;
                    }
                    st.overlay_state.audio_dropdown = None;
                    st.platform_view
                        .set_keybinds_state(&st.keybind_defs, st.capturing_keybind);
                    st.platform_view.set_session_hover(None);
                    st.platform_view.set_layout_state(st.overlay_state);
                }
            }
            SessionOverlayAction::StartCaptureKeybind(act) => {
                if let Some(st) = self.streaming.as_mut() {
                    st.capturing_keybind = if st.capturing_keybind == Some(act) {
                        None
                    } else {
                        Some(act)
                    };
                    st.platform_view
                        .set_keybinds_state(&st.keybind_defs, st.capturing_keybind);
                }
            }
            SessionOverlayAction::ResetKeybind(act) => {
                let mut updated_kbs = None;
                if let Some(st) = self.streaming.as_mut() {
                    st.keybind_defs.reset_one(act);
                    st.keybinds = st.keybind_defs.compile();
                    if st.capturing_keybind == Some(act) {
                        st.capturing_keybind = None;
                    }
                    st.platform_view
                        .set_keybinds_state(&st.keybind_defs, st.capturing_keybind);
                    updated_kbs = Some(st.keybind_defs.clone());
                }
                if let Some(kbs) = updated_kbs {
                    self.persist_settings_async(|sf| sf.keybinds = kbs);
                }
            }
            SessionOverlayAction::ResetAllKeybinds => {
                let mut updated_kbs = None;
                if let Some(st) = self.streaming.as_mut() {
                    st.keybind_defs = Keybinds::default();
                    st.keybinds = st.keybind_defs.compile();
                    st.capturing_keybind = None;
                    st.platform_view.set_keybinds_state(&st.keybind_defs, None);
                    updated_kbs = Some(st.keybind_defs.clone());
                }
                if let Some(kbs) = updated_kbs {
                    self.persist_settings_async(|sf| sf.keybinds = kbs);
                }
            }
            SessionOverlayAction::BitrateDec => {
                if let Some(st) = self.streaming.as_mut() {
                    let next = clamp_bitrate_mbps(st.bitrate_mbps.saturating_sub(5));
                    st.bitrate_mbps = next;
                    st.quality_preset = QualityPreset::Custom;
                    st.platform_view.set_bitrate_display(next, st.quality_preset);
                }
                self.commit_live_bitrate(true);
            }
            SessionOverlayAction::BitrateInc => {
                if let Some(st) = self.streaming.as_mut() {
                    let next = clamp_bitrate_mbps(st.bitrate_mbps.saturating_add(5));
                    st.bitrate_mbps = next;
                    st.quality_preset = QualityPreset::Custom;
                    st.platform_view.set_bitrate_display(next, st.quality_preset);
                }
                self.commit_live_bitrate(true);
            }
            SessionOverlayAction::BitratePreset(idx) => {
                if let Some(&(preset, _, mbps)) = OVERLAY_QUALITY_PRESETS.get(idx) {
                    if let Some(st) = self.streaming.as_mut() {
                        let next = clamp_bitrate_mbps(mbps);
                        st.bitrate_mbps = next;
                        st.quality_preset = preset;
                        st.platform_view.set_bitrate_display(next, preset);
                    }
                    self.commit_live_bitrate(true);
                }
            }
            SessionOverlayAction::CopySessionId => {
                if let Some(st) = self.streaming.as_mut() {
                    if !st.session_id.is_empty() {
                        copy_to_clipboard(&st.session_id);
                        st.copy_feedback_until = Some(Instant::now() + Duration::from_millis(1500));
                        st.platform_view.set_copy_feedback(true);
                    }
                }
            }
            SessionOverlayAction::BitrateTrack => {}
        }
    }

    fn handle_inactivity_overlay_action(&mut self, action: InactivityOverlayAction, event_loop: &ActiveEventLoop) {
        match action {
            InactivityOverlayAction::ImHere => {
                let _ = self.cmd_tx.send(Command::ConfirmActivity);
                if let Some(st) = self.streaming.as_mut() {
                    st.inactivity_overlay_visible = false;
                    st.last_inactivity_secs = None;
                    st.set_inactivity_overlay(None);
                }
                self.sync_cursor_grab_and_shape(event_loop, true);
            }
            InactivityOverlayAction::EndSession => self.stop_streaming(StopMode::Terminate),
        }
    }

    fn sync_cursor_grab_and_shape(&mut self, event_loop: &ActiveEventLoop, force: bool) {
        let (cur_gen, visible, focused, was_locked, overlay_active, unchanged) = {
            let Some(st) = &self.streaming else { return };
            let cur_gen = st.parts.cursor_generation.load(Ordering::Acquire);
            (
                cur_gen,
                st.parts.cursor_visible.load(Ordering::Acquire),
                st.window_focused,
                st.cursor_locked,
                st.session_overlay_open || st.inactivity_overlay_visible,
                st.last_cursor_gen == cur_gen,
            )
        };

        let want_locked = !visible && focused && !overlay_active;
        if want_locked == was_locked && !overlay_active && unchanged && !force {
            return;
        }
        let Some(window) = self.window.clone() else { return };

        if want_locked != was_locked {
            if want_locked {
                let locked_ok = window.set_cursor_grab(CursorGrabMode::Locked).is_ok();
                window.set_cursor_visible(false);
                if let Some(st) = self.streaming.as_mut() {
                    st.cursor_locked = locked_ok;
                    if !locked_ok {
                        let sz = window.inner_size();
                        let center = PhysicalPosition::new(sz.width as f64 / 2.0, sz.height as f64 / 2.0);
                        let _ = window.set_cursor_position(center);
                        st.last_physical = (center.x, center.y);
                    }
                    st.kb_mouse.rel_remainder = (0.0, 0.0);
                }
            } else {
                let _ = window.set_cursor_grab(CursorGrabMode::None);
                window.set_cursor_visible(visible || !focused || overlay_active);
                if overlay_active {
                    window.set_cursor(<winit::window::Cursor as Default>::default());
                }
                if let Some(st) = self.streaming.as_mut() {
                    st.cursor_locked = false;
                }
            }
        }

        if overlay_active {
            window.set_cursor_visible(true);
            window.set_cursor(<winit::window::Cursor as Default>::default());
            return;
        }

        if unchanged && !force {
            return;
        }
        if let Some(st) = self.streaming.as_mut() {
            st.last_cursor_gen = cur_gen;
        }
        window.set_cursor_visible(visible || !focused);
        if !visible {
            return;
        }

        let (cur_name, cur_image, cur_image_name, applied_name, applied_img_key) = {
            let Some(st) = &self.streaming else { return };
            let guard = st.parts.cursor.lock().unwrap();
            (
                guard.name.clone(),
                guard.image.clone(),
                guard.image_name.clone(),
                st.cursor_name_applied.clone(),
                st.cursor_image_applied_key.clone(),
            )
        };
        let name = cur_name.unwrap_or_default();
        let want_image = name != "none"
            && cur_image.is_some()
            && cur_image_name.as_deref() == Some(name.as_str());
        let desired_key = if want_image {
            cur_image.as_deref().map(|img| CustomCursorKey::from_cursor_image(&name, img))
        } else {
            None
        };
        if applied_name.as_deref() == Some(name.as_str()) {
            if want_image && applied_img_key.is_some() && applied_img_key == desired_key {
                return;
            }
            if !want_image && applied_img_key.is_none() {
                return;
            }
        }

        let mut applied_key: Option<CustomCursorKey> = None;
        if want_image {
            if let (Some(img), Some(key)) = (cur_image.as_deref(), desired_key) {
                let cached = self
                    .streaming
                    .as_mut()
                    .and_then(|st| st.custom_cursor_cache.get(&key));
                let custom = if let Some(hit) = cached {
                    Some(hit)
                } else {
                    build_custom_cursor_source(img).map(|source| {
                        let created = event_loop.create_custom_cursor(source);
                        if let Some(st) = self.streaming.as_mut() {
                            st.custom_cursor_cache.insert(key.clone(), created.clone());
                        }
                        created
                    })
                };
                if let Some(custom) = custom {
                    window.set_cursor(custom);
                    applied_key = Some(key);
                }
            }
        } else {
            window.set_cursor(<winit::window::Cursor as Default>::default());
        }

        if let Some(st) = self.streaming.as_mut() {
            st.cursor_image_applied_key = applied_key;
            st.cursor_name_applied = Some(name);
        }
    }

    fn check_stream_health(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(window) = &self.window {
            let occ = window_is_occluded(window);
            let mut verify_pres = false;
            if let Some(st) = self.streaming.as_mut() {
                if st.window_occluded != occ {
                    st.window_occluded = occ;
                    st.parts.slot.set_occluded(occ);
                }
                verify_pres = st.fullscreen_active && st.window_focused && !occ;
            }
            if verify_pres {
                ensure_game_presentation_options_active();
            }
        }
        let stats = {
            let Some(streaming) = &self.streaming else { return };
            streaming.parts.stats.snapshot()
        };
        if let Some(err) = stats.setup_error.clone() {
            {
                let mut g = self.shared.lock().unwrap();
                g.push_toast(ToastKind::Error, "WebRTC Setup Failed", Some(err));
            }
            self.stop_streaming(StopMode::Detach);
            return;
        }
        if let Some(reason) = stats.end_reason.clone() {
            {
                let mut g = self.shared.lock().unwrap();
                g.push_toast(ToastKind::Info, "Session Ended", Some(reason));
                g.active_session = None;
            }
            self.stop_streaming(StopMode::RemoteEnded);
            return;
        }

        let mut cursor_resync_needed = false;
        if let Some(st) = self.streaming.as_mut() {
            if st.auto_anti_idle != stats.auto_prevent_inactivity {
                st.auto_anti_idle = stats.auto_prevent_inactivity;
                st.platform_view.set_auto_anti_idle_label(st.auto_anti_idle);
            }
            if let Some(deadline) = stats.inactivity_deadline {
                let now = Instant::now();
                if now >= deadline {
                    log::info!("[stream] inactivity countdown expired; terminating session");
                    if let Ok(mut g) = self.shared.lock() {
                        g.push_toast(
                            ToastKind::Info,
                            "Session Ended",
                            Some("Ended due to inactivity.".into()),
                        );
                        g.active_session = None;
                    }
                    self.stop_streaming(StopMode::Terminate);
                    return;
                }
                let rem_ms = deadline.saturating_duration_since(now).as_millis();
                let rem = rem_ms.div_ceil(1000).max(1) as u64;
                let was_visible = st.inactivity_overlay_visible;
                st.inactivity_overlay_visible = true;
                if st.last_inactivity_secs != Some(rem) || !was_visible {
                    st.last_inactivity_secs = Some(rem);
                    st.set_inactivity_overlay(Some(rem));
                }
                if !was_visible {
                    st.kb_mouse.release_all(&st.parts.input);
                    cursor_resync_needed = true;
                    if !st.window_focused {
                        PlatformStreamView::request_user_attention();
                    }
                }
            } else if st.inactivity_overlay_visible {
                st.inactivity_overlay_visible = false;
                st.last_inactivity_secs = None;
                st.set_inactivity_overlay(None);
                cursor_resync_needed = true;
            }
        }
        if cursor_resync_needed {
            self.sync_cursor_grab_and_shape(event_loop, true);
        }
    }

    fn refresh_hud_metrics(&mut self) {
        let overlay_open = self.streaming.as_ref().map(|s| s.session_overlay_open).unwrap_or(false);
        let (audio_sync, resolved_srv) = if overlay_open {
            let gw_host = self
                .streaming
                .as_ref()
                .map(|st| st.parts.stats.snapshot().gateway_host)
                .unwrap_or_default();
            if let Ok(g) = self.shared.lock() {
                (
                    Some((g.audio_outputs.clone(), g.audio_inputs.clone())),
                    Some(g.resolve_server_name_for_gateway(&gw_host)),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let Some(streaming) = self.streaming.as_mut() else { return };
        let stats = streaming.parts.stats.snapshot();
        if let Some((w, h)) = streaming.presenter.stream_dims() {
            streaming.stream_dims = (w, h);
        } else if stats.width > 0 && stats.height > 0 {
            streaming.stream_dims = (stats.width, stats.height);
        }
        if streaming.session_overlay_open {
            if let Some((outs, ins)) = audio_sync {
                streaming.sync_audio_devices(&outs, &ins);
            }
            if let Some(srv) = resolved_srv {
                streaming.server_name = srv;
            }
            let elapsed = format_elapsed_duration(streaming.session_started_at.elapsed());
            streaming.platform_view.set_elapsed_text(&elapsed);
            streaming.platform_view.set_bottom_telemetry(
                stats.bitrate_bps as f64 / 1e6,
                stats.gateway_rtt_ms,
                &streaming.server_name,
            );
            if let Some(until) = streaming.copy_feedback_until {
                if Instant::now() >= until {
                    streaming.copy_feedback_until = None;
                    streaming.platform_view.set_copy_feedback(false);
                }
            }
        }
        if !streaming.show_hud || !streaming.hud_metrics.any_enabled() {
            streaming.presenter.set_hud_text(None);
            return;
        }
        let dropped = streaming.parts.slot.dropped_stale.load(Ordering::Relaxed);
        let present_ms = streaming.presenter.present_ms();
        let text = format_hud_text(&stats, &streaming.hud_metrics, present_ms, dropped);
        streaming.presenter.set_hud_text(Some(&text));
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (initial_size, initial_pos) = compute_initial_window_geometry(event_loop);
        let min_w = 880.0f64.min(initial_size.width);
        let min_h = 560.0f64.min(initial_size.height);
        let mut attrs = Window::default_attributes()
            .with_title("Quasar")
            .with_inner_size(initial_size)
            .with_min_inner_size(LogicalSize::new(min_w, min_h))
            .with_theme(Some(winit::window::Theme::Dark));
        if let Some(pos) = initial_pos {
            attrs = attrs.with_position(pos);
        }
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        apply_full_visible_window_frame(&window);

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let surface = instance.create_surface(window.clone()).expect("surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .expect("device");
        let size = window.inner_size();
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !format!("{f:?}").contains("Srgb"))
            .unwrap_or(caps.formats[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);
        let egui_renderer = egui_wgpu::Renderer::new(&device, config.format, egui_wgpu::RendererOptions::default());
        self.surface = Some(SurfaceState {
            surface,
            device,
            queue,
            config,
            egui_renderer,
            size: (size.width, size.height),
        });
        let ctx = self.egui_ctx.clone();
        self.egui_state = Some(egui_winit::State::new(
            ctx,
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        ));
        window.request_redraw();
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if self.is_streaming() {
            self.stream_window_event(event_loop, event);
            return;
        }
        let Some(window) = self.window.clone() else { return };
        if let WindowEvent::ModifiersChanged(mods) = &event {
            self.modifiers = mods.state();
        }
        if self.ui_state.tab != ui::Tab::Settings {
            self.ui_state.capturing_keybind = None;
        }
        if let Some(action) = self.ui_state.capturing_keybind {
            if let WindowEvent::KeyboardInput { event: key_event, .. } = &event {
                if key_event.state == ElementState::Pressed {
                    if let PhysicalKey::Code(code) = key_event.physical_key {
                        let is_modifier_only = matches!(
                            code,
                            KeyCode::ControlLeft
                                | KeyCode::ControlRight
                                | KeyCode::SuperLeft
                                | KeyCode::SuperRight
                                | KeyCode::AltLeft
                                | KeyCode::AltRight
                                | KeyCode::ShiftLeft
                                | KeyCode::ShiftRight
                                | KeyCode::CapsLock
                        );
                        if !is_modifier_only {
                            if code == KeyCode::Escape && self.modifiers.is_empty() {
                                self.ui_state.capturing_keybind = None;
                                window.request_redraw();
                            } else if let Some(bind) = Keybind::from_winit(code, self.modifiers) {
                                let mut conflict: Option<KeybindAction> = None;
                                let mut saved_sf: Option<SettingsFile> = None;
                                if let Ok(mut g) = self.shared.lock() {
                                    if let Some(sf) = g.settings.as_mut() {
                                        for other in KeybindAction::ALL {
                                            if other != action && sf.keybinds.get(other) == &bind {
                                                conflict = Some(other);
                                                break;
                                            }
                                        }
                                        if conflict.is_none() {
                                            sf.keybinds.set(action, bind.clone());
                                            saved_sf = Some(sf.clone());
                                        }
                                    }
                                    if let Some(other) = conflict {
                                        g.push_toast(
                                            ToastKind::Error,
                                            "Shortcut Already In Use",
                                            Some(format!(
                                                "{} is already bound to {}.",
                                                bind.display_label(),
                                                other.label()
                                            )),
                                        );
                                    }
                                }
                                if let Some(sf) = saved_sf {
                                    let _ = self.cmd_tx.send(Command::SaveSettings(Box::new(sf)));
                                    self.ui_state.capturing_keybind = None;
                                }
                                window.request_redraw();
                            }
                        }
                    }
                }
                return;
            }
        }
        if let Some(st) = self.egui_state.as_mut() {
            let resp = st.on_window_event(&window, &event);
            if resp.repaint
                && !matches!(
                    event,
                    WindowEvent::RedrawRequested | WindowEvent::CloseRequested | WindowEvent::Destroyed
                )
            {
                window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Focused(true) => {
                if self.restore_presentation_opts_pending && apply_game_presentation_options(false) {
                    self.restore_presentation_opts_pending = false;
                }
                let _ = self.cmd_tx.send(Command::RefreshAwdlStatus);
                window.request_redraw();
            }
            WindowEvent::Resized(size) => {
                if self.restore_presentation_opts_pending && apply_game_presentation_options(false) {
                    self.restore_presentation_opts_pending = false;
                }
                self.drive_window_frame_restore();
                if let Some(s) = self.surface.as_mut() {
                    s.size = (size.width, size.height);
                    s.config.width = size.width.max(1);
                    s.config.height = size.height.max(1);
                    s.surface.configure(&s.device, &s.config);
                }
                window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.render_ui(),
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _device_id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event {
            if let Some(st) = self.streaming.as_mut() {
                if !st.window_focused || st.session_overlay_open || st.inactivity_overlay_visible {
                    return;
                }
                let visible = st.parts.cursor_visible.load(Ordering::Acquire);
                if !visible {
                    if !st.mouse_activated {
                        st.mouse_activated = true;
                        st.parts.input.send_event(cursor_missed());
                        st.parts.input.send_event(mouse_connected(false, false, false));
                    }
                    st.last_raw_motion = Instant::now();
                    let sense = st.sense as f64;
                    st.kb_mouse.mouse_move_relative(delta, sense, &st.parts.input);
                }
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::CursorChanged => {
                if self.is_streaming() {
                    self.sync_cursor_grab_and_shape(event_loop, false);
                }
            }
            UserEvent::UiDirty => {
                self.ui_wake_pending.store(false, Ordering::Release);
                if self.quit_for_update.load(Ordering::Acquire) {
                    event_loop.exit();
                    return;
                }
                if !self.is_streaming() {
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.quit_for_update.load(Ordering::Acquire) {
            event_loop.exit();
            return;
        }
        if self.smoke_enabled && !self.smoke_started && self.window.is_some() {
            self.smoke_started = true;
            let slot = FrameSlot::new();
            {
                let slot2 = slot.clone();
                std::thread::spawn(move || {
                    if let Ok(r) = quasar_media::metal_renderer::MetalRenderer::new() {
                        loop {
                            if let Ok(frame) = r.make_test_frame(320, 240) {
                                slot2.store_frame(frame);
                            }
                            std::thread::sleep(Duration::from_millis(16));
                        }
                    }
                });
            }
            let parts = state::StreamParts {
                slot,
                stats: Arc::new(quasar_stream::session::SharedStats::new()),
                cursor: Arc::new(Mutex::new(quasar_stream::session::CursorShared::default())),
                cursor_visible: Arc::new(AtomicBool::new(true)),
                cursor_generation: Arc::new(AtomicU64::new(1)),
                cursor_notify: Arc::new(Mutex::new(None)),
                input: quasar_stream::session::InputSender::new(),
                controller_ids: Arc::new(Mutex::new(std::collections::HashMap::new())),
            };
            self.start_streaming(parts);
            return;
        }

        if self.is_streaming() {
            self.sync_cursor_grab_and_shape(event_loop, false);
            let now = Instant::now();
            let health_due = self
                .streaming
                .as_ref()
                .map(|st| now.duration_since(st.last_health_check) >= Duration::from_millis(250))
                .unwrap_or(false);
            if health_due {
                if let Some(st) = self.streaming.as_mut() {
                    st.last_health_check = now;
                }
                self.check_stream_health(event_loop);
            }
            let hud_due = self
                .streaming
                .as_ref()
                .map(|st| now.duration_since(st.last_hud_metrics) >= Duration::from_secs(1))
                .unwrap_or(false);
            if hud_due {
                if let Some(st) = self.streaming.as_mut() {
                    st.last_hud_metrics = now;
                }
                self.refresh_hud_metrics();
            }
            if let Some(st) = &self.streaming {
                let next_health = st.last_health_check + Duration::from_millis(250);
                let next_hud = st.last_hud_metrics + Duration::from_secs(1);
                let deadline = next_health.min(next_hud);
                if self.last_control_flow_until != Some(deadline) {
                    self.last_control_flow_until = Some(deadline);
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            }
            return;
        }

        if self.restore_presentation_opts_pending {
            if apply_game_presentation_options(false) {
                self.restore_presentation_opts_pending = false;
            } else {
                let retry = Instant::now() + Duration::from_millis(100);
                self.next_ui_repaint = Some(self.next_ui_repaint.map_or(retry, |d| d.min(retry)));
            }
        }
        self.drive_window_frame_restore();
        let parts = self.shared.lock().unwrap().stream_parts.take();
        if let Some(parts) = parts {
            self.start_streaming(parts);
            self.sync_cursor_grab_and_shape(event_loop, true);
            return;
        }

        if let Some(deadline) = self.next_ui_repaint {
            if Instant::now() >= deadline {
                self.next_ui_repaint = None;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                self.last_control_flow_until = None;
                event_loop.set_control_flow(ControlFlow::Wait);
            } else if self.last_control_flow_until != Some(deadline) {
                self.last_control_flow_until = Some(deadline);
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
        } else if self.last_control_flow_until.is_some() {
            self.last_control_flow_until = None;
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.is_streaming() {
            self.stop_streaming(StopMode::Detach);
        }
        apply_game_presentation_options(false);
        state::SettingsFile::save_latest_from_shared(&self.shared);
        let _ = self.cmd_tx.send(Command::QrCancel);
        let _ = self.cmd_tx.send(Command::ShutdownAwdl);
        // WHY: brief grace window lets the worker send XPC "enable" before process exit.
        std::thread::sleep(Duration::from_millis(40));
    }
}

impl App {
    fn stream_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        let Some(window) = self.window.clone() else { return };
        match event {
            WindowEvent::CloseRequested => {
                // WHY: closing the stream window performs a warm detach to keep the remote VM resumable.
                self.stop_streaming(StopMode::Detach);
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(st) = self.streaming.as_mut() {
                    let scale = window.scale_factor().max(0.5);
                    st.window_phys_size = (size.width.max(1), size.height.max(1));
                    st.window_scale = scale;
                    st.presenter.set_hud_scale(scale as f32);
                    st.presenter.set_preferred_hz(screen_max_refresh_hz(&window));
                    st.presenter.set_drawable_size(size.width, size.height);
                    st.presenter.with_layer_paused(|| {
                        st.platform_view.resize(size.width, size.height, scale);
                    });
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(st) = self.streaming.as_mut() {
                    let size = window.inner_size();
                    let scale = scale_factor.max(0.5);
                    st.window_phys_size = (size.width.max(1), size.height.max(1));
                    st.window_scale = scale;
                    st.presenter.set_hud_scale(scale as f32);
                    st.presenter.set_preferred_hz(screen_max_refresh_hz(&window));
                    st.presenter.set_drawable_size(size.width, size.height);
                    st.presenter.with_layer_paused(|| {
                        st.platform_view.resize(size.width, size.height, scale);
                    });
                }
            }
            WindowEvent::KeyboardInput { event: key_event, .. } => {
                let pressed = key_event.state == ElementState::Pressed;
                let PhysicalKey::Code(code) = key_event.physical_key else { return };

                let overlay_capturing = self
                    .streaming
                    .as_ref()
                    .filter(|st| st.session_overlay_open)
                    .and_then(|st| st.capturing_keybind);
                if let Some(action) = overlay_capturing {
                    if pressed && !key_event.repeat {
                        let is_modifier_only = matches!(
                            code,
                            KeyCode::ControlLeft
                                | KeyCode::ControlRight
                                | KeyCode::SuperLeft
                                | KeyCode::SuperRight
                                | KeyCode::AltLeft
                                | KeyCode::AltRight
                                | KeyCode::ShiftLeft
                                | KeyCode::ShiftRight
                                | KeyCode::CapsLock
                        );
                        if !is_modifier_only {
                            if code == KeyCode::Escape && self.modifiers.is_empty() {
                                if let Some(st) = self.streaming.as_mut() {
                                    st.capturing_keybind = None;
                                    st.platform_view.set_keybinds_state(&st.keybind_defs, None);
                                }
                            } else if let Some(bind) = Keybind::from_winit(code, self.modifiers) {
                                let mut updated_kbs: Option<Keybinds> = None;
                                if let Some(st) = self.streaming.as_mut() {
                                    let conflict = KeybindAction::ALL
                                        .iter()
                                        .any(|&other| other != action && st.keybind_defs.get(other) == &bind);
                                    if !conflict {
                                        st.keybind_defs.set(action, bind);
                                        st.keybinds = st.keybind_defs.compile();
                                        st.capturing_keybind = None;
                                        st.platform_view.set_keybinds_state(&st.keybind_defs, None);
                                        updated_kbs = Some(st.keybind_defs.clone());
                                    }
                                }
                                if let Some(kbs) = updated_kbs {
                                    self.persist_settings_async(|sf| sf.keybinds = kbs);
                                }
                            }
                        }
                    }
                    return;
                }

                let (inactivity_open, session_open, overlay_state, matched_bind) = self
                    .streaming
                    .as_ref()
                    .map(|st| {
                        let matched = if st.keybinds.session_overlay.matches(code, self.modifiers) {
                            Some(KeybindAction::SessionOverlay)
                        } else if st.keybinds.toggle_hud.matches(code, self.modifiers) {
                            Some(KeybindAction::ToggleHud)
                        } else if st.keybinds.toggle_mic_mute.matches(code, self.modifiers) {
                            Some(KeybindAction::ToggleMicMute)
                        } else if st.keybinds.toggle_anti_idle.matches(code, self.modifiers) {
                            Some(KeybindAction::ToggleAntiIdle)
                        } else {
                            None
                        };
                        (st.inactivity_overlay_visible, st.session_overlay_open, st.overlay_state, matched)
                    })
                    .unwrap_or((false, false, OverlayLayoutState::default(), None));

                if inactivity_open {
                    if pressed && !key_event.repeat {
                        match code {
                            KeyCode::Space | KeyCode::Enter => {
                                self.handle_inactivity_overlay_action(InactivityOverlayAction::ImHere, event_loop);
                            }
                            _ => {}
                        }
                    }
                    return;
                }

                if let Some(action) = matched_bind {
                    if pressed && !key_event.repeat {
                        match action {
                            KeybindAction::SessionOverlay => self.set_session_overlay(!session_open, event_loop),
                            KeybindAction::ToggleHud => {
                                self.handle_session_overlay_action(SessionOverlayAction::ToggleHud, event_loop);
                            }
                            KeybindAction::ToggleMicMute => {
                                self.handle_session_overlay_action(SessionOverlayAction::ToggleMicMute, event_loop);
                            }
                            KeybindAction::ToggleAntiIdle => {
                                self.handle_session_overlay_action(SessionOverlayAction::ToggleAutoAntiIdle, event_loop);
                            }
                        }
                    }
                    return;
                }

                if session_open {
                    if pressed {
                        match code {
                            KeyCode::Escape => {
                                if overlay_state.confirm_end {
                                    self.handle_session_overlay_action(
                                        SessionOverlayAction::CancelEndSession,
                                        event_loop,
                                    );
                                } else if overlay_state.audio_dropdown.is_some() {
                                    if let Some(st) = self.streaming.as_mut() {
                                        st.overlay_state.audio_dropdown = None;
                                        st.platform_view.set_session_hover(None);
                                        st.platform_view.set_layout_state(st.overlay_state);
                                    }
                                } else {
                                    self.handle_session_overlay_action(SessionOverlayAction::Resume, event_loop);
                                }
                            }
                            KeyCode::BracketLeft | KeyCode::Minus if !overlay_state.confirm_end => {
                                self.handle_session_overlay_action(SessionOverlayAction::BitrateDec, event_loop);
                            }
                            KeyCode::BracketRight | KeyCode::Equal if !overlay_state.confirm_end => {
                                self.handle_session_overlay_action(SessionOverlayAction::BitrateInc, event_loop);
                            }
                            _ => {}
                        }
                    }
                    return;
                }

                if let Some(st) = self.streaming.as_mut() {
                    let vk = input::key_to_vk(code);
                    st.kb_mouse.key_event(vk, pressed, &st.parts.input);
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                let (inactivity_open, session_open, overlay_state, last_logical) = self
                    .streaming
                    .as_ref()
                    .map(|st| {
                        (
                            st.inactivity_overlay_visible,
                            st.session_overlay_open,
                            st.overlay_state,
                            st.last_logical,
                        )
                    })
                    .unwrap_or((false, false, OverlayLayoutState::default(), (0.0, 0.0)));

                if inactivity_open || session_open {
                    if button == MouseButton::Left {
                        let (win_w, win_h) = self.window_logical_size();
                        let layout = OverlayLayout::compute(win_w, win_h, overlay_state);
                        if pressed {
                            if inactivity_open {
                                if let Some(act) = layout.hit_inactivity(last_logical.0, last_logical.1) {
                                    self.handle_inactivity_overlay_action(act, event_loop);
                                }
                            } else if session_open {
                                if let Some(act) = layout.hit_session(last_logical.0, last_logical.1) {
                                    if act == SessionOverlayAction::BitrateTrack {
                                        let mbps = layout.bitrate_from_track_x(last_logical.0);
                                        if let Some(st) = self.streaming.as_mut() {
                                            st.bitrate_dragging = true;
                                            st.bitrate_mbps = mbps;
                                            st.quality_preset = QualityPreset::Custom;
                                            st.platform_view.set_bitrate_display(mbps, st.quality_preset);
                                        }
                                    } else {
                                        self.handle_session_overlay_action(act, event_loop);
                                    }
                                } else if overlay_state.audio_dropdown.is_some() {
                                    if let Some(st) = self.streaming.as_mut() {
                                        st.overlay_state.audio_dropdown = None;
                                        st.platform_view.set_session_hover(None);
                                        st.platform_view.set_layout_state(st.overlay_state);
                                    }
                                } else if overlay_state.confirm_end
                                    && !layout.confirm_card.contains(last_logical.0, last_logical.1)
                                {
                                    self.handle_session_overlay_action(
                                        SessionOverlayAction::CancelEndSession,
                                        event_loop,
                                    );
                                }
                            }
                        } else if session_open {
                            let was_dragging = self
                                .streaming
                                .as_mut()
                                .map(|st| std::mem::replace(&mut st.bitrate_dragging, false))
                                .unwrap_or(false);
                            if was_dragging {
                                self.commit_live_bitrate(true);
                            }
                        }
                    }
                    return;
                }

                let btn = match button {
                    MouseButton::Left => Some(0),
                    MouseButton::Middle => Some(1),
                    MouseButton::Right => Some(2),
                    MouseButton::Back => Some(3),
                    MouseButton::Forward => Some(4),
                    _ => None,
                };
                if let (Some(btn), Some(st)) = (btn, self.streaming.as_mut()) {
                    if pressed && !st.mouse_activated {
                        st.mouse_activated = true;
                        st.parts.input.send_event(cursor_missed());
                        st.parts.input.send_event(mouse_connected(false, false, false));
                    }
                    st.kb_mouse.mouse_button(btn, pressed, &st.parts.input);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(st) = self.streaming.as_mut() {
                    let scale = st.window_scale;
                    let logical = position.to_logical::<f64>(scale);
                    let win_w = st.window_phys_size.0 as f64 / scale;
                    let win_h = st.window_phys_size.1 as f64 / scale;
                    st.last_logical = (logical.x, logical.y);
                    if st.inactivity_overlay_visible || st.session_overlay_open {
                        let layout = OverlayLayout::compute(win_w, win_h, st.overlay_state);
                        if st.inactivity_overlay_visible {
                            st.platform_view
                                .set_inactivity_hover(layout.hit_inactivity(logical.x, logical.y));
                        } else if st.bitrate_dragging {
                            let mbps = layout.bitrate_from_track_x(logical.x);
                            if mbps != st.bitrate_mbps {
                                st.bitrate_mbps = mbps;
                                st.quality_preset = QualityPreset::Custom;
                                st.platform_view.set_bitrate_display(mbps, st.quality_preset);
                            }
                            let should_commit = st.bitrate_mbps != st.committed_bitrate_mbps
                                && st.last_bitrate_commit.elapsed() >= Duration::from_millis(200);
                            if should_commit {
                                let target = st.bitrate_mbps;
                                st.committed_bitrate_mbps = target;
                                st.last_bitrate_commit = Instant::now();
                                let _ = self.cmd_tx.send(Command::SetLiveBitrate(target));
                            }
                        } else {
                            st.platform_view
                                .set_session_hover(layout.hit_session(logical.x, logical.y));
                        }
                        return;
                    }
                    if !st.window_focused {
                        st.last_physical = (position.x, position.y);
                        return;
                    }
                    let cursor_visible = st.parts.cursor_visible.load(Ordering::Acquire);
                    if !st.mouse_activated {
                        st.mouse_activated = true;
                        st.parts.input.send_event(cursor_missed());
                        st.parts.input.send_event(mouse_connected(false, false, false));
                    }
                    if cursor_visible {
                        let (sw, sh) = st.presenter.stream_dims().unwrap_or(st.stream_dims);
                        let norm = input::normalize_cursor_pos(logical.x, logical.y, win_w, win_h, sw, sh);
                        let movement = (
                            logical.x - st.last_physical.0 / scale,
                            logical.y - st.last_physical.1 / scale,
                        );
                        st.kb_mouse.mouse_move_absolute(norm, movement, &st.parts.input);
                        st.last_physical = (position.x, position.y);
                    } else if st.cursor_locked || st.last_raw_motion.elapsed() < Duration::from_millis(250) {
                        st.last_physical = (position.x, position.y);
                    } else {
                        let (pw, ph) = st.window_phys_size;
                        let center = PhysicalPosition::new(pw as f64 / 2.0, ph as f64 / 2.0);
                        let delta_phys = (position.x - center.x, position.y - center.y);
                        if delta_phys != (0.0, 0.0) {
                            st.kb_mouse.mouse_move_relative(
                                (delta_phys.0 / scale, delta_phys.1 / scale),
                                st.sense as f64,
                                &st.parts.input,
                            );
                            let _ = window.set_cursor_position(center);
                            st.last_physical = (center.x, center.y);
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(st) = self.streaming.as_mut() {
                    if st.session_overlay_open || st.inactivity_overlay_visible {
                        return;
                    }
                    match delta {
                        MouseScrollDelta::LineDelta(_x, y) => {
                            st.kb_mouse.mouse_wheel_lines(y as f64, &st.parts.input);
                        }
                        MouseScrollDelta::PixelDelta(p) => {
                            st.kb_mouse.mouse_wheel_pixels(p.y, &st.parts.input);
                        }
                    }
                }
            }
            WindowEvent::Occluded(occluded) => {
                let mut verify_pres = false;
                if let Some(st) = self.streaming.as_mut() {
                    st.window_occluded = occluded;
                    st.parts.slot.set_occluded(occluded);
                    verify_pres = !occluded && st.fullscreen_active && st.window_focused;
                }
                if verify_pres {
                    ensure_game_presentation_options_active();
                }
            }
            WindowEvent::Focused(focused) => {
                if let Some(st) = self.streaming.as_mut() {
                    st.window_focused = focused;
                    st.parts.slot.set_focused(focused);
                    if focused {
                        st.window_occluded = false;
                        st.parts.slot.set_occluded(false);
                        if st.fullscreen_active {
                            apply_game_presentation_options(true);
                        }
                        st.parts.slot.force_reset.store(true, Ordering::Relaxed);
                    } else {
                        let occ = window_is_occluded(&window);
                        st.window_occluded = occ;
                        st.parts.slot.set_occluded(occ);
                        st.kb_mouse.release_all(&st.parts.input);
                    }
                }
                self.sync_cursor_grab_and_shape(event_loop, true);
            }
            _ => {}
        }
    }

    fn render_ui(&mut self) {
        let Some(window) = self.window.clone() else { return };
        let (launch_w, launch_h) = self.launch_target_size();
        let Some(surf) = self.surface.as_mut() else { return };
        let Some(egui_state) = self.egui_state.as_mut() else { return };
        let raw_input = egui_state.take_egui_input(&window);
        let ctx = self.egui_ctx.clone();
        let shared = self.shared.clone();
        let cmd_tx = self.cmd_tx.clone();
        let ui_state = &mut self.ui_state;
        let mut output = ctx.run_ui(raw_input, |ui_ed| {
            ui::draw(ui_ed, &shared, &cmd_tx, ui_state, launch_w, launch_h);
        });

        let repaint_delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .unwrap_or(Duration::MAX);
        if repaint_delay.is_zero() {
            window.request_redraw();
            self.next_ui_repaint = None;
        } else if repaint_delay < Duration::from_secs(3600) {
            self.next_ui_repaint = Instant::now().checked_add(repaint_delay);
        } else {
            self.next_ui_repaint = None;
        }

        egui_state.handle_platform_output(&window, output.platform_output);
        let clipped = ctx.tessellate(output.shapes, ctx.pixels_per_point());
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas.iter() {
                surf.egui_renderer.update_texture(&surf.device, &surf.queue, *id, delta);
            }
        }
        let texture = match surf.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => t,
            wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                surf.surface.configure(&surf.device, &surf.config);
                t
            }
            other => {
                eprintln!("[surface] {other:?}");
                surf.surface.configure(&surf.device, &surf.config);
                for id in &output.textures_delta.free {
                    surf.egui_renderer.free_texture(id);
                }
                output.textures_delta.clear();
                return;
            }
        };
        let view = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = surf.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [surf.size.0, surf.size.1],
            pixels_per_point: ctx.pixels_per_point(),
        };
        surf.egui_renderer
            .update_buffers(&surf.device, &surf.queue, &mut encoder, &clipped, &screen_descriptor);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            surf.egui_renderer.render(&mut pass, &clipped, &screen_descriptor);
        }
        surf.queue.submit([encoder.finish()]);
        drop(view);
        surf.queue.present(texture);
        for id in &output.textures_delta.free {
            surf.egui_renderer.free_texture(id);
        }
        output.textures_delta.clear();
    }
}

#[allow(deprecated)]
fn install_crypto_provider() {
    let _ = rustls::crypto::CryptoProvider::install_default(rustls::crypto::ring::default_provider());
}

// WHY: On macOS 26+ SDK builds, AppKit enables NSApplicationUpdateCycleEnabled
// by default, which caps NSEvent mouse polling to the display refresh rate
// (VSync). Registering NO via registerDefaults: opts out for both `cargo run`
// and `.app` bundles without persisting across launches, while preserving
// `-NSApplicationUpdateCycleEnabled YES` CLI overrides for A/B testing.
#[cfg(target_os = "macos")]
fn disable_macos_appkit_update_cycle() {
    use objc2::rc::autoreleasepool;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{ns_string, NSDictionary, NSNumber, NSString, NSUserDefaults};

    autoreleasepool(|_| {
        let defaults = NSUserDefaults::standardUserDefaults();
        let key: &NSString = ns_string!("NSApplicationUpdateCycleEnabled");
        let value = NSNumber::numberWithBool(false);
        let value_obj: &AnyObject = value.as_ref();
        let dict = NSDictionary::from_slices(&[key], &[value_obj]);
        // SAFETY: `dict` maps an `NSString` key to a valid property-list `NSNumber`
        // boolean value, matching `NSUserDefaults.registerDefaults:` requirements.
        unsafe {
            defaults.registerDefaults(&dict);
        }
    });
}

fn main() {
    #[cfg(target_os = "macos")]
    disable_macos_appkit_update_cycle();
    quasar_media::promote_current_thread_interactive();
    install_crypto_provider();
    let lock_path = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join(".local/share/quasar/instance.lock");
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let instance_lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .expect("instance lock file");
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(instance_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            eprintln!("[main] another Quasar instance is already running; exiting");
            std::process::exit(0);
        }
    }
    {
        let mut builder = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
        if std::env::var_os("QUASAR_LOG_STDERR").is_none() {
            let log_dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join("Library/Logs/Quasar");
            let _ = std::fs::create_dir_all(&log_dir);
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_dir.join("app.log"))
            {
                builder.target(env_logger::Target::Pipe(Box::new(std::io::LineWriter::new(file))));
            }
        }
        let _ = builder.try_init();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("quasar-rt")
        .on_thread_start(quasar_media::promote_current_thread_interactive)
        .build()
        .expect("tokio runtime");
    if std::env::var_os("QUASAR_LIVE_PROBE").is_some() {
        let code = runtime.block_on(live_probe::run_live_probe());
        std::process::exit(code);
    }

    let event_loop = EventLoop::<UserEvent>::with_user_event().build().expect("event loop");
    let proxy = event_loop.create_proxy();
    let ui_wake_pending = Arc::new(AtomicBool::new(false));

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
    let bg_pause = Arc::new(AtomicBool::new(false));
    let quit_for_update = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Mutex::new(Shared {
        settings: Some(SettingsFile::load()),
        hw_av1: quasar_media::vt_decoder::VtDecoder::supports_av1(),
        hw_hevc: quasar_media::vt_decoder::VtDecoder::supports_hevc(),
        bg_pause: bg_pause.clone(),
        quit_for_update: quit_for_update.clone(),
        ..Shared::default()
    }));
    {
        let shared2 = shared.clone();
        let proxy_wake = proxy.clone();
        let pending_wake = ui_wake_pending.clone();
        let ui_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if !pending_wake.swap(true, Ordering::AcqRel) {
                let _ = proxy_wake.send_event(UserEvent::UiDirty);
            }
        });
        runtime.spawn(async move {
            state::spawn_worker(cmd_rx, shared2, ui_wake);
        });
    }
    let _ = cmd_tx.send(Command::Restore);

    let egui_ctx = egui::Context::default();
    theme::install_fonts_and_theme(&egui_ctx);

    let mut app = App {
        proxy: Some(proxy),
        ui_wake_pending,
        window: None,
        surface: None,
        egui_ctx,
        egui_state: None,
        next_ui_repaint: None,
        shared,
        cmd_tx,
        ui_state: ui::UiState::default(),
        streaming: None,
        modifiers: ModifiersState::empty(),
        bg_pause,
        quit_for_update,
        smoke_enabled: std::env::var_os("QUASAR_SMOKE_STREAM").is_some(),
        smoke_started: false,
        last_control_flow_until: None,
        restore_presentation_opts_pending: false,
        pre_stream_frame: None,
        restore_frame_deadline: None,
        _instance_lock: instance_lock,
        _runtime: runtime,
    };
    event_loop.run_app(&mut app).expect("run app");
}

#[cfg(test)]
mod tests {
    use super::*;
    use quasar_stream::session::StatsSnapshot;

    #[test]
    fn hud_metrics_toggle_individually() {
        let stats = StatsSnapshot {
            width: 2560,
            height: 1600,
            codec: "video/H265".into(),
            bitrate_bps: 45_000_000,
            decoded_fps: 120,
            received_fps: 120,
            packet_loss_pct: 0.12,
            gateway_rtt_ms: Some(18.4),
            input_rtt_ms: Some(19.2),
            ..StatsSnapshot::default()
        };

        let all = format_hud_text(&stats, &HudMetrics::default(), Some(0.42), 3);
        assert!(all.contains("2560x1600"));
        assert!(all.contains("H265"));
        assert!(all.contains("45.0 Mbps"));
        assert!(all.contains("dec 120 fps"));
        assert!(all.contains("ping 18.4 ms"));
        assert!(all.contains("render 0.42 ms"));
        assert!(all.contains("dropped 3"));

        let minimal = HudMetrics {
            resolution: false,
            codec: false,
            bitrate: false,
            decoded_fps: true,
            received_fps: false,
            packet_loss: false,
            ping: true,
            input_rtt: false,
            present_ms: false,
            dropped: false,
        };
        assert_eq!(format_hud_text(&stats, &minimal, Some(0.42), 3), "dec 120 fps | ping 18.4 ms");
    }

    #[test]
    fn overlay_bitrate_track_clamps_to_valid_range() {
        let layout = OverlayLayout::compute(1440.0, 900.0, OverlayLayoutState::default());
        assert_eq!(layout.bitrate_from_track_x(layout.bitrate_track.x - 50.0), MIN_STREAM_BITRATE_MBPS);
        assert_eq!(
            layout.bitrate_from_track_x(layout.bitrate_track.x + layout.bitrate_track.w + 50.0),
            MAX_STREAM_BITRATE_MBPS
        );
        let mid = layout.bitrate_from_track_x(layout.bitrate_track.x + layout.bitrate_track.w * 0.5);
        assert!((40..=43).contains(&mid));
        assert_eq!(format_elapsed_duration(Duration::from_secs(3665)), "01:01:05");
    }

    #[test]
    fn overlay_hud_audio_keybinds_and_confirm_hit_cleanly_without_overlap() {
        let base = OverlayLayout::compute(1440.0, 900.0, OverlayLayoutState::default());
        let hit_center = |l: &OverlayLayout, r: LogicalRect| l.hit_session(r.x + r.w * 0.5, r.y + r.h * 0.5);
        for (i, (_, rect)) in base.bitrate_presets.iter().enumerate() {
            assert_eq!(hit_center(&base, *rect), Some(SessionOverlayAction::BitratePreset(i)));
        }
        assert_eq!(hit_center(&base, base.hud_toggle_btn), Some(SessionOverlayAction::ToggleHud));
        assert_eq!(hit_center(&base, base.hud_edit_btn), Some(SessionOverlayAction::ToggleHudElementsPanel));
        assert_eq!(hit_center(&base, base.idle_toggle_btn), Some(SessionOverlayAction::ToggleAutoAntiIdle));
        assert_eq!(hit_center(&base, base.audio_refresh_btn), Some(SessionOverlayAction::RefreshAudioDevices));
        assert_eq!(
            hit_center(&base, base.audio_output_btn),
            Some(SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Output))
        );
        assert_eq!(
            hit_center(&base, base.audio_input_btn),
            Some(SessionOverlayAction::ToggleAudioDropdown(AudioDropdownKind::Input))
        );
        assert_eq!(hit_center(&base, base.mic_enable_btn), Some(SessionOverlayAction::ToggleMicEnabled));
        assert_eq!(hit_center(&base, base.mic_mute_btn), Some(SessionOverlayAction::ToggleMicMute));
        assert_eq!(hit_center(&base, base.keybinds_toggle_btn), Some(SessionOverlayAction::ToggleKeybindsPanel));
        assert_eq!(hit_center(&base, base.copy_session_btn), Some(SessionOverlayAction::CopySessionId));
        assert_eq!(hit_center(&base, base.action_buttons[2].1), Some(SessionOverlayAction::RequestEndSession));

        let hud_open = OverlayLayout::compute(
            1440.0,
            900.0,
            OverlayLayoutState {
                hud_expanded: true,
                ..Default::default()
            },
        );
        for (i, (kind, rect)) in hud_open.hud_metric_buttons.iter().enumerate() {
            assert!(rect.x >= hud_open.hud_metrics_panel.x);
            assert!(rect.x + rect.w <= hud_open.hud_metrics_panel.x + hud_open.hud_metrics_panel.w + 0.5);
            assert!(rect.y >= hud_open.hud_metrics_panel.y);
            assert!(rect.y + rect.h <= hud_open.hud_metrics_panel.y + hud_open.hud_metrics_panel.h + 0.5);
            assert_eq!(hit_center(&hud_open, *rect), Some(SessionOverlayAction::ToggleHudMetric(*kind)));
            for (j, (_, other)) in hud_open.hud_metric_buttons.iter().enumerate() {
                if i != j {
                    let overlap_x = rect.x < other.x + other.w && rect.x + rect.w > other.x;
                    let overlap_y = rect.y < other.y + other.h && rect.y + rect.h > other.y;
                    assert!(!(overlap_x && overlap_y), "metric pills {i} and {j} overlap");
                }
            }
        }
        assert!(hud_open.audio_panel.y > hud_open.hud_metrics_panel.y + hud_open.hud_metrics_panel.h);

        let kb_open = OverlayLayout::compute(
            1440.0,
            900.0,
            OverlayLayoutState {
                keybinds_expanded: true,
                ..Default::default()
            },
        );
        assert_eq!(hit_center(&kb_open, kb_open.keybinds_reset_all_btn), Some(SessionOverlayAction::ResetAllKeybinds));
        for (act, rect) in kb_open.keybind_capture_btns {
            assert_eq!(hit_center(&kb_open, rect), Some(SessionOverlayAction::StartCaptureKeybind(act)));
        }
        for (act, rect) in kb_open.keybind_reset_btns {
            assert_eq!(hit_center(&kb_open, rect), Some(SessionOverlayAction::ResetKeybind(act)));
        }

        let confirm = OverlayLayout::compute(
            1440.0,
            900.0,
            OverlayLayoutState {
                confirm_end: true,
                ..Default::default()
            },
        );
        assert_eq!(hit_center(&confirm, confirm.confirm_cancel_btn), Some(SessionOverlayAction::CancelEndSession));
        assert_eq!(hit_center(&confirm, confirm.confirm_end_btn), Some(SessionOverlayAction::ConfirmEndSession));
        assert_eq!(hit_center(&confirm, confirm.hud_toggle_btn), None);

        assert_eq!((base.mic_enable_btn.w, base.mic_enable_btn.h), (36.0, 20.0));
        let sid_gap = base.copy_session_btn.x - (base.bottom_session_rect.x + base.bottom_session_rect.w);
        assert!((sid_gap - 6.0).abs() < 0.01, "copy button must sit right after session id (gap={sid_gap})");
        let dd_open = OverlayLayout::compute(
            1440.0,
            900.0,
            OverlayLayoutState {
                audio_dropdown: Some(AudioDropdownKind::Output),
                dropdown_item_count: 3,
                ..Default::default()
            },
        );
        assert!(
            dd_open.audio_dropdown_items[1].y > dd_open.audio_dropdown_items[0].y + dd_open.audio_dropdown_items[0].h + 2.0,
            "audio dropdown items must have clean vertical spacing"
        );
    }

    fn make_rgba_cursor(width: u32, height: u32, hx: u32, hy: u32, fill: u8) -> quasar_protocol::cursor::CursorImage {
        quasar_protocol::cursor::CursorImage {
            hotspot_x: hx,
            hotspot_y: hy,
            width,
            height,
            data: quasar_protocol::cursor::CursorImageData::Rgba {
                width,
                height,
                pixels: vec![fill; (width * height * 4) as usize],
            },
        }
    }

    #[test]
    fn custom_cursor_cache_hits_and_detects_hotspot_or_pixel_updates() {
        let mut cache = CustomCursorCache::new(CUSTOM_CURSOR_CACHE_CAPACITY);
        let arrow_a = make_rgba_cursor(16, 16, 1, 2, 0xAA);
        let arrow_a_same = make_rgba_cursor(16, 16, 1, 2, 0xAA);
        let arrow_new_hotspot = make_rgba_cursor(16, 16, 4, 5, 0xAA);
        let arrow_new_pixels = make_rgba_cursor(16, 16, 1, 2, 0xBB);

        let key_a = CustomCursorKey::from_cursor_image("arrow", &arrow_a);
        let key_a_same = CustomCursorKey::from_cursor_image("arrow", &arrow_a_same);
        let key_hotspot = CustomCursorKey::from_cursor_image("arrow", &arrow_new_hotspot);
        let key_pixels = CustomCursorKey::from_cursor_image("arrow", &arrow_new_pixels);

        assert_eq!(key_a, key_a_same);
        assert_ne!(key_a, key_hotspot, "hotspot change under same name must invalidate cache key");
        assert_ne!(key_a, key_pixels, "pixel change under same name must invalidate cache key");

        cache.insert(key_a.clone(), 1usize);
        assert_eq!(cache.get(&key_a_same), Some(1));
        assert_eq!(cache.get(&key_hotspot), None);
        assert_eq!(cache.get(&key_pixels), None);

        cache.insert(key_hotspot.clone(), 2usize);
        assert_eq!(cache.get(&key_hotspot), Some(2));
        assert_eq!(cache.get(&key_a), Some(1));
    }

    #[test]
    fn custom_cursor_cache_enforces_lru_eviction_bounds() {
        let mut cache = CustomCursorCache::new(3);
        let k0 = CustomCursorKey::from_cursor_image("c0", &make_rgba_cursor(2, 2, 0, 0, 1));
        let k1 = CustomCursorKey::from_cursor_image("c1", &make_rgba_cursor(2, 2, 0, 0, 2));
        let k2 = CustomCursorKey::from_cursor_image("c2", &make_rgba_cursor(2, 2, 0, 0, 3));
        let k3 = CustomCursorKey::from_cursor_image("c3", &make_rgba_cursor(2, 2, 0, 0, 4));

        cache.insert(k0.clone(), 10usize);
        cache.insert(k1.clone(), 20usize);
        cache.insert(k2.clone(), 30usize);
        assert_eq!(cache.len(), 3);

        // Access k0 so k1 becomes least recently used.
        assert_eq!(cache.get(&k0), Some(10));
        cache.insert(k3.clone(), 40usize);

        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(&k1), None, "least recently used cursor must be evicted");
        assert_eq!(cache.get(&k0), Some(10));
        assert_eq!(cache.get(&k2), Some(30));
        assert_eq!(cache.get(&k3), Some(40));
    }

    #[test]
    fn build_custom_cursor_source_handles_rgba_and_malformed_png_safely() {
        let valid_rgba = make_rgba_cursor(4, 4, 10, 10, 0xFF);
        assert!(build_custom_cursor_source(&valid_rgba).is_some());

        let malformed_png = quasar_protocol::cursor::CursorImage {
            hotspot_x: 0,
            hotspot_y: 0,
            width: 16,
            height: 16,
            data: quasar_protocol::cursor::CursorImageData::Png(b"\x89PNG\r\n\x1a\ncorrupt".to_vec()),
        };
        assert!(build_custom_cursor_source(&malformed_png).is_none());
    }
}
