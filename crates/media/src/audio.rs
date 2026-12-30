use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, StreamConfig, SupportedStreamConfig};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub const SAMPLE_RATE: u32 = 48000;
pub const CHANNELS: u16 = 2;

const TARGET_MIN_FRAMES: usize = 256;
const TARGET_MAX_FRAMES: usize = 2048;
const TARGET_STEP_FRAMES: usize = 256;
const FINE_SCALE_LIMIT: f64 = 250e-6;
const CATCHUP_SCALE_LIMIT: f64 = 1500e-6;
const DRIFT_GAIN: f64 = 5e-5;
const STABLE_PACKETS_TO_DECAY_BASE: usize = 1500;
const STABLE_PACKETS_TO_DECAY_MAX: usize = 6000;
pub const PACKET_FRAMES: usize = SAMPLE_RATE as usize / 50;
const HIGH_WATER_EXTRA_FRAMES: usize = PACKET_FRAMES * 3;

pub struct LockFreeAudioRing {
    buf: Box<[UnsafeCell<f32>]>,
    mask: usize,
    read_pos: AtomicUsize,
    write_pos: AtomicUsize,
}

unsafe impl Send for LockFreeAudioRing {}
unsafe impl Sync for LockFreeAudioRing {}

impl LockFreeAudioRing {
    pub fn new(min_capacity_frames: usize) -> Self {
        let samples = (min_capacity_frames * CHANNELS as usize).max(256).next_power_of_two();
        let buf: Vec<UnsafeCell<f32>> = (0..samples).map(|_| UnsafeCell::new(0.0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            mask: samples - 1,
            read_pos: AtomicUsize::new(0),
            write_pos: AtomicUsize::new(0),
        }
    }

    pub fn capacity_samples(&self) -> usize {
        self.mask + 1
    }

    pub fn len_samples(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        w.wrapping_sub(r)
    }

    pub fn len_frames(&self) -> usize {
        self.len_samples() / CHANNELS as usize
    }

    pub fn push_interleaved(&self, samples: &[f32]) -> usize {
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let cap = self.capacity_samples();
        let room = cap.saturating_sub(used) & !1usize;
        let take = (samples.len() & !1usize).min(room);
        for (i, &s) in samples[..take].iter().enumerate() {
            let idx = w.wrapping_add(i) & self.mask;
            unsafe {
                *self.buf[idx].get() = s;
            }
        }
        self.write_pos.store(w.wrapping_add(take), Ordering::Release);
        take
    }

    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        self.pop_into_bounded(out, 0, 0).0
    }

    pub fn pop_into_bounded(
        &self,
        out: &mut [f32],
        max_buffered_samples: usize,
        trim_to_samples: usize,
    ) -> (usize, usize) {
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let mut avail = w.wrapping_sub(r) & !1usize;
        let out_even = out.len() & !1usize;
        let mut trimmed = 0usize;
        if max_buffered_samples > 0 {
            let limit = (max_buffered_samples & !1usize).max(out_even);
            if avail > limit {
                // WHY: consumer-only read_pos advance keeps SPSC soundness while bounding burst latency without packet truncation.
                let keep = (trim_to_samples & !1usize).max(out_even).min(limit);
                trimmed = avail.saturating_sub(keep) & !1usize;
                r = r.wrapping_add(trimmed);
                avail = avail.saturating_sub(trimmed);
            }
        }
        let n = out_even.min(avail);
        for (i, slot) in out[..n].iter_mut().enumerate() {
            let idx = r.wrapping_add(i) & self.mask;
            unsafe {
                *slot = *self.buf[idx].get();
            }
        }
        for slot in out[n..].iter_mut() {
            *slot = 0.0;
        }
        self.read_pos.store(r.wrapping_add(n), Ordering::Release);
        (n, trimmed)
    }

    pub fn trim_to_max(&self, max_buffered_samples: usize, trim_to_samples: usize) -> usize {
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r) & !1usize;
        let limit = max_buffered_samples & !1usize;
        if limit == 0 || avail <= limit {
            return 0;
        }
        let keep = (trim_to_samples & !1usize).min(limit);
        let trimmed = avail.saturating_sub(keep) & !1usize;
        if trimmed > 0 {
            self.read_pos.store(r.wrapping_add(trimmed), Ordering::Release);
        }
        trimmed
    }
}

#[derive(Clone, Copy)]
pub struct StereoResampler {
    phase: f64,
    prev: [f32; 2],
    scale: f64,
}

impl StereoResampler {
    pub fn new() -> Self {
        Self { phase: 0.0, prev: [0.0, 0.0], scale: 1.0 }
    }

    pub fn set_scale(&mut self, scale: f64) {
        self.scale = scale.clamp(1.0 - FINE_SCALE_LIMIT, 1.0 + CATCHUP_SCALE_LIMIT);
    }

    pub fn convert_into(&mut self, input: &[f32], in_rate: u32, out_rate: u32, out: &mut Vec<f32>) {
        out.clear();
        let frames = input.len() / 2;
        if frames == 0 {
            return;
        }
        let saved_prev = self.prev;
        self.prev = [input[frames * 2 - 2], input[frames * 2 - 1]];
        if in_rate == out_rate && (self.scale - 1.0).abs() < 1e-12 && self.phase.abs() < 1e-12 {
            out.extend_from_slice(&input[..frames * 2]);
            return;
        }
        let step = in_rate as f64 / out_rate as f64 * self.scale;
        let est = (frames as f64 / step) as usize * 2 + 4;
        if out.capacity() < est {
            out.reserve(est - out.capacity());
        }
        let sample_at = |pos: f64, input: &[f32], prev: [f32; 2]| -> [f32; 2] {
            let idx = pos.floor() as i64;
            let frac = (pos - idx as f64) as f32;
            let get = |i: i64| -> [f32; 2] {
                if i < 0 {
                    prev
                } else if (i as usize) < frames {
                    [input[i as usize * 2], input[i as usize * 2 + 1]]
                } else {
                    [input[frames * 2 - 2], input[frames * 2 - 1]]
                }
            };
            let a = get(idx);
            let b = get(idx + 1);
            [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac]
        };
        while self.phase < frames as f64 {
            let s = sample_at(self.phase, input, saved_prev);
            out.push(s[0]);
            out.push(s[1]);
            self.phase += step;
        }
        self.phase -= frames as f64;
    }
}

impl Default for StereoResampler {
    fn default() -> Self {
        Self::new()
    }
}

pub struct OpusAudioDecoder {
    inner: opus::Decoder,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, String> {
        let inner = opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo)
            .map_err(|e| format!("opus decoder: {e:?}"))?;
        Ok(Self { inner })
    }

    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize, String> {
        self.inner.decode_float(packet, out, false).map_err(|e| format!("opus decode: {e:?}"))
    }

    pub fn decode_fec(&mut self, next_packet: &[u8], out: &mut [f32]) -> Result<usize, String> {
        let dur = opus::packet::get_nb_samples(next_packet, SAMPLE_RATE)
            .ok()
            .or_else(|| self.inner.get_last_packet_duration().ok().map(|d| d as usize))
            .unwrap_or(PACKET_FRAMES)
            .clamp(120, 2880);
        let slice_len = (dur * CHANNELS as usize).min(out.len());
        self.inner
            .decode_float(next_packet, &mut out[..slice_len], true)
            .map_err(|e| format!("opus fec: {e:?}"))
    }

    pub fn decode_with_plc(&mut self, out: &mut [f32]) -> Result<usize, String> {
        let dur = self
            .inner
            .get_last_packet_duration()
            .ok()
            .map(|d| d as usize)
            .filter(|&d| (120..=2880).contains(&d))
            .unwrap_or(PACKET_FRAMES);
        let slice_len = (dur * CHANNELS as usize).min(out.len());
        self.inner
            .decode_float(&[], &mut out[..slice_len], false)
            .map_err(|e| format!("opus plc: {e:?}"))
    }
}

pub struct OpusAudioEncoder {
    inner: opus::Encoder,
}

impl OpusAudioEncoder {
    pub fn new() -> Result<Self, String> {
        let mut inner = opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, opus::Application::Voip)
            .map_err(|e| format!("opus encoder: {e:?}"))?;
        let _ = inner.set_inband_fec(true);
        let _ = inner.set_packet_loss_perc(5);
        Ok(Self { inner })
    }

    pub fn encode(&mut self, input: &[f32], out: &mut [u8]) -> Result<usize, String> {
        self.inner.encode_float(input, out).map_err(|e| format!("opus encode: {e:?}"))
    }

    pub fn set_bitrate(&mut self, bits_per_second: i32) {
        let _ = self.inner.set_bitrate(opus::Bitrate::Bits(bits_per_second));
    }
}

fn pick_config(ranges: Vec<cpal::SupportedStreamConfigRange>) -> Result<SupportedStreamConfig, String> {
    for fmt in [SampleFormat::F32, SampleFormat::I16] {
        for range in &ranges {
            if range.sample_format() == fmt
                && range.channels() == 2
                && range.min_sample_rate() <= SAMPLE_RATE
                && SAMPLE_RATE <= range.max_sample_rate()
            {
                return Ok((*range).with_sample_rate(SAMPLE_RATE));
            }
        }
    }
    for range in &ranges {
        if range.sample_format() == SampleFormat::F32 {
            let target = SAMPLE_RATE.clamp(range.min_sample_rate(), range.max_sample_rate());
            return Ok((*range).with_sample_rate(target));
        }
    }
    ranges
        .into_iter()
        .next()
        .map(|r| {
            let target = SAMPLE_RATE.clamp(r.min_sample_rate(), r.max_sample_rate());
            r.with_sample_rate(target)
        })
        .ok_or_else(|| "no supported stream configurations".to_string())
}

struct AudioCallbackShared {
    ring: Arc<LockFreeAudioRing>,
    target_frames: Arc<AtomicUsize>,
    underruns: Arc<AtomicU64>,
    underran: Arc<AtomicBool>,
    overflow_trims: Arc<AtomicU64>,
    xruns: Arc<AtomicU64>,
    needs_reopen: Arc<AtomicBool>,
    primed: Arc<AtomicBool>,
}

fn handle_output_stream_error(err: cpal::Error, xruns: &AtomicU64, needs_reopen: &AtomicBool) {
    match err.kind() {
        cpal::ErrorKind::Xrun => {
            let n = xruns.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_multiple_of(64) {
                eprintln!("[audio] output xrun #{n}: {err}");
            }
        }
        cpal::ErrorKind::StreamInvalidated | cpal::ErrorKind::DeviceNotAvailable => {
            needs_reopen.store(true, Ordering::Release);
            eprintln!("[audio] output stream invalidated: {err}");
        }
        cpal::ErrorKind::DeviceChanged => {
            eprintln!("[audio] default output device changed: {err}");
        }
        _ => eprintln!("[audio] output error: {err}"),
    }
}

fn build_output_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    shared: &AudioCallbackShared,
) -> Result<cpal::Stream, String> {
    let channels = config.channels.max(1) as usize;
    let build = |buffer_size: BufferSize| -> Result<cpal::Stream, String> {
        let mut cfg = *config;
        cfg.buffer_size = buffer_size;
        let xruns_err = shared.xruns.clone();
        let reopen_err = shared.needs_reopen.clone();
        let on_err = move |err: cpal::Error| handle_output_stream_error(err, &xruns_err, &reopen_err);
        match sample_format {
            SampleFormat::F32 => {
                let ring_cb = shared.ring.clone();
                let target_cb = shared.target_frames.clone();
                let underruns_cb = shared.underruns.clone();
                let underran_cb = shared.underran.clone();
                let trims_cb = shared.overflow_trims.clone();
                let primed_cb = shared.primed.clone();
                let mut fade_gain = 0.0f32;
                device
                    .build_output_stream(
                        cfg,
                        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                            if !primed_cb.load(Ordering::Acquire) {
                                fade_gain = 0.0;
                                data.fill(0.0);
                                return;
                            }
                            let target = target_cb.load(Ordering::Relaxed);
                            let high_water = (target + HIGH_WATER_EXTRA_FRAMES) * CHANNELS as usize;
                            let trim_to = (target + PACKET_FRAMES) * CHANNELS as usize;
                            let total_frames = data.len() / channels;
                            if channels == 2 {
                                let (got, trimmed) = ring_cb.pop_into_bounded(data, high_water, trim_to);
                                if trimmed > 0 {
                                    trims_cb.fetch_add(1, Ordering::Relaxed);
                                    fade_gain = 0.0;
                                }
                                if got < data.len() {
                                    underruns_cb.fetch_add(1, Ordering::Relaxed);
                                    underran_cb.store(true, Ordering::Release);
                                    fade_gain = 0.0;
                                } else if fade_gain < 1.0 {
                                    for frame in data.as_chunks_mut::<2>().0 {
                                        fade_gain = (fade_gain + (1.0 / 32.0)).min(1.0);
                                        frame[0] *= fade_gain;
                                        frame[1] *= fade_gain;
                                    }
                                }
                            } else {
                                if ring_cb.trim_to_max(high_water, trim_to) > 0 {
                                    trims_cb.fetch_add(1, Ordering::Relaxed);
                                }
                                let mut chunk = [0.0f32; 256];
                                let mut done = 0usize;
                                let mut starved = false;
                                while done < total_frames {
                                    let batch = (total_frames - done).min(128);
                                    let got = ring_cb.pop_into(&mut chunk[..batch * 2]);
                                    if got < batch * 2 {
                                        starved = true;
                                    }
                                    for f in 0..batch {
                                        let l = chunk[f * 2];
                                        let r = chunk[f * 2 + 1];
                                        let base = (done + f) * channels;
                                        for c in 0..channels {
                                            data[base + c] = if c % 2 == 0 { l } else { r };
                                        }
                                    }
                                    done += batch;
                                }
                                if starved {
                                    underruns_cb.fetch_add(1, Ordering::Relaxed);
                                    underran_cb.store(true, Ordering::Release);
                                }
                            }
                        },
                        on_err,
                        None,
                    )
                    .map_err(|e| e.to_string())
            }
            SampleFormat::I16 => {
                let ring_cb = shared.ring.clone();
                let target_cb = shared.target_frames.clone();
                let underruns_cb = shared.underruns.clone();
                let underran_cb = shared.underran.clone();
                let trims_cb = shared.overflow_trims.clone();
                let primed_cb = shared.primed.clone();
                device
                    .build_output_stream(
                        cfg,
                        move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                            if !primed_cb.load(Ordering::Acquire) {
                                data.fill(0);
                                return;
                            }
                            let target = target_cb.load(Ordering::Relaxed);
                            let high_water = (target + HIGH_WATER_EXTRA_FRAMES) * CHANNELS as usize;
                            let trim_to = (target + PACKET_FRAMES) * CHANNELS as usize;
                            if ring_cb.trim_to_max(high_water, trim_to) > 0 {
                                trims_cb.fetch_add(1, Ordering::Relaxed);
                            }
                            let total_frames = data.len() / channels;
                            let mut chunk = [0.0f32; 256];
                            let mut done = 0usize;
                            let mut starved = false;
                            while done < total_frames {
                                let batch = (total_frames - done).min(128);
                                let got = ring_cb.pop_into(&mut chunk[..batch * 2]);
                                if got < batch * 2 {
                                    starved = true;
                                }
                                for f in 0..batch {
                                    let l = chunk[f * 2];
                                    let r = chunk[f * 2 + 1];
                                    let base = (done + f) * channels;
                                    for c in 0..channels {
                                        let v = if c % 2 == 0 { l } else { r };
                                        data[base + c] = (v * 32767.0).clamp(-32768.0, 32767.0) as i16;
                                    }
                                }
                                done += batch;
                            }
                            if starved {
                                underruns_cb.fetch_add(1, Ordering::Relaxed);
                                underran_cb.store(true, Ordering::Release);
                            }
                        },
                        on_err,
                        None,
                    )
                    .map_err(|e| e.to_string())
            }
            other => Err(format!("unsupported output sample format {other:?}")),
        }
    };
    let mut last_err = String::new();
    for frames in [128u32, 256, 512] {
        match build(BufferSize::Fixed(frames)) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e,
        }
    }
    build(BufferSize::Default).map_err(|e| {
        format!("output stream build failed (128/256/512/default; last fixed-size error: {last_err}): {e}")
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioOutputStats {
    pub underruns: u64,
    pub xruns: u64,
    pub overflow_trims: u64,
    pub buffered_frames: usize,
    pub target_frames: usize,
}

struct AudioBufferControl {
    target_frames: usize,
    stable_packets: usize,
    decay_threshold: usize,
    packets_since_decay: usize,
}

impl AudioBufferControl {
    fn new() -> Self {
        Self {
            target_frames: TARGET_MIN_FRAMES,
            stable_packets: 0,
            decay_threshold: STABLE_PACKETS_TO_DECAY_BASE,
            packets_since_decay: STABLE_PACKETS_TO_DECAY_BASE,
        }
    }

    fn on_push(&mut self, had_underrun: bool, trough: usize) -> (usize, f64) {
        if had_underrun {
            if self.packets_since_decay < STABLE_PACKETS_TO_DECAY_BASE {
                self.decay_threshold = (self.decay_threshold.saturating_mul(2)).min(STABLE_PACKETS_TO_DECAY_MAX);
            }
            self.stable_packets = 0;
            if self.target_frames < TARGET_MAX_FRAMES {
                self.target_frames = (self.target_frames + TARGET_STEP_FRAMES).min(TARGET_MAX_FRAMES);
            }
        }
        let err = trough as f64 - self.target_frames as f64;
        let max_up = if err > PACKET_FRAMES as f64 { CATCHUP_SCALE_LIMIT } else { FINE_SCALE_LIMIT };
        let scale = 1.0 + (err * DRIFT_GAIN).clamp(-FINE_SCALE_LIMIT, max_up);
        (self.target_frames, scale)
    }

    fn on_post_push(&mut self, had_underrun: bool, level: usize) -> usize {
        self.packets_since_decay = self.packets_since_decay.saturating_add(1);
        if self.target_frames > TARGET_MIN_FRAMES {
            if !had_underrun && level >= self.target_frames {
                self.stable_packets += 1;
                if self.stable_packets >= self.decay_threshold {
                    self.target_frames = self.target_frames.saturating_sub(TARGET_STEP_FRAMES).max(TARGET_MIN_FRAMES);
                    self.stable_packets = 0;
                    self.packets_since_decay = 0;
                }
            } else {
                self.stable_packets = 0;
            }
        }
        if !had_underrun
            && self.decay_threshold > STABLE_PACKETS_TO_DECAY_BASE
            && self.packets_since_decay >= self.decay_threshold.saturating_mul(2)
        {
            self.decay_threshold = (self.decay_threshold / 2).max(STABLE_PACKETS_TO_DECAY_BASE);
            self.packets_since_decay = STABLE_PACKETS_TO_DECAY_BASE;
        }
        self.target_frames
    }
}

struct ResampleScratch {
    resampler: StereoResampler,
    control: AudioBufferControl,
    buf: Vec<f32>,
}

pub struct AudioOutput {
    _stream: cpal::Stream,
    ring: Arc<LockFreeAudioRing>,
    state: Mutex<ResampleScratch>,
    device_rate: u32,
    target_frames: Arc<AtomicUsize>,
    primed: Arc<AtomicBool>,
    underran: Arc<AtomicBool>,
    pub underruns: Arc<AtomicU64>,
    pub overflow_trims: Arc<AtomicU64>,
    pub xruns: Arc<AtomicU64>,
    needs_reopen: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
}

fn device_display_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Audio Device".to_string())
}

fn device_stable_id(device: &cpal::Device) -> String {
    device
        .id()
        .map(|id| id.to_string())
        .unwrap_or_else(|_| device_display_name(device))
}

pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        if dev.supported_output_configs().map(|mut c| c.next().is_some()).unwrap_or(false) {
            let name = device_display_name(&dev);
            let id = device_stable_id(&dev);
            if !name.is_empty() && !out.iter().any(|x: &AudioDeviceInfo| x.id == id) {
                out.push(AudioDeviceInfo { id, name });
            }
        }
    }
    out
}

pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        if dev.supported_input_configs().map(|mut c| c.next().is_some()).unwrap_or(false) {
            let name = device_display_name(&dev);
            let id = device_stable_id(&dev);
            if !name.is_empty() && !out.iter().any(|x: &AudioDeviceInfo| x.id == id) {
                out.push(AudioDeviceInfo { id, name });
            }
        }
    }
    out
}

fn resolve_output_device(host: &cpal::Host, preferred_id: Option<&str>) -> Result<cpal::Device, String> {
    if let Some(target) = preferred_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed_id) = target.parse::<cpal::DeviceId>() {
            if let Some(dev) = host.device_by_id(&parsed_id) {
                if dev.supported_output_configs().map(|mut c| c.next().is_some()).unwrap_or(false) {
                    return Ok(dev);
                }
            }
        }
        if let Ok(devices) = host.output_devices() {
            for dev in devices {
                if device_stable_id(&dev) == target || device_display_name(&dev) == target {
                    return Ok(dev);
                }
            }
        }
    }
    host.default_output_device().ok_or_else(|| "no output device".to_string())
}

fn resolve_input_device(host: &cpal::Host, preferred_id: Option<&str>) -> Result<cpal::Device, String> {
    if let Some(target) = preferred_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed_id) = target.parse::<cpal::DeviceId>() {
            if let Some(dev) = host.device_by_id(&parsed_id) {
                if dev.supported_input_configs().map(|mut c| c.next().is_some()).unwrap_or(false) {
                    return Ok(dev);
                }
            }
        }
        if let Ok(devices) = host.input_devices() {
            for dev in devices {
                if device_stable_id(&dev) == target || device_display_name(&dev) == target {
                    return Ok(dev);
                }
            }
        }
    }
    host.default_input_device().ok_or_else(|| "no input device".to_string())
}

impl AudioOutput {
    pub fn start_with_device(device_id: Option<&str>) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = resolve_output_device(&host, device_id)?;
        let ranges: Vec<_> = device
            .supported_output_configs()
            .map_err(|e| format!("output configs: {e}"))?
            .collect();
        let supported = pick_config(ranges)?;
        let sample_format = supported.sample_format();
        let device_rate = supported.sample_rate();
        let config: StreamConfig = supported.config();
        let ring = Arc::new(LockFreeAudioRing::new(8192));
        let target_frames = Arc::new(AtomicUsize::new(TARGET_MIN_FRAMES));
        let underruns = Arc::new(AtomicU64::new(0));
        let underran = Arc::new(AtomicBool::new(false));
        let overflow_trims = Arc::new(AtomicU64::new(0));
        let xruns = Arc::new(AtomicU64::new(0));
        let needs_reopen = Arc::new(AtomicBool::new(false));
        let primed = Arc::new(AtomicBool::new(false));
        let shared = AudioCallbackShared {
            ring: ring.clone(),
            target_frames: target_frames.clone(),
            underruns: underruns.clone(),
            underran: underran.clone(),
            overflow_trims: overflow_trims.clone(),
            xruns: xruns.clone(),
            needs_reopen: needs_reopen.clone(),
            primed: primed.clone(),
        };
        let stream = build_output_stream(&device, &config, sample_format, &shared)?;
        stream.play().map_err(|e| format!("play output stream: {e}"))?;
        Ok(Self {
            _stream: stream,
            ring,
            state: Mutex::new(ResampleScratch {
                resampler: StereoResampler::new(),
                control: AudioBufferControl::new(),
                buf: Vec::with_capacity(4096),
            }),
            device_rate,
            target_frames,
            primed,
            underran,
            underruns,
            overflow_trims,
            xruns,
            needs_reopen,
        })
    }

    pub fn buffered_frames(&self) -> usize {
        self.ring.len_frames()
    }

    pub fn target_frames(&self) -> usize {
        self.target_frames.load(Ordering::Relaxed)
    }

    pub fn needs_reopen(&self) -> bool {
        self.needs_reopen.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> AudioOutputStats {
        AudioOutputStats {
            underruns: self.underruns.load(Ordering::Relaxed),
            xruns: self.xruns.load(Ordering::Relaxed),
            overflow_trims: self.overflow_trims.load(Ordering::Relaxed),
            buffered_frames: self.ring.len_frames(),
            target_frames: self.target_frames.load(Ordering::Relaxed),
        }
    }

    pub fn push(&self, samples_48k: &[f32]) {
        // WHY: atomic swap consumes IOProc underruns without a count race and avoids re-muting primed playback for 60-80 ms.
        let had_underrun = self.underran.swap(false, Ordering::AcqRel);
        let trough = self.ring.len_frames();
        let (target, level) = {
            let mut st = self.state.lock().unwrap();
            let ResampleScratch { resampler, control, buf } = &mut *st;
            let (t_pre, scale) = control.on_push(had_underrun, trough);
            self.target_frames.store(t_pre, Ordering::Relaxed);
            resampler.convert_into(samples_48k, SAMPLE_RATE, self.device_rate, buf);
            self.ring.push_interleaved(buf);
            resampler.set_scale(scale);
            let level = self.ring.len_frames();
            let t_post = control.on_post_push(had_underrun, level);
            if t_post != t_pre {
                self.target_frames.store(t_post, Ordering::Relaxed);
            }
            (t_post, level)
        };

        if !self.primed.load(Ordering::Acquire) && level >= target + PACKET_FRAMES {
            self.primed.store(true, Ordering::Release);
        }
    }
}

pub struct MicCapture {
    _stream: cpal::Stream,
}

impl MicCapture {
    pub fn start_with_device<F>(
        device_id: Option<&str>,
        muted: Arc<AtomicBool>,
        mut on_frame: F,
    ) -> Result<Self, String>
    where
        F: FnMut(&[f32]) + Send + 'static,
    {
        let host = cpal::default_host();
        let device = resolve_input_device(&host, device_id)?;
        let ranges: Vec<_> = device
            .supported_input_configs()
            .map_err(|e| format!("input configs: {e}"))?
            .collect();
        let supported = pick_config(ranges)?;
        let sample_format = supported.sample_format();
        let device_rate = supported.sample_rate();
        let channels = supported.channels().max(1) as usize;
        let config: StreamConfig = supported.config();
        let mut resampler = StereoResampler::new();
        let mut stereo_scratch: Vec<f32> = Vec::with_capacity(2048);
        let mut resampled_scratch: Vec<f32> = Vec::with_capacity(2048);
        let mut acc: Vec<f32> = Vec::with_capacity(960 * 4);
        let stream = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    if muted.load(Ordering::Relaxed) {
                        acc.clear();
                        return;
                    }
                    stereo_scratch.clear();
                    for frame in data.chunks(channels) {
                        if frame.is_empty() {
                            continue;
                        }
                        let l = frame[0];
                        let r = if frame.len() > 1 { frame[1] } else { frame[0] };
                        stereo_scratch.push(l);
                        stereo_scratch.push(r);
                    }
                    resampler.convert_into(&stereo_scratch, device_rate, SAMPLE_RATE, &mut resampled_scratch);
                    acc.extend_from_slice(&resampled_scratch);
                    let mut offset = 0usize;
                    while acc.len() - offset >= 960 * 2 {
                        on_frame(&acc[offset..offset + 960 * 2]);
                        offset += 960 * 2;
                    }
                    if offset > 0 {
                        acc.copy_within(offset.., 0);
                        acc.truncate(acc.len() - offset);
                    }
                },
                move |err| eprintln!("[audio] input error: {err}"),
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _: &cpal::InputCallbackInfo| {
                    if muted.load(Ordering::Relaxed) {
                        acc.clear();
                        return;
                    }
                    stereo_scratch.clear();
                    for frame in data.chunks(channels) {
                        if frame.is_empty() {
                            continue;
                        }
                        let l = frame[0] as f32 / 32768.0;
                        let r = if frame.len() > 1 { frame[1] as f32 / 32768.0 } else { l };
                        stereo_scratch.push(l);
                        stereo_scratch.push(r);
                    }
                    resampler.convert_into(&stereo_scratch, device_rate, SAMPLE_RATE, &mut resampled_scratch);
                    acc.extend_from_slice(&resampled_scratch);
                    let mut offset = 0usize;
                    while acc.len() - offset >= 960 * 2 {
                        on_frame(&acc[offset..offset + 960 * 2]);
                        offset += 960 * 2;
                    }
                    if offset > 0 {
                        acc.copy_within(offset.., 0);
                        acc.truncate(acc.len() - offset);
                    }
                },
                move |err| eprintln!("[audio] input error: {err}"),
                None,
            ),
            other => return Err(format!("unsupported input sample format {other:?}")),
        }
        .map_err(|e| format!("build input stream: {e}"))?;
        stream.play().map_err(|e| format!("play input stream: {e}"))?;
        Ok(Self { _stream: stream })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_free_ring_roundtrip_and_wrap() {
        let ring = LockFreeAudioRing::new(128);
        for iter in 0..20 {
            let input: Vec<f32> = (0..120).map(|i| (iter * 1000 + i) as f32).collect();
            let pushed = ring.push_interleaved(&input);
            assert_eq!(pushed, 120);
            let mut out = vec![0.0f32; 120];
            let popped = ring.pop_into(&mut out);
            assert_eq!(popped, 120);
            assert_eq!(out, input);
        }
        assert_eq!(ring.len_frames(), 0);
    }

    fn resample(r: &mut StereoResampler, input: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
        let mut out = Vec::new();
        r.convert_into(input, in_rate, out_rate, &mut out);
        out
    }

    #[test]
    fn resampler_passthrough_when_rates_match() {
        let mut r = StereoResampler::new();
        let input: Vec<f32> = (0..64).map(|i| i as f32).collect();
        let out = resample(&mut r, &input, SAMPLE_RATE, SAMPLE_RATE);
        assert_eq!(out, input);
    }

    #[test]
    fn resampler_scale_bends_output_rate_on_average() {
        let packets: Vec<Vec<f32>> = (0..200).map(|p| vec![p as f32 * 0.001; 960 * 2]).collect();
        let input_total: usize = packets.iter().map(|p| p.len()).sum();
        let mut r = StereoResampler::new();
        r.set_scale(1.0 + FINE_SCALE_LIMIT);
        let mut out_total = 0usize;
        for p in &packets {
            out_total += resample(&mut r, p, SAMPLE_RATE, SAMPLE_RATE).len();
        }
        assert!(out_total < input_total);
        let mut r2 = StereoResampler::new();
        r2.set_scale(1.0 - FINE_SCALE_LIMIT);
        let mut out_total2 = 0usize;
        for p in &packets {
            out_total2 += resample(&mut r2, p, SAMPLE_RATE, SAMPLE_RATE).len();
        }
        assert!(out_total2 > input_total);
    }

    #[test]
    fn lock_free_ring_bounded_pop_trims_excess_without_truncating_future_pushes() {
        let ring = LockFreeAudioRing::new(4096);
        let pkt: Vec<f32> = (0..960 * 2).map(|i| i as f32).collect();
        for _ in 0..4 {
            assert_eq!(ring.push_interleaved(&pkt), 960 * 2);
        }
        assert_eq!(ring.len_frames(), 3840);
        let mut out = vec![0.0f32; 128 * 2];
        let (popped, trimmed) = ring.pop_into_bounded(&mut out, 2000 * 2, 1000 * 2);
        assert_eq!(popped, 128 * 2);
        assert_eq!(trimmed, (3840 - 1000) * 2);
        assert_eq!(ring.len_frames(), 1000 - 128);
    }

    #[test]
    fn resampler_drains_residual_phase_when_returning_to_unity_scale() {
        let mut r = StereoResampler::new();
        r.set_scale(1.0 + FINE_SCALE_LIMIT);
        let ramp: Vec<f32> = (0..960 * 2).map(|i| i as f32).collect();
        let _ = resample(&mut r, &ramp, SAMPLE_RATE, SAMPLE_RATE);
        assert!(r.phase.abs() > 1e-12);
        r.set_scale(1.0);
        let out = resample(&mut r, &ramp, SAMPLE_RATE, SAMPLE_RATE);
        assert!((out[0] - ramp[0]).abs() > 1e-4, "residual fractional phase must interpolate rather than jump");
    }

    #[test]
    fn buffer_control_preserves_floor_backs_off_decay_and_accelerates_overshoot() {
        let mut ctl = AudioBufferControl::new();
        let (t0, s0) = ctl.on_push(false, TARGET_MIN_FRAMES);
        assert_eq!(t0, TARGET_MIN_FRAMES);
        assert!((s0 - 1.0).abs() < 1e-12);

        let (t_over, s_over) = ctl.on_push(false, TARGET_MIN_FRAMES + PACKET_FRAMES * 2);
        assert_eq!(t_over, TARGET_MIN_FRAMES);
        assert!(s_over > 1.0 + FINE_SCALE_LIMIT);
        assert!(s_over <= 1.0 + CATCHUP_SCALE_LIMIT);

        let (t_up, _) = ctl.on_push(true, 0);
        assert_eq!(t_up, TARGET_MIN_FRAMES + TARGET_STEP_FRAMES);
        for _ in 0..STABLE_PACKETS_TO_DECAY_BASE {
            ctl.on_post_push(false, t_up);
        }
        assert_eq!(ctl.target_frames, TARGET_MIN_FRAMES);

        let (t_reup, _) = ctl.on_push(true, 0);
        assert_eq!(t_reup, TARGET_MIN_FRAMES + TARGET_STEP_FRAMES);
        assert_eq!(ctl.decay_threshold, STABLE_PACKETS_TO_DECAY_BASE * 2);
    }

    #[test]
    fn resampler_rate_conversion_shape() {
        let mut r = StereoResampler::new();
        let input: Vec<f32> = (0..480 * 2).map(|i| i as f32).collect();
        let out = resample(&mut r, &input, 48000, 24000);
        assert!((out.len() as i64 - 480).abs() < 8);
        assert_eq!(out.len() % 2, 0);
    }

    #[test]
    fn opus_fec_and_plc_decode() {
        let mut enc = OpusAudioEncoder::new().unwrap();
        enc.set_bitrate(128_000);
        let mut dec = OpusAudioDecoder::new().unwrap();
        let pcm = vec![0.05f32; 960 * 2];
        let mut pkt = [0u8; 1024];
        let mut out = vec![0.0f32; 5760];
        let n1 = enc.encode(&pcm, &mut pkt).unwrap();
        let s1 = dec.decode(&pkt[..n1], &mut out).unwrap();
        assert_eq!(s1, 960);
        let n2 = enc.encode(&pcm, &mut pkt).unwrap();
        let s_fec = dec.decode_fec(&pkt[..n2], &mut out).unwrap();
        assert_eq!(s_fec, 960);
        let s_plc = dec.decode_with_plc(&mut out).unwrap();
        assert_eq!(s_plc, 960);
    }
}
