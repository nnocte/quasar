use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FastDeviceOp {
    MouseMove { x: f64, y: f64, offset_x: i64, offset_y: i64, is_visible: bool },
    MouseButton { is_pressed: bool, btn: i64 },
    MouseWheel { delta_y: i64 },
    KeyboardButton { code: u64, is_pressed: bool },
    ControllerButton { id: u64, button: usize, value: f32 },
    ControllerPad { id: u64, hat: u32 },
    ControllerAxes { id: u64, axes: usize, value: i32 },
}

#[derive(Serialize)]
struct FastMouseMove<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    #[serde(rename = "X")]
    x: f64,
    #[serde(rename = "Y")]
    y: f64,
    #[serde(rename = "offsetX")]
    offset_x: i64,
    #[serde(rename = "offsetY")]
    offset_y: i64,
    #[serde(rename = "isVisible")]
    is_visible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

#[derive(Serialize)]
struct FastMouseBtn<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    #[serde(rename = "isPressed")]
    is_pressed: bool,
    btn: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

#[derive(Serialize)]
struct FastMouseWheel<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    #[serde(rename = "deltaY")]
    delta_y: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

#[derive(Serialize)]
struct FastKeyboardBtn<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    #[serde(rename = "isPressed")]
    is_pressed: bool,
    code: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

#[derive(Serialize)]
struct FastControllerBtn<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    id: u64,
    button: usize,
    value: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

#[derive(Serialize)]
struct FastControllerPad<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    id: u64,
    hat: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

#[derive(Serialize)]
struct FastControllerAxes<'a> {
    #[serde(rename = "type")]
    ty: &'a str,
    action: &'a str,
    id: u64,
    axes: usize,
    value: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    time: Option<u64>,
    id_cmd: u64,
    from_udp: bool,
}

impl FastDeviceOp {
    pub const fn is_continuous_motion(self) -> bool {
        matches!(self, FastDeviceOp::MouseMove { .. } | FastDeviceOp::ControllerAxes { .. })
    }

    pub const fn is_discrete(self) -> bool {
        !self.is_continuous_motion()
    }

    pub const fn requires_mouse_move_flush(self) -> bool {
        matches!(self, FastDeviceOp::MouseButton { .. } | FastDeviceOp::MouseWheel { .. })
    }

    pub fn encode_single(self, id_cmd: u64, from_udp: bool, time: Option<u64>) -> String {
        let mut buf = Vec::with_capacity(160);
        let res = match self {
            FastDeviceOp::MouseMove { x, y, offset_x, offset_y, is_visible } => serde_json::to_writer(
                &mut buf,
                &FastMouseMove { ty: "mouse", action: "move", x, y, offset_x, offset_y, is_visible, time, id_cmd, from_udp },
            ),
            FastDeviceOp::MouseButton { is_pressed, btn } => serde_json::to_writer(
                &mut buf,
                &FastMouseBtn { ty: "mouse", action: "button", is_pressed, btn, time, id_cmd, from_udp },
            ),
            FastDeviceOp::MouseWheel { delta_y } => serde_json::to_writer(
                &mut buf,
                &FastMouseWheel { ty: "mouse", action: "wheel", delta_y, time, id_cmd, from_udp },
            ),
            FastDeviceOp::KeyboardButton { code, is_pressed } => serde_json::to_writer(
                &mut buf,
                &FastKeyboardBtn { ty: "keyboard", action: "button", is_pressed, code, time, id_cmd, from_udp },
            ),
            FastDeviceOp::ControllerButton { id, button, value } => serde_json::to_writer(
                &mut buf,
                &FastControllerBtn { ty: "controller", action: "button", id, button, value, time, id_cmd, from_udp },
            ),
            FastDeviceOp::ControllerPad { id, hat } => serde_json::to_writer(
                &mut buf,
                &FastControllerPad { ty: "controller", action: "pad", id, hat, time, id_cmd, from_udp },
            ),
            FastDeviceOp::ControllerAxes { id, axes, value } => serde_json::to_writer(
                &mut buf,
                &FastControllerAxes { ty: "controller", action: "axes", id, axes, value, time, id_cmd, from_udp },
            ),
        };
        debug_assert!(res.is_ok());
        // SAFETY: serde_json always emits valid UTF-8.
        unsafe { String::from_utf8_unchecked(buf) }
    }

    pub fn encode_pair(self, id_cmd: u64, time: Option<u64>, need_dc: bool) -> (String, Option<String>) {
        let ws = self.encode_single(id_cmd, false, time);
        if !need_dc {
            return (ws, None);
        }
        // WHY: every Fast* struct ends with `"from_udp":false}`, so deriving the DC payload avoids a second JSON/float encode.
        let dc = if let Some(prefix) = ws.strip_suffix("false}") {
            let mut s = String::with_capacity(prefix.len() + 5);
            s.push_str(prefix);
            s.push_str("true}");
            s
        } else {
            self.encode_single(id_cmd, true, time)
        };
        (ws, Some(dc))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutboundEvent {
    pub value: Value,
    pub external_device: bool,
    pub fast: Option<FastDeviceOp>,
}

impl OutboundEvent {
    pub fn plain(value: Value) -> Self {
        Self { value, external_device: false, fast: None }
    }

    pub fn device(value: Value) -> Self {
        Self { value, external_device: true, fast: None }
    }

    pub fn device_fast(value: Value, fast: FastDeviceOp) -> Self {
        Self { value, external_device: true, fast: Some(fast) }
    }
}

pub fn envelope(event: &OutboundEvent, id_cmd: u64) -> (Value, Value) {
    if !event.external_device {
        return (event.value.clone(), event.value.clone());
    }
    let mut ws = event.value.clone();
    ws["id_cmd"] = json!(id_cmd);
    ws["from_udp"] = json!(false);
    let mut dc = event.value.clone();
    dc["id_cmd"] = json!(id_cmd);
    dc["from_udp"] = json!(true);
    (ws, dc)
}

pub fn mouse_connected(left: bool, middle: bool, right: bool) -> OutboundEvent {
    OutboundEvent::device(json!({
        "type": "mouse", "action": "connected",
        "LeftBtnState": left, "MiddleBtnState": middle, "RightBtnState": right,
    }))
}

pub fn mouse_move(x: f64, y: f64, offset_x: i64, offset_y: i64, is_visible: bool) -> OutboundEvent {
    OutboundEvent::device_fast(
        json!({
            "type": "mouse", "action": "move",
            "X": x, "Y": y, "offsetX": offset_x, "offsetY": offset_y,
            "isVisible": is_visible,
        }),
        FastDeviceOp::MouseMove { x, y, offset_x, offset_y, is_visible },
    )
}

pub fn mouse_button(is_pressed: bool, btn: i64) -> OutboundEvent {
    OutboundEvent::device_fast(
        json!({
            "type": "mouse", "action": "button", "isPressed": is_pressed, "btn": btn,
        }),
        FastDeviceOp::MouseButton { is_pressed, btn },
    )
}

pub fn mouse_wheel_delta_sign(delta_y: f64) -> i64 {
    if delta_y > 0.0 {
        1
    } else if delta_y < 0.0 {
        -1
    } else {
        0
    }
}

pub fn mouse_wheel(delta_y: f64) -> OutboundEvent {
    let dy = mouse_wheel_delta_sign(delta_y);
    OutboundEvent::device_fast(
        json!({
            "type": "mouse", "action": "wheel", "deltaY": dy,
        }),
        FastDeviceOp::MouseWheel { delta_y: dy },
    )
}

pub fn cursor_missed() -> OutboundEvent {
    OutboundEvent::device(json!({"type": "cursor", "action": "missed"}))
}

pub fn cursor_missed_named(name: &str) -> OutboundEvent {
    OutboundEvent::device(json!({"type": "cursor", "action": "missed", "name": name}))
}

pub fn keyboard_connected() -> OutboundEvent {
    OutboundEvent::device(json!({"type": "keyboard", "action": "connected"}))
}

pub fn keyboard_button(code: u64, is_pressed: bool) -> OutboundEvent {
    OutboundEvent::device_fast(
        json!({
            "type": "keyboard", "action": "button", "isPressed": is_pressed, "code": code,
        }),
        FastDeviceOp::KeyboardButton { code, is_pressed },
    )
}

pub fn mac_keycode_to_vk(mac: u16) -> u16 {
    match mac {
        0x00 => 0x41,
        0x01 => 0x53,
        0x02 => 0x44,
        0x03 => 0x46,
        0x04 => 0x48,
        0x05 => 0x47,
        0x06 => 0x5A,
        0x07 => 0x58,
        0x08 => 0x43,
        0x09 => 0x56,
        0x0A => 0xE2,
        0x0B => 0x42,
        0x0C => 0x51,
        0x0D => 0x57,
        0x0E => 0x45,
        0x0F => 0x52,
        0x10 => 0x59,
        0x11 => 0x54,
        0x1F => 0x4F,
        0x20 => 0x55,
        0x22 => 0x49,
        0x23 => 0x50,
        0x26 => 0x4A,
        0x28 => 0x4B,
        0x25 => 0x4C,
        0x2D => 0x4E,
        0x2E => 0x4D,
        0x12 => 0x31,
        0x13 => 0x32,
        0x14 => 0x33,
        0x15 => 0x34,
        0x17 => 0x35,
        0x16 => 0x36,
        0x1A => 0x37,
        0x1C => 0x38,
        0x19 => 0x39,
        0x1D => 0x30,
        0x18 => 0xBB,
        0x1B => 0xBD,
        0x21 => 0xDB,
        0x1E => 0xDD,
        0x29 => 0xBA,
        0x27 => 0xDE,
        0x2A => 0xDC,
        0x2B => 0xBC,
        0x2C => 0xBF,
        0x2F => 0xBE,
        0x32 => 0xC0,
        0x24 => 0x0D,
        0x4C => 0x0D,
        0x33 => 0x08,
        0x75 => 0x2E,
        0x35 => 0x1B,
        0x30 => 0x09,
        0x31 => 0x20,
        0x7B => 0x25,
        0x7C => 0x27,
        0x7D => 0x28,
        0x7E => 0x26,
        0x73 => 0x24,
        0x77 => 0x23,
        0x74 => 0x21,
        0x79 => 0x22,
        0x72 => 0x2D,
        0x6E => 0x5D,
        0x37 => 0x5B,
        0x36 => 0x5C,
        0x38 => 0xA0,
        0x3C => 0xA1,
        0x3A => 0xA4,
        0x3D => 0xA5,
        0x3B => 0xA2,
        0x3E => 0xA3,
        0x39 => 0x14,
        0x52 => 0x60,
        0x53 => 0x61,
        0x54 => 0x62,
        0x55 => 0x63,
        0x56 => 0x64,
        0x57 => 0x65,
        0x58 => 0x66,
        0x59 => 0x67,
        0x5B => 0x68,
        0x5C => 0x69,
        0x45 => 0x6B,
        0x4E => 0x6D,
        0x41 => 0x6E,
        0x43 => 0x6A,
        0x4B => 0x6F,
        0x47 => 0x90,
        0x51 => 0xBB,
        0x5D => 0xDC,
        0x5E => 0xE2,
        0x7A => 0x70,
        0x78 => 0x71,
        0x63 => 0x72,
        0x76 => 0x73,
        0x60 => 0x74,
        0x61 => 0x75,
        0x62 => 0x76,
        0x64 => 0x77,
        0x65 => 0x78,
        0x6D => 0x79,
        0x67 => 0x7A,
        0x6F => 0x7B,
        0x69 => 0x7C,
        0x6B => 0x7D,
        0x71 => 0x7E,
        0x6A => 0x7F,
        0x40 => 0x80,
        0x4F => 0x81,
        0x50 => 0x82,
        0x5A => 0x83,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_ids_and_udp_flag() {
        let (ws, dc) = envelope(&mouse_button(true, 0), 7);
        assert_eq!(ws["id_cmd"], 7);
        assert_eq!(ws["from_udp"], false);
        assert_eq!(dc["from_udp"], true);
        let (ws2, _) = envelope(&OutboundEvent::plain(json!({"type": "ping"})), 9);
        assert!(ws2.get("id_cmd").is_none());
    }

    #[test]
    fn fast_op_matches_envelope_json() {
        let op = FastDeviceOp::MouseMove { x: 0.5, y: 0.25, offset_x: 3, offset_y: -2, is_visible: true };
        let s = op.encode_single(42, true, Some(123456));
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "mouse");
        assert_eq!(v["action"], "move");
        assert_eq!(v["X"], 0.5);
        assert_eq!(v["Y"], 0.25);
        assert_eq!(v["offsetX"], 3);
        assert_eq!(v["offsetY"], -2);
        assert_eq!(v["isVisible"], true);
        assert_eq!(v["id_cmd"], 42);
        assert_eq!(v["from_udp"], true);
        assert_eq!(v["time"], 123456);
    }

    #[test]
    fn encode_pair_matches_encode_single_for_all_variants() {
        let ops = [
            FastDeviceOp::MouseMove { x: 0.125, y: 0.875, offset_x: -4, offset_y: 7, is_visible: false },
            FastDeviceOp::MouseButton { is_pressed: true, btn: 2 },
            FastDeviceOp::MouseWheel { delta_y: -1 },
            FastDeviceOp::KeyboardButton { code: 0x57, is_pressed: true },
            FastDeviceOp::ControllerButton { id: 3, button: 1, value: 0.75 },
            FastDeviceOp::ControllerPad { id: 3, hat: 6 },
            FastDeviceOp::ControllerAxes { id: 3, axes: 2, value: -16384 },
        ];
        for time in [None, Some(987654321)] {
            for op in ops {
                let (ws, dc) = op.encode_pair(99, time, true);
                assert_eq!(ws, op.encode_single(99, false, time));
                assert_eq!(dc.unwrap(), op.encode_single(99, true, time));
                let (ws_only, dc_none) = op.encode_pair(99, time, false);
                assert_eq!(ws_only, ws);
                assert!(dc_none.is_none());
            }
        }
    }

    #[test]
    fn mac_keymap_letters_modifiers_and_p() {
        assert_eq!(mac_keycode_to_vk(0x00), 0x41);
        assert_eq!(mac_keycode_to_vk(0x23), 0x50);
        assert_eq!(mac_keycode_to_vk(0x26), 0x4A);
        assert_eq!(mac_keycode_to_vk(0x38), 0xA0);
        assert_eq!(mac_keycode_to_vk(0x3E), 0xA3);
        assert_eq!(mac_keycode_to_vk(0x31), 0x20);
        assert_eq!(mac_keycode_to_vk(0x7E), 0x26);
        assert_eq!(mac_keycode_to_vk(0x35), 0x1B);
        assert_eq!(mac_keycode_to_vk(0x7A), 0x70);
        assert_eq!(mac_keycode_to_vk(0x12), 0x31);
        assert_eq!(mac_keycode_to_vk(0x0A), 0xE2);
    }

    #[test]
    fn wire_shapes_and_zero_wheel() {
        let m = mouse_move(0.5, 0.25, 3, -2, true);
        assert_eq!(m.value["type"], "mouse");
        assert_eq!(m.value["action"], "move");
        assert_eq!(m.value["X"], 0.5);
        assert_eq!(m.value["offsetX"], 3);
        assert!(m.external_device);
        assert_eq!(mouse_wheel(-120.0).value["deltaY"], -1);
        assert_eq!(mouse_wheel(120.0).value["deltaY"], 1);
        assert_eq!(mouse_wheel(0.0).value["deltaY"], 0);
        assert_eq!(mouse_wheel(-0.0).value["deltaY"], 0);
    }

    #[test]
    fn fast_device_op_classification() {
        let continuous = [
            FastDeviceOp::MouseMove { x: 0.5, y: 0.5, offset_x: 1, offset_y: -1, is_visible: true },
            FastDeviceOp::ControllerAxes { id: 1, axes: 0, value: 12000 },
        ];
        for op in continuous {
            assert!(op.is_continuous_motion());
            assert!(!op.is_discrete());
            assert!(!op.requires_mouse_move_flush());
        }

        let discrete_flush = [
            FastDeviceOp::MouseButton { is_pressed: true, btn: 0 },
            FastDeviceOp::MouseWheel { delta_y: 1 },
        ];
        for op in discrete_flush {
            assert!(!op.is_continuous_motion());
            assert!(op.is_discrete());
            assert!(op.requires_mouse_move_flush());
        }

        let discrete_no_flush = [
            FastDeviceOp::KeyboardButton { code: 0x41, is_pressed: true },
            FastDeviceOp::ControllerButton { id: 1, button: 0, value: 1.0 },
            FastDeviceOp::ControllerPad { id: 1, hat: 2 },
        ];
        for op in discrete_no_flush {
            assert!(!op.is_continuous_motion());
            assert!(op.is_discrete());
            assert!(!op.requires_mouse_move_flush());
        }
    }
}
