#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityPreset {
    Auto,
    High,
    Balanced,
    DataSaver,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectRatio {
    Auto,
    Ratio16x9,
    Ratio16x10,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionPreset {
    Auto,
    P720,
    P1080,
    P1440,
    P2160,
    W800,
    W1200,
    W1600,
    W2400,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingPreset {
    Auto,
    H264,
    Av1,
    Hevc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolutionOption {
    pub value: ResolutionPreset,
    pub aspect: AspectRatio,
    pub tier: &'static str,
    pub width: u32,
    pub height: u32,
}

pub const RESOLUTION_OPTIONS: [ResolutionOption; 9] = [
    ResolutionOption { value: ResolutionPreset::Auto, aspect: AspectRatio::Auto, tier: "AUTO", width: 0, height: 0 },
    ResolutionOption { value: ResolutionPreset::P720, aspect: AspectRatio::Ratio16x9, tier: "720p", width: 1280, height: 720 },
    ResolutionOption { value: ResolutionPreset::P1080, aspect: AspectRatio::Ratio16x9, tier: "1080p", width: 1920, height: 1080 },
    ResolutionOption { value: ResolutionPreset::P1440, aspect: AspectRatio::Ratio16x9, tier: "1440p", width: 2560, height: 1440 },
    ResolutionOption { value: ResolutionPreset::P2160, aspect: AspectRatio::Ratio16x9, tier: "4K", width: 3840, height: 2160 },
    ResolutionOption { value: ResolutionPreset::W800, aspect: AspectRatio::Ratio16x10, tier: "800p", width: 1280, height: 800 },
    ResolutionOption { value: ResolutionPreset::W1200, aspect: AspectRatio::Ratio16x10, tier: "1200p", width: 1920, height: 1200 },
    ResolutionOption { value: ResolutionPreset::W1600, aspect: AspectRatio::Ratio16x10, tier: "1600p", width: 2560, height: 1600 },
    ResolutionOption { value: ResolutionPreset::W2400, aspect: AspectRatio::Ratio16x10, tier: "4K", width: 3840, height: 2400 },
];

pub fn option_for_preset(preset: ResolutionPreset) -> ResolutionOption {
    RESOLUTION_OPTIONS
        .iter()
        .copied()
        .find(|o| o.value == preset)
        .unwrap_or(RESOLUTION_OPTIONS[0])
}

pub fn resolution_for_preset(preset: ResolutionPreset) -> Option<(u32, u32)> {
    RESOLUTION_OPTIONS
        .iter()
        .find(|o| o.value == preset && o.width > 0)
        .map(|o| (o.width, o.height))
}

pub const MIN_STREAM_BITRATE_MBPS: u32 = 3;
pub const MAX_STREAM_BITRATE_MBPS: u32 = 80;

pub fn clamp_bitrate_mbps(v: u32) -> u32 {
    v.clamp(MIN_STREAM_BITRATE_MBPS, MAX_STREAM_BITRATE_MBPS)
}

pub fn normalize_valid_framerate(fps: u32) -> u32 {
    if fps <= 60 {
        60
    } else {
        120
    }
}

pub fn to_landscape_resolution(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (1920, 1080);
    }
    (width.max(height), width.min(height))
}

pub fn snap_auto_resolution(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = to_landscape_resolution(width, height);
    let aspect = w as f64 / (h.max(1) as f64);
    if aspect < 1.689 {
        if w < 1600 {
            (1280, 800)
        } else if w < 2240 {
            (1920, 1200)
        } else if w < 3200 {
            (2560, 1600)
        } else {
            (3840, 2400)
        }
    } else if w < 1600 {
        (1280, 720)
    } else if w < 2240 {
        (1920, 1080)
    } else if w < 3200 {
        (2560, 1440)
    } else {
        (3840, 2160)
    }
}

#[derive(Debug, Clone)]
pub struct StreamSettings {
    pub max_bitrate_mbps: u32,
    pub max_framerate: u32,
    pub resolution: ResolutionPreset,
    pub encoding: EncodingPreset,
    pub fsr_enabled: bool,
    pub microphone_enabled: bool,
    pub filler_enabled: bool,
    pub quality: QualityPreset,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            max_bitrate_mbps: 45,
            max_framerate: 120,
            resolution: ResolutionPreset::Auto,
            encoding: EncodingPreset::Auto,
            fsr_enabled: false,
            microphone_enabled: false,
            filler_enabled: false,
            quality: QualityPreset::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_resolve() {
        assert_eq!(resolution_for_preset(ResolutionPreset::Auto), None);
        assert_eq!(resolution_for_preset(ResolutionPreset::P720), Some((1280, 720)));
        assert_eq!(resolution_for_preset(ResolutionPreset::P1080), Some((1920, 1080)));
        assert_eq!(resolution_for_preset(ResolutionPreset::P1440), Some((2560, 1440)));
        assert_eq!(resolution_for_preset(ResolutionPreset::P2160), Some((3840, 2160)));
        assert_eq!(resolution_for_preset(ResolutionPreset::W800), Some((1280, 800)));
        assert_eq!(resolution_for_preset(ResolutionPreset::W1200), Some((1920, 1200)));
        assert_eq!(resolution_for_preset(ResolutionPreset::W1600), Some((2560, 1600)));
        assert_eq!(resolution_for_preset(ResolutionPreset::W2400), Some((3840, 2400)));

        assert_eq!(option_for_preset(ResolutionPreset::W1600).aspect, AspectRatio::Ratio16x10);
        assert_eq!(option_for_preset(ResolutionPreset::P1440).aspect, AspectRatio::Ratio16x9);
        assert_eq!(option_for_preset(ResolutionPreset::Auto).aspect, AspectRatio::Auto);

        assert_eq!(clamp_bitrate_mbps(1), 3);
        assert_eq!(clamp_bitrate_mbps(999), 80);
        assert_eq!(normalize_valid_framerate(30), 60);
        assert_eq!(normalize_valid_framerate(60), 60);
        assert_eq!(normalize_valid_framerate(120), 120);
        assert_eq!(normalize_valid_framerate(144), 120);
        assert_eq!(normalize_valid_framerate(240), 120);
        assert_eq!(to_landscape_resolution(720, 1280), (1280, 720));
        assert_eq!(to_landscape_resolution(0, 0), (1920, 1080));
    }

    #[test]
    fn auto_snapping_respects_16x9_and_16x10_aspects() {
        assert_eq!(snap_auto_resolution(1440, 900), (1280, 800));
        assert_eq!(snap_auto_resolution(1920, 1200), (1920, 1200));
        assert_eq!(snap_auto_resolution(2560, 1600), (2560, 1600));
        assert_eq!(snap_auto_resolution(3024, 1964), (2560, 1600));
        assert_eq!(snap_auto_resolution(3456, 2234), (3840, 2400));

        assert_eq!(snap_auto_resolution(1280, 720), (1280, 720));
        assert_eq!(snap_auto_resolution(1920, 1080), (1920, 1080));
        assert_eq!(snap_auto_resolution(2560, 1440), (2560, 1440));
        assert_eq!(snap_auto_resolution(3840, 2160), (3840, 2160));
    }
}
