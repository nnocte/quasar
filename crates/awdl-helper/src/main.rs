#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("quasar-awdl-helper is only supported on macOS.");
}

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(target_os = "macos")]
mod macos {
    use block2::RcBlock;
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    const SERVICE_NAME: &CStr = c"dev.nocte.quasar.awdlhelper";
    const XPC_CONNECTION_MACH_SERVICE_LISTENER: u64 = 1 << 0;

    // WHY: macOS SDK <sys/sockio.h> and <net/if.h> ioctl constants not exposed by libc.
    const SIOCSIFFLAGS: libc::c_ulong = 0x8020_6910;
    const SIOCGIFFLAGS: libc::c_ulong = 0xc020_6911;
    const IFF_UP: i16 = 0x0001;

    #[repr(C)]
    struct IfReq {
        ifr_name: [u8; 16],
        ifr_flags: i16,
        _pad: [u8; 14],
    }

    unsafe extern "C" {
        static _xpc_type_connection: u8;
        static _xpc_type_dictionary: u8;
        static _xpc_type_error: u8;

        fn xpc_get_type(object: *mut c_void) -> *const c_void;
        fn xpc_connection_create_mach_service(
            name: *const c_char,
            targetq: *mut c_void,
            flags: u64,
        ) -> *mut c_void;
        fn xpc_connection_set_event_handler(connection: *mut c_void, handler: *const c_void);
        fn xpc_connection_resume(connection: *mut c_void);
        fn xpc_connection_cancel(connection: *mut c_void);
        fn xpc_connection_send_message(connection: *mut c_void, message: *mut c_void);
        fn xpc_dictionary_create_reply(original: *mut c_void) -> *mut c_void;
        fn xpc_dictionary_get_string(xdict: *mut c_void, key: *const c_char) -> *const c_char;
        fn xpc_dictionary_set_bool(xdict: *mut c_void, key: *const c_char, value: bool);
        fn xpc_dictionary_set_string(xdict: *mut c_void, key: *const c_char, value: *const c_char);
        fn xpc_release(object: *mut c_void);
        fn dispatch_main() -> !;
    }

    fn make_awdl_ifreq() -> IfReq {
        let mut req = IfReq {
            ifr_name: [0u8; 16],
            ifr_flags: 0,
            _pad: [0u8; 14],
        };
        let name = b"awdl0";
        req.ifr_name[..name.len()].copy_from_slice(name);
        req
    }

    fn get_awdl_up() -> Result<bool, i32> {
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return Err(*libc::__error());
            }
            let mut req = make_awdl_ifreq();
            let rc = libc::ioctl(fd, SIOCGIFFLAGS, &mut req);
            let err = *libc::__error();
            libc::close(fd);
            if rc < 0 {
                return Err(err);
            }
            Ok((req.ifr_flags & IFF_UP) != 0)
        }
    }

    fn set_awdl_up(up: bool) -> Result<bool, i32> {
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return Err(*libc::__error());
            }
            let mut req = make_awdl_ifreq();
            if libc::ioctl(fd, SIOCGIFFLAGS, &mut req) < 0 {
                let err = *libc::__error();
                libc::close(fd);
                return Err(err);
            }
            let currently_up = (req.ifr_flags & IFF_UP) != 0;
            if currently_up != up {
                if up {
                    req.ifr_flags |= IFF_UP;
                } else {
                    req.ifr_flags &= !IFF_UP;
                }
                if libc::ioctl(fd, SIOCSIFFLAGS, &mut req) < 0 {
                    let err = *libc::__error();
                    libc::close(fd);
                    return Err(err);
                }
            }
            libc::close(fd);
            Ok(up)
        }
    }

    static DISABLE_HOLDERS: AtomicUsize = AtomicUsize::new(0);

    unsafe fn send_reply(peer: *mut c_void, request: *mut c_void, ok: bool, awdl_up: bool, err_msg: Option<&CStr>) {
        let reply = xpc_dictionary_create_reply(request);
        if reply.is_null() {
            return;
        }
        xpc_dictionary_set_bool(reply, c"ok".as_ptr(), ok);
        xpc_dictionary_set_bool(reply, c"awdl_up".as_ptr(), awdl_up);
        if let Some(msg) = err_msg {
            xpc_dictionary_set_string(reply, c"error".as_ptr(), msg.as_ptr());
        }
        xpc_connection_send_message(peer, reply);
        xpc_release(reply);
    }

    unsafe fn handle_peer(peer: *mut c_void) {
        let peer_holds_disable = Arc::new(AtomicBool::new(false));
        let peer_ptr_addr = peer as usize;

        let peer_handler = RcBlock::new(move |event: *mut c_void| {
            let peer = peer_ptr_addr as *mut c_void;
            if event.is_null() {
                return;
            }
            let ty = xpc_get_type(event);
            let dict_ty = &raw const _xpc_type_dictionary as *const c_void;
            let err_ty = &raw const _xpc_type_error as *const c_void;

            if ty == err_ty {
                // WHY: restore awdl0 automatically when the last client exits or crashes.
                if peer_holds_disable.swap(false, Ordering::AcqRel)
                    && DISABLE_HOLDERS.fetch_sub(1, Ordering::AcqRel) == 1
                {
                    let _ = set_awdl_up(true);
                }
                return;
            }

            if ty != dict_ty {
                return;
            }

            let action_ptr = xpc_dictionary_get_string(event, c"action".as_ptr());
            let action = if action_ptr.is_null() {
                ""
            } else {
                CStr::from_ptr(action_ptr).to_str().unwrap_or("")
            };

            match action {
                "disable" => {
                    if !peer_holds_disable.swap(true, Ordering::AcqRel) {
                        DISABLE_HOLDERS.fetch_add(1, Ordering::AcqRel);
                    }
                    match set_awdl_up(false) {
                        Ok(up) => send_reply(peer, event, true, up, None),
                        Err(_) => send_reply(peer, event, false, true, Some(c"ioctl SIOCSIFFLAGS failed")),
                    }
                }
                "enable" => {
                    if peer_holds_disable.swap(false, Ordering::AcqRel) {
                        DISABLE_HOLDERS.fetch_sub(1, Ordering::AcqRel);
                    }
                    if DISABLE_HOLDERS.load(Ordering::Acquire) == 0 {
                        match set_awdl_up(true) {
                            Ok(up) => send_reply(peer, event, true, up, None),
                            Err(_) => send_reply(peer, event, false, false, Some(c"ioctl SIOCSIFFLAGS failed")),
                        }
                    } else {
                        let up = get_awdl_up().unwrap_or(false);
                        send_reply(peer, event, true, up, None);
                    }
                }
                "status" | "ping" => match get_awdl_up() {
                    Ok(up) => send_reply(peer, event, true, up, None),
                    Err(_) => send_reply(peer, event, false, false, Some(c"awdl0 not found")),
                },
                _ => {
                    let up = get_awdl_up().unwrap_or(false);
                    send_reply(peer, event, false, up, Some(c"unknown action"));
                }
            }
        });

        xpc_connection_set_event_handler(peer, RcBlock::as_ptr(&peer_handler).cast());
        xpc_connection_resume(peer);
    }

    pub fn run() {
        unsafe {
            let listener = xpc_connection_create_mach_service(
                SERVICE_NAME.as_ptr(),
                std::ptr::null_mut(),
                XPC_CONNECTION_MACH_SERVICE_LISTENER,
            );
            if listener.is_null() {
                std::process::exit(1);
            }

            let listener_handler = RcBlock::new(|event: *mut c_void| {
                if event.is_null() {
                    return;
                }
                let ty = xpc_get_type(event);
                let conn_ty = &raw const _xpc_type_connection as *const c_void;
                let err_ty = &raw const _xpc_type_error as *const c_void;
                if ty == conn_ty {
                    handle_peer(event);
                } else if ty == err_ty {
                    xpc_connection_cancel(event);
                }
            });

            xpc_connection_set_event_handler(listener, RcBlock::as_ptr(&listener_handler).cast());
            xpc_connection_resume(listener);
            dispatch_main();
        }
    }
}
