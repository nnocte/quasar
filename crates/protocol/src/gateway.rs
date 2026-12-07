use serde_json::{json, Value};

pub const CLIENT_VER: &str = "v_7.4.50";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn gateway_value(self) -> Option<&'static str> {
        match self {
            VideoCodec::H264 => None,
            VideoCodec::Hevc => Some("h265"),
            VideoCodec::Av1 => Some("av1"),
        }
    }
}

pub fn normalize_refresh_rate(hz: u32) -> u32 {
    if hz <= 63 {
        60
    } else if hz <= 78 {
        75
    } else if hz <= 93 {
        90
    } else if hz <= 103 {
        100
    } else if hz <= 123 {
        120
    } else if hz <= 147 {
        144
    } else if hz <= 168 {
        165
    } else if hz <= 243 {
        240
    } else {
        360
    }
}

#[derive(Debug, Clone)]
pub struct GatewayStatusParams {
    pub max_framerate: u32,
    pub max_bitrate_bps: u64,
    pub cursor_zip: bool,
    pub filler: bool,
    pub network_type: String,
    pub codec: VideoCodec,
}

pub fn build_gateway_status_params(p: &GatewayStatusParams) -> Value {
    let mut obj = json!({
        "type": "web",
        "ver": CLIENT_VER,
        "gpu": "Apple, Apple Silicon Metal",
        "proto": 1,
        "framerate_max": p.max_framerate,
        "bitrate_max": p.max_bitrate_bps,
        "cursor_zip": p.cursor_zip,
        "filler": p.filler,
        "beta": 0,
        "rtcEngine": "webrtc",
        "rtcAudio": "pcm",
    });
    if !p.network_type.is_empty() && p.network_type != "unknown" {
        obj["network_type"] = json!(p.network_type);
    }
    if let Some(c) = p.codec.gateway_value() {
        obj["codec"] = json!(c);
    }
    obj
}

pub fn control_socket_query(
    width: u32,
    height: u32,
    refresh_rate: u32,
    os_code: &str,
    codec: VideoCodec,
) -> String {
    let norm_hz = normalize_refresh_rate(refresh_rate);
    let mut parts: Vec<String> = vec![
        format!("x={width}"),
        format!("y={height}"),
        "lang=en".to_string(),
        format!("refreshRate={norm_hz}"),
        "rtcEngine=webrtc".to_string(),
        "clientType=web".to_string(),
        "devType=desktop".to_string(),
        format!("os={os_code}"),
        "rtcAudio=pcm".to_string(),
    ];
    if let Some(c) = codec.gateway_value() {
        parts.push(format!("codec={c}"));
    }
    parts.join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_params_match_wire_shape() {
        let v = build_gateway_status_params(&GatewayStatusParams {
            max_framerate: 120,
            max_bitrate_bps: 45_000_000,
            cursor_zip: true,
            filler: false,
            network_type: "4g".to_string(),
            codec: VideoCodec::Av1,
        });
        assert_eq!(v["type"], "web");
        assert_eq!(v["proto"], 1);
        assert_eq!(v["framerate_max"], 120);
        assert_eq!(v["bitrate_max"], 45_000_000);
        assert_eq!(v["codec"], "av1");
        assert_eq!(v["rtcAudio"], "pcm");
    }

    #[test]
    fn h264_omits_codec_and_hevc_emits_h265() {
        let v = build_gateway_status_params(&GatewayStatusParams {
            max_framerate: 60,
            max_bitrate_bps: 20_000_000,
            cursor_zip: false,
            filler: true,
            network_type: "unknown".to_string(),
            codec: VideoCodec::H264,
        });
        assert!(v.get("codec").is_none());

        let v_hevc = build_gateway_status_params(&GatewayStatusParams {
            max_framerate: 120,
            max_bitrate_bps: 60_000_000,
            cursor_zip: true,
            filler: false,
            network_type: "unknown".to_string(),
            codec: VideoCodec::Hevc,
        });
        assert_eq!(v_hevc["codec"], "h265");
    }

    #[test]
    fn control_query_shape() {
        let q = control_socket_query(2560, 1440, 120, "mac", VideoCodec::H264);
        assert_eq!(
            q,
            "x=2560&y=1440&lang=en&refreshRate=120&rtcEngine=webrtc&clientType=web&devType=desktop&os=mac&rtcAudio=pcm"
        );
        assert!(control_socket_query(1920, 1080, 60, "mac", VideoCodec::Av1).ends_with("&codec=av1"));
        assert!(control_socket_query(2560, 1440, 120, "mac", VideoCodec::Hevc).ends_with("&codec=h265"));
    }
}
