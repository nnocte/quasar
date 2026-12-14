use crate::input::{FastDeviceOp, OutboundEvent};
use serde_json::json;

pub const AXIS_DEADZONE: i32 = 900;
pub const AXIS_THRESHOLD: i32 = 128;
pub const MAX_AXIS: i32 = 32767;

#[derive(Debug, Clone, Default)]
pub struct PadSnapshot {
    pub buttons: Vec<f32>,
    pub axes: Vec<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct PadState {
    pub buttons: Vec<f32>,
    pub axes: Vec<i32>,
    pub last_hat: u32,
}

impl PadState {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn analog_axis_value(value: f32) -> i32 {
    ((value.clamp(0.0, 1.0) * (MAX_AXIS as f32) * 2.0).round() as i32 - MAX_AXIS)
        .clamp(-MAX_AXIS, MAX_AXIS)
}

fn op_to_outbound(op: FastDeviceOp) -> OutboundEvent {
    let val = match op {
        FastDeviceOp::ControllerButton { id, button, value } => json!({
            "type": "controller", "action": "button", "id": id, "button": button, "value": value,
        }),
        FastDeviceOp::ControllerPad { id, hat } => json!({
            "type": "controller", "action": "pad", "id": id, "hat": hat,
        }),
        FastDeviceOp::ControllerAxes { id, axes, value } => json!({
            "type": "controller", "action": "axes", "id": id, "axes": axes, "value": value,
        }),
        _ => json!({}),
    };
    OutboundEvent::device_fast(val, op)
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct PadDiff {
    pub events: Vec<OutboundEvent>,
    pub combo_release: bool,
}

fn compute_hat(up: bool, down: bool, left: bool, right: bool) -> u32 {
    if up && left {
        9
    } else if up && right {
        3
    } else if down && left {
        12
    } else if down && right {
        6
    } else if up {
        1
    } else if right {
        2
    } else if down {
        4
    } else if left {
        8
    } else {
        0
    }
}

pub fn diff_pad_fast(
    state: &mut PadState,
    snap: &PadSnapshot,
    server_id: Option<u64>,
    is_f310: bool,
    iphone_axes_as_dpad: bool,
    out: &mut Vec<FastDeviceOp>,
) -> bool {
    out.clear();
    let mut combo_release = false;
    let btn = |pad: &PadSnapshot, i: usize| -> f32 { pad.buttons.get(i).copied().unwrap_or(0.0) };

    if state.buttons.len() < snap.buttons.len() {
        state.buttons.resize(snap.buttons.len(), 0.0);
    }
    if state.axes.len() < snap.axes.len() {
        state.axes.resize(snap.axes.len(), 0);
    }

    let mut dpad_changed = false;
    for i in 0..snap.buttons.len() {
        let mapped = if is_f310 && i == 2 {
            3
        } else if is_f310 && i == 3 {
            2
        } else {
            i
        };
        let raw = snap.buttons[i];
        let old = state.buttons.get(mapped).copied().unwrap_or(0.0);
        if (old - raw).abs() <= f32::EPSILON {
            continue;
        }

        if i == 6 {
            if let Some(id) = server_id {
                out.push(FastDeviceOp::ControllerAxes { id, axes: 2, value: analog_axis_value(raw) });
            }
        } else if i == 7 {
            if let Some(id) = server_id {
                out.push(FastDeviceOp::ControllerAxes { id, axes: 5, value: analog_axis_value(raw) });
            }
        } else if (8..12).contains(&i) {
            if btn(snap, 8) != 0.0 && btn(snap, 9) != 0.0 {
                combo_release = true;
            }
            if let Some(id) = server_id {
                out.push(FastDeviceOp::ControllerButton { id, button: i - 2, value: raw });
            }
        } else if (12..16).contains(&i) {
            dpad_changed = true;
        } else if let Some(id) = server_id {
            out.push(FastDeviceOp::ControllerButton { id, button: mapped, value: raw });
        }

        if mapped < state.buttons.len() {
            state.buttons[mapped] = raw;
        }
    }

    if dpad_changed {
        let hat = compute_hat(
            btn(snap, 12) != 0.0,
            btn(snap, 13) != 0.0,
            btn(snap, 14) != 0.0,
            btn(snap, 15) != 0.0,
        );
        if hat != state.last_hat {
            state.last_hat = hat;
            if let Some(id) = server_id {
                out.push(FastDeviceOp::ControllerPad { id, hat });
            }
        }
    }

    for i in 0..snap.axes.len() {
        let axis_value = snap.axes[i].clamp(-1.0, 1.0);
        if iphone_axes_as_dpad && i > 3 {
            let old = state.axes.get(i).copied().unwrap_or(0);
            let v = axis_value.round() as i32;
            if v != old {
                let hat = match (v, i > 4) {
                    (1, true) => 1,
                    (1, false) => 2,
                    (-1, true) => 4,
                    (-1, false) => 8,
                    _ => 0,
                };
                if let Some(id) = server_id {
                    out.push(FastDeviceOp::ControllerPad { id, hat });
                }
                if i < state.axes.len() {
                    state.axes[i] = v;
                }
            }
        } else {
            let raw_aval = (axis_value * MAX_AXIS as f32).round() as i32;
            let aval = if raw_aval.abs() < AXIS_DEADZONE { 0 } else { raw_aval };
            let old = state.axes.get(i).copied().unwrap_or(0);
            let center_return = aval == 0 && old != 0;
            let extreme_hit = aval.abs() == MAX_AXIS && old != aval;
            if center_return || extreme_hit || (old - aval).abs() >= AXIS_THRESHOLD {
                let temp_index = if i > 1 { i + 1 } else { i };
                if let Some(id) = server_id {
                    out.push(FastDeviceOp::ControllerAxes { id, axes: temp_index, value: aval });
                }
                if i < state.axes.len() {
                    state.axes[i] = aval;
                }
            }
        }
    }

    combo_release
}

pub fn diff_pad(
    state: &mut PadState,
    snap: &PadSnapshot,
    server_id: Option<u64>,
    is_f310: bool,
    iphone_axes_as_dpad: bool,
) -> PadDiff {
    let mut ops = Vec::new();
    let combo_release = diff_pad_fast(state, snap, server_id, is_f310, iphone_axes_as_dpad, &mut ops);
    PadDiff {
        events: ops.into_iter().map(op_to_outbound).collect(),
        combo_release,
    }
}

pub fn controller_connected(name: &str) -> OutboundEvent {
    OutboundEvent::device(json!({"type": "controller", "action": "connected", "name": name}))
}

pub fn controller_disconnected(id: u64) -> OutboundEvent {
    OutboundEvent::device(json!({"type": "controller", "action": "disconnected", "id": id}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(buttons: &[(usize, f32)], axes: &[(usize, f32)]) -> PadSnapshot {
        let mut s = PadSnapshot { buttons: vec![0.0; 16], axes: vec![0.0; 4] };
        for (i, v) in buttons {
            s.buttons[*i] = *v;
        }
        for (i, v) in axes {
            s.axes[*i] = *v;
        }
        s
    }

    #[test]
    fn face_button_and_no_repeat() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[(0, 1.0)], &[]), Some(5), false, false);
        assert_eq!(d.events.len(), 1);
        assert_eq!(d.events[0].value["button"], 0);
        assert_eq!(d.events[0].value["value"], 1.0);
        let d2 = diff_pad(&mut st, &snap(&[(0, 1.0)], &[]), Some(5), false, false);
        assert!(d2.events.is_empty());
    }

    #[test]
    fn triggers_become_axes_2_and_5() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[(6, 1.0), (7, 0.5)], &[]), Some(1), false, false);
        assert_eq!(d.events.len(), 2);
        assert_eq!(d.events[0].value["axes"], 2);
        assert_eq!(d.events[0].value["value"], 32767);
        assert_eq!(d.events[1].value["axes"], 5);
        assert_eq!(d.events[1].value["value"], 0);
    }

    #[test]
    fn buttons_8_to_11_shift_and_combo() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[(8, 1.0), (9, 1.0)], &[]), Some(2), false, false);
        assert!(d.combo_release);
        assert_eq!(d.events[0].value["button"], 6);
        assert_eq!(d.events[1].value["button"], 7);
    }

    #[test]
    fn dpad_diagonals_deduplicated() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[(12, 1.0), (15, 1.0)], &[]), Some(2), false, false);
        assert_eq!(d.events.len(), 1);
        assert_eq!(d.events[0].value["hat"], 3);
        let d2 = diff_pad(&mut st, &snap(&[(12, 1.0)], &[]), Some(2), false, false);
        assert_eq!(d2.events.len(), 1);
        assert_eq!(d2.events[0].value["hat"], 1);
        let d3 = diff_pad(&mut st, &snap(&[], &[]), Some(2), false, false);
        assert_eq!(d3.events.len(), 1);
        assert_eq!(d3.events[0].value["hat"], 0);
    }

    #[test]
    fn stick_deadzone_smooth_step_and_zero_return() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[], &[(0, 0.01)]), Some(3), false, false);
        assert!(d.events.is_empty());

        let d_active = diff_pad(&mut st, &snap(&[], &[(0, 0.03)]), Some(3), false, false);
        assert_eq!(d_active.events.len(), 1);
        assert_eq!(d_active.events[0].value["axes"], 0);

        let d_return = diff_pad(&mut st, &snap(&[], &[(0, 0.01)]), Some(3), false, false);
        assert_eq!(d_return.events.len(), 1);
        assert_eq!(d_return.events[0].value["value"], 0);

        let d2 = diff_pad(&mut st, &snap(&[], &[(2, 1.0)]), Some(3), false, false);
        assert_eq!(d2.events.len(), 1);
        assert_eq!(d2.events[0].value["axes"], 3);
        assert_eq!(d2.events[0].value["value"], 32767);
    }

    #[test]
    fn f310_swaps_buttons_2_and_3() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[(2, 1.0)], &[]), Some(4), true, false);
        assert_eq!(d.events[0].value["button"], 3);
    }

    #[test]
    fn no_server_id_no_events_but_state_advances() {
        let mut st = PadState::new();
        let d = diff_pad(&mut st, &snap(&[(0, 1.0)], &[]), None, false, false);
        assert!(d.events.is_empty());
        assert_eq!(st.buttons[0], 1.0);
    }
}
