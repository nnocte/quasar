use quasar_protocol::gamepad::{diff_pad_fast, PadSnapshot, PadState};
use quasar_protocol::input::{mouse_wheel_delta_sign, FastDeviceOp};
use quasar_stream::session::InputSender;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use winit::keyboard::KeyCode;

const PIXELS_PER_WHEEL_LINE: f64 = 28.0;

pub fn winit_key_to_mac_vk(key: KeyCode) -> u16 {
    match key {
        KeyCode::KeyA => 0x00,
        KeyCode::KeyS => 0x01,
        KeyCode::KeyD => 0x02,
        KeyCode::KeyF => 0x03,
        KeyCode::KeyH => 0x04,
        KeyCode::KeyG => 0x05,
        KeyCode::KeyZ => 0x06,
        KeyCode::KeyX => 0x07,
        KeyCode::KeyC => 0x08,
        KeyCode::KeyV => 0x09,
        KeyCode::IntlBackslash => 0x0A,
        KeyCode::KeyB => 0x0B,
        KeyCode::KeyQ => 0x0C,
        KeyCode::KeyW => 0x0D,
        KeyCode::KeyE => 0x0E,
        KeyCode::KeyR => 0x0F,
        KeyCode::KeyY => 0x10,
        KeyCode::KeyT => 0x11,
        KeyCode::Digit1 => 0x12,
        KeyCode::Digit2 => 0x13,
        KeyCode::Digit3 => 0x14,
        KeyCode::Digit4 => 0x15,
        KeyCode::Digit6 => 0x16,
        KeyCode::Digit5 => 0x17,
        KeyCode::Equal => 0x18,
        KeyCode::Digit9 => 0x19,
        KeyCode::Digit7 => 0x1A,
        KeyCode::Minus => 0x1B,
        KeyCode::Digit8 => 0x1C,
        KeyCode::Digit0 => 0x1D,
        KeyCode::BracketRight => 0x1E,
        KeyCode::KeyO => 0x1F,
        KeyCode::KeyU => 0x20,
        KeyCode::BracketLeft => 0x21,
        KeyCode::KeyI => 0x22,
        KeyCode::KeyP => 0x23,
        KeyCode::Enter => 0x24,
        KeyCode::KeyL => 0x25,
        KeyCode::KeyJ => 0x26,
        KeyCode::Quote => 0x27,
        KeyCode::KeyK => 0x28,
        KeyCode::Semicolon => 0x29,
        KeyCode::Backslash => 0x2A,
        KeyCode::Comma => 0x2B,
        KeyCode::Slash => 0x2C,
        KeyCode::KeyN => 0x2D,
        KeyCode::KeyM => 0x2E,
        KeyCode::Period => 0x2F,
        KeyCode::Backquote => 0x32,
        KeyCode::Tab => 0x30,
        KeyCode::Space => 0x31,
        KeyCode::Backspace => 0x33,
        KeyCode::Escape => 0x35,
        KeyCode::SuperLeft => 0x37,
        KeyCode::SuperRight => 0x36,
        KeyCode::ShiftLeft => 0x38,
        KeyCode::CapsLock => 0x39,
        KeyCode::AltLeft => 0x3A,
        KeyCode::ControlLeft => 0x3B,
        KeyCode::ShiftRight => 0x3C,
        KeyCode::AltRight => 0x3D,
        KeyCode::ControlRight => 0x3E,
        KeyCode::NumpadDecimal => 0x41,
        KeyCode::NumpadMultiply => 0x43,
        KeyCode::NumpadAdd => 0x45,
        KeyCode::NumpadClear => 0x47,
        KeyCode::NumpadDivide => 0x4B,
        KeyCode::NumpadEnter => 0x4C,
        KeyCode::NumpadSubtract => 0x4E,
        KeyCode::NumpadEqual => 0x51,
        KeyCode::Numpad0 => 0x52,
        KeyCode::Numpad1 => 0x53,
        KeyCode::Numpad2 => 0x54,
        KeyCode::Numpad3 => 0x55,
        KeyCode::Numpad4 => 0x56,
        KeyCode::Numpad5 => 0x57,
        KeyCode::Numpad6 => 0x58,
        KeyCode::Numpad7 => 0x59,
        KeyCode::Numpad8 => 0x5B,
        KeyCode::Numpad9 => 0x5C,
        KeyCode::IntlYen => 0x5D,
        KeyCode::IntlRo => 0x5E,
        KeyCode::F5 => 0x60,
        KeyCode::F6 => 0x61,
        KeyCode::F7 => 0x62,
        KeyCode::F3 => 0x63,
        KeyCode::F8 => 0x64,
        KeyCode::F9 => 0x65,
        KeyCode::F11 => 0x67,
        KeyCode::F10 => 0x6D,
        KeyCode::F12 => 0x6F,
        KeyCode::Help => 0x72,
        KeyCode::Home => 0x73,
        KeyCode::PageUp => 0x74,
        KeyCode::Delete => 0x75,
        KeyCode::End => 0x77,
        KeyCode::PageDown => 0x79,
        KeyCode::F1 => 0x7A,
        KeyCode::ArrowLeft => 0x7B,
        KeyCode::ArrowRight => 0x7C,
        KeyCode::ArrowDown => 0x7D,
        KeyCode::ArrowUp => 0x7E,
        KeyCode::F2 => 0x78,
        KeyCode::F4 => 0x76,
        KeyCode::F13 => 0x69,
        KeyCode::F14 => 0x6B,
        KeyCode::F15 => 0x71,
        KeyCode::F16 => 0x6A,
        KeyCode::F17 => 0x40,
        KeyCode::F18 => 0x4F,
        KeyCode::F19 => 0x50,
        KeyCode::F20 => 0x5A,
        KeyCode::PrintScreen => 0x69,
        KeyCode::ScrollLock => 0x6B,
        KeyCode::Pause => 0x71,
        KeyCode::Insert => 0x72,
        KeyCode::ContextMenu => 0x6E,
        KeyCode::NumLock => 0x47,
        _ => 0,
    }
}

pub fn key_to_vk(key: KeyCode) -> u16 {
    let mac = winit_key_to_mac_vk(key);
    if mac == 0 && key != KeyCode::KeyA {
        return 0;
    }
    quasar_protocol::input::mac_keycode_to_vk(mac)
}

#[derive(Default)]
pub struct KeyboardMouseState {
    pub pressed: HashSet<u16>,
    pub pressed_mouse: u8,
    pub last_norm: (f64, f64),
    pub rel_remainder: (f64, f64),
    pub wheel_remainder: f64,
}

impl KeyboardMouseState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn key_event(&mut self, vk: u16, pressed: bool, input: &InputSender) {
        if vk == 0 {
            return;
        }
        if pressed {
            if !self.pressed.insert(vk) {
                return;
            }
        } else if !self.pressed.remove(&vk) {
            return;
        }
        input.send_fast(FastDeviceOp::KeyboardButton { code: vk as u64, is_pressed: pressed });
    }

    pub fn release_all(&mut self, input: &InputSender) {
        let keys: Vec<u16> = self.pressed.drain().collect();
        for vk in keys {
            input.send_fast(FastDeviceOp::KeyboardButton { code: vk as u64, is_pressed: false });
        }
        let held_btns = self.pressed_mouse;
        self.pressed_mouse = 0;
        for btn in 0..5u8 {
            if (held_btns & (1 << btn)) != 0 {
                input.send_fast(FastDeviceOp::MouseButton { is_pressed: false, btn: btn as i64 });
            }
        }
        self.rel_remainder = (0.0, 0.0);
        self.wheel_remainder = 0.0;
    }

    pub fn mouse_move_absolute(&mut self, norm: (f64, f64), movement: (f64, f64), input: &InputSender) {
        let clamped = (norm.0.clamp(0.0, 1.0), norm.1.clamp(0.0, 1.0));
        self.last_norm = clamped;
        self.rel_remainder = (0.0, 0.0);
        input.send_fast(FastDeviceOp::MouseMove {
            x: clamped.0,
            y: clamped.1,
            offset_x: movement.0.round() as i64,
            offset_y: movement.1.round() as i64,
            is_visible: true,
        });
    }

    pub fn mouse_move_relative(&mut self, delta: (f64, f64), sense: f64, input: &InputSender) {
        let total_x = delta.0 * sense + self.rel_remainder.0;
        let total_y = delta.1 * sense + self.rel_remainder.1;
        let off_x = total_x.trunc();
        let off_y = total_y.trunc();
        self.rel_remainder = (total_x - off_x, total_y - off_y);
        let ix = off_x as i64;
        let iy = off_y as i64;
        if ix == 0 && iy == 0 {
            return;
        }
        input.send_fast(FastDeviceOp::MouseMove {
            x: self.last_norm.0,
            y: self.last_norm.1,
            offset_x: ix,
            offset_y: iy,
            is_visible: false,
        });
    }

    pub fn mouse_button(&mut self, btn: i64, pressed: bool, input: &InputSender) {
        if (0..5).contains(&btn) {
            let mask = 1u8 << (btn as u8);
            if pressed {
                self.pressed_mouse |= mask;
            } else {
                self.pressed_mouse &= !mask;
            }
        }
        input.send_fast(FastDeviceOp::MouseButton { is_pressed: pressed, btn });
    }

    pub fn mouse_wheel_lines(&mut self, delta_lines: f64, input: &InputSender) {
        if !delta_lines.is_finite() || delta_lines == 0.0 {
            return;
        }
        if (self.wheel_remainder > 0.0 && delta_lines < 0.0)
            || (self.wheel_remainder < 0.0 && delta_lines > 0.0)
        {
            self.wheel_remainder = 0.0;
        }
        self.wheel_remainder += delta_lines;
        let steps = (self.wheel_remainder.trunc() as i64).clamp(-8, 8);
        if steps == 0 {
            return;
        }
        self.wheel_remainder -= steps as f64;
        let dy = mouse_wheel_delta_sign(if steps > 0 { 1.0 } else { -1.0 });
        for _ in 0..steps.unsigned_abs() {
            input.send_fast(FastDeviceOp::MouseWheel { delta_y: dy });
        }
    }

    pub fn mouse_wheel_pixels(&mut self, delta_pixels_y: f64, input: &InputSender) {
        self.mouse_wheel_lines(delta_pixels_y / PIXELS_PER_WHEEL_LINE, input);
    }
}

pub fn content_rect(win_w: f64, win_h: f64, stream_w: u32, stream_h: u32) -> (f64, f64, f64, f64) {
    if win_w <= 0.0 || win_h <= 0.0 || stream_w == 0 || stream_h == 0 {
        return (0.0, 0.0, win_w, win_h);
    }
    let stream_aspect = stream_w as f64 / stream_h as f64;
    let win_aspect = win_w / win_h;
    if win_aspect > stream_aspect {
        let w = win_h * stream_aspect;
        ((win_w - w) / 2.0, 0.0, w, win_h)
    } else {
        let h = win_w / stream_aspect;
        (0.0, (win_h - h) / 2.0, win_w, h)
    }
}

pub fn normalize_cursor_pos(
    lx: f64,
    ly: f64,
    win_w: f64,
    win_h: f64,
    stream_w: u32,
    stream_h: u32,
) -> (f64, f64) {
    let (rx, ry, rw, rh) = content_rect(win_w, win_h, stream_w, stream_h);
    // WHY: macOS screen cursor coordinates span [0, W-1] x [0, H-1]; dividing by (span - 1) ensures
    // bottom/right screen edges reach exact 1.0 for MOBA/RTS edge-panning at 1600p/4K.
    let norm_axis = |pos: f64, origin: f64, span: f64| -> f64 {
        let rel = pos - origin;
        if rel <= 0.5 {
            return 0.0;
        }
        let max_coord = (span - 1.0).max(1.0);
        if rel >= max_coord - 0.5 {
            return 1.0;
        }
        (rel / max_coord).clamp(0.0, 1.0)
    };
    (norm_axis(lx, rx, rw), norm_axis(ly, ry, rh))
}

pub struct GamepadThread {
    pub stop: Arc<AtomicBool>,
    pub handle: Option<std::thread::JoinHandle<()>>,
}

pub fn spawn_gamepad_thread(
    input: InputSender,
    controller_ids: Arc<Mutex<HashMap<String, u64>>>,
) -> GamepadThread {
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::Builder::new()
        .name("quasar-pad".into())
        .spawn(move || {
            quasar_media::promote_current_thread_interactive();
            let mut gilrs = match gilrs::Gilrs::new() {
                Ok(g) => g,
                Err(e) => {
                    eprintln!("[gamepad] unavailable: {e}");
                    return;
                }
            };
            let mut states: HashMap<usize, PadState> = HashMap::new();
            let mut names: HashMap<usize, String> = HashMap::new();
            let mut is_f310_map: HashMap<usize, bool> = HashMap::new();
            let mut active_gids: HashSet<usize> = HashSet::with_capacity(4);
            let mut snapshot = PadSnapshot { buttons: vec![0.0; 16], axes: vec![0.0; 4] };
            let mut fast_ops: Vec<FastDeviceOp> = Vec::with_capacity(16);
            let mut counter: usize = 0;
            loop {
                if stop2.load(Ordering::Relaxed) {
                    break;
                }
                // WHY: sleep longer when no controller is connected while still waking immediately on HID connect.
                let wait_ms = if states.is_empty() { 25 } else { 1 };
                let _ = gilrs.next_event_blocking(Some(Duration::from_millis(wait_ms)));
                while gilrs.next_event().is_some() {}

                active_gids.clear();
                for (gid, pad) in gilrs.gamepads() {
                    let gid_usize: usize = gid.into();
                    let name = names.entry(gid_usize).or_insert_with(|| {
                        let c = counter;
                        counter += 1;
                        format!("{}{}", pad.name(), c)
                    });
                    let is_f310 = *is_f310_map
                        .entry(gid_usize)
                        .or_insert_with(|| pad.name().to_ascii_lowercase().contains("f310"));
                    active_gids.insert(gid_usize);
                    let server_id = controller_ids.lock().unwrap().get(name.as_str()).copied();
                    if server_id.is_none() && !states.contains_key(&gid_usize) {
                        input.send_event(quasar_protocol::gamepad::controller_connected(name));
                        states.insert(gid_usize, PadState::new());
                        continue;
                    }
                    fill_snapshot_of(&pad, &mut snapshot);
                    let state = states.entry(gid_usize).or_default();
                    let _ = diff_pad_fast(state, &snapshot, server_id, is_f310, false, &mut fast_ops);
                    for op in fast_ops.drain(..) {
                        input.send_fast(op);
                    }
                }

                if states.len() > active_gids.len() {
                    let vanished: Vec<usize> = states
                        .keys()
                        .copied()
                        .filter(|g| !active_gids.contains(g))
                        .collect();
                    for gid_usize in vanished {
                        states.remove(&gid_usize);
                        if let Some(name) = names.remove(&gid_usize) {
                            if let Some(id) = controller_ids.lock().unwrap().remove(&name) {
                                input.send_event(quasar_protocol::gamepad::controller_disconnected(id));
                            }
                        }
                        is_f310_map.remove(&gid_usize);
                    }
                }
            }
        })
        .ok();
    GamepadThread { stop, handle }
}

impl GamepadThread {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn fill_snapshot_of(pad: &gilrs::Gamepad, out: &mut PadSnapshot) {
    use gilrs::{Axis, Button};
    let b = |btn: Button| pad.button_data(btn).map(|d| d.value()).unwrap_or(0.0);
    let a = |axis: Axis| pad.axis_data(axis).map(|d| d.value()).unwrap_or(0.0);
    out.buttons.resize(16, 0.0);
    out.buttons[0] = b(Button::South);
    out.buttons[1] = b(Button::East);
    out.buttons[2] = b(Button::West);
    out.buttons[3] = b(Button::North);
    out.buttons[4] = b(Button::LeftTrigger);
    out.buttons[5] = b(Button::RightTrigger);
    out.buttons[6] = b(Button::LeftTrigger2);
    out.buttons[7] = b(Button::RightTrigger2);
    out.buttons[8] = b(Button::Select);
    out.buttons[9] = b(Button::Start);
    out.buttons[10] = b(Button::LeftThumb);
    out.buttons[11] = b(Button::RightThumb);
    out.buttons[12] = b(Button::DPadUp);
    out.buttons[13] = b(Button::DPadDown);
    out.buttons[14] = b(Button::DPadLeft);
    out.buttons[15] = b(Button::DPadRight);
    out.axes.resize(4, 0.0);
    out.axes[0] = a(Axis::LeftStickX);
    out.axes[1] = a(Axis::LeftStickY);
    out.axes[2] = a(Axis::RightStickX);
    out.axes[3] = a(Axis::RightStickY);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_covers_common_gaming_keys() {
        assert_eq!(key_to_vk(KeyCode::KeyW), 0x57);
        assert_eq!(key_to_vk(KeyCode::KeyA), 0x41);
        assert_eq!(key_to_vk(KeyCode::KeyS), 0x53);
        assert_eq!(key_to_vk(KeyCode::KeyD), 0x44);
        assert_eq!(key_to_vk(KeyCode::KeyP), 0x50);
        assert_eq!(key_to_vk(KeyCode::ShiftLeft), 0xA0);
        assert_eq!(key_to_vk(KeyCode::ControlLeft), 0xA2);
        assert_eq!(key_to_vk(KeyCode::Space), 0x20);
    }

    #[test]
    fn subpixel_relative_motion_accumulates_without_zero_spam() {
        let sender = InputSender::new();
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        sender.attach_ws(ws_tx);

        let mut kbm = KeyboardMouseState::new();
        kbm.mouse_move_relative((0.4, 0.4), 1.0, &sender);
        assert!(ws_rx.try_recv().is_err());

        kbm.mouse_move_relative((0.7, 0.7), 1.0, &sender);
        let msg = ws_rx.try_recv().expect("accumulated step emitted");
        assert!(msg.contains("\"offsetX\":1"));
        assert!(msg.contains("\"offsetY\":1"));
    }

    #[test]
    fn pixel_scroll_accumulates_smoothly() {
        let sender = InputSender::new();
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        sender.attach_ws(ws_tx);

        let mut kbm = KeyboardMouseState::new();
        kbm.mouse_wheel_pixels(10.0, &sender);
        assert!(ws_rx.try_recv().is_err());
        kbm.mouse_wheel_pixels(20.0, &sender);
        let msg = ws_rx.try_recv().expect("one wheel notch");
        assert!(msg.contains("\"deltaY\":1"));
        assert!(ws_rx.try_recv().is_err());
    }

    #[test]
    fn release_all_releases_held_mouse_buttons_and_keys() {
        let sender = InputSender::new();
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::unbounded_channel();
        sender.attach_ws(ws_tx);

        let mut kbm = KeyboardMouseState::new();
        kbm.key_event(0x57, true, &sender);
        kbm.mouse_button(0, true, &sender);
        kbm.mouse_button(3, true, &sender);
        while ws_rx.try_recv().is_ok() {}

        kbm.release_all(&sender);
        let mut released = Vec::new();
        while let Ok(m) = ws_rx.try_recv() {
            released.push(m);
        }
        assert_eq!(released.len(), 3);
    }

    #[test]
    fn normalize_cursor_pos_hits_exact_edges_at_1600p_and_letterboxed_1080p() {
        let (x0, y0) = normalize_cursor_pos(0.0, 0.0, 1312.0, 820.0, 2560, 1600);
        assert_eq!((x0, y0), (0.0, 0.0));
        let (x1, y1) = normalize_cursor_pos(1311.0, 819.0, 1312.0, 820.0, 2560, 1600);
        assert_eq!((x1, y1), (1.0, 1.0));
        let (cx, cy) = normalize_cursor_pos(655.5, 409.5, 1312.0, 820.0, 2560, 1600);
        assert!((cx - 0.5).abs() < 1e-6 && (cy - 0.5).abs() < 1e-6);

        let (_, top_lb) = normalize_cursor_pos(656.0, 20.0, 1312.0, 820.0, 1920, 1080);
        let (_, bot_lb) = normalize_cursor_pos(656.0, 819.0, 1312.0, 820.0, 1920, 1080);
        assert_eq!(top_lb, 0.0);
        assert_eq!(bot_lb, 1.0);
    }
}
