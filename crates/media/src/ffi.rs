use std::ffi::{c_int, c_void};
use std::ptr;

pub type OSStatus = c_int;
pub type CFTypeRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CVPixelBufferRef = *mut c_void;
pub type CVMetalTextureRef = *mut c_void;
pub type CVMetalTextureCacheRef = *mut c_void;
pub type CVDisplayLinkRef = *mut c_void;
pub type CFRunLoopRef = *mut c_void;
pub type CMFormatDescriptionRef = *mut c_void;
pub type CMBlockBufferRef = *mut c_void;
pub type CMSampleBufferRef = *mut c_void;
pub type VTDecompressionSessionRef = *mut c_void;

pub const OK: OSStatus = 0;
pub const K_CF_ALLOCATOR_DEFAULT: CFAllocatorRef = ptr::null();

pub const VT_INVALID_SESSION_ERR: OSStatus = -12903;
pub const VT_VIDEO_DECODER_MALFUNCTION_ERR: OSStatus = -12911;
pub const VT_VIDEO_DECODER_NOT_AVAILABLE_NOW_ERR: OSStatus = -12913;
pub const VT_VIDEO_DECODER_REMOVED_ERR: OSStatus = -17690;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CMTime {
    pub value: i64,
    pub timescale: c_int,
    pub flags: u32,
    pub epoch: i64,
}

impl CMTime {
    pub fn invalid() -> Self {
        Self { value: 0, timescale: 0, flags: 0, epoch: 0 }
    }

    pub fn make(value: i64, timescale: c_int) -> Self {
        Self { value, timescale, flags: 1, epoch: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CMSampleTimingInfo {
    pub decode_timestamp: CMTime,
    pub presentation_timestamp: CMTime,
    pub duration: CMTime,
}

pub type VTDecompressionOutputCallback = unsafe extern "C" fn(
    context: *mut c_void,
    reserved: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: CVPixelBufferRef,
    presentation_time_stamp: CMTime,
    duration_time_stamp: CMTime,
);

#[repr(C)]
pub struct VTDecompressionOutputCallbackStruct {
    pub callback: VTDecompressionOutputCallback,
    pub context: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CGSizeI32 {
    pub width: i32,
    pub height: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CvPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CvSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CvRect {
    pub origin: CvPoint,
    pub size: CvSize,
}

pub const PIXEL_FORMAT_NV12_VIDEO: u32 = u32::from_be_bytes(*b"420v");
pub const PIXEL_FORMAT_NV12_FULL: u32 = u32::from_be_bytes(*b"420f");
pub const PIXEL_FORMAT_P010_VIDEO: u32 = u32::from_be_bytes(*b"x420");
pub const PIXEL_FORMAT_P010_FULL: u32 = u32::from_be_bytes(*b"xf20");

pub const MTL_R8_UNORM: u64 = 10;
pub const MTL_R16_UNORM: u64 = 20;
pub const MTL_RG8_UNORM: u64 = 30;
pub const MTL_RG16_UNORM: u64 = 60;

pub const VT_DECODE_ASYNC: u32 = 1;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::ffi::c_char;

    extern "C" {
        pub fn CFStringCreateWithCString(alloc: CFAllocatorRef, cstr: *const c_char, encoding: u32) -> CFStringRef;
        pub fn CFNumberCreate(alloc: CFAllocatorRef, ty: i64, value_ptr: *const c_void) -> CFTypeRef;
        pub fn CFArrayCreate(alloc: CFAllocatorRef, values: *const CFTypeRef, num_values: isize, callbacks: *const c_void) -> CFArrayRef;
        pub fn CFRelease(cf: CFTypeRef);
        pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        pub fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: isize) -> CFTypeRef;
        pub static kCFBooleanTrue: CFTypeRef;
        pub static kCFTypeArrayCallBacks: [usize; 5];

        pub fn VTDecompressionSessionCreate(
            alloc: CFAllocatorRef,
            video_format_description: CMFormatDescriptionRef,
            decoder_specification: CFDictionaryRef,
            image_buffer_attributes: CFDictionaryRef,
            output_callback: *const VTDecompressionOutputCallbackStruct,
            decompression_session_out: *mut VTDecompressionSessionRef,
        ) -> OSStatus;
        pub fn VTDecompressionSessionDecodeFrame(
            session: VTDecompressionSessionRef,
            sample_buffer: CMSampleBufferRef,
            decode_flags: u32,
            frame_ref_con: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;
        pub fn VTDecompressionSessionWaitForAsynchronousFrames(session: VTDecompressionSessionRef) -> OSStatus;
        pub fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
        pub fn VTSessionSetProperty(session: *mut c_void, property_key: CFStringRef, property_value: CFTypeRef) -> OSStatus;
        pub static kVTDecompressionPropertyKey_RealTime: CFStringRef;
        pub static kVTDecompressionPropertyKey_OutputPoolRequestedMinimumBufferCount: CFStringRef;
        pub static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: CFStringRef;
        pub fn VTIsHardwareDecodeSupported(codec_type: u32) -> bool;

        pub fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            alloc: CFAllocatorRef,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: c_int,
            format_description_out: *mut CMFormatDescriptionRef,
        ) -> OSStatus;
        pub fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            alloc: CFAllocatorRef,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: c_int,
            extensions: CFDictionaryRef,
            format_description_out: *mut CMFormatDescriptionRef,
        ) -> OSStatus;
        pub fn CMVideoFormatDescriptionCreate(
            alloc: CFAllocatorRef,
            codec_type: u32,
            width: i32,
            height: i32,
            extensions: CFDictionaryRef,
            format_description_out: *mut CMFormatDescriptionRef,
        ) -> OSStatus;
        pub fn CMVideoFormatDescriptionGetDimensions(desc: CMFormatDescriptionRef) -> CGSizeI32;
        pub fn CMVideoFormatDescriptionGetCleanAperture(
            desc: CMFormatDescriptionRef,
            origin_is_at_top_left: u8,
        ) -> CvRect;

        pub fn CMBlockBufferCreateWithMemoryBlock(
            alloc: CFAllocatorRef,
            memory_block: *mut c_void,
            block_length: usize,
            block_allocator: CFAllocatorRef,
            custom_block_source: *const c_void,
            offset: usize,
            length: usize,
            flags: u32,
            block_buffer_out: *mut CMBlockBufferRef,
        ) -> OSStatus;
        pub fn CMBlockBufferReplaceDataBytes(src: *const u8, block_buffer: CMBlockBufferRef, offset: usize, length: usize) -> OSStatus;
        pub fn CMSampleBufferCreateReady(
            alloc: CFAllocatorRef,
            data_buffer: CMBlockBufferRef,
            format_description: CMFormatDescriptionRef,
            num_samples: usize,
            num_sample_timing_entries: usize,
            sample_timing_array: *const CMSampleTimingInfo,
            num_sample_size_entries: usize,
            sample_size_array: *const usize,
            sample_buffer_out: *mut CMSampleBufferRef,
        ) -> OSStatus;

        pub static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
        pub static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
        pub static kCVPixelBufferMetalCompatibilityKey: CFStringRef;

        pub fn CVPixelBufferGetWidth(pb: CVPixelBufferRef) -> usize;
        pub fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
        pub fn CVImageBufferGetCleanRect(pb: CVPixelBufferRef) -> CvRect;
        pub fn CVPixelBufferGetPixelFormatType(pb: CVPixelBufferRef) -> u32;
        pub fn CVPixelBufferGetBytesPerRowOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
        pub fn CVPixelBufferGetHeightOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
        pub fn CVPixelBufferGetWidthOfPlane(pb: CVPixelBufferRef, plane: usize) -> usize;
        pub fn CVPixelBufferGetBaseAddressOfPlane(pb: CVPixelBufferRef, plane: usize) -> *mut c_void;
        pub fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
        pub fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
        pub fn CVPixelBufferCreate(
            alloc: CFAllocatorRef,
            width: usize,
            height: usize,
            pixel_format_type: u32,
            pixel_buffer_attributes: CFDictionaryRef,
            pixel_buffer_out: *mut CVPixelBufferRef,
        ) -> i32;
        pub fn CVMetalTextureCacheCreate(
            alloc: CFAllocatorRef,
            cache_attributes: CFDictionaryRef,
            metal_device: *mut c_void,
            texture_attributes: CFDictionaryRef,
            cache_out: *mut CVMetalTextureCacheRef,
        ) -> i32;
        pub fn CVMetalTextureCacheCreateTextureFromImage(
            alloc: CFAllocatorRef,
            texture_cache: CVMetalTextureCacheRef,
            image_buffer: CVPixelBufferRef,
            texture_attributes: CFDictionaryRef,
            pixel_format: u64,
            width: usize,
            height: usize,
            plane_index: usize,
            texture_out: *mut CVMetalTextureRef,
        ) -> i32;
        pub fn CVMetalTextureGetTexture(texture: CVMetalTextureRef) -> *mut c_void;
        pub fn CVMetalTextureCacheFlush(texture_cache: CVMetalTextureCacheRef, plane_index: usize);

        pub fn CACurrentMediaTime() -> f64;
        pub static kCFRunLoopDefaultMode: CFStringRef;
        pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        pub fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: u8) -> i32;
        pub fn CFRunLoopStop(rl: CFRunLoopRef);
        pub fn CFRunLoopWakeUp(rl: CFRunLoopRef);

        pub fn CVDisplayLinkCreateWithActiveCGDisplays(display_link_out: *mut CVDisplayLinkRef) -> i32;
        pub fn CVDisplayLinkSetOutputCallback(
            display_link: CVDisplayLinkRef,
            callback: unsafe extern "C" fn(
                display_link: CVDisplayLinkRef,
                in_now: *const c_void,
                in_output_time: *const c_void,
                flags_in: u64,
                flags_out: *mut u64,
                user_info: *mut c_void,
            ) -> i32,
            user_info: *mut c_void,
        ) -> i32;
        pub fn CVDisplayLinkStart(display_link: CVDisplayLinkRef) -> i32;
        pub fn CVDisplayLinkStop(display_link: CVDisplayLinkRef) -> i32;
        pub fn CVDisplayLinkRelease(display_link: CVDisplayLinkRef);
        pub fn CVDisplayLinkGetActualOutputVideoRefreshPeriod(display_link: CVDisplayLinkRef) -> f64;
    }

    pub fn cf_string(s: &str) -> CFStringRef {
        let mut buf = Vec::with_capacity(s.len() + 1);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
        unsafe { CFStringCreateWithCString(K_CF_ALLOCATOR_DEFAULT, buf.as_ptr().cast(), 0x08000100) }
    }

    pub fn cf_number_i32(v: i32) -> CFTypeRef {
        unsafe { CFNumberCreate(K_CF_ALLOCATOR_DEFAULT, 3, ptr::addr_of!(v).cast()) }
    }

    pub fn cf_number_u32(v: u32) -> CFTypeRef {
        if v <= i32::MAX as u32 {
            cf_number_i32(v as i32)
        } else {
            let v64 = v as i64;
            unsafe { CFNumberCreate(K_CF_ALLOCATOR_DEFAULT, 11, ptr::addr_of!(v64).cast()) }
        }
    }

    pub fn make_array(items: &[CFTypeRef]) -> CFArrayRef {
        unsafe {
            CFArrayCreate(
                K_CF_ALLOCATOR_DEFAULT,
                items.as_ptr(),
                items.len() as isize,
                ptr::addr_of!(kCFTypeArrayCallBacks).cast(),
            )
        }
    }

    pub fn empty_dict() -> CFDictionaryRef {
        unsafe {
            core_foundation::dictionary::CFDictionaryCreate(
                K_CF_ALLOCATOR_DEFAULT.cast(),
                ptr::null(),
                ptr::null(),
                0,
                ptr::addr_of!(core_foundation::dictionary::kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(core_foundation::dictionary::kCFTypeDictionaryValueCallBacks),
            )
            .cast::<c_void>()
        }
    }

    pub fn make_dict(pairs: &[(CFStringRef, CFTypeRef)]) -> CFDictionaryRef {
        use core_foundation::dictionary::*;
        let keys: Vec<CFTypeRef> = pairs.iter().map(|(k, _)| *k).collect();
        let values: Vec<CFTypeRef> = pairs.iter().map(|(_, v)| *v).collect();
        let raw = unsafe {
            CFDictionaryCreate(
                K_CF_ALLOCATOR_DEFAULT.cast(),
                keys.as_ptr(),
                values.as_ptr(),
                pairs.len() as isize,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            )
        };
        raw.cast::<c_void>()
    }

    pub fn with_autorelease_pool<R>(f: impl FnOnce() -> R) -> R {
        objc2::rc::autoreleasepool(|_| f())
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn release(cf: CFTypeRef) {
        if !cf.is_null() {
            unsafe { CFRelease(cf) }
        }
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn retain(cf: CFTypeRef) -> CFTypeRef {
        if cf.is_null() {
            ptr::null()
        } else {
            unsafe { CFRetain(cf) }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(target_os = "macos"))]
pub fn release(_cf: CFTypeRef) {}

#[cfg(not(target_os = "macos"))]
pub fn retain(cf: CFTypeRef) -> CFTypeRef {
    cf
}
