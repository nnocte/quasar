use crate::ffi::*;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(test)]
thread_local! {
    static TEST_RELEASED_WIDTHS: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub pixel_buffer: CVPixelBufferRef,
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub pixel_format: u32,
    pub decoded_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCrop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

fn amd_av1_aligned_active_dims(coded_w: u32, coded_h: u32) -> Option<(u32, u32)> {
    // WHY: AMD VCN 4.0 AMF AV1 pads non-64x16 streams directly in OBU_SEQUENCE_HEADER with no bitstream crop syntax (AMF#423).
    match (coded_w, coded_h) {
        (3392, 2112) => Some((3360, 2100)),
        (3840, 2432) => Some((3840, 2400)),
        (2176, 1360) => Some((2160, 1350)),
        (1920, 1216) => Some((1920, 1200)),
        (1728, 1056) | (1696, 1056) => Some((1680, 1050)),
        (1472, 912) => Some((1440, 900)),
        (1920, 1082) | (1920, 1088) => Some((1920, 1080)),
        (1600, 912) => Some((1600, 900)),
        (3200, 1808) => Some((3200, 1800)),
        (2560, 1472) => Some((2560, 1440)),
        (3840, 2162) | (3840, 2176) => Some((3840, 2160)),
        (3328, 2160) => Some((3320, 2160)),
        (2944, 1920) => Some((2940, 1912)),
        (2752, 2048) => Some((2732, 2048)),
        (2048, 1344) => Some((2048, 1330)),
        (1856, 1168) => Some((1800, 1168)),
        (1920, 816) => Some((1920, 810)),
        (3072, 1968) => Some((3024, 1964)),
        (3072, 1904) => Some((3024, 1890)),
        (3456, 2240) => Some((3456, 2234)),
        _ => None,
    }
}

fn parse_clean_rect(
    coded_w: u32,
    coded_h: u32,
    rect: (f64, f64, f64, f64),
    origin_top_left: bool,
) -> Option<FrameCrop> {
    let (rx, ry, rw, rh) = rect;
    if coded_w == 0 || coded_h == 0 || !rx.is_finite() || !ry.is_finite() || !rw.is_finite() || !rh.is_finite() {
        return None;
    }
    if rw < 1.0 || rh < 1.0 || rw > coded_w as f64 + 0.5 || rh > coded_h as f64 + 0.5 {
        return None;
    }
    let width = (rw.round() as u32).clamp(1, coded_w);
    let height = (rh.round() as u32).clamp(1, coded_h);
    let x = (rx.round().max(0.0) as u32).min(coded_w.saturating_sub(width));
    let top_y_f = if origin_top_left {
        ry
    } else {
        // WHY: CVImageBufferGetCleanRect uses Quartz bottom-left Y; flip to top-left Metal texture coords.
        (coded_h as f64) - (ry + rh)
    };
    let y = (top_y_f.round().max(0.0) as u32).min(coded_h.saturating_sub(height));
    if x > 0 || y > 0 || width < coded_w || height < coded_h {
        Some(FrameCrop { x, y, width, height })
    } else {
        None
    }
}

pub fn resolve_active_crop(
    codec: CodecKind,
    coded_w: u32,
    coded_h: u32,
    pb_clean_bottom_left: Option<(f64, f64, f64, f64)>,
    fmt_clean_top_left: Option<(f64, f64, f64, f64)>,
) -> FrameCrop {
    if let Some(crop) = pb_clean_bottom_left.and_then(|r| parse_clean_rect(coded_w, coded_h, r, false)) {
        return crop;
    }
    if let Some(crop) = fmt_clean_top_left.and_then(|r| parse_clean_rect(coded_w, coded_h, r, true)) {
        return crop;
    }
    if codec == CodecKind::Av1 {
        if let Some((w, h)) = amd_av1_aligned_active_dims(coded_w, coded_h) {
            return FrameCrop { x: 0, y: 0, width: w, height: h };
        }
    }
    FrameCrop {
        x: 0,
        y: 0,
        width: coded_w,
        height: coded_h,
    }
}

unsafe impl Send for DecodedFrame {}

pub fn release_frame(frame: &DecodedFrame) {
    #[cfg(test)]
    TEST_RELEASED_WIDTHS.with(|w| w.borrow_mut().push(frame.width));
    release(frame.pixel_buffer.cast());
}

struct FrameSlotInner {
    latest: Option<DecodedFrame>,
    vsync_pushed: u32,
}

pub struct FrameSlot {
    inner: Mutex<FrameSlotInner>,
    condvar: Condvar,
    notify: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    vsync_mode: AtomicBool,
    vsync_late_latch: AtomicBool,
    occluded: AtomicBool,
    focused: AtomicBool,
    has_notify: AtomicBool,
    wake_pending: AtomicBool,
    has_pending: AtomicBool,
    pub decoded: AtomicU64,
    pub dropped_stale: AtomicU64,
    pub decode_errors: AtomicU64,
    pub consecutive_errors: AtomicU32,
    pub fatal_error: AtomicBool,
    pub force_reset: AtomicBool,
}

impl FrameSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(FrameSlotInner { latest: None, vsync_pushed: 0 }),
            condvar: Condvar::new(),
            notify: Mutex::new(None),
            vsync_mode: AtomicBool::new(false),
            vsync_late_latch: AtomicBool::new(false),
            occluded: AtomicBool::new(false),
            focused: AtomicBool::new(true),
            has_notify: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
            has_pending: AtomicBool::new(false),
            decoded: AtomicU64::new(0),
            dropped_stale: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            consecutive_errors: AtomicU32::new(0),
            fatal_error: AtomicBool::new(false),
            force_reset: AtomicBool::new(false),
        })
    }

    pub fn set_occluded(&self, occluded: bool) {
        let prev = self.occluded.swap(occluded, Ordering::AcqRel);
        if prev != occluded && !occluded {
            self.condvar.notify_all();
        }
    }

    pub fn is_occluded(&self) -> bool {
        self.occluded.load(Ordering::Acquire)
    }

    pub fn set_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::Release);
    }

    pub fn is_focused(&self) -> bool {
        self.focused.load(Ordering::Acquire)
    }

    pub fn wake_all(&self) {
        self.condvar.notify_all();
    }

    pub fn set_vsync_mode(&self, enabled: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            self.vsync_mode.store(enabled, Ordering::Release);
            self.vsync_late_latch.store(false, Ordering::Release);
            inner.vsync_pushed = 0;
            if enabled {
                self.has_pending.store(false, Ordering::Release);
            } else {
                self.has_pending.store(inner.latest.is_some(), Ordering::SeqCst);
            }
        }
        self.condvar.notify_all();
    }

    pub fn set_vsync_late_latch(&self, enabled: bool) {
        self.vsync_late_latch.store(enabled, Ordering::Relaxed);
    }

    pub fn wake_vsync(&self) {
        self.condvar.notify_all();
    }

    pub fn store_frame(&self, frame: DecodedFrame) {
        self.store(frame)
    }

    fn store(&self, frame: DecodedFrame) {
        self.decoded.fetch_add(1, Ordering::Relaxed);
        self.consecutive_errors.store(0, Ordering::Relaxed);
        let occluded = self.occluded.load(Ordering::Acquire);
        if self.vsync_mode.load(Ordering::Acquire) {
            let late_latch = self.vsync_late_latch.load(Ordering::Relaxed);
            let replaced = {
                let mut inner = self.inner.lock().unwrap();
                if occluded {
                    inner.vsync_pushed = 0;
                } else {
                    inner.vsync_pushed = inner.vsync_pushed.saturating_add(1);
                }
                inner.latest.replace(frame)
            };
            if let Some(old) = replaced {
                release_frame(&old);
                // WHY: high-rate late-latching (e.g. 120 FPS on 60 Hz) intentionally downsamples to the newest frame rather than dropping.
                if !occluded && !late_latch && self.focused.load(Ordering::Relaxed) {
                    self.dropped_stale.fetch_add(1, Ordering::Relaxed);
                }
            }
            if !occluded && !late_latch {
                self.condvar.notify_one();
            }
            return;
        }
        let replaced = {
            let mut inner = self.inner.lock().unwrap();
            let old = inner.latest.replace(frame);
            self.has_pending.store(true, Ordering::SeqCst);
            old
        };
        if let Some(old) = replaced {
            release_frame(&old);
            if !occluded && self.focused.load(Ordering::Relaxed) {
                self.dropped_stale.fetch_add(1, Ordering::Relaxed);
            }
        }
        if occluded {
            return;
        }
        self.condvar.notify_one();
        if self.has_notify.load(Ordering::Relaxed) && !self.wake_pending.swap(true, Ordering::SeqCst) {
            let cb = self.notify.lock().unwrap().clone();
            if let Some(cb) = cb {
                cb();
            }
        }
    }

    pub fn set_notify(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.notify.lock().unwrap() = Some(cb);
        self.has_notify.store(true, Ordering::Release);
    }

    pub fn take_latest(&self) -> Option<DecodedFrame> {
        self.wake_pending.store(false, Ordering::SeqCst);
        if !self.has_pending.load(Ordering::SeqCst) {
            return None;
        }
        let mut inner = self.inner.lock().unwrap();
        let frame = inner.latest.take();
        self.has_pending.store(false, Ordering::Release);
        frame
    }

    pub fn take_latest_if_visible(&self) -> Option<DecodedFrame> {
        if self.occluded.load(Ordering::Acquire) {
            return None;
        }
        self.take_latest()
    }

    pub fn wait_take_latest(&self, stop: &AtomicBool) -> Option<DecodedFrame> {
        let mut guard = self.inner.lock().unwrap();
        loop {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            if !self.occluded.load(Ordering::Acquire) {
                if let Some(frame) = guard.latest.take() {
                    self.has_pending.store(false, Ordering::Release);
                    self.wake_pending.store(false, Ordering::Relaxed);
                    return Some(frame);
                }
            }
            let (next, _) = self.condvar.wait_timeout(guard, Duration::from_millis(50)).unwrap();
            guard = next;
        }
    }

    pub fn take_for_vsync(
        &self,
        deadline: Instant,
        late_latch: bool,
        stop: &AtomicBool,
    ) -> (Option<DecodedFrame>, u32) {
        let mut guard = self.inner.lock().unwrap();
        while !stop.load(Ordering::Acquire) {
            if !late_latch && guard.latest.is_some() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, _) = self
                .condvar
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = g;
        }
        let pushed = std::mem::take(&mut guard.vsync_pushed);
        if stop.load(Ordering::Acquire) {
            (None, pushed)
        } else {
            (guard.latest.take(), pushed)
        }
    }

    pub fn take_latest_vsync_nonblocking(&self) -> Option<DecodedFrame> {
        if self.occluded.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.inner.lock().unwrap();
        guard.latest.take()
    }
}

impl Drop for FrameSlot {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(f) = inner.latest.take() {
                release_frame(&f);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VtPropertyStatuses {
    pub real_time: OSStatus,
    pub output_pool_min_buffers: OSStatus,
}

impl VtPropertyStatuses {
    pub fn warnings(&self) -> impl Iterator<Item = (&'static str, OSStatus)> {
        [
            ("kVTDecompressionPropertyKey_RealTime", self.real_time),
            (
                "kVTDecompressionPropertyKey_OutputPoolRequestedMinimumBufferCount",
                self.output_pool_min_buffers,
            ),
        ]
        .into_iter()
        .filter(|(_, status)| *status != OK)
    }
}

#[derive(Debug)]
pub enum VtError {
    FormatDescription(OSStatus),
    SessionCreate(OSStatus),
    SampleBuffer(OSStatus),
    Decode(OSStatus),
    MissingParameterSets(&'static str),
    Unsupported(&'static str),
}

impl std::fmt::Display for VtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VtError::FormatDescription(s) => write!(f, "CMVideoFormatDescriptionCreate failed ({s})"),
            VtError::SessionCreate(s) => write!(f, "VTDecompressionSessionCreate failed ({s})"),
            VtError::SampleBuffer(s) => write!(f, "CMSampleBufferCreate failed ({s})"),
            VtError::Decode(s) => write!(f, "VTDecompressionSessionDecodeFrame failed ({s})"),
            VtError::MissingParameterSets(k) => write!(f, "missing {k} parameter set"),
            VtError::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for VtError {}

impl VtError {
    pub fn is_session_fatal(&self) -> bool {
        matches!(
            self,
            VtError::Decode(
                VT_INVALID_SESSION_ERR
                    | VT_VIDEO_DECODER_MALFUNCTION_ERR
                    | VT_VIDEO_DECODER_NOT_AVAILABLE_NOW_ERR
                    | VT_VIDEO_DECODER_REMOVED_ERR
            )
        )
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::depacketize::build_av1c_record;
    use std::ffi::c_void;
    use std::ptr;

    struct CallbackContext {
        slot: Arc<FrameSlot>,
        codec: CodecKind,
        fmt_coded: (u32, u32),
        fmt_clean_top_left: (f64, f64, f64, f64),
    }

    unsafe extern "C" fn decode_output_callback(
        context: *mut c_void,
        _reserved: *mut c_void,
        status: OSStatus,
        _info_flags: u32,
        image_buffer: CVPixelBufferRef,
        _pts: CMTime,
        _dur: CMTime,
    ) {
        if context.is_null() {
            return;
        }
        let ctx = &*(context.cast::<CallbackContext>());
        if status != OK || image_buffer.is_null() {
            ctx.slot.decode_errors.fetch_add(1, Ordering::Relaxed);
            ctx.slot.consecutive_errors.fetch_add(1, Ordering::Relaxed);
            if matches!(
                status,
                VT_INVALID_SESSION_ERR
                    | VT_VIDEO_DECODER_MALFUNCTION_ERR
                    | VT_VIDEO_DECODER_NOT_AVAILABLE_NOW_ERR
                    | VT_VIDEO_DECODER_REMOVED_ERR
            ) {
                ctx.slot.fatal_error.store(true, Ordering::Release);
            }
            return;
        }
        let coded_width = CVPixelBufferGetWidth(image_buffer) as u32;
        let coded_height = CVPixelBufferGetHeight(image_buffer) as u32;
        let clean = CVImageBufferGetCleanRect(image_buffer);
        let fmt_clean = ((coded_width, coded_height) == ctx.fmt_coded).then_some(ctx.fmt_clean_top_left);
        let crop = resolve_active_crop(
            ctx.codec,
            coded_width,
            coded_height,
            Some((clean.origin.x, clean.origin.y, clean.size.width, clean.size.height)),
            fmt_clean,
        );
        let pixel_format = CVPixelBufferGetPixelFormatType(image_buffer);
        ctx.slot.store(DecodedFrame {
            pixel_buffer: retain(image_buffer.cast()).cast_mut(),
            width: crop.width,
            height: crop.height,
            coded_width,
            coded_height,
            crop_x: crop.x,
            crop_y: crop.y,
            pixel_format,
            decoded_at: Instant::now(),
        });
    }

    pub struct VtDecoder {
        session: VTDecompressionSessionRef,
        format_desc: CMFormatDescriptionRef,
        context: Box<CallbackContext>,
        pub slot: Arc<FrameSlot>,
        pub codec: CodecKind,
        frame_counter: i64,
        property_statuses: VtPropertyStatuses,
        _callback_record: Box<VTDecompressionOutputCallbackStruct>,
    }

    unsafe impl Send for VtDecoder {}

    fn pixel_buffer_attributes() -> CFDictionaryRef {
        unsafe {
            let f0 = cf_number_u32(PIXEL_FORMAT_NV12_VIDEO);
            let f1 = cf_number_u32(PIXEL_FORMAT_NV12_FULL);
            let f2 = cf_number_u32(PIXEL_FORMAT_P010_VIDEO);
            let f3 = cf_number_u32(PIXEL_FORMAT_P010_FULL);
            let fmt_arr = make_array(&[f0, f1, f2, f3]);
            let iosurf_val = empty_dict();
            let pairs: [(CFStringRef, CFTypeRef); 3] = [
                (kCVPixelBufferPixelFormatTypeKey, fmt_arr),
                (kCVPixelBufferIOSurfacePropertiesKey, iosurf_val),
                (kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue),
            ];
            let dict = make_dict(&pairs);
            release(f0);
            release(f1);
            release(f2);
            release(f3);
            release(fmt_arr);
            release(iosurf_val);
            dict
        }
    }

    fn decoder_specification() -> CFDictionaryRef {
        unsafe {
            let pairs: [(CFStringRef, CFTypeRef); 1] = [(
                kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
                kCFBooleanTrue,
            )];
            make_dict(&pairs)
        }
    }

    fn format_desc_h264(sps: &[u8], pps: &[u8]) -> Result<CMFormatDescriptionRef, VtError> {
        let pointers: [*const u8; 2] = [sps.as_ptr(), pps.as_ptr()];
        let sizes: [usize; 2] = [sps.len(), pps.len()];
        let mut desc: CMFormatDescriptionRef = ptr::null_mut();
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                K_CF_ALLOCATOR_DEFAULT,
                2,
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut desc,
            )
        };
        if status != OK || desc.is_null() {
            Err(VtError::FormatDescription(status))
        } else {
            Ok(desc)
        }
    }

    fn format_desc_hevc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<CMFormatDescriptionRef, VtError> {
        let pointers: [*const u8; 3] = [vps.as_ptr(), sps.as_ptr(), pps.as_ptr()];
        let sizes: [usize; 3] = [vps.len(), sps.len(), pps.len()];
        let mut desc: CMFormatDescriptionRef = ptr::null_mut();
        let extensions = empty_dict();
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                K_CF_ALLOCATOR_DEFAULT,
                3,
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                extensions,
                &mut desc,
            )
        };
        release(extensions);
        if status != OK || desc.is_null() {
            Err(VtError::FormatDescription(status))
        } else {
            Ok(desc)
        }
    }

    fn format_desc_av1(sequence_header_obu: &[u8]) -> Result<CMFormatDescriptionRef, VtError> {
        let (record, info) = build_av1c_record(sequence_header_obu)
            .ok_or(VtError::Unsupported("invalid AV1 sequence header OBU"))?;

        let codec_type = u32::from_be_bytes(*b"av01");
        let mut desc: CMFormatDescriptionRef = ptr::null_mut();
        let (atoms_key, av1c_key, atoms, dict, data) = unsafe {
            let key = cf_string("SampleDescriptionExtensionAtoms");
            let atom_name = cf_string("av1C");
            let data = CFDataCreate(K_CF_ALLOCATOR_DEFAULT, record.as_ptr(), record.len() as isize);
            let atoms = make_dict(&[(atom_name, data)]);
            let ext = make_dict(&[(key, atoms.cast())]);
            (key, atom_name, atoms, ext, data)
        };
        let status = unsafe {
            CMVideoFormatDescriptionCreate(
                K_CF_ALLOCATOR_DEFAULT,
                codec_type,
                info.width.max(16) as i32,
                info.height.max(16) as i32,
                dict,
                &mut desc,
            )
        };
        release(dict);
        release(atoms);
        release(atoms_key);
        release(av1c_key);
        release(data);
        if status != OK || desc.is_null() {
            Err(VtError::FormatDescription(status))
        } else {
            Ok(desc)
        }
    }

    impl VtDecoder {
        pub fn new_h264(sps: &[u8], pps: &[u8], slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            let desc = format_desc_h264(sps, pps)?;
            Self::create(desc, CodecKind::H264, slot)
        }

        pub fn new_hevc(vps: &[u8], sps: &[u8], pps: &[u8], slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            let desc = format_desc_hevc(vps, sps, pps)?;
            Self::create(desc, CodecKind::Hevc, slot)
        }

        pub fn new_av1(sequence_header_obu: &[u8], slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            let desc = format_desc_av1(sequence_header_obu)?;
            Self::create(desc, CodecKind::Av1, slot)
        }

        pub fn supports_hevc() -> bool {
            unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(*b"hvc1")) }
        }

        pub fn supports_av1() -> bool {
            unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(*b"av01")) }
        }

        fn create(format_desc: CMFormatDescriptionRef, codec: CodecKind, slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            let fmt_dim = unsafe { CMVideoFormatDescriptionGetDimensions(format_desc) };
            let fmt_coded = (fmt_dim.width.max(0) as u32, fmt_dim.height.max(0) as u32);
            let fmt_clean = unsafe { CMVideoFormatDescriptionGetCleanAperture(format_desc, 1) };
            let mut context = Box::new(CallbackContext {
                slot: slot.clone(),
                codec,
                fmt_coded,
                fmt_clean_top_left: (
                    fmt_clean.origin.x,
                    fmt_clean.origin.y,
                    fmt_clean.size.width,
                    fmt_clean.size.height,
                ),
            });
            let ctx_ptr: *mut c_void = (&mut *context as *mut CallbackContext).cast::<c_void>();
            let callback_struct = Box::new(VTDecompressionOutputCallbackStruct {
                callback: decode_output_callback,
                context: ctx_ptr,
            });
            let spec = decoder_specification();
            let attrs = pixel_buffer_attributes();
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let status = unsafe {
                VTDecompressionSessionCreate(
                    K_CF_ALLOCATOR_DEFAULT,
                    format_desc,
                    spec,
                    attrs,
                    &*callback_struct,
                    &mut session,
                )
            };
            release(spec);
            release(attrs);
            if status != OK || session.is_null() {
                release(format_desc.cast());
                return Err(VtError::SessionCreate(status));
            }
            let property_statuses = unsafe {
                let real_time = VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
                // WHY: pre-size output IOSurface pool to cover Metal retention + FrameSlot + in-flight decode at 120 FPS.
                let min_pool = cf_number_i32(6);
                let output_pool_min_buffers = VTSessionSetProperty(
                    session,
                    kVTDecompressionPropertyKey_OutputPoolRequestedMinimumBufferCount,
                    min_pool,
                );
                release(min_pool);
                VtPropertyStatuses {
                    real_time,
                    output_pool_min_buffers,
                }
            };
            Ok(Self {
                session,
                format_desc,
                context,
                slot,
                codec,
                frame_counter: 0,
                property_statuses,
                _callback_record: callback_struct,
            })
        }

        pub fn property_statuses(&self) -> VtPropertyStatuses {
            self.property_statuses
        }

        pub fn coded_dimensions(&self) -> (u32, u32) {
            let d = unsafe { CMVideoFormatDescriptionGetDimensions(self.format_desc) };
            (d.width.max(0) as u32, d.height.max(0) as u32)
        }

        pub fn dimensions(&self) -> (u32, u32) {
            let (cw, ch) = self.coded_dimensions();
            let clean = unsafe { CMVideoFormatDescriptionGetCleanAperture(self.format_desc, 1) };
            let crop = resolve_active_crop(
                self.codec,
                cw,
                ch,
                None,
                Some((clean.origin.x, clean.origin.y, clean.size.width, clean.size.height)),
            );
            (crop.width, crop.height)
        }

        pub fn decode(&mut self, sample_data: &[u8]) -> Result<(), VtError> {
            self.frame_counter += 1;
            self.decode_with_pts(sample_data, self.frame_counter * 1500)
        }

        pub fn decode_with_pts(&mut self, sample_data: &[u8], pts_90k: i64) -> Result<(), VtError> {
            if sample_data.is_empty() {
                return Ok(());
            }
            with_autorelease_pool(|| {
                let sample = make_sample_buffer(sample_data, self.format_desc, pts_90k)?;
                let mut info_flags: u32 = 0;
                let status = unsafe {
                    // WHY: vt-decode already runs on a dedicated thread; synchronous decode avoids hidden internal VT queuing.
                    VTDecompressionSessionDecodeFrame(
                        self.session,
                        sample,
                        0,
                        ptr::null_mut(),
                        &mut info_flags,
                    )
                };
                release(sample.cast());
                if status != OK {
                    self.slot.decode_errors.fetch_add(1, Ordering::Relaxed);
                    return Err(VtError::Decode(status));
                }
                Ok(())
            })
        }

        pub fn wait_for_pending(&mut self) {
            unsafe {
                let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            }
        }
    }

    impl Drop for VtDecoder {
        fn drop(&mut self) {
            unsafe {
                // WHY: drain pending callbacks before invalidating so CallbackContext cannot be freed mid-callback.
                let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                VTDecompressionSessionInvalidate(self.session);
            }
            release(self.session.cast());
            release(self.format_desc.cast());
            let _ = &mut self.context;
        }
    }

    fn make_sample_buffer(data: &[u8], desc: CMFormatDescriptionRef, pts_value: i64) -> Result<CMSampleBufferRef, VtError> {
        unsafe {
            let mut block: CMBlockBufferRef = ptr::null_mut();
            let status = CMBlockBufferCreateWithMemoryBlock(
                K_CF_ALLOCATOR_DEFAULT,
                ptr::null_mut(),
                data.len(),
                K_CF_ALLOCATOR_DEFAULT,
                ptr::null(),
                0,
                data.len(),
                1,
                &mut block,
            );
            if status != OK || block.is_null() {
                return Err(VtError::SampleBuffer(status));
            }
            let status = CMBlockBufferReplaceDataBytes(data.as_ptr(), block, 0, data.len());
            if status != OK {
                release(block.cast());
                return Err(VtError::SampleBuffer(status));
            }
            let timing = CMSampleTimingInfo {
                decode_timestamp: CMTime::invalid(),
                presentation_timestamp: CMTime::make(pts_value, 90000),
                duration: CMTime::invalid(),
            };
            let sizes: [usize; 1] = [data.len()];
            let mut sample: CMSampleBufferRef = ptr::null_mut();
            let status = CMSampleBufferCreateReady(
                K_CF_ALLOCATOR_DEFAULT,
                block,
                desc,
                1,
                1,
                ptr::addr_of!(timing),
                1,
                sizes.as_ptr(),
                &mut sample,
            );
            release(block.cast());
            if status != OK || sample.is_null() {
                Err(VtError::SampleBuffer(status))
            } else {
                Ok(sample)
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    pub struct VtDecoder {
        pub slot: Arc<FrameSlot>,
        pub codec: CodecKind,
    }

    impl VtDecoder {
        pub fn new_h264(_sps: &[u8], _pps: &[u8], _slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            Err(VtError::Unsupported("VideoToolbox requires macOS"))
        }

        pub fn new_hevc(_vps: &[u8], _sps: &[u8], _pps: &[u8], _slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            Err(VtError::Unsupported("VideoToolbox requires macOS"))
        }

        pub fn new_av1(_sequence_header_obu: &[u8], _slot: Arc<FrameSlot>) -> Result<Self, VtError> {
            Err(VtError::Unsupported("VideoToolbox requires macOS"))
        }

        pub fn supports_hevc() -> bool {
            false
        }

        pub fn supports_av1() -> bool {
            false
        }

        pub fn coded_dimensions(&self) -> (u32, u32) {
            (0, 0)
        }

        pub fn dimensions(&self) -> (u32, u32) {
            (0, 0)
        }

        pub fn decode(&mut self, _sample_data: &[u8]) -> Result<(), VtError> {
            Err(VtError::Unsupported("VideoToolbox requires macOS"))
        }

        pub fn decode_with_pts(&mut self, _sample_data: &[u8], _pts_90k: i64) -> Result<(), VtError> {
            Err(VtError::Unsupported("VideoToolbox requires macOS"))
        }

        pub fn wait_for_pending(&mut self) {}

        pub fn property_statuses(&self) -> VtPropertyStatuses {
            VtPropertyStatuses::default()
        }
    }
}

pub use imp::VtDecoder;

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;
    use std::sync::atomic::AtomicUsize;

    fn dummy_frame(width: u32, height: u32, decoded_at: Instant) -> DecodedFrame {
        DecodedFrame {
            pixel_buffer: ptr::null_mut(),
            width,
            height,
            coded_width: width,
            coded_height: height,
            crop_x: 0,
            crop_y: 0,
            pixel_format: PIXEL_FORMAT_NV12_VIDEO,
            decoded_at,
        }
    }

    #[test]
    fn resolve_active_crop_flips_corevideo_clean_rect_and_prefers_pb_over_fmt() {
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 3392, 2112, Some((0.0, 12.0, 3360.0, 2100.0)), None),
            FrameCrop { x: 0, y: 0, width: 3360, height: 2100 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Hevc, 3392, 2112, Some((0.0, 0.0, 3360.0, 2100.0)), None),
            FrameCrop { x: 0, y: 12, width: 3360, height: 2100 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::H264, 3392, 2112, Some((16.0, 6.0, 3360.0, 2100.0)), None),
            FrameCrop { x: 16, y: 6, width: 3360, height: 2100 }
        );
        assert_eq!(
            resolve_active_crop(
                CodecKind::Hevc,
                3392,
                2112,
                Some((0.0, 0.0, 3392.0, 2112.0)),
                Some((0.0, 0.0, 3360.0, 2100.0)),
            ),
            FrameCrop { x: 0, y: 0, width: 3360, height: 2100 }
        );
        assert_eq!(
            resolve_active_crop(
                CodecKind::Av1,
                3392,
                2112,
                Some((8.0, 10.0, 3360.0, 2100.0)),
                Some((0.0, 0.0, 3360.0, 2100.0)),
            ),
            FrameCrop { x: 8, y: 2, width: 3360, height: 2100 }
        );
    }

    #[test]
    fn resolve_active_crop_strips_amd_av1_alignment_padding_only_for_av1() {
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 3392, 2112, Some((0.0, 0.0, 3392.0, 2112.0)), None),
            FrameCrop { x: 0, y: 0, width: 3360, height: 2100 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 1920, 1082, None, None),
            FrameCrop { x: 0, y: 0, width: 1920, height: 1080 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 1920, 1088, None, None),
            FrameCrop { x: 0, y: 0, width: 1920, height: 1080 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 1728, 1056, None, None),
            FrameCrop { x: 0, y: 0, width: 1680, height: 1050 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 1472, 912, None, None),
            FrameCrop { x: 0, y: 0, width: 1440, height: 900 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 3840, 2432, None, None),
            FrameCrop { x: 0, y: 0, width: 3840, height: 2400 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Av1, 2560, 1600, None, None),
            FrameCrop { x: 0, y: 0, width: 2560, height: 1600 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::Hevc, 3392, 2112, None, None),
            FrameCrop { x: 0, y: 0, width: 3392, height: 2112 }
        );
        assert_eq!(
            resolve_active_crop(CodecKind::H264, 3392, 2112, None, None),
            FrameCrop { x: 0, y: 0, width: 3392, height: 2112 }
        );
    }

    #[test]
    fn frame_slot_coalesces_wakeups_until_taken() {
        let slot = FrameSlot::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let w2 = wakes.clone();
        slot.set_notify(Arc::new(move || {
            w2.fetch_add(1, Ordering::SeqCst);
        }));

        for _ in 0..5 {
            slot.store_frame(dummy_frame(1920, 1080, Instant::now()));
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 4);

        assert!(slot.take_latest().is_some());
        slot.store_frame(dummy_frame(1920, 1080, Instant::now()));
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn vsync_slot_replaces_unconsumed_frame_and_returns_newest() {
        TEST_RELEASED_WIDTHS.with(|w| w.borrow_mut().clear());
        let slot = FrameSlot::new();
        slot.set_vsync_mode(true);
        let stop = AtomicBool::new(false);

        slot.store_frame(dummy_frame(1280, 720, Instant::now() - Duration::from_millis(16)));
        slot.store_frame(dummy_frame(1920, 1080, Instant::now()));

        let released = TEST_RELEASED_WIDTHS.with(|w| w.borrow().clone());
        assert_eq!(released, vec![1280], "superseded frame must be released immediately");
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 1);

        let t0 = Instant::now();
        let (newest, pushed) = slot.take_for_vsync(Instant::now() + Duration::from_millis(200), false, &stop);
        let newest = newest.expect("newest frame");
        assert_eq!(newest.width, 1920);
        assert_eq!(pushed, 2);
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "take_for_vsync must return immediately when a frame is already present"
        );
        let (empty, pushed_empty) = slot.take_for_vsync(Instant::now(), false, &stop);
        assert!(
            empty.is_none() && pushed_empty == 0,
            "single-slot VSync storage must be empty after taking the latest frame"
        );
    }

    #[test]
    fn vsync_slot_waits_only_when_empty_and_respects_stop() {
        let slot = FrameSlot::new();
        slot.set_vsync_mode(true);
        let stop = Arc::new(AtomicBool::new(false));

        let slot_tx = slot.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            slot_tx.store_frame(dummy_frame(2560, 1440, Instant::now()));
        });
        let (frame, pushed) = slot.take_for_vsync(Instant::now() + Duration::from_millis(200), false, &stop);
        assert_eq!(frame.expect("frame arriving before deadline").width, 2560);
        assert_eq!(pushed, 1);
        handle.join().unwrap();

        let slot_wake = slot.clone();
        let stop_wake = stop.clone();
        let wake_handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            stop_wake.store(true, Ordering::Release);
            slot_wake.wake_vsync();
        });
        let t0 = Instant::now();
        assert!(
            slot.take_for_vsync(Instant::now() + Duration::from_millis(500), false, &stop)
                .0
                .is_none()
        );
        assert!(t0.elapsed() < Duration::from_millis(200));
        wake_handle.join().unwrap();
    }

    #[test]
    fn vsync_slot_late_latch_waits_for_deadline_without_counting_drops() {
        let slot = FrameSlot::new();
        slot.set_vsync_mode(true);
        slot.set_vsync_late_latch(true);
        let stop = Arc::new(AtomicBool::new(false));

        slot.store_frame(dummy_frame(1280, 720, Instant::now()));

        let slot_tx = slot.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(12));
            slot_tx.store_frame(dummy_frame(2560, 1440, Instant::now()));
        });

        let t0 = Instant::now();
        let (frame, pushed) = slot.take_for_vsync(t0 + Duration::from_millis(35), true, &stop);
        assert!(t0.elapsed() >= Duration::from_millis(25));
        assert_eq!(frame.expect("late-latched newest frame").width, 2560);
        assert_eq!(pushed, 2);
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 0);
        handle.join().unwrap();

        slot.store_frame(dummy_frame(3840, 2160, Instant::now()));
        assert_eq!(
            slot.take_latest_vsync_nonblocking().expect("nonblocking refresh").width,
            3840
        );
        assert!(slot.take_latest_vsync_nonblocking().is_none());
    }

    #[test]
    fn occluded_slot_keeps_newest_frame_without_counting_drops() {
        let slot = FrameSlot::new();
        slot.set_occluded(true);
        for w in [1280u32, 1920, 2560] {
            slot.store_frame(dummy_frame(w, 1600, Instant::now()));
        }
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 0);
        assert!(slot.take_latest_if_visible().is_none());

        slot.set_occluded(false);
        let latest = slot.take_latest_if_visible().expect("newest frame on resume");
        assert_eq!(latest.width, 2560);
    }

    #[test]
    fn property_statuses_report_only_non_zero_errors() {
        let ok = VtPropertyStatuses::default();
        assert_eq!(ok.warnings().count(), 0);

        let rt_err = VtPropertyStatuses {
            real_time: -12900,
            output_pool_min_buffers: OK,
        };
        let rt_warnings: Vec<_> = rt_err.warnings().collect();
        assert_eq!(rt_warnings, vec![("kVTDecompressionPropertyKey_RealTime", -12900)]);

        let both_err = VtPropertyStatuses {
            real_time: -12900,
            output_pool_min_buffers: -12901,
        };
        let both_warnings: Vec<_> = both_err.warnings().collect();
        assert_eq!(
            both_warnings,
            vec![
                ("kVTDecompressionPropertyKey_RealTime", -12900),
                ("kVTDecompressionPropertyKey_OutputPoolRequestedMinimumBufferCount", -12901),
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rapid_drop_and_recreate_under_active_decode() {
        // Minimal H.264 Baseline 16x16 SPS, PPS, and 1-macroblock I_PCM IDR slice (AVCC length-prefixed).
        const SPS: &[u8] = &[0x67, 0x42, 0x80, 0x0a, 0xda, 0x71];
        const PPS: &[u8] = &[0x68, 0xce, 0x38, 0x80];

        let mut idr_avcc = Vec::with_capacity(4 + 390);
        idr_avcc.extend_from_slice(&390u32.to_be_bytes());
        idr_avcc.extend_from_slice(&[0x65, 0x88, 0x84, 0x86, 0x80]);
        idr_avcc.resize(idr_avcc.len() + 384, 0x80);
        idr_avcc.push(0x80);

        for i in 0..50 {
            let slot = FrameSlot::new();
            let mut decoder = VtDecoder::new_h264(SPS, PPS, slot.clone()).expect("create H.264 VT session");
            assert_eq!(decoder.dimensions(), (16, 16));
            decoder.decode(&idr_avcc).expect("decode minimal IDR");
            decoder.decode(&idr_avcc).expect("decode second IDR");
            // Drop immediately without calling wait_for_pending() to stress Drop teardown ordering.
            drop(decoder);
            assert!(
                slot.decoded.load(Ordering::Relaxed) >= 1,
                "iteration {i}: expected at least one decoded frame"
            );
            if let Some(frame) = slot.take_latest() {
                release_frame(&frame);
            }
        }
    }
}
