use crate::ffi::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub pixel_buffer: CVPixelBufferRef,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub decoded_at: Instant,
}

unsafe impl Send for DecodedFrame {}

pub fn release_frame(frame: &DecodedFrame) {
    release(frame.pixel_buffer.cast());
}

struct FrameSlotInner {
    latest: Option<DecodedFrame>,
    vsync_queue: VecDeque<DecodedFrame>,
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
            inner: Mutex::new(FrameSlotInner {
                latest: None,
                vsync_queue: VecDeque::with_capacity(2),
                vsync_pushed: 0,
            }),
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
        let mut stale: Vec<DecodedFrame> = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            self.vsync_mode.store(enabled, Ordering::Release);
            if !enabled {
                self.vsync_late_latch.store(false, Ordering::Relaxed);
            }
            if enabled {
                if let Some(frame) = inner.latest.take() {
                    self.has_pending.store(false, Ordering::Release);
                    if inner.vsync_queue.len() >= 2 {
                        if let Some(old) = inner.vsync_queue.pop_front() {
                            stale.push(old);
                        }
                    }
                    inner.vsync_queue.push_back(frame);
                }
            } else if let Some(newest) = inner.vsync_queue.pop_back() {
                stale.extend(inner.vsync_queue.drain(..));
                if let Some(old) = inner.latest.replace(newest) {
                    stale.push(old);
                }
                self.has_pending.store(true, Ordering::SeqCst);
            }
        }
        for old in stale {
            release_frame(&old);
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
            let mut stale_a: Option<DecodedFrame> = None;
            let mut stale_b: Option<DecodedFrame> = None;
            {
                let mut inner = self.inner.lock().unwrap();
                if occluded {
                    // WHY: keep only the newest decoded buffer while off-screen so VT pool stays healthy and resume is instant.
                    stale_a = inner.vsync_queue.pop_front();
                    stale_b = inner.vsync_queue.pop_front();
                    inner.vsync_queue.push_back(frame);
                    inner.vsync_pushed = 0;
                } else {
                    inner.vsync_pushed = inner.vsync_pushed.saturating_add(1);
                    if inner.vsync_queue.len() >= 2 {
                        stale_a = inner.vsync_queue.pop_front();
                    }
                    inner.vsync_queue.push_back(frame);
                }
            }
            if let Some(old) = stale_a {
                release_frame(&old);
                if !occluded && !late_latch && self.focused.load(Ordering::Relaxed) {
                    self.dropped_stale.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some(old) = stale_b {
                release_frame(&old);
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
        trim_min_age: Option<Duration>,
        stop: &AtomicBool,
    ) -> (Option<DecodedFrame>, u32, usize) {
        let mut to_release: Vec<DecodedFrame> = Vec::new();
        let result = {
            let mut guard = self.inner.lock().unwrap();
            if late_latch {
                while !stop.load(Ordering::Acquire) {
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
                if stop.load(Ordering::Acquire) {
                    (None, 0, 0)
                } else {
                    let pushed = std::mem::take(&mut guard.vsync_pushed);
                    let newest = guard.vsync_queue.pop_back();
                    to_release.extend(guard.vsync_queue.drain(..));
                    (newest, pushed, 0)
                }
            } else {
                while guard.vsync_queue.is_empty() && !stop.load(Ordering::Acquire) {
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
                if stop.load(Ordering::Acquire) || guard.vsync_queue.is_empty() {
                    let pushed = std::mem::take(&mut guard.vsync_pushed);
                    (None, pushed, 0)
                } else {
                    let pushed = std::mem::take(&mut guard.vsync_pushed);
                    let should_trim = guard.vsync_queue.len() >= 2
                        && trim_min_age
                            .and_then(|min_age| guard.vsync_queue.back().map(|f| f.decoded_at.elapsed() >= min_age))
                            .unwrap_or(false);
                    let chosen = if should_trim {
                        let newest = guard.vsync_queue.pop_back();
                        to_release.extend(guard.vsync_queue.drain(..));
                        newest
                    } else {
                        guard.vsync_queue.pop_front()
                    };
                    let remaining = guard.vsync_queue.len();
                    (chosen, pushed, remaining)
                }
            }
        };
        if !to_release.is_empty() {
            let count = to_release.len() as u64;
            for old in to_release {
                release_frame(&old);
            }
            // WHY: high-rate late-latching (e.g. 120 FPS on 60 Hz) intentionally picks the newest frame rather than dropping.
            if !late_latch && !self.occluded.load(Ordering::Acquire) && self.focused.load(Ordering::Relaxed) {
                self.dropped_stale.fetch_add(count, Ordering::Relaxed);
            }
        }
        result
    }
}

impl Drop for FrameSlot {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(f) = inner.latest.take() {
                release_frame(&f);
            }
            for f in inner.vsync_queue.drain(..) {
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
        let width = CVPixelBufferGetWidth(image_buffer) as u32;
        let height = CVPixelBufferGetHeight(image_buffer) as u32;
        let pixel_format = CVPixelBufferGetPixelFormatType(image_buffer);
        ctx.slot.store(DecodedFrame {
            pixel_buffer: retain(image_buffer.cast()).cast_mut(),
            width,
            height,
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
            let mut context = Box::new(CallbackContext { slot: slot.clone() });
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

        pub fn dimensions(&self) -> (u32, u32) {
            let d = unsafe { CMVideoFormatDescriptionGetDimensions(self.format_desc) };
            (d.width.max(0) as u32, d.height.max(0) as u32)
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

    #[test]
    fn frame_slot_coalesces_wakeups_until_taken() {
        let slot = FrameSlot::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let w2 = wakes.clone();
        slot.set_notify(Arc::new(move || {
            w2.fetch_add(1, Ordering::SeqCst);
        }));

        for _ in 0..5 {
            slot.store_frame(DecodedFrame {
                pixel_buffer: ptr::null_mut(),
                width: 1920,
                height: 1080,
                pixel_format: PIXEL_FORMAT_NV12_VIDEO,
                decoded_at: Instant::now(),
            });
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 4);

        assert!(slot.take_latest().is_some());
        slot.store_frame(DecodedFrame {
            pixel_buffer: ptr::null_mut(),
            width: 1920,
            height: 1080,
            pixel_format: PIXEL_FORMAT_NV12_VIDEO,
            decoded_at: Instant::now(),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn vsync_slot_preserves_two_frame_fifo_and_trims_when_requested() {
        let slot = FrameSlot::new();
        slot.set_vsync_mode(true);
        let stop = AtomicBool::new(false);
        let old_ts = Instant::now() - Duration::from_millis(20);
        let new_ts = Instant::now() - Duration::from_millis(8);
        slot.store_frame(DecodedFrame {
            pixel_buffer: ptr::null_mut(),
            width: 1280,
            height: 720,
            pixel_format: PIXEL_FORMAT_NV12_VIDEO,
            decoded_at: old_ts,
        });
        slot.store_frame(DecodedFrame {
            pixel_buffer: ptr::null_mut(),
            width: 1920,
            height: 1080,
            pixel_format: PIXEL_FORMAT_NV12_VIDEO,
            decoded_at: new_ts,
        });
        let (f1, pushed1, rem1) = slot.take_for_vsync(Instant::now(), false, None, &stop);
        assert_eq!(f1.expect("first fifo frame").width, 1280);
        assert_eq!(pushed1, 2);
        assert_eq!(rem1, 1);
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 0);

        slot.store_frame(DecodedFrame {
            pixel_buffer: ptr::null_mut(),
            width: 2560,
            height: 1440,
            pixel_format: PIXEL_FORMAT_NV12_VIDEO,
            decoded_at: Instant::now() - Duration::from_millis(6),
        });
        let (f2, _, rem2) = slot.take_for_vsync(Instant::now(), false, Some(Duration::from_millis(4)), &stop);
        assert_eq!(f2.expect("trimmed newest frame").width, 2560);
        assert_eq!(rem2, 0);
        assert_eq!(slot.dropped_stale.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn occluded_slot_keeps_newest_frame_without_counting_drops() {
        let slot = FrameSlot::new();
        slot.set_occluded(true);
        for w in [1280u32, 1920, 2560] {
            slot.store_frame(DecodedFrame {
                pixel_buffer: ptr::null_mut(),
                width: w,
                height: 1600,
                pixel_format: PIXEL_FORMAT_NV12_VIDEO,
                decoded_at: Instant::now(),
            });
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
