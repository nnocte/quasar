#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AwdlHelperStatus {
    #[default]
    NotRegistered,
    Enabled,
    RequiresApproval,
    NotBundled,
    Unsupported,
}

#[derive(Debug, Clone, Default)]
pub struct AwdlStateSnapshot {
    pub helper_status: AwdlHelperStatus,
    pub suppressed: bool,
    pub applied: bool,
    pub message: Option<String>,
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    const DAEMON_PLIST_NAME: &str = "dev.nocte.quasar.awdlhelper.plist";
    const SERVICE_NAME: &CStr = c"dev.nocte.quasar.awdlhelper";
    const XPC_CONNECTION_MACH_SERVICE_PRIVILEGED: u64 = 1 << 1;

    // WHY: macOS SDK <sys/sockio.h>, <net/if.h>, and <net/route.h> constants not exposed by libc.
    const SIOCGIFFLAGS: libc::c_ulong = 0xc020_6911;
    const IFF_UP: i16 = 0x0001;
    const PF_ROUTE: libc::c_int = 17;
    const RTM_IFINFO: u8 = 0x0e;
    const RTM_IFINFO2: u8 = 0x12;

    #[link(name = "ServiceManagement", kind = "framework")]
    unsafe extern "C" {}

    unsafe extern "C" {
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
        fn xpc_connection_send_message_with_reply_sync(
            connection: *mut c_void,
            message: *mut c_void,
        ) -> *mut c_void;
        fn xpc_dictionary_create(
            keys: *const *const c_char,
            values: *const *mut c_void,
            count: usize,
        ) -> *mut c_void;
        fn xpc_dictionary_set_string(xdict: *mut c_void, key: *const c_char, value: *const c_char);
        fn xpc_dictionary_get_bool(xdict: *mut c_void, key: *const c_char) -> bool;
        fn xpc_dictionary_get_string(xdict: *mut c_void, key: *const c_char) -> *const c_char;
        fn xpc_release(object: *mut c_void);
    }

    #[repr(C)]
    struct IfReq {
        ifr_name: [u8; 16],
        ifr_flags: i16,
        _pad: [u8; 14],
    }

    pub fn query_awdl_up() -> Option<bool> {
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return None;
            }
            let mut req = IfReq {
                ifr_name: [0u8; 16],
                ifr_flags: 0,
                _pad: [0u8; 14],
            };
            let name = b"awdl0";
            req.ifr_name[..name.len()].copy_from_slice(name);
            let rc = libc::ioctl(fd, SIOCGIFFLAGS, &mut req);
            libc::close(fd);
            if rc < 0 {
                None
            } else {
                Some((req.ifr_flags & IFF_UP) != 0)
            }
        }
    }

    fn is_running_in_app_bundle() -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(macos_dir) = exe.parent() else {
            return false;
        };
        let Some(contents_dir) = macos_dir.parent() else {
            return false;
        };
        contents_dir
            .join("Library")
            .join("LaunchDaemons")
            .join(DAEMON_PLIST_NAME)
            .exists()
    }

    fn sm_daemon_service() -> Option<Retained<AnyObject>> {
        autoreleasepool(|_| unsafe {
            let cls = AnyClass::get(c"SMAppService")?;
            let plist = NSString::from_str(DAEMON_PLIST_NAME);
            let obj: *mut AnyObject = msg_send![cls, daemonServiceWithPlistName: &*plist];
            Retained::retain(obj)
        })
    }

    pub fn helper_status() -> AwdlHelperStatus {
        if !is_running_in_app_bundle() {
            return AwdlHelperStatus::NotBundled;
        }
        let Some(svc) = sm_daemon_service() else {
            return AwdlHelperStatus::Unsupported;
        };
        let raw: isize = unsafe { msg_send![&*svc, status] };
        match raw {
            0 => AwdlHelperStatus::NotRegistered,
            1 => AwdlHelperStatus::Enabled,
            2 => AwdlHelperStatus::RequiresApproval,
            _ => AwdlHelperStatus::NotBundled,
        }
    }

    pub fn register_helper() -> Result<AwdlHelperStatus, String> {
        if !is_running_in_app_bundle() {
            return Ok(AwdlHelperStatus::NotBundled);
        }
        let Some(svc) = sm_daemon_service() else {
            return Err("SMAppService unavailable on this macOS version.".into());
        };
        let current = helper_status();
        if current == AwdlHelperStatus::Enabled {
            return Ok(AwdlHelperStatus::Enabled);
        }
        let res = autoreleasepool(|_| unsafe {
            let mut err: *mut AnyObject = std::ptr::null_mut();
            let ok: bool = msg_send![&*svc, registerAndReturnError: &mut err];
            if ok {
                Ok(())
            } else if !err.is_null() {
                let desc: *mut NSString = msg_send![err, localizedDescription];
                let msg = if !desc.is_null() {
                    (*desc).to_string()
                } else {
                    "Failed to register AWDL helper.".to_string()
                };
                Err(msg)
            } else {
                Err("Failed to register AWDL helper.".to_string())
            }
        });
        let after = helper_status();
        // WHY: macOS returns an NSError when user approval is pending in Login Items.
        if after == AwdlHelperStatus::RequiresApproval || after == AwdlHelperStatus::Enabled {
            Ok(after)
        } else {
            res.map(|_| after)
        }
    }

    struct XpcClient {
        conn: *mut c_void,
    }

    unsafe impl Send for XpcClient {}

    impl XpcClient {
        fn connect() -> Result<Self, String> {
            unsafe {
                let conn = xpc_connection_create_mach_service(
                    SERVICE_NAME.as_ptr(),
                    std::ptr::null_mut(),
                    XPC_CONNECTION_MACH_SERVICE_PRIVILEGED,
                );
                if conn.is_null() {
                    return Err("Could not create XPC connection to AWDL helper.".into());
                }
                let handler = RcBlock::new(|_event: *mut c_void| {});
                xpc_connection_set_event_handler(conn, RcBlock::as_ptr(&handler).cast());
                xpc_connection_resume(conn);
                Ok(Self { conn })
            }
        }

        fn send_action(&self, action: &CStr) -> Result<bool, String> {
            unsafe {
                let msg = xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0);
                if msg.is_null() {
                    return Err("Failed to allocate XPC message.".into());
                }
                xpc_dictionary_set_string(msg, c"action".as_ptr(), action.as_ptr());
                let reply = xpc_connection_send_message_with_reply_sync(self.conn, msg);
                xpc_release(msg);
                if reply.is_null() {
                    return Err("No reply from AWDL helper.".into());
                }
                let ty = xpc_get_type(reply);
                let dict_ty = &raw const _xpc_type_dictionary as *const c_void;
                let err_ty = &raw const _xpc_type_error as *const c_void;
                let res = if ty == dict_ty {
                    let ok = xpc_dictionary_get_bool(reply, c"ok".as_ptr());
                    let awdl_up = xpc_dictionary_get_bool(reply, c"awdl_up".as_ptr());
                    if ok {
                        Ok(awdl_up)
                    } else {
                        let eptr = xpc_dictionary_get_string(reply, c"error".as_ptr());
                        let emsg = if eptr.is_null() {
                            "AWDL helper returned error".to_string()
                        } else {
                            CStr::from_ptr(eptr).to_string_lossy().into_owned()
                        };
                        Err(emsg)
                    }
                } else if ty == err_ty {
                    Err("AWDL helper unavailable (approve in System Settings -> Login Items).".into())
                } else {
                    Err("Unexpected XPC reply type.".into())
                };
                xpc_release(reply);
                res
            }
        }
    }

    impl Drop for XpcClient {
        fn drop(&mut self) {
            unsafe {
                if !self.conn.is_null() {
                    xpc_connection_cancel(self.conn);
                    xpc_release(self.conn);
                    self.conn = std::ptr::null_mut();
                }
            }
        }
    }

    struct WatcherHandle {
        stop: Arc<AtomicBool>,
        wake_wr: libc::c_int,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl WatcherHandle {
        fn stop(mut self) {
            self.stop.store(true, Ordering::Release);
            unsafe {
                let b: u8 = 1;
                let _ = libc::write(self.wake_wr, (&b as *const u8).cast(), 1);
                libc::close(self.wake_wr);
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn run_ifconfig_admin(disable: bool) -> Result<(), String> {
        let action = if disable { "down" } else { "up" };
        let script = format!("do shell script \"/sbin/ifconfig awdl0 {action}\" with administrator privileges");
        let output = std::process::Command::new("osascript")
            .arg("-e")
            .arg(&script)
            .output()
            .map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if err.is_empty() || err.contains("-128") || err.to_ascii_lowercase().contains("cancel") {
                Err("Cancelled".into())
            } else {
                Err(err)
            }
        }
    }

    struct Inner {
        client: Option<XpcClient>,
        watcher: Option<WatcherHandle>,
        suppressed: bool,
    }

    pub struct AwdlManager {
        inner: Arc<Mutex<Inner>>,
    }

    impl AwdlManager {
        pub fn new() -> Self {
            Self {
                inner: Arc::new(Mutex::new(Inner {
                    client: None,
                    watcher: None,
                    suppressed: false,
                })),
            }
        }

        pub fn snapshot(&self, message: Option<String>) -> AwdlStateSnapshot {
            let awdl_up = query_awdl_up();
            let helper_suppressed = self.inner.lock().unwrap().suppressed;
            let suppressed = helper_suppressed || awdl_up == Some(false);
            AwdlStateSnapshot {
                helper_status: helper_status(),
                suppressed,
                applied: true,
                message,
            }
        }

        pub fn set_suppress(&self, enable_suppress: bool, allow_admin_prompt: bool) -> AwdlStateSnapshot {
            if !enable_suppress {
                let had_helper = {
                    let g = self.inner.lock().unwrap();
                    g.client.is_some() || g.watcher.is_some()
                };
                self.stop_suppression();
                if !had_helper && query_awdl_up() == Some(false) && allow_admin_prompt {
                    if let Err(e) = run_ifconfig_admin(false) {
                        let up = query_awdl_up();
                        return AwdlStateSnapshot {
                            helper_status: helper_status(),
                            suppressed: up == Some(false),
                            applied: false,
                            message: Some(format!("Could not re-enable AWDL: {e}")),
                        };
                    }
                }
                let up = query_awdl_up();
                return AwdlStateSnapshot {
                    helper_status: helper_status(),
                    suppressed: up == Some(false),
                    applied: true,
                    message: Some("AWDL re-enabled.".into()),
                };
            }

            let status = match helper_status() {
                AwdlHelperStatus::NotRegistered => register_helper().unwrap_or(AwdlHelperStatus::NotRegistered),
                other => other,
            };

            if status == AwdlHelperStatus::Enabled {
                let mut guard = self.inner.lock().unwrap();
                if guard.client.is_none() {
                    if let Ok(c) = XpcClient::connect() {
                        guard.client = Some(c);
                    }
                }
                if let Some(client) = guard.client.as_ref() {
                    if client.send_action(c"disable").is_ok() {
                        guard.suppressed = true;
                        if guard.watcher.is_none() {
                            guard.watcher = spawn_pf_route_watcher(self.inner.clone());
                        }
                        drop(guard);
                        return AwdlStateSnapshot {
                            helper_status: AwdlHelperStatus::Enabled,
                            suppressed: true,
                            applied: true,
                            message: Some("AWDL disabled.".into()),
                        };
                    }
                }
                guard.client = None;
                guard.suppressed = false;
            }

            if query_awdl_up() == Some(false) {
                return AwdlStateSnapshot {
                    helper_status: status,
                    suppressed: true,
                    applied: true,
                    message: Some("AWDL disabled.".into()),
                };
            }

            if allow_admin_prompt {
                match run_ifconfig_admin(true) {
                    Ok(()) => {
                        let ok = query_awdl_up() != Some(true);
                        return AwdlStateSnapshot {
                            helper_status: status,
                            suppressed: ok,
                            applied: ok,
                            message: Some(if ok {
                                "AWDL disabled.".into()
                            } else {
                                "AWDL remained active.".into()
                            }),
                        };
                    }
                    Err(e) => {
                        let up = query_awdl_up();
                        return AwdlStateSnapshot {
                            helper_status: status,
                            suppressed: up == Some(false),
                            applied: false,
                            message: Some(if e == "Cancelled" {
                                "AWDL disable cancelled.".into()
                            } else {
                                format!("Could not disable AWDL: {e}")
                            }),
                        };
                    }
                }
            }

            AwdlStateSnapshot {
                helper_status: status,
                suppressed: false,
                applied: false,
                message: None,
            }
        }

        pub fn stop_suppression(&self) {
            let (watcher, client) = {
                let mut guard = self.inner.lock().unwrap();
                guard.suppressed = false;
                (guard.watcher.take(), guard.client.take())
            };
            if let Some(w) = watcher {
                w.stop();
            }
            if let Some(c) = client {
                let _ = c.send_action(c"enable");
                drop(c);
            }
        }
    }

    impl Drop for AwdlManager {
        fn drop(&mut self) {
            self.stop_suppression();
        }
    }

    fn spawn_pf_route_watcher(inner: Arc<Mutex<Inner>>) -> Option<WatcherHandle> {
        unsafe {
            let route_fd = libc::socket(PF_ROUTE, libc::SOCK_RAW, 0);
            if route_fd < 0 {
                return None;
            }
            let mut pipe_fds = [0 as libc::c_int; 2];
            if libc::pipe(pipe_fds.as_mut_ptr()) != 0 {
                libc::close(route_fd);
                return None;
            }
            let wake_rd = pipe_fds[0];
            let wake_wr = pipe_fds[1];
            let stop = Arc::new(AtomicBool::new(false));
            let stop2 = stop.clone();

            let join = std::thread::Builder::new()
                .name("awdl-route-watch".into())
                .spawn(move || {
                    let mut buf = [0u8; 2048];
                    let mut awdl_idx = libc::if_nametoindex(c"awdl0".as_ptr()) as u16;
                    let mut fds = [
                        libc::pollfd {
                            fd: route_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake_rd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];

                    while !stop2.load(Ordering::Acquire) {
                        fds[0].revents = 0;
                        fds[1].revents = 0;
                        let ready = libc::poll(fds.as_mut_ptr(), 2, -1);
                        if ready <= 0 {
                            if ready < 0 && *libc::__error() == libc::EINTR {
                                continue;
                            }
                            break;
                        }
                        if (fds[1].revents & libc::POLLIN) != 0 || stop2.load(Ordering::Acquire) {
                            break;
                        }
                        if (fds[0].revents & libc::POLLIN) != 0 {
                            let n = libc::read(route_fd, buf.as_mut_ptr().cast(), buf.len());
                            if n >= 16 {
                                let msg_type = buf[3];
                                if msg_type == RTM_IFINFO || msg_type == RTM_IFINFO2 {
                                    if awdl_idx == 0 {
                                        awdl_idx = libc::if_nametoindex(c"awdl0".as_ptr()) as u16;
                                    }
                                    let ifm_flags = i32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
                                    let ifm_index = u16::from_ne_bytes([buf[12], buf[13]]);
                                    if awdl_idx != 0 && ifm_index == awdl_idx && (ifm_flags & (IFF_UP as i32)) != 0 {
                                        let guard = inner.lock().unwrap();
                                        if guard.suppressed {
                                            if let Some(client) = guard.client.as_ref() {
                                                let _ = client.send_action(c"disable");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    libc::close(route_fd);
                    libc::close(wake_rd);
                })
                .ok()?;

            Some(WatcherHandle {
                stop,
                wake_wr,
                join: Some(join),
            })
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    pub fn query_awdl_up() -> Option<bool> {
        None
    }

    pub fn helper_status() -> AwdlHelperStatus {
        AwdlHelperStatus::Unsupported
    }

    pub struct AwdlManager;

    impl AwdlManager {
        pub fn new() -> Self {
            Self
        }

        pub fn snapshot(&self, message: Option<String>) -> AwdlStateSnapshot {
            AwdlStateSnapshot {
                helper_status: AwdlHelperStatus::Unsupported,
                suppressed: false,
                applied: false,
                message,
            }
        }

        pub fn set_suppress(&self, _enable_suppress: bool, _allow_admin_prompt: bool) -> AwdlStateSnapshot {
            self.snapshot(Some("AWDL control is macOS-only.".into()))
        }

        pub fn stop_suppression(&self) {}
    }
}

pub use imp::AwdlManager;
