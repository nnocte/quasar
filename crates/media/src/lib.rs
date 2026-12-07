pub mod audio;
pub mod depacketize;
pub mod ffi;
pub mod metal_renderer;
pub mod vt_decoder;

pub fn promote_current_thread_interactive() {
    #[cfg(target_os = "macos")]
    unsafe {
        let _ = libc::pthread_set_qos_class_self_np(
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
            0,
        );
    }
}
