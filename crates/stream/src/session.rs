use crate::gateway::{
    connect_gateway_tcp, normalize_gateway_host, rank_gateways_by_rtt, sibling_reserve_gateway, GatewayRest,
};
use quasar_media::audio::{
    AudioOutput, AudioOutputStats, MicCapture, OpusAudioDecoder, OpusAudioEncoder, PACKET_FRAMES,
};
use quasar_media::depacketize::{Av1Assembler, H264Assembler, HevcAssembler, RtpHeader};
use quasar_media::vt_decoder::{FrameSlot, VtDecoder};
use quasar_protocol::cursor::{decode_cursor_bytes, parse_cursor, CursorImage, CursorImageData};
use quasar_protocol::gateway::{
    build_gateway_status_params, control_socket_query, normalize_refresh_rate, GatewayStatusParams, VideoCodec,
};
use quasar_protocol::input::{
    cursor_missed, cursor_missed_named, envelope, keyboard_connected, mouse_connected, FastDeviceOp, OutboundEvent,
};
use quasar_protocol::launch::{first_gateway_value, truncate_utf8};
use quasar_protocol::sdp::prepare_offer_sdp;
use quasar_protocol::stream_options::{
    clamp_bitrate_mbps, resolution_for_preset, snap_auto_resolution, EncodingPreset, StreamSettings,
};
use arc_swap::ArcSwapOption;
use futures_util::{SinkExt, StreamExt};
use rtc::media::Sample;
use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};
use webrtc::data_channel::{DataChannelEvent, RTCDataChannelInit};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionBuilder,
    PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceServer, RTCPeerConnectionIceEvent,
    RTCPeerConnectionState, RTCSessionDescription, Registry, SettingEngineBuilder,
};
use webrtc::runtime::{
    AsyncInterval, AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, JoinHandle, Runtime, TokioRuntime,
};

pub type LogFn = Arc<dyn Fn(String) + Send + Sync>;
pub type CursorNotifySlot = Arc<StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

#[cfg(unix)]
fn apply_realtime_socket_opts(fd: std::os::unix::io::RawFd, is_ipv6: bool, rcv_target: Option<usize>, snd_target: Option<usize>) {
    unsafe {
        if let Some(target) = rcv_target {
            for sz in [target, 4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024] {
                if sz > target {
                    continue;
                }
                let val = sz as libc::c_int;
                if libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&val as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                ) == 0
                {
                    break;
                }
            }
        }
        if let Some(target) = snd_target {
            for sz in [target, 1024 * 1024, 512 * 1024] {
                if sz > target {
                    continue;
                }
                let val = sz as libc::c_int;
                if libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&val as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                ) == 0
                {
                    break;
                }
            }
        }
        let dscp_ef: libc::c_int = 0xB8;
        if is_ipv6 {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_IPV6,
                libc::IPV6_TCLASS,
                (&dscp_ef as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        } else {
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_TOS,
                (&dscp_ef as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        #[cfg(target_os = "macos")]
        {
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            const NET_SERVICE_TYPE_VO: libc::c_int = 4;
            let svc: libc::c_int = NET_SERVICE_TYPE_VO;
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&svc as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

#[derive(Debug)]
struct LowLatencyRuntime {
    inner: TokioRuntime,
}

impl LowLatencyRuntime {
    fn new() -> Self {
        Self { inner: TokioRuntime }
    }
}

impl Runtime for LowLatencyRuntime {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> Box<dyn JoinHandle> {
        self.inner.spawn(future)
    }

    fn spawn_reactor(
        &self,
        reactor_pool_size: usize,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> Box<dyn JoinHandle> {
        self.inner.spawn_reactor(reactor_pool_size, Box::pin(async move {
            quasar_media::promote_current_thread_interactive();
            future.await;
        }))
    }

    fn wrap_udp_socket(&self, sock: std::net::UdpSocket) -> std::io::Result<Arc<dyn AsyncUdpSocket>> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let is_ipv6 = sock.local_addr().map(|a| a.is_ipv6()).unwrap_or(false);
            apply_realtime_socket_opts(sock.as_raw_fd(), is_ipv6, Some(8 * 1024 * 1024), Some(2 * 1024 * 1024));
        }
        self.inner.wrap_udp_socket(sock)
    }

    fn wrap_tcp_listener(&self, listener: std::net::TcpListener) -> std::io::Result<Arc<dyn AsyncTcpListener>> {
        self.inner.wrap_tcp_listener(listener)
    }

    fn connect_tcp<'a>(
        &'a self,
        remote_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Arc<dyn AsyncTcpStream>>> + Send + 'a>> {
        self.inner.connect_tcp(remote_addr)
    }

    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        self.inner.resolve_host(host)
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.inner.sleep(duration)
    }

    fn interval(&self, period: Duration) -> Box<dyn AsyncInterval> {
        self.inner.interval(period)
    }

    fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
        self.inner.block_on(future)
    }

    fn yield_now(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.inner.yield_now()
    }

    fn name(&self) -> &'static str {
        "tokio-low-latency"
    }
}

#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub session_id: String,
    pub session_query: String,
    pub preferred_gateway: Option<String>,
    pub gateways: Vec<Value>,
    pub home_url: String,
    pub settings: StreamSettings,
    pub window_width: u32,
    pub window_height: u32,
    pub auto_prevent_inactivity: bool,
    pub audio_output_device: Option<String>,
    pub audio_input_device: Option<String>,
    pub microphone_muted: bool,
}

#[derive(Debug, Clone, Default)]
pub struct StatsSnapshot {
    pub session_id: String,
    pub bitrate_bps: u64,
    pub target_bitrate_mbps: u32,
    pub decoded_fps: u64,
    pub received_fps: u64,
    pub packet_loss_pct: f64,
    pub frames_decoded_total: u64,
    pub nacks_sent: u64,
    pub rtx_received: u64,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub pc_state: String,
    pub dc_open: bool,
    pub ws_open: bool,
    pub input_rtt_ms: Option<f64>,
    pub gateway_rtt_ms: Option<f64>,
    pub gateway_host: String,
    pub setup_error: Option<String>,
    pub end_reason: Option<String>,
    pub inactivity_deadline: Option<Instant>,
    pub inactivity_total_secs: u32,
    pub auto_prevent_inactivity: bool,
    pub mic_enabled: bool,
    pub mic_muted: bool,
}

pub struct SharedStats {
    inner: StdMutex<StatsSnapshot>,
}

impl SharedStats {
    pub fn new() -> Self {
        Self { inner: StdMutex::new(StatsSnapshot::default()) }
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        self.inner.lock().unwrap().clone()
    }

    fn update<F: FnOnce(&mut StatsSnapshot)>(&self, f: F) {
        f(&mut self.inner.lock().unwrap());
    }
}

impl Default for SharedStats {
    fn default() -> Self {
        Self::new()
    }
}

const CURSOR_CACHE_CAPACITY: usize = 128;

#[derive(Debug, Clone)]
pub struct CursorShared {
    pub name: Option<String>,
    pub x: f64,
    pub y: f64,
    pub visible: bool,
    pub image: Option<Arc<CursorImage>>,
    pub image_name: Option<String>,
    pub cache: HashMap<String, Arc<CursorImage>>,
    cache_order: VecDeque<String>,
    pub miss_cooldown: HashMap<String, Instant>,
}

impl Default for CursorShared {
    fn default() -> Self {
        Self {
            name: None,
            x: 0.5,
            y: 0.5,
            visible: true,
            image: None,
            image_name: None,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            miss_cooldown: HashMap::new(),
        }
    }
}

impl CursorShared {
    fn touch_cache_key(&mut self, name: &str) {
        if let Some(pos) = self.cache_order.iter().position(|k| k == name) {
            if let Some(key) = self.cache_order.remove(pos) {
                self.cache_order.push_back(key);
            }
        }
    }

    fn get_cached(&mut self, name: &str) -> Option<Arc<CursorImage>> {
        let img = self.cache.get(name).cloned()?;
        self.touch_cache_key(name);
        Some(img)
    }

    fn insert_cached(&mut self, name: String, image: Arc<CursorImage>) {
        if self.cache.contains_key(&name) {
            self.cache.insert(name.clone(), image);
            self.touch_cache_key(&name);
            return;
        }
        while self.cache.len() >= CURSOR_CACHE_CAPACITY {
            if let Some(evicted) = self.cache_order.pop_front() {
                self.cache.remove(&evicted);
            } else {
                break;
            }
        }
        self.cache_order.push_back(name.clone());
        self.cache.insert(name, image);
    }
}

struct RttProbeTable {
    entries: [(u64, Instant); 16],
    cursor: usize,
}

impl RttProbeTable {
    fn new() -> Self {
        let now = Instant::now();
        Self { entries: [(0, now); 16], cursor: 0 }
    }

    fn record(&mut self, tag_ms: u64, at: Instant) {
        self.entries[self.cursor & 15] = (tag_ms, at);
        self.cursor = self.cursor.wrapping_add(1);
    }

    fn match_tag(&self, tag_ms: u64, now: Instant) -> Option<f64> {
        if tag_ms == 0 {
            return None;
        }
        for i in 0..16 {
            let idx = self.cursor.wrapping_sub(1).wrapping_sub(i) & 15;
            if self.entries[idx].0 == tag_ms {
                return Some(now.duration_since(self.entries[idx].1).as_secs_f64() * 1000.0);
            }
        }
        None
    }
}

const QUASAR_DUPLICATE_MOTION_WS_ENV: &str = "QUASAR_DUPLICATE_MOTION_WS";
const QUASAR_MOTION_INTERVAL_MS_ENV: &str = "QUASAR_MOTION_INTERVAL_MS";
const DEFAULT_DC_MOTION_INTERVAL_MS: u64 = 4;
const MAX_FLUSHED_MOUSE_MOVES: usize = 16;
const MAX_PENDING_CONTROLLER_AXES: usize = 64;

fn parse_env_bool(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn read_duplicate_motion_ws_env() -> bool {
    std::env::var(QUASAR_DUPLICATE_MOTION_WS_ENV)
        .map(|v| parse_env_bool(&v))
        .unwrap_or(false)
}

fn parse_motion_interval_ms(val: &str) -> Option<Duration> {
    val.trim()
        .parse::<u64>()
        .ok()
        .map(|ms| Duration::from_millis(ms.min(50)))
}

fn read_dc_motion_interval() -> Duration {
    std::env::var(QUASAR_MOTION_INTERVAL_MS_ENV)
        .ok()
        .and_then(|v| parse_motion_interval_ms(&v))
        .unwrap_or(Duration::from_millis(DEFAULT_DC_MOTION_INTERVAL_MS))
}

#[derive(Debug, Clone, Copy)]
struct PendingMouseMove {
    x: f64,
    y: f64,
    offset_x: i64,
    offset_y: i64,
    is_visible: bool,
    id_cmd: u64,
    time_tag: Option<u64>,
}

impl PendingMouseMove {
    fn encode(self, from_udp: bool) -> String {
        FastDeviceOp::MouseMove {
            x: self.x,
            y: self.y,
            offset_x: self.offset_x,
            offset_y: self.offset_y,
            is_visible: self.is_visible,
        }
        .encode_single(self.id_cmd, from_udp, self.time_tag)
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingControllerAxis {
    id: u64,
    axes: usize,
    value: i32,
    id_cmd: u64,
    time_tag: Option<u64>,
}

impl PendingControllerAxis {
    fn encode(self, from_udp: bool) -> String {
        FastDeviceOp::ControllerAxes {
            id: self.id,
            axes: self.axes,
            value: self.value,
        }
        .encode_single(self.id_cmd, from_udp, self.time_tag)
    }
}

#[derive(Default)]
struct MotionMailboxState {
    flushed_moves: VecDeque<PendingMouseMove>,
    pending_move: Option<PendingMouseMove>,
    pending_axes: VecDeque<PendingControllerAxis>,
}

struct MotionMailbox {
    state: StdMutex<MotionMailboxState>,
}

impl MotionMailbox {
    fn new() -> Self {
        Self { state: StdMutex::new(MotionMailboxState::default()) }
    }

    fn push(&self, op: FastDeviceOp, id_cmd: u64, time_tag: Option<u64>) -> bool {
        let mut st = self.state.lock().unwrap();
        match op {
            FastDeviceOp::MouseMove { x, y, offset_x, offset_y, is_visible } => {
                if let Some(prev) = st.pending_move.as_mut() {
                    if prev.is_visible == is_visible {
                        prev.x = x;
                        prev.y = y;
                        prev.offset_x = prev.offset_x.saturating_add(offset_x);
                        prev.offset_y = prev.offset_y.saturating_add(offset_y);
                        prev.id_cmd = id_cmd;
                        if let Some(t) = time_tag {
                            prev.time_tag = Some(t);
                        }
                        return false;
                    }
                    // WHY: cursor lock/unlock transitions must flush ahead of the new mode rather than coalescing across it.
                    let prev_move = *prev;
                    if st.flushed_moves.len() >= MAX_FLUSHED_MOUSE_MOVES {
                        st.flushed_moves.pop_front();
                    }
                    st.flushed_moves.push_back(prev_move);
                }
                st.pending_move = Some(PendingMouseMove {
                    x,
                    y,
                    offset_x,
                    offset_y,
                    is_visible,
                    id_cmd,
                    time_tag,
                });
                true
            }
            FastDeviceOp::ControllerAxes { id, axes, value } => {
                let was_empty = st.pending_axes.is_empty();
                if let Some(existing) = st.pending_axes.iter_mut().find(|a| a.id == id && a.axes == axes) {
                    existing.value = value;
                    existing.id_cmd = id_cmd;
                    if let Some(t) = time_tag {
                        existing.time_tag = Some(t);
                    }
                } else {
                    if st.pending_axes.len() >= MAX_PENDING_CONTROLLER_AXES {
                        st.pending_axes.pop_front();
                    }
                    st.pending_axes.push_back(PendingControllerAxis {
                        id,
                        axes,
                        value,
                        id_cmd,
                        time_tag,
                    });
                }
                was_empty
            }
            _ => false,
        }
    }

    fn take_mouse_moves(&self) -> Vec<PendingMouseMove> {
        let mut st = self.state.lock().unwrap();
        let mut out = Vec::with_capacity(st.flushed_moves.len() + usize::from(st.pending_move.is_some()));
        while let Some(m) = st.flushed_moves.pop_front() {
            out.push(m);
        }
        if let Some(m) = st.pending_move.take() {
            out.push(m);
        }
        out
    }

    fn pop_next(&self, from_udp: bool) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        if let Some(m) = st.flushed_moves.pop_front() {
            return Some(m.encode(from_udp));
        }
        if let Some(m) = st.pending_move.take() {
            return Some(m.encode(from_udp));
        }
        if let Some(a) = st.pending_axes.pop_front() {
            return Some(a.encode(from_udp));
        }
        None
    }

    fn pop_flushed_move(&self, from_udp: bool) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        st.flushed_moves.pop_front().map(|m| m.encode(from_udp))
    }

    fn pop_pending_move(&self, from_udp: bool) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        st.pending_move.take().map(|m| m.encode(from_udp))
    }

    fn drain_pending_axes_into(&self, from_udp: bool, out: &mut VecDeque<String>) {
        let mut st = self.state.lock().unwrap();
        while let Some(a) = st.pending_axes.pop_front() {
            out.push_back(a.encode(from_udp));
        }
    }

    fn pending_motion_flags(&self) -> (bool, bool) {
        let st = self.state.lock().unwrap();
        (st.pending_move.is_some(), !st.pending_axes.is_empty())
    }

    fn clear(&self) {
        let mut st = self.state.lock().unwrap();
        st.flushed_moves.clear();
        st.pending_move = None;
        st.pending_axes.clear();
    }
}

struct InputLaneSender {
    discrete_tx: mpsc::UnboundedSender<String>,
    motion: Option<Arc<MotionMailbox>>,
    from_udp: bool,
    notify: Option<Arc<Notify>>,
    closed: Arc<AtomicBool>,
}

impl InputLaneSender {
    fn direct_ws(tx: mpsc::UnboundedSender<String>) -> Arc<Self> {
        Arc::new(Self {
            discrete_tx: tx,
            motion: None,
            from_udp: false,
            notify: None,
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    fn send_discrete(&self, msg: String) {
        let _ = self.discrete_tx.send(msg);
        if let Some(notify) = &self.notify {
            notify.notify_one();
        }
    }

    fn flush_mouse_moves_and_send_discrete(&self, msg: String) {
        if let Some(mailbox) = &self.motion {
            for mv in mailbox.take_mouse_moves() {
                let _ = self.discrete_tx.send(mv.encode(self.from_udp));
            }
        }
        let _ = self.discrete_tx.send(msg);
        if let Some(notify) = &self.notify {
            notify.notify_one();
        }
    }

    fn push_motion(&self, op: FastDeviceOp, id_cmd: u64, time_tag: Option<u64>) {
        if let Some(mailbox) = &self.motion {
            if mailbox.push(op, id_cmd, time_tag) {
                if let Some(notify) = &self.notify {
                    notify.notify_one();
                }
            }
        } else {
            let encoded = op.encode_single(id_cmd, self.from_udp, time_tag);
            let _ = self.discrete_tx.send(encoded);
        }
    }

    fn clear_motion(&self) {
        if let Some(mailbox) = &self.motion {
            mailbox.clear();
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(notify) = &self.notify {
            notify.notify_waiters();
        }
    }
}

impl Drop for InputLaneSender {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct InputLaneReceiver {
    discrete_rx: mpsc::UnboundedReceiver<String>,
    motion: Arc<MotionMailbox>,
    from_udp: bool,
    notify: Arc<Notify>,
    closed: Arc<AtomicBool>,
    last_mouse_sent: Option<Instant>,
    last_axes_sent: Option<Instant>,
    axes_burst: VecDeque<String>,
}

impl InputLaneReceiver {
    fn try_recv_fields(
        discrete_rx: &mut mpsc::UnboundedReceiver<String>,
        axes_burst: &mut VecDeque<String>,
        motion: &MotionMailbox,
        from_udp: bool,
    ) -> Option<String> {
        if let Ok(msg) = discrete_rx.try_recv() {
            return Some(msg);
        }
        if let Some(msg) = axes_burst.pop_front() {
            return Some(msg);
        }
        motion.pop_next(from_udp)
    }

    pub fn try_recv(&mut self) -> Option<String> {
        Self::try_recv_fields(&mut self.discrete_rx, &mut self.axes_burst, &self.motion, self.from_udp)
    }

    pub async fn recv(&mut self) -> Option<String> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(msg) =
                Self::try_recv_fields(&mut self.discrete_rx, &mut self.axes_burst, &self.motion, self.from_udp)
            {
                return Some(msg);
            }
            if self.closed.load(Ordering::Acquire) {
                return Self::try_recv_fields(
                    &mut self.discrete_rx,
                    &mut self.axes_burst,
                    &self.motion,
                    self.from_udp,
                );
            }
            notified.await;
        }
    }

    // WHY: leading-edge pacing caps sustained 1000+ Hz mouse/axis UDP bursts without delaying clicks, keys, visibility flips, or first motion.
    pub async fn recv_paced(&mut self, min_interval: Duration) -> Option<String> {
        if min_interval.is_zero() {
            return self.recv().await;
        }
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Ok(msg) = self.discrete_rx.try_recv() {
                return Some(msg);
            }
            if let Some(msg) = self.motion.pop_flushed_move(self.from_udp) {
                return Some(msg);
            }
            if let Some(msg) = self.axes_burst.pop_front() {
                return Some(msg);
            }

            let closed = self.closed.load(Ordering::Acquire);
            let now = Instant::now();
            let (has_move, has_axes) = self.motion.pending_motion_flags();
            let mut next_deadline: Option<Instant> = None;

            if has_move {
                let due = self.last_mouse_sent.map(|t| t + min_interval);
                if closed || due.is_none_or(|d| now >= d) {
                    if let Some(msg) = self.motion.pop_pending_move(self.from_udp) {
                        self.last_mouse_sent = Some(now);
                        return Some(msg);
                    }
                } else if let Some(d) = due {
                    next_deadline = Some(next_deadline.map_or(d, |cur| cur.min(d)));
                }
            }

            if has_axes {
                let due = self.last_axes_sent.map(|t| t + min_interval);
                if closed || due.is_none_or(|d| now >= d) {
                    self.motion.drain_pending_axes_into(self.from_udp, &mut self.axes_burst);
                    if let Some(msg) = self.axes_burst.pop_front() {
                        self.last_axes_sent = Some(now);
                        return Some(msg);
                    }
                } else if let Some(d) = due {
                    next_deadline = Some(next_deadline.map_or(d, |cur| cur.min(d)));
                }
            }

            if closed {
                return Self::try_recv_fields(
                    &mut self.discrete_rx,
                    &mut self.axes_burst,
                    &self.motion,
                    self.from_udp,
                );
            }

            if let Some(deadline) = next_deadline {
                tokio::select! {
                    biased;
                    _ = &mut notified => {}
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {}
                }
            } else {
                notified.await;
            }
        }
    }
}

fn coalescing_lane(from_udp: bool) -> (Arc<InputLaneSender>, InputLaneReceiver) {
    let (discrete_tx, discrete_rx) = mpsc::unbounded_channel();
    let motion = Arc::new(MotionMailbox::new());
    let notify = Arc::new(Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    let sender = Arc::new(InputLaneSender {
        discrete_tx,
        motion: Some(motion.clone()),
        from_udp,
        notify: Some(notify.clone()),
        closed: closed.clone(),
    });
    let receiver = InputLaneReceiver {
        discrete_rx,
        motion,
        from_udp,
        notify,
        closed,
        last_mouse_sent: None,
        last_axes_sent: None,
        axes_burst: VecDeque::new(),
    };
    (sender, receiver)
}

#[derive(Clone)]
pub struct InputSender {
    dc_tx: Arc<ArcSwapOption<InputLaneSender>>,
    ws_tx: Arc<ArcSwapOption<InputLaneSender>>,
    dc_open: Arc<AtomicBool>,
    duplicate_motion_to_ws: Arc<AtomicBool>,
    id_cmd: Arc<AtomicU64>,
    rtt_counter: Arc<AtomicU32>,
    rtt_probes: Arc<StdMutex<RttProbeTable>>,
    boot_instant: Instant,
    last_input_ms: Arc<AtomicU64>,
    last_cursor_x_bits: Arc<AtomicU64>,
    last_cursor_y_bits: Arc<AtomicU64>,
}

impl Default for InputSender {
    fn default() -> Self {
        Self::new()
    }
}

impl InputSender {
    pub fn new() -> Self {
        Self {
            dc_tx: Arc::new(ArcSwapOption::empty()),
            ws_tx: Arc::new(ArcSwapOption::empty()),
            dc_open: Arc::new(AtomicBool::new(false)),
            duplicate_motion_to_ws: Arc::new(AtomicBool::new(read_duplicate_motion_ws_env())),
            id_cmd: Arc::new(AtomicU64::new(0)),
            rtt_counter: Arc::new(AtomicU32::new(0)),
            rtt_probes: Arc::new(StdMutex::new(RttProbeTable::new())),
            boot_instant: Instant::now(),
            last_input_ms: Arc::new(AtomicU64::new(0)),
            last_cursor_x_bits: Arc::new(AtomicU64::new(0.5f64.to_bits())),
            last_cursor_y_bits: Arc::new(AtomicU64::new(0.5f64.to_bits())),
        }
    }

    pub fn set_duplicate_motion_to_ws(&self, enabled: bool) {
        self.duplicate_motion_to_ws.store(enabled, Ordering::Relaxed);
    }

    pub fn duplicate_motion_to_ws(&self) -> bool {
        self.duplicate_motion_to_ws.load(Ordering::Relaxed)
    }

    pub fn record_ping_tag(&self) -> u64 {
        let now_inst = Instant::now();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        let tag = now_ms ^ 1u64;
        self.rtt_probes.lock().unwrap().record(tag, now_inst);
        tag
    }

    pub fn recently_active(&self, within: Duration) -> bool {
        let last = self.last_input_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = self.boot_instant.elapsed().as_millis() as u64;
        now.saturating_sub(last) <= within.as_millis() as u64
    }

    pub fn idle_duration(&self) -> Duration {
        let now = self.boot_instant.elapsed().as_millis() as u64;
        let last = self.last_input_ms.load(Ordering::Relaxed);
        Duration::from_millis(now.saturating_sub(last))
    }

    pub fn attach_ws(&self, tx: mpsc::UnboundedSender<String>) {
        if let Some(old) = self.ws_tx.swap(Some(InputLaneSender::direct_ws(tx))) {
            old.close();
        }
    }

    pub fn attach_ws_lane(&self) -> InputLaneReceiver {
        let (tx, rx) = coalescing_lane(false);
        if let Some(old) = self.ws_tx.swap(Some(tx)) {
            old.close();
        }
        rx
    }

    pub fn close_ws(&self) {
        if let Some(old) = self.ws_tx.swap(None) {
            old.close();
        }
    }

    pub fn attach_dc_lane(&self) -> InputLaneReceiver {
        let (tx, rx) = coalescing_lane(true);
        if let Some(old) = self.dc_tx.swap(Some(tx)) {
            old.close();
        }
        rx
    }

    pub fn close_dc(&self) {
        if let Some(old) = self.dc_tx.swap(None) {
            old.close();
        }
    }

    pub fn set_dc_open(&self, open: bool) {
        self.dc_open.store(open, Ordering::Release);
        if !open {
            let guard = self.dc_tx.load();
            if let Some(dc) = guard.as_deref() {
                dc.clear_motion();
            }
        }
    }

    pub fn is_dc_open(&self) -> bool {
        self.dc_open.load(Ordering::Acquire)
    }

    fn resolve_rtt_ms(&self, echoed_time: f64) -> f64 {
        let now_inst = Instant::now();
        let tag = echoed_time.round() as u64;
        if let Some(precise_ms) = self.rtt_probes.lock().unwrap().match_tag(tag, now_inst) {
            return precise_ms;
        }
        let now_wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        (now_wall - echoed_time).max(0.0)
    }

    fn send_ws_discrete(&self, msg: String) {
        let guard = self.ws_tx.load();
        if let Some(ws) = guard.as_deref() {
            ws.send_discrete(msg);
        }
    }

    fn send_dc_discrete(&self, msg: String) {
        if !self.dc_open.load(Ordering::Acquire) {
            return;
        }
        let guard = self.dc_tx.load();
        if let Some(dc) = guard.as_deref() {
            dc.send_discrete(msg);
        }
    }

    fn dispatch_fast_op(&self, op: FastDeviceOp, time_tag: Option<u64>) {
        let id = self.id_cmd.fetch_add(1, Ordering::Relaxed);
        let dc_active = self.dc_open.load(Ordering::Acquire);

        if op.is_continuous_motion() {
            if dc_active {
                let dc_guard = self.dc_tx.load();
                if let Some(dc) = dc_guard.as_deref() {
                    dc.push_motion(op, id, time_tag);
                }
                if self.duplicate_motion_to_ws.load(Ordering::Relaxed) {
                    let ws_guard = self.ws_tx.load();
                    if let Some(ws) = ws_guard.as_deref() {
                        ws.push_motion(op, id, time_tag);
                    }
                }
            } else {
                let ws_guard = self.ws_tx.load();
                if let Some(ws) = ws_guard.as_deref() {
                    ws.push_motion(op, id, time_tag);
                }
            }
        } else {
            // Discrete event: always send over reliable WebSocket and mandatorily mirror onto
            // ClientDataChannel's separate high-priority lane when dc_open is true.
            let flush_mouse = op.requires_mouse_move_flush();
            let (ws_str, dc_str) = op.encode_pair(id, time_tag, dc_active);

            let ws_guard = self.ws_tx.load();
            if let Some(ws) = ws_guard.as_deref() {
                if flush_mouse {
                    ws.flush_mouse_moves_and_send_discrete(ws_str);
                } else {
                    ws.send_discrete(ws_str);
                }
            }

            if let Some(dc_msg) = dc_str {
                let dc_guard = self.dc_tx.load();
                if let Some(dc) = dc_guard.as_deref() {
                    if flush_mouse {
                        dc.flush_mouse_moves_and_send_discrete(dc_msg);
                    } else {
                        dc.send_discrete(dc_msg);
                    }
                }
            }
        }
    }

    // WHY: do not update last_input_ms so synthetic keepalives never mask real user idle time.
    pub fn send_synthetic_op(&self, op: FastDeviceOp) {
        self.dispatch_fast_op(op, None);
    }

    pub fn last_cursor_pos(&self) -> (f64, f64) {
        (
            f64::from_bits(self.last_cursor_x_bits.load(Ordering::Relaxed)),
            f64::from_bits(self.last_cursor_y_bits.load(Ordering::Relaxed)),
        )
    }

    pub fn last_input_stamp(&self) -> u64 {
        self.last_input_ms.load(Ordering::Relaxed)
    }

    fn next_rtt_time_tag(&self) -> Option<u64> {
        let n = self.rtt_counter.fetch_add(1, Ordering::Relaxed);
        if n % 30 == 29 {
            let now_inst = Instant::now();
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1);
            let unique_ms = now_ms.saturating_add((n as u64) & 3);
            self.rtt_probes.lock().unwrap().record(unique_ms, now_inst);
            Some(unique_ms)
        } else {
            None
        }
    }

    // WHY: bypasses serde_json::Value DOM allocation on 1000 Hz mouse/key/gamepad hot paths.
    pub fn send_fast(&self, op: FastDeviceOp) {
        self.last_input_ms
            .store(self.boot_instant.elapsed().as_millis().max(1) as u64, Ordering::Relaxed);
        if let FastDeviceOp::MouseMove { x, y, .. } = op {
            self.last_cursor_x_bits.store(x.to_bits(), Ordering::Relaxed);
            self.last_cursor_y_bits.store(y.to_bits(), Ordering::Relaxed);
        }
        let time_tag = self.next_rtt_time_tag();
        self.dispatch_fast_op(op, time_tag);
    }

    pub fn send_event(&self, mut event: OutboundEvent) {
        if event.external_device {
            self.last_input_ms
                .store(self.boot_instant.elapsed().as_millis().max(1) as u64, Ordering::Relaxed);
            if let Some(FastDeviceOp::MouseMove { x, y, .. }) = event.fast {
                self.last_cursor_x_bits.store(x.to_bits(), Ordering::Relaxed);
                self.last_cursor_y_bits.store(y.to_bits(), Ordering::Relaxed);
            }
            let time_tag = self
                .next_rtt_time_tag()
                .or_else(|| event.value.get("time").and_then(|v| v.as_u64()));

            if let Some(fast) = event.fast {
                self.dispatch_fast_op(fast, time_tag);
            } else {
                let id = self.id_cmd.fetch_add(1, Ordering::Relaxed);
                let dc_active = self.dc_open.load(Ordering::Acquire);
                if let Some(t) = time_tag {
                    event.value["time"] = json!(t);
                }
                let (ws_val, dc_val) = envelope(&event, id);
                if let Ok(s) = serde_json::to_string(&ws_val) {
                    self.send_ws_discrete(s);
                }
                if dc_active {
                    if let Ok(s) = serde_json::to_string(&dc_val) {
                        self.send_dc_discrete(s);
                    }
                }
            }
        } else if let Ok(s) = serde_json::to_string(&event.value) {
            self.send_ws_discrete(s);
        }
    }

    pub fn send_plain(&self, value: Value) {
        if let Ok(s) = serde_json::to_string(&value) {
            self.send_ws_discrete(s);
        }
    }
}

pub struct SessionInner {
    config: StreamConfig,
    rest: GatewayRest,
    peer_id: String,
    input: InputSender,
    stats: Arc<SharedStats>,
    cursor: Arc<StdMutex<CursorShared>>,
    pub cursor_visible: Arc<AtomicBool>,
    pub cursor_generation: Arc<AtomicU64>,
    cursor_notify: CursorNotifySlot,
    controller_ids: Arc<StdMutex<HashMap<String, u64>>>,
    slot: Arc<FrameSlot>,
    frames_received: AtomicU64,
    audio_out: StdMutex<Option<AudioOutput>>,
    audio_last_stats: StdMutex<AudioOutputStats>,
    audio_reopen_in_flight: AtomicBool,
    audio_opus_pt: AtomicU8,
    audio_red_pt: AtomicU8,
    audio_output_device: StdMutex<Option<String>>,
    audio_input_device: StdMutex<Option<String>>,
    mic: StdMutex<Option<MicCapture>>,
    mic_track: StdMutex<Option<Arc<TrackLocalStaticSample>>>,
    mic_stop_tx: StdMutex<Option<watch::Sender<bool>>>,
    mic_enabled: AtomicBool,
    started_webrtc: AtomicBool,
    ice_connected: AtomicBool,
    auto_prevent_inactivity: AtomicBool,
    target_bitrate_mbps: AtomicU32,
    mic_muted: Arc<AtomicBool>,
    gateway_codec: StdMutex<String>,
    elected: VideoCodec,
    allow_av1: bool,
    allow_hevc: bool,
    pc: StdMutex<Option<Arc<dyn PeerConnection>>>,
    runtime: Arc<dyn Runtime>,
    disconnect_tx: watch::Sender<bool>,
    log: LogFn,
}

impl SessionInner {
    fn log(&self, msg: String) {
        (self.log)(msg);
    }

    fn disconnected(&self) -> bool {
        *self.disconnect_tx.borrow()
    }
}

struct PcHandler {
    inner: Arc<SessionInner>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PcHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(init) = event.candidate.to_json() {
            if let Ok(val) = serde_json::to_value(&init) {
                let rest = self.inner.rest.clone();
                let peer_id = self.inner.peer_id.clone();
                let session_id = self.inner.config.session_id.clone();
                self.inner.runtime.spawn(Box::pin(async move {
                    rest.add_ice_candidate(&peer_id, &session_id, &val).await;
                }));
            }
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let label = format!("{state:?}");
        self.inner.stats.update(|s| s.pc_state = label.clone());
        self.inner.log(format!("[webrtc] connection state {label}"));
        match state {
            RTCPeerConnectionState::Connected => {
                self.inner.ice_connected.store(true, Ordering::Release);
                self.inner.input.send_plain(json!({"type": "settings", "action": "ready"}));
                self.inner.input.send_plain(json!({"type": "stream", "action": "page", "is_visible": true}));
            }
            RTCPeerConnectionState::Failed => {
                self.inner.stats.update(|s| {
                    if s.setup_error.is_none() {
                        s.setup_error = Some("WebRTC connection failed (ICE)".to_string());
                    }
                });
                self.inner.log("[webrtc] connection failed".into());
            }
            RTCPeerConnectionState::Disconnected => {
                self.inner.log("[webrtc] connection degraded".into());
            }
            _ => {}
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let inner = self.inner.clone();
        self.inner.runtime.spawn(Box::pin(async move {
            run_track_loop(track, inner).await;
        }));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedBlock<'a> {
    pub payload_type: u8,
    pub ts_offset: u32,
    pub data: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRed<'a> {
    pub redundant: Vec<RedBlock<'a>>,
    pub primary_pt: u8,
    pub primary: &'a [u8],
}

pub fn parse_rfc2198_red(payload: &[u8]) -> Option<ParsedRed<'_>> {
    let mut headers: [(u8, u32, usize); 4] = [(0, 0, 0); 4];
    let mut hdr_len = 0usize;
    let mut overflow: Vec<(u8, u32, usize)> = Vec::new();
    let (primary_pt, pos) = parse_rfc2198_headers(payload, &mut headers, &mut hdr_len, &mut overflow)?;
    let hdr_slice: &[(u8, u32, usize)] = if overflow.is_empty() { &headers[..hdr_len] } else { &overflow };
    let mut pos = pos;
    let mut redundant = Vec::with_capacity(hdr_slice.len());
    for &(pt, ts_offset, len) in hdr_slice {
        let end = pos.checked_add(len)?;
        if end > payload.len() {
            return None;
        }
        redundant.push(RedBlock {
            payload_type: pt,
            ts_offset,
            data: &payload[pos..end],
        });
        pos = end;
    }

    Some(ParsedRed {
        redundant,
        primary_pt,
        primary: &payload[pos..],
    })
}

fn parse_rfc2198_headers(
    payload: &[u8],
    stack: &mut [(u8, u32, usize); 4],
    stack_len: &mut usize,
    overflow: &mut Vec<(u8, u32, usize)>,
) -> Option<(u8, usize)> {
    if payload.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    *stack_len = 0;
    overflow.clear();
    loop {
        if pos >= payload.len() {
            return None;
        }
        let b0 = payload[pos];
        let has_more = (b0 & 0x80) != 0;
        let pt = b0 & 0x7F;
        if !has_more {
            return Some((pt, pos + 1));
        }
        if pos + 4 > payload.len() {
            return None;
        }
        let b1 = payload[pos + 1];
        let b2 = payload[pos + 2];
        let b3 = payload[pos + 3];
        let ts_offset = ((b1 as u32) << 6) | ((b2 as u32) >> 2);
        let block_len = (((b2 & 0x03) as usize) << 8) | (b3 as usize);
        if overflow.is_empty() && *stack_len < stack.len() {
            stack[*stack_len] = (pt, ts_offset, block_len);
            *stack_len += 1;
        } else {
            if overflow.is_empty() {
                overflow.extend_from_slice(&stack[..*stack_len]);
            }
            overflow.push((pt, ts_offset, block_len));
        }
        pos += 4;
    }
}

fn parse_rfc2198_red_fast<'a>(
    payload: &'a [u8],
    red_blocks: &mut [RedBlock<'a>; 4],
    red_count: &mut usize,
    hdr_overflow: &mut Vec<(u8, u32, usize)>,
) -> Option<(u8, &'a [u8])> {
    let mut hdr_stack: [(u8, u32, usize); 4] = [(0, 0, 0); 4];
    let mut hdr_len = 0usize;
    let (primary_pt, mut pos) = parse_rfc2198_headers(payload, &mut hdr_stack, &mut hdr_len, hdr_overflow)?;
    let hdrs: &[(u8, u32, usize)] = if hdr_overflow.is_empty() {
        &hdr_stack[..hdr_len]
    } else {
        hdr_overflow
    };
    *red_count = 0;
    for &(pt, ts_offset, len) in hdrs {
        let end = pos.checked_add(len)?;
        if end > payload.len() {
            return None;
        }
        if *red_count < red_blocks.len() {
            red_blocks[*red_count] = RedBlock {
                payload_type: pt,
                ts_offset,
                data: &payload[pos..end],
            };
            *red_count += 1;
        }
        pos = end;
    }
    Some((primary_pt, &payload[pos..]))
}

pub fn parse_audio_answer_pts(sdp: &str) -> (u8, u8) {
    let mut in_audio = false;
    let mut m_pts: Vec<u8> = Vec::new();
    let mut opus_pt = 0u8;
    let mut red_pt = 0u8;
    for raw in sdp.lines() {
        let line = raw.trim();
        if line.starts_with("m=") {
            if in_audio {
                break;
            }
            if line.starts_with("m=audio") {
                in_audio = true;
                for tok in line.split_whitespace().skip(3) {
                    if let Ok(pt) = tok.parse::<u8>() {
                        m_pts.push(pt);
                    }
                }
            }
            continue;
        }
        if !in_audio {
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            let mut parts = rest.splitn(2, ' ');
            let Ok(pt) = parts.next().unwrap_or("").trim().parse::<u8>() else { continue };
            if !m_pts.is_empty() && !m_pts.contains(&pt) {
                continue;
            }
            let codec = parts
                .next()
                .unwrap_or("")
                .split('/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if codec == "opus" && opus_pt == 0 {
                opus_pt = pt;
            } else if codec == "red" && red_pt == 0 {
                red_pt = pt;
            }
        }
    }
    (opus_pt, red_pt)
}

async fn run_track_loop(track: Arc<dyn TrackRemote>, inner: Arc<SessionInner>) {
    let kind_debug = format!("{:?}", track.kind().await);
    let is_video = kind_debug.contains("Video");
    let ssrcs = track.ssrcs().await;
    let codec_mime = match ssrcs.first() {
        Some(ssrc) => track.codec(*ssrc).await.map(|c| c.mime_type.clone()).unwrap_or_default(),
        None => String::new(),
    };
    let mime_lower = codec_mime.to_ascii_lowercase();
    inner.log(format!("[track] kind={kind_debug} codec={codec_mime}"));
    if is_video {
        inner.stats.update(|s| s.codec = codec_mime.clone());
        run_video_loop(track, inner, &mime_lower).await;
    } else {
        run_audio_loop(track, inner, &mime_lower).await;
    }
}

const PLI_MIN_GAP: Duration = Duration::from_millis(150);

#[derive(Default)]
struct LossRecovery {
    since: Option<Instant>,
    count: u32,
    total: Duration,
    max: Duration,
}

impl LossRecovery {
    fn on_loss(&mut self, now: Instant) {
        self.since.get_or_insert(now);
    }

    fn on_keyframe(&mut self, now: Instant) {
        if let Some(since) = self.since.take() {
            let took = now.duration_since(since);
            self.count += 1;
            self.total += took;
            self.max = self.max.max(took);
        }
    }

    fn avg_ms(&self) -> u128 {
        self.total.as_millis() / u128::from(self.count.max(1))
    }
}

struct KeyframeRequester {
    ssrc: u32,
    last: Option<Instant>,
    sent: u64,
    fir_seq: u8,
}

impl KeyframeRequester {
    fn new(ssrc: u32) -> Self {
        Self { ssrc, last: None, sent: 0, fir_seq: 0 }
    }

    async fn request(&mut self, track: &Arc<dyn TrackRemote>, inner: &Arc<SessionInner>, reason: &str) {
        if self.ssrc == 0 {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last {
            if now.duration_since(last) < PLI_MIN_GAP {
                return;
            }
        }
        self.last = Some(now);
        self.sent += 1;
        let seq = self.fir_seq;
        self.fir_seq = self.fir_seq.wrapping_add(1);
        let pli: Box<dyn rtc::rtcp::Packet> = Box::new(PictureLossIndication {
            sender_ssrc: 0,
            media_ssrc: self.ssrc,
        });
        let fir: Box<dyn rtc::rtcp::Packet> = Box::new(FullIntraRequest {
            sender_ssrc: 0,
            media_ssrc: 0,
            fir: vec![FirEntry { ssrc: self.ssrc, sequence_number: seq }],
        });
        match track.write_rtcp(vec![pli, fir]).await {
            Ok(()) => {
                if self.sent == 1 || self.sent.is_multiple_of(20) {
                    inner.log(format!("[vt] keyframe request #{} ({reason}) ssrc={}", self.sent, self.ssrc));
                }
            }
            Err(e) => inner.log(format!("[vt] keyframe request failed ({reason}): {e}")),
        }
    }
}

#[derive(Default)]
struct ReceivedFrameCounter {
    last_ts: Option<u32>,
    last_ts_completed: bool,
}

impl ReceivedFrameCounter {
    fn on_packet(&mut self, timestamp: u32, marker: bool) -> u64 {
        let mut completed = 0u64;
        match self.last_ts {
            Some(prev) if prev == timestamp => {
                if marker && !self.last_ts_completed {
                    self.last_ts_completed = true;
                    completed += 1;
                }
            }
            Some(prev) => {
                // WHY: ignore out-of-order/duplicate packets from older RTP timestamps so late RTX never double-counts frames.
                if (timestamp.wrapping_sub(prev) as i32) <= 0 {
                    return 0;
                }
                if !self.last_ts_completed {
                    completed += 1;
                }
                self.last_ts = Some(timestamp);
                self.last_ts_completed = marker;
                if marker {
                    completed += 1;
                }
            }
            None => {
                self.last_ts = Some(timestamp);
                self.last_ts_completed = marker;
                if marker {
                    completed += 1;
                }
            }
        }
        completed
    }
}

struct PtsUnwrapper {
    last_raw: Option<u32>,
    epoch_offset: i64,
}

impl PtsUnwrapper {
    fn new() -> Self {
        Self { last_raw: None, epoch_offset: 0 }
    }

    fn unwrap(&mut self, ts: u32) -> i64 {
        if let Some(prev) = self.last_raw {
            let delta = ts.wrapping_sub(prev) as i32;
            if delta < 0 && prev > 0xC000_0000 && ts < 0x4000_0000 {
                self.epoch_offset += 1i64 << 32;
            }
        }
        self.last_raw = Some(ts);
        self.epoch_offset + ts as i64
    }
}

const MAX_DECODE_QUEUE: usize = 4;

enum DecodeParams {
    H264 { sps: Vec<u8>, pps: Vec<u8> },
    Hevc { vps: Vec<u8>, sps: Vec<u8>, pps: Vec<u8> },
    Av1 { seq_hdr: Vec<u8> },
}

enum DecodeWork {
    Frame {
        data: Vec<u8>,
        pts: i64,
        is_keyframe: bool,
        params_gen: u64,
        params: Option<DecodeParams>,
    },
    ForceReset,
    Shutdown,
}

struct DecodeQueueState {
    items: VecDeque<DecodeWork>,
    closed: bool,
    need_keyframe: bool,
    has_decoder_or_params: bool,
}

struct DecodeQueue {
    state: StdMutex<DecodeQueueState>,
    ready: Condvar,
    decoder_ready: AtomicBool,
    cached_params_gen: AtomicU64,
}

impl DecodeQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(DecodeQueueState {
                items: VecDeque::with_capacity(MAX_DECODE_QUEUE + 1),
                closed: false,
                need_keyframe: true,
                has_decoder_or_params: false,
            }),
            ready: Condvar::new(),
            decoder_ready: AtomicBool::new(false),
            cached_params_gen: AtomicU64::new(0),
        })
    }

    fn push_frame(
        &self,
        frame: DecodeWork,
        is_keyframe: bool,
        has_params: bool,
        kf_tx: &mpsc::Sender<&'static str>,
    ) {
        let mut guard = self.state.lock().unwrap();
        if guard.closed {
            return;
        }
        if has_params {
            guard.has_decoder_or_params = true;
        }
        if is_keyframe {
            guard.items.clear();
            guard.items.push_back(frame);
            // WHY: clear need_keyframe under the lock so P-frames immediately following this IDR are never dropped or locked out.
            if guard.has_decoder_or_params || self.decoder_ready.load(Ordering::Acquire) {
                guard.need_keyframe = false;
            }
            drop(guard);
            self.ready.notify_one();
            return;
        }
        if guard.need_keyframe {
            drop(guard);
            let _ = kf_tx.try_send("waiting for keyframe");
            return;
        }
        if guard.items.len() >= MAX_DECODE_QUEUE {
            guard.items.clear();
            guard.need_keyframe = true;
            drop(guard);
            let _ = kf_tx.try_send("decode queue overflow");
            return;
        }
        guard.items.push_back(frame);
        drop(guard);
        self.ready.notify_one();
    }

    fn clear_to_keyframe(&self, reset_decoder_ready: bool) -> bool {
        let mut guard = self.state.lock().unwrap();
        // WHY: an IDR can land while the worker tears down the old session; dropping it would cost another PLI round trip.
        let keyframe_at = guard
            .items
            .iter()
            .position(|w| matches!(w, DecodeWork::Frame { is_keyframe: true, .. }));
        match keyframe_at {
            Some(at) => drop(guard.items.drain(..at)),
            None => guard.items.clear(),
        }
        guard.need_keyframe = keyframe_at.is_none();
        if reset_decoder_ready {
            self.decoder_ready.store(false, Ordering::Release);
        }
        keyframe_at.is_some()
    }

    fn mark_decoder_ready(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.has_decoder_or_params = true;
        guard.need_keyframe = false;
        self.decoder_ready.store(true, Ordering::Release);
    }

    fn push_reset(&self) {
        let mut guard = self.state.lock().unwrap();
        if guard.closed {
            return;
        }
        // WHY: push_front without clearing avoids dropping mid-GOP P-frames when focus reset is skipped on a healthy decoder.
        guard.items.push_front(DecodeWork::ForceReset);
        drop(guard);
        self.ready.notify_one();
    }

    fn shutdown(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.closed = true;
        guard.items.clear();
        guard.items.push_back(DecodeWork::Shutdown);
        drop(guard);
        self.ready.notify_all();
    }

    fn pop(&self) -> DecodeWork {
        let mut guard = self.state.lock().unwrap();
        loop {
            if let Some(item) = guard.items.pop_front() {
                return item;
            }
            if guard.closed {
                return DecodeWork::Shutdown;
            }
            guard = self.ready.wait(guard).unwrap();
        }
    }
}

fn run_vt_decode_worker(
    queue: Arc<DecodeQueue>,
    inner: Arc<SessionInner>,
    mime: String,
    kf_tx: mpsc::Sender<&'static str>,
) -> u32 {
    quasar_media::promote_current_thread_interactive();

    let mut decoder: Option<VtDecoder> = None;
    let mut active_params_gen: u64 = 0;
    let mut cached_params: Option<DecodeParams> = None;
    let mut last_decoded_seen: u64 = 0;
    let mut last_decode_progress = Instant::now();
    let mut resets: u32 = 0;

    loop {
        match queue.pop() {
            DecodeWork::Shutdown => break,
            DecodeWork::ForceReset => {
                let decoded_now = inner.slot.decoded.load(Ordering::Relaxed);
                if decoded_now > last_decoded_seen {
                    last_decoded_seen = decoded_now;
                    last_decode_progress = Instant::now();
                }
                if decoder.is_some()
                    && !inner.slot.fatal_error.load(Ordering::Acquire)
                    && last_decode_progress.elapsed() < Duration::from_millis(500)
                {
                    inner.log("[vt] focus reset skipped (decoder healthy)".to_string());
                } else {
                    decoder = None;
                    inner.slot.fatal_error.store(false, Ordering::Release);
                    inner.slot.consecutive_errors.store(0, Ordering::Relaxed);
                    if !queue.clear_to_keyframe(true) {
                        let _ = kf_tx.try_send("focus reset");
                    }
                }
            }
            DecodeWork::Frame {
                data,
                pts,
                is_keyframe,
                params_gen,
                params,
            } => {
                let decoded_now = inner.slot.decoded.load(Ordering::Relaxed);
                if decoded_now > last_decoded_seen {
                    last_decoded_seen = decoded_now;
                    last_decode_progress = Instant::now();
                }
                if let Some(p) = params {
                    cached_params = Some(p);
                    queue.cached_params_gen.store(params_gen, Ordering::Release);
                }
                let async_fatal = inner.slot.fatal_error.swap(false, Ordering::AcqRel)
                    || inner.slot.consecutive_errors.load(Ordering::Relaxed) >= 15;
                if async_fatal && decoder.is_some() {
                    resets += 1;
                    inner.log("[vt] resetting decoder after fatal/consecutive callback errors".to_string());
                    decoder = None;
                    inner.slot.consecutive_errors.store(0, Ordering::Relaxed);
                    if !is_keyframe {
                        if !queue.clear_to_keyframe(true) {
                            let _ = kf_tx.try_send("vt callback recovery");
                        }
                        continue;
                    }
                    queue.decoder_ready.store(false, Ordering::Release);
                }
                if is_keyframe && decoder.is_some() && params_gen != active_params_gen {
                    decoder = None;
                    queue.decoder_ready.store(false, Ordering::Release);
                }
                if decoder.is_none() {
                    if !is_keyframe {
                        if !queue.clear_to_keyframe(true) {
                            let _ = kf_tx.try_send("waiting for keyframe");
                        }
                        continue;
                    }
                    let Some(p) = cached_params.as_ref() else {
                        if !queue.clear_to_keyframe(true) {
                            let _ = kf_tx.try_send("missing parameter sets");
                        }
                        continue;
                    };
                    let created = match p {
                        DecodeParams::H264 { sps, pps } => VtDecoder::new_h264(sps, pps, inner.slot.clone()),
                        DecodeParams::Hevc { vps, sps, pps } => VtDecoder::new_hevc(vps, sps, pps, inner.slot.clone()),
                        DecodeParams::Av1 { seq_hdr } => VtDecoder::new_av1(seq_hdr, inner.slot.clone()),
                    };
                    match created {
                        Ok(d) => {
                            let (w, h) = d.dimensions();
                            let (cw, ch) = d.coded_dimensions();
                            let tag = match p {
                                DecodeParams::H264 { .. } => "h264",
                                DecodeParams::Hevc { .. } => "hevc",
                                DecodeParams::Av1 { .. } => "av1",
                            };
                            if (cw, ch) != (w, h) && cw > 0 && ch > 0 {
                                inner.log(format!("[vt] {tag} session created {w}x{h} (coded {cw}x{ch})"));
                            } else {
                                inner.log(format!("[vt] {tag} session created {w}x{h}"));
                            }
                            for (prop, status) in d.property_statuses().warnings() {
                                inner.log(format!("[vt] {tag} property {prop} failed ({status})"));
                            }
                            inner.stats.update(|s| {
                                s.width = w;
                                s.height = h;
                                s.codec = mime.clone();
                            });
                            active_params_gen = params_gen;
                            decoder = Some(d);
                            inner.slot.consecutive_errors.store(0, Ordering::Relaxed);
                            queue.mark_decoder_ready();
                        }
                        Err(e) => {
                            inner.log(format!("[vt] session create failed: {e}"));
                            if !queue.clear_to_keyframe(true) {
                                let _ = kf_tx.try_send("session create failed");
                            }
                            continue;
                        }
                    }
                }
                if let Some(d) = decoder.as_mut() {
                    if let Err(e) = d.decode_with_pts(&data, pts) {
                        let fatal = e.is_session_fatal();
                        inner.log(format!("[vt] decode error: {e} (fatal={fatal})"));
                        let mut keyframe_queued = false;
                        if fatal {
                            decoder = None;
                            keyframe_queued = queue.clear_to_keyframe(true);
                        } else if is_keyframe {
                            keyframe_queued = queue.clear_to_keyframe(false);
                        }
                        if !keyframe_queued {
                            let _ = kf_tx.try_send("decode error");
                        }
                    }
                }
            }
        }
    }
    drop(decoder);
    resets
}

async fn run_video_loop(track: Arc<dyn TrackRemote>, inner: Arc<SessionInner>, mime: &str) {
    quasar_media::promote_current_thread_interactive();

    enum Assembler {
        H264(H264Assembler),
        Hevc(HevcAssembler),
        Av1(Av1Assembler),
    }

    let mut assembler = if mime.contains("265") || mime.contains("hevc") {
        Assembler::Hevc(HevcAssembler::new())
    } else if mime.contains("av1") {
        Assembler::Av1(Av1Assembler::new())
    } else {
        Assembler::H264(H264Assembler::new())
    };

    let video_ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
    let (kf_tx, mut kf_rx) = mpsc::channel::<&'static str>(8);
    {
        let track_rtcp = track.clone();
        let inner_rtcp = inner.clone();
        tokio::spawn(async move {
            let mut requester = KeyframeRequester::new(video_ssrc);
            while let Some(reason) = kf_rx.recv().await {
                if inner_rtcp.disconnected() {
                    break;
                }
                requester.request(&track_rtcp, &inner_rtcp, reason).await;
            }
        });
    }

    let decode_queue = DecodeQueue::new();
    let decode_thread = {
        let q = decode_queue.clone();
        let inner_vt = inner.clone();
        let mime_owned = mime.to_string();
        let kf_vt = kf_tx.clone();
        std::thread::Builder::new()
            .name("vt-decode".into())
            .spawn(move || run_vt_decode_worker(q, inner_vt, mime_owned, kf_vt))
            .ok()
    };

    let mut pts_unwrapper = PtsUnwrapper::new();
    let mut rx_frame_counter = ReceivedFrameCounter::default();
    let mut last_errors_seen: u64 = 0;
    let mut last_loss_seen: u64 = 0;
    let mut recovery = LossRecovery::default();
    let mut pkt_count: u64 = 0;

    loop {
        if inner.disconnected() {
            break;
        }
        let stall_deadline = match &assembler {
            Assembler::H264(a) => a.stall_deadline(),
            Assembler::Hevc(a) => a.stall_deadline(),
            Assembler::Av1(a) => a.stall_deadline(),
        };
        let packet_event = if let Some(deadline) = stall_deadline {
            tokio::select! {
                biased;
                event = track.poll() => match event {
                    Some(ev) => Some(ev),
                    None => break,
                },
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => None,
            }
        } else {
            match track.poll().await {
                Some(ev) => Some(ev),
                None => break,
            }
        };
        if inner.disconnected() {
            break;
        }

        let rtp_pkt = match packet_event {
            Some(TrackRemoteEvent::OnRtpPacket(p)) => {
                pkt_count += 1;
                let completed = rx_frame_counter.on_packet(p.header.timestamp, p.header.marker);
                if completed > 0 {
                    inner.frames_received.fetch_add(completed, Ordering::Relaxed);
                }
                Some(p)
            }
            Some(TrackRemoteEvent::OnEnded | TrackRemoteEvent::OnEnding) => break,
            Some(_) => continue,
            None => None,
        };

        if inner.slot.force_reset.swap(false, Ordering::Relaxed) {
            last_errors_seen = inner.slot.decode_errors.load(Ordering::Relaxed);
            decode_queue.push_reset();
        }

        let errs = inner.slot.decode_errors.load(Ordering::Relaxed);
        if decode_queue.decoder_ready.load(Ordering::Acquire) && errs > last_errors_seen {
            let _ = kf_tx.try_send("decode errors");
        }
        last_errors_seen = errs;

        let packet_parts = rtp_pkt.as_ref().map(|pkt| {
            let header = RtpHeader {
                payload_type: pkt.header.payload_type,
                sequence: pkt.header.sequence_number,
                timestamp: pkt.header.timestamp,
                marker: pkt.header.marker,
                payload_offset: 0,
            };
            (header, pkt.payload.as_ref())
        });

        match &mut assembler {
            Assembler::H264(a) => {
                let first = match packet_parts {
                    Some((header, payload)) => a.push(&header, payload),
                    None => a.flush_stalled(Instant::now()),
                };
                if a.loss_drops > last_loss_seen {
                    last_loss_seen = a.loss_drops;
                    recovery.on_loss(Instant::now());
                    let _ = kf_tx.try_send("rtp sequence gap");
                }
                let mut next_au = first;
                while let Some(au) = next_au {
                    let want_params = a.params_generation != decode_queue.cached_params_gen.load(Ordering::Acquire)
                        || !decode_queue.decoder_ready.load(Ordering::Acquire);
                    let params = if want_params {
                        match (&a.sps, &a.pps) {
                            (Some(sps), Some(pps)) => Some(DecodeParams::H264 {
                                sps: sps.clone(),
                                pps: pps.clone(),
                            }),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let has_params = params.is_some();
                    let pts = pts_unwrapper.unwrap(au.timestamp);
                    let is_key = au.is_keyframe;
                    if is_key {
                        recovery.on_keyframe(Instant::now());
                    }
                    decode_queue.push_frame(
                        DecodeWork::Frame {
                            data: au.data,
                            pts,
                            is_keyframe: is_key,
                            params_gen: a.params_generation,
                            params,
                        },
                        is_key,
                        has_params,
                        &kf_tx,
                    );
                    next_au = a.drain_extra();
                }
            }
            Assembler::Hevc(a) => {
                let first = match packet_parts {
                    Some((header, payload)) => a.push(&header, payload),
                    None => a.flush_stalled(Instant::now()),
                };
                if a.loss_drops > last_loss_seen {
                    last_loss_seen = a.loss_drops;
                    recovery.on_loss(Instant::now());
                    let _ = kf_tx.try_send("rtp sequence gap");
                }
                let mut next_au = first;
                while let Some(au) = next_au {
                    let want_params = a.params_generation != decode_queue.cached_params_gen.load(Ordering::Acquire)
                        || !decode_queue.decoder_ready.load(Ordering::Acquire);
                    let params = if want_params {
                        match (&a.vps, &a.sps, &a.pps) {
                            (Some(vps), Some(sps), Some(pps)) => Some(DecodeParams::Hevc {
                                vps: vps.clone(),
                                sps: sps.clone(),
                                pps: pps.clone(),
                            }),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let has_params = params.is_some();
                    let pts = pts_unwrapper.unwrap(au.timestamp);
                    let is_key = au.is_keyframe;
                    if is_key {
                        recovery.on_keyframe(Instant::now());
                    }
                    decode_queue.push_frame(
                        DecodeWork::Frame {
                            data: au.data,
                            pts,
                            is_keyframe: is_key,
                            params_gen: a.params_generation,
                            params,
                        },
                        is_key,
                        has_params,
                        &kf_tx,
                    );
                    next_au = a.drain_extra();
                }
            }
            Assembler::Av1(a) => {
                let first = match packet_parts {
                    Some((header, payload)) => a.push(&header, payload),
                    None => a.flush_stalled(Instant::now()),
                };
                if a.loss_drops > last_loss_seen {
                    last_loss_seen = a.loss_drops;
                    recovery.on_loss(Instant::now());
                    let _ = kf_tx.try_send("rtp sequence gap");
                }
                let mut next_au = first;
                while let Some(au) = next_au {
                    let want_params = a.params_generation != decode_queue.cached_params_gen.load(Ordering::Acquire)
                        || !decode_queue.decoder_ready.load(Ordering::Acquire);
                    let params = if want_params {
                        a.sequence_header.as_ref().map(|seq_hdr| DecodeParams::Av1 {
                            seq_hdr: seq_hdr.clone(),
                        })
                    } else {
                        None
                    };
                    let has_params = params.is_some();
                    let pts = pts_unwrapper.unwrap(au.timestamp);
                    let is_key = au.is_keyframe;
                    if is_key {
                        recovery.on_keyframe(Instant::now());
                    }
                    decode_queue.push_frame(
                        DecodeWork::Frame {
                            data: au.stream,
                            pts,
                            is_keyframe: is_key,
                            params_gen: a.params_generation,
                            params,
                        },
                        is_key,
                        has_params,
                        &kf_tx,
                    );
                    next_au = a.drain_extra();
                }
            }
        }
    }

    decode_queue.shutdown();
    drop(kf_tx);
    let resets = decode_thread.and_then(|handle| handle.join().ok()).unwrap_or(0);
    let reorder = match &assembler {
        Assembler::H264(a) => a.reorder_stats(),
        Assembler::Hevc(a) => a.reorder_stats(),
        Assembler::Av1(a) => a.reorder_stats(),
    };
    let snap = inner.stats.snapshot();
    let rx_frames = inner.frames_received.load(Ordering::Relaxed);
    let dec_frames = inner.slot.decoded.load(Ordering::Relaxed);
    inner.log(format!(
        "[video-loop] ended after {pkt_count} packets: rx_frames={rx_frames} dec_frames={dec_frames} gaps={} healed={} late={} loss_drops={last_loss_seen} nacks={} rtx={} idr_recoveries={} idr_avg_ms={} idr_max_ms={} decoder_resets={resets}",
        reorder.gaps_opened,
        reorder.gaps_healed,
        reorder.late_packets,
        snap.nacks_sent,
        snap.rtx_received,
        recovery.count,
        recovery.avg_ms(),
        recovery.max.as_millis(),
    ));
}

const AUDIO_REORDER_WINDOW: usize = 8;
const AUDIO_REORDER_STALL_TIMEOUT: Duration = Duration::from_millis(12);
const MAX_RED_RECOVERY_BLOCKS: usize = 3;

#[derive(Clone)]
struct AudioPacketItem {
    seq: u16,
    timestamp: u32,
    payload_type: u8,
    payload: bytes::Bytes,
}

struct AudioOrderedPacket {
    packet: AudioPacketItem,
    seq_gap: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AudioReorderStats {
    gaps_opened: u64,
    gaps_healed: u64,
    late_packets: u64,
}

struct AudioReorderQueue {
    expected_seq: Option<u16>,
    slots: [Option<AudioPacketItem>; AUDIO_REORDER_WINDOW],
    buffered_count: usize,
    gap_opened_at: Option<Instant>,
    ready: VecDeque<AudioOrderedPacket>,
    stats: AudioReorderStats,
}

impl AudioReorderQueue {
    fn new() -> Self {
        Self {
            expected_seq: None,
            slots: std::array::from_fn(|_| None),
            buffered_count: 0,
            gap_opened_at: None,
            ready: VecDeque::with_capacity(AUDIO_REORDER_WINDOW),
            stats: AudioReorderStats::default(),
        }
    }

    #[inline]
    fn stall_deadline(&self) -> Option<Instant> {
        self.gap_opened_at.map(|opened| opened + AUDIO_REORDER_STALL_TIMEOUT)
    }

    fn pop_ready(&mut self) -> Option<AudioOrderedPacket> {
        self.ready.pop_front()
    }

    fn push(&mut self, pkt: AudioPacketItem, now: Instant) {
        let Some(expected) = self.expected_seq else {
            self.expected_seq = Some(pkt.seq.wrapping_add(1));
            self.ready.push_back(AudioOrderedPacket { packet: pkt, seq_gap: 0 });
            return;
        };

        let diff = pkt.seq.wrapping_sub(expected) as i16;
        if diff < 0 {
            self.stats.late_packets += 1;
            return;
        }
        if diff == 0 {
            self.expected_seq = Some(expected.wrapping_add(1));
            self.ready.push_back(AudioOrderedPacket { packet: pkt, seq_gap: 0 });
            if self.buffered_count > 0 {
                self.drain_ready();
                self.stats.gaps_healed += 1;
                self.gap_opened_at = if self.buffered_count > 0 { Some(now) } else { None };
            }
            return;
        }

        let offset = diff as usize;
        if offset < AUDIO_REORDER_WINDOW {
            let idx = (pkt.seq as usize) & (AUDIO_REORDER_WINDOW - 1);
            let already = self.slots[idx].as_ref().is_some_and(|p| p.seq == pkt.seq);
            if !already {
                if self.slots[idx].is_none() {
                    self.buffered_count += 1;
                }
                if self.gap_opened_at.is_none() {
                    self.gap_opened_at = Some(now);
                    self.stats.gaps_opened += 1;
                }
                self.slots[idx] = Some(pkt);
            }
            let timed_out = self
                .gap_opened_at
                .is_some_and(|opened| now.saturating_duration_since(opened) >= AUDIO_REORDER_STALL_TIMEOUT);
            if timed_out || self.buffered_count >= AUDIO_REORDER_WINDOW - 1 {
                self.force_advance(now);
            }
            return;
        }

        self.clear_slots();
        self.expected_seq = Some(pkt.seq.wrapping_add(1));
        self.ready.push_back(AudioOrderedPacket { packet: pkt, seq_gap: offset });
    }

    fn flush_stalled(&mut self, now: Instant) {
        let Some(opened) = self.gap_opened_at else { return };
        if now.saturating_duration_since(opened) >= AUDIO_REORDER_STALL_TIMEOUT {
            self.force_advance(now);
        }
    }

    fn drain_ready(&mut self) {
        while let Some(exp) = self.expected_seq {
            let idx = (exp as usize) & (AUDIO_REORDER_WINDOW - 1);
            if !self.slots[idx].as_ref().is_some_and(|p| p.seq == exp) {
                break;
            }
            let pkt = self.slots[idx].take().unwrap();
            self.buffered_count = self.buffered_count.saturating_sub(1);
            self.expected_seq = Some(exp.wrapping_add(1));
            self.ready.push_back(AudioOrderedPacket { packet: pkt, seq_gap: 0 });
        }
    }

    fn force_advance(&mut self, now: Instant) {
        if self.buffered_count == 0 {
            self.gap_opened_at = None;
            return;
        }
        let Some(expected) = self.expected_seq else {
            self.clear_slots();
            return;
        };
        for offset in 1..AUDIO_REORDER_WINDOW {
            let seq = expected.wrapping_add(offset as u16);
            let idx = (seq as usize) & (AUDIO_REORDER_WINDOW - 1);
            if self.slots[idx].as_ref().is_some_and(|p| p.seq == seq) {
                let first = self.slots[idx].take().unwrap();
                self.buffered_count = self.buffered_count.saturating_sub(1);
                self.expected_seq = Some(seq.wrapping_add(1));
                self.ready.push_back(AudioOrderedPacket { packet: first, seq_gap: offset });
                self.drain_ready();
                self.gap_opened_at = if self.buffered_count > 0 { Some(now) } else { None };
                return;
            }
        }
        self.clear_slots();
    }

    fn clear_slots(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.buffered_count = 0;
        self.gap_opened_at = None;
    }

    fn peek_next_buffered(&self) -> Option<(usize, &AudioPacketItem)> {
        if self.buffered_count == 0 {
            return None;
        }
        let expected = self.expected_seq?;
        for offset in 1..AUDIO_REORDER_WINDOW {
            let seq = expected.wrapping_add(offset as u16);
            let idx = (seq as usize) & (AUDIO_REORDER_WINDOW - 1);
            if let Some(pkt) = self.slots[idx].as_ref() {
                if pkt.seq == seq {
                    return Some((offset, pkt));
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn try_bypass_red_stall(
        &mut self,
        now: Instant,
        last_ts: Option<u32>,
        last_pkt_samples: usize,
        opus_pt: u8,
        red_pt: u8,
        track_is_red: bool,
        red_hdr_overflow: &mut Vec<(u8, u32, usize)>,
    ) -> bool {
        let Some((gap, head)) = self.peek_next_buffered() else {
            return false;
        };
        if !red_packet_covers_gap(
            head,
            gap,
            last_ts,
            last_pkt_samples,
            opus_pt,
            red_pt,
            track_is_red,
            red_hdr_overflow,
        ) {
            return false;
        }
        self.force_advance(now);
        true
    }
}

fn select_recoverable_red_blocks<'a>(
    red_blocks: &[RedBlock<'a>],
    opus_pt: u8,
    ts: u32,
    prev_ts: u32,
    out: &mut [RedBlock<'a>; 4],
) -> usize {
    let mut count = 0usize;
    for blk in red_blocks {
        if blk.data.is_empty()
            || (opus_pt != 0 && blk.payload_type != opus_pt)
            || blk.ts_offset == 0
            || ts.wrapping_sub(blk.ts_offset).wrapping_sub(prev_ts) as i32 <= 0
        {
            continue;
        }
        if out[..count].iter().any(|existing| existing.ts_offset == blk.ts_offset) {
            continue;
        }
        if count < out.len() {
            out[count] = *blk;
            count += 1;
        }
    }
    out[..count].sort_unstable_by_key(|b| std::cmp::Reverse(b.ts_offset));
    count
}

#[allow(clippy::too_many_arguments)]
fn red_packet_covers_gap(
    pkt: &AudioPacketItem,
    seq_gap: usize,
    last_ts: Option<u32>,
    last_pkt_samples: usize,
    opus_pt: u8,
    red_pt: u8,
    track_is_red: bool,
    red_hdr_overflow: &mut Vec<(u8, u32, usize)>,
) -> bool {
    let pkt_is_red = if red_pt != 0 { pkt.payload_type == red_pt } else { track_is_red };
    if !pkt_is_red {
        return false;
    }
    let Some(prev_ts) = last_ts else {
        return false;
    };
    let Some(missing_packets) = compute_missing_audio_packets(seq_gap, Some(prev_ts), pkt.timestamp, last_pkt_samples)
    else {
        return false;
    };
    if missing_packets == 0 || missing_packets != seq_gap || missing_packets > MAX_RED_RECOVERY_BLOCKS {
        return false;
    }
    let empty = RedBlock { payload_type: 0, ts_offset: 0, data: &[] };
    let mut red_blocks = [empty; 4];
    let mut red_count = 0usize;
    let Some((primary_pt, primary)) =
        parse_rfc2198_red_fast(&pkt.payload, &mut red_blocks, &mut red_count, red_hdr_overflow)
    else {
        return false;
    };
    if primary.is_empty() || (opus_pt != 0 && primary_pt != opus_pt) || red_count == 0 {
        return false;
    }
    let mut recoverable = [empty; 4];
    select_recoverable_red_blocks(
        &red_blocks[..red_count],
        opus_pt,
        pkt.timestamp,
        prev_ts,
        &mut recoverable,
    ) >= missing_packets
}

fn compute_missing_audio_packets(
    seq_gap: usize,
    prev_ts: Option<u32>,
    ts: u32,
    last_pkt_samples: usize,
) -> Option<usize> {
    let Some(prev) = prev_ts else {
        return Some(0);
    };
    let ts_delta = ts.wrapping_sub(prev) as i32;
    if ts_delta <= 0 {
        return None;
    }
    if seq_gap == 0 {
        return Some(0);
    }
    let pkt_samples = last_pkt_samples.clamp(120, 2880) as u32;
    let ts_missing = ((ts_delta as u32).saturating_sub(pkt_samples) / pkt_samples) as usize;
    Some(seq_gap.min(ts_missing))
}

fn concealment_frames_to_emit(still_missing: usize, buffered_frames: usize, target_frames: usize) -> usize {
    match still_missing {
        0 => 0,
        1 => 1,
        // WHY: cap synthetic concealment to at most 1 bridge frame so bursts never inject 60-120 ms of repeating CELT PLC.
        2 if buffered_frames <= target_frames + PACKET_FRAMES => 1,
        _ => 0,
    }
}

fn record_audio_stats_before_drop(inner: &SessionInner, output: &AudioOutput) {
    *inner.audio_last_stats.lock().unwrap() = output.stats();
}

fn audio_ring_state(inner: &SessionInner) -> (usize, usize) {
    let guard = inner.audio_out.lock().unwrap();
    match guard.as_ref() {
        Some(o) => (o.buffered_frames(), o.target_frames()),
        None => (0, 256),
    }
}

fn maybe_reopen_audio_output(inner: &Arc<SessionInner>, last_reopen: &mut Option<Instant>) {
    let needs = inner
        .audio_out
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|o| o.needs_reopen());
    if !needs {
        return;
    }
    if last_reopen.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
        return;
    }
    if inner.audio_reopen_in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    *last_reopen = Some(Instant::now());
    let inner2 = inner.clone();
    tokio::task::spawn_blocking(move || {
        if !inner2.disconnected() {
            let dev = inner2.audio_output_device.lock().unwrap().clone();
            match AudioOutput::start_with_device(dev.as_deref()) {
                Ok(new_out) => {
                    let old = inner2.audio_out.lock().unwrap().replace(new_out);
                    if let Some(old) = old {
                        record_audio_stats_before_drop(&inner2, &old);
                        drop(old);
                    }
                    inner2.log("[audio] reopened output stream after device invalidation".into());
                }
                Err(e) => inner2.log(format!("[audio] output reopen failed: {e}")),
            }
        }
        inner2.audio_reopen_in_flight.store(false, Ordering::Release);
    });
}

fn push_audio_frames(
    inner: &Arc<SessionInner>,
    output_tried: &mut bool,
    last_reopen: &mut Option<Instant>,
    samples: &[f32],
) {
    if samples.is_empty() {
        return;
    }
    maybe_reopen_audio_output(inner, last_reopen);
    let mut out = inner.audio_out.lock().unwrap();
    if out.is_none() && !*output_tried {
        *output_tried = true;
        let dev = inner.audio_output_device.lock().unwrap().clone();
        match AudioOutput::start_with_device(dev.as_deref()) {
            Ok(o) => {
                inner.log("[audio] output started".into());
                *out = Some(o);
            }
            Err(e) => inner.log(format!("[audio] output unavailable: {e}")),
        }
    }
    if let Some(o) = out.as_ref() {
        o.push(samples);
    }
}

async fn run_audio_loop(track: Arc<dyn TrackRemote>, inner: Arc<SessionInner>, mime: &str) {
    quasar_media::promote_current_thread_interactive();

    let mut decoder = match OpusAudioDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            inner.log(format!("[audio] decoder: {e}"));
            return;
        }
    };
    let track_is_red = mime.contains("red");
    let mut output_tried = false;
    let mut last_reopen: Option<Instant> = None;
    let mut scratch = vec![0f32; 5760];
    let mut red_hdr_overflow: Vec<(u8, u32, usize)> = Vec::new();
    let mut reorder = AudioReorderQueue::new();
    let mut last_ts: Option<u32> = None;
    let mut last_pkt_samples: usize = PACKET_FRAMES;
    let mut consecutive_decode_errors: u32 = 0;

    let mut pkt_count: u64 = 0;
    let mut red_packets: u64 = 0;
    let mut red_recovered_total: u64 = 0;
    let mut conceal_frames: u64 = 0;
    let mut dup_ts_dropped: u64 = 0;
    let mut skipped_pt: u64 = 0;
    let mut decode_errors: u64 = 0;

    loop {
        if inner.disconnected() {
            break;
        }
        let packet_event = if let Some(deadline) = reorder.stall_deadline() {
            tokio::select! {
                biased;
                event = track.poll() => match event {
                    Some(ev) => Some(ev),
                    None => break,
                },
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => None,
            }
        } else {
            match track.poll().await {
                Some(ev) => Some(ev),
                None => break,
            }
        };
        if inner.disconnected() {
            break;
        }

        let now = Instant::now();
        match packet_event {
            Some(TrackRemoteEvent::OnRtpPacket(p)) => {
                pkt_count += 1;
                reorder.push(
                    AudioPacketItem {
                        seq: p.header.sequence_number,
                        timestamp: p.header.timestamp,
                        payload_type: p.header.payload_type,
                        payload: p.payload,
                    },
                    now,
                );
            }
            Some(TrackRemoteEvent::OnEnded | TrackRemoteEvent::OnEnding) => break,
            Some(_) => continue,
            None => reorder.flush_stalled(now),
        }

        let opus_pt = inner.audio_opus_pt.load(Ordering::Acquire);
        let red_pt = inner.audio_red_pt.load(Ordering::Acquire);

        loop {
            while let Some(ordered) = reorder.pop_ready() {
                let pkt = ordered.packet;
                let ts = pkt.timestamp;
                let pt = pkt.payload_type;
                let pkt_is_red = if red_pt != 0 { pt == red_pt } else { track_is_red };

                let empty_red = RedBlock { payload_type: 0, ts_offset: 0, data: &[] };
                let mut red_blocks = [empty_red; 4];
                let mut red_count = 0usize;
                let opus_payload: &[u8] = if pkt_is_red {
                    red_packets += 1;
                    match parse_rfc2198_red_fast(&pkt.payload, &mut red_blocks, &mut red_count, &mut red_hdr_overflow) {
                        Some((primary_pt, primary))
                            if !primary.is_empty() && (opus_pt == 0 || primary_pt == opus_pt) =>
                        {
                            primary
                        }
                        _ => {
                            skipped_pt += 1;
                            continue;
                        }
                    }
                } else if opus_pt != 0 && pt != opus_pt {
                    skipped_pt += 1;
                    continue;
                } else {
                    if pkt.payload.is_empty() {
                        continue;
                    }
                    &pkt.payload
                };

                let Some(missing_packets) = compute_missing_audio_packets(ordered.seq_gap, last_ts, ts, last_pkt_samples)
                else {
                    dup_ts_dropped += 1;
                    continue;
                };

                if missing_packets > 0 {
                    let mut recovered_by_red = 0usize;
                    if pkt_is_red && red_count > 0 {
                        if let Some(prev_ts) = last_ts {
                            let mut candidates = [empty_red; 4];
                            let candidate_count = select_recoverable_red_blocks(
                                &red_blocks[..red_count],
                                opus_pt,
                                ts,
                                prev_ts,
                                &mut candidates,
                            );
                            for blk in &candidates[..candidate_count.min(missing_packets.min(MAX_RED_RECOVERY_BLOCKS))] {
                                if let Ok(spc) = decoder.decode(blk.data, &mut scratch) {
                                    let frames = spc.min(scratch.len() / 2);
                                    push_audio_frames(&inner, &mut output_tried, &mut last_reopen, &scratch[..frames * 2]);
                                    recovered_by_red += 1;
                                    red_recovered_total += 1;
                                }
                            }
                        }
                    }

                    let still_missing = missing_packets.saturating_sub(recovered_by_red);
                    let (buf_frames, target_frames) = audio_ring_state(&inner);
                    let conceal = concealment_frames_to_emit(still_missing, buf_frames, target_frames);
                    if conceal > 0 {
                        let recovered = decoder
                            .decode_fec(opus_payload, &mut scratch)
                            .or_else(|_| decoder.decode_with_plc(&mut scratch));
                        if let Ok(spc) = recovered {
                            let frames = spc.min(scratch.len() / 2);
                            push_audio_frames(&inner, &mut output_tried, &mut last_reopen, &scratch[..frames * 2]);
                            conceal_frames += 1;
                        }
                    }
                }
                last_ts = Some(ts);

                match decoder.decode(opus_payload, &mut scratch) {
                    Ok(samples_per_channel) => {
                        consecutive_decode_errors = 0;
                        last_pkt_samples = samples_per_channel.clamp(120, 2880);
                        let frames = samples_per_channel.min(scratch.len() / 2);
                        push_audio_frames(&inner, &mut output_tried, &mut last_reopen, &scratch[..frames * 2]);
                    }
                    Err(_) => {
                        decode_errors += 1;
                        if consecutive_decode_errors < 2 {
                            if let Ok(spc) = decoder.decode_with_plc(&mut scratch) {
                                let frames = spc.min(scratch.len() / 2);
                                push_audio_frames(&inner, &mut output_tried, &mut last_reopen, &scratch[..frames * 2]);
                                conceal_frames += 1;
                            }
                        }
                        consecutive_decode_errors = consecutive_decode_errors.saturating_add(1);
                    }
                }
            }

            // WHY: release immediately when lossless RFC 2198 RED already covers the gap instead of stalling 12 ms into CoreAudio underruns; never bypass for lossy Opus FEC.
            if !reorder.try_bypass_red_stall(
                now,
                last_ts,
                last_pkt_samples,
                opus_pt,
                red_pt,
                track_is_red,
                &mut red_hdr_overflow,
            ) {
                break;
            }
        }
    }

    let out_stats = inner
        .audio_out
        .lock()
        .unwrap()
        .as_ref()
        .map(|o| o.stats())
        .unwrap_or_else(|| *inner.audio_last_stats.lock().unwrap());
    inner.log(format!(
        "[audio-loop] ended after {pkt_count} packets: red_pkts={red_packets} red_rec={red_recovered_total} conceal={conceal_frames} gaps={} healed={} late={} dup_ts={dup_ts_dropped} skipped_pt={skipped_pt} dec_err={decode_errors} underruns={} xruns={} trims={} target_frames={}",
        reorder.stats.gaps_opened,
        reorder.stats.gaps_healed,
        reorder.stats.late_packets,
        out_stats.underruns,
        out_stats.xruns,
        out_stats.overflow_trims,
        out_stats.target_frames,
    ));
}

fn stop_mic_capture(inner: &SessionInner) {
    if let Some(tx) = inner.mic_stop_tx.lock().unwrap().take() {
        let _ = tx.send(true);
    }
    let old_mic = inner.mic.lock().unwrap().take();
    drop(old_mic);
}

fn start_mic_capture(inner: &Arc<SessionInner>, track: Arc<TrackLocalStaticSample>) {
    stop_mic_capture(inner);
    let (stop_tx, stop_rx) = watch::channel(false);
    *inner.mic_stop_tx.lock().unwrap() = Some(stop_tx);
    let device_id = inner.audio_input_device.lock().unwrap().clone();
    let (tx, mut rx) = mpsc::channel::<Vec<f32>>(64);
    let mic = MicCapture::start_with_device(
        device_id.as_deref(),
        inner.mic_muted.clone(),
        move |frame: &[f32]| {
            let _ = tx.try_send(frame.to_vec());
        },
    );
    match mic {
        Ok(m) => {
            *inner.mic.lock().unwrap() = Some(m);
            let active = inner.mic_enabled.load(Ordering::Acquire) && !inner.mic_muted.load(Ordering::Acquire);
            inner
                .input
                .send_plain(build_microphone_toggle_message(active));
            inner.log(format!("[mic] capture started (active={active})"));
        }
        Err(e) => {
            inner.log(format!("[mic] capture unavailable: {e}"));
            return;
        }
    }
    let inner2 = inner.clone();
    tokio::spawn(async move {
        let mut encoder = match OpusAudioEncoder::new() {
            Ok(e) => e,
            Err(e) => {
                inner2.log(format!("[mic] encoder: {e}"));
                return;
            }
        };
        encoder.set_bitrate(128000);
        let mut opus_buf = vec![0u8; 4096];
        let mut stop_rx = stop_rx;
        loop {
            let frame = tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() { break; }
                    continue;
                }
                maybe_f = rx.recv() => {
                    let Some(f) = maybe_f else { break };
                    f
                }
            };
            if inner2.disconnected() || *stop_rx.borrow() {
                break;
            }
            match encoder.encode(&frame, &mut opus_buf) {
                Ok(n) => {
                    let sample = Sample {
                        data: bytes::Bytes::copy_from_slice(&opus_buf[..n]),
                        timestamp: std::time::Instant::now(),
                        duration: Duration::from_millis(20),
                        packet_timestamp: 0,
                        prev_dropped_packets: 0,
                        prev_padding_packets: 0,
                    };
                    let writer = track.sample_writer(0, 111);
                    let _ = writer.write_sample(&sample).await;
                }
                Err(e) => {
                    inner2.log(format!("[mic] encode: {e}"));
                    break;
                }
            }
        }
    });
}

fn random_ssrc() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0x2545);
    let n = COUNTER.fetch_add(0x9E3779B9, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u32)
        .unwrap_or(0);
    (n ^ t).max(1)
}

async fn start_webrtc(inner: Arc<SessionInner>) -> Result<(), String> {
    if inner.started_webrtc.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let session_id = inner.config.session_id.clone();
    let (gateway_codec, ice_configs) = tokio::join!(
        inner.rest.get_params_codec(&session_id),
        inner.rest.get_ice_servers(&session_id),
    );
    *inner.gateway_codec.lock().unwrap() = gateway_codec.clone();
    inner.log(format!("[webrtc] gateway codec={gateway_codec} elected={:?}", inner.elected));

    let ice_servers: Vec<RTCIceServer> = ice_configs
        .iter()
        .map(|c| RTCIceServer {
            urls: c.urls.clone(),
            username: c.username.clone().unwrap_or_default(),
            credential: c.credential.clone().unwrap_or_default(),
        })
        .collect();

    let mut media_engine = MediaEngine::default();
    let hevc_fb = vec![
        RTCPFeedback { typ: "goog-remb".to_owned(), parameter: String::new() },
        RTCPFeedback { typ: "ccm".to_owned(), parameter: "fir".to_owned() },
        RTCPFeedback { typ: "nack".to_owned(), parameter: String::new() },
        RTCPFeedback { typ: "nack".to_owned(), parameter: "pli".to_owned() },
    ];
    let _ = media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "video/H265".to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line: "level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".to_owned(),
                rtcp_feedback: hevc_fb,
            },
            payload_type: 126,
        },
        RtpCodecKind::Video,
    );
    let _ = media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "video/rtx".to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line: "apt=126".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 107,
        },
        RtpCodecKind::Video,
    );
    media_engine.register_default_codecs().map_err(|e| format!("codecs: {e}"))?;
    // WHY: register RFC 2198 RED after default Opus so outbound mic keeps Opus primary while inbound audio can negotiate lossless RED recovery.
    let _ = media_engine.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "audio/red".to_owned(),
                clock_rate: 48000,
                channels: 2,
                sdp_fmtp_line: "111/111".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 63,
        },
        RtpCodecKind::Audio,
    );

    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .map_err(|e| format!("interceptors: {e}"))?;
    let registry = registry
        .with(
            rtc::interceptor::Slot::NackGenerator,
            rtc::interceptor::NackGeneratorBuilder::new()
                .with_size(1024)
                .with_interval(Duration::from_millis(5))
                .with_skip_last_n(1)
                .with_max_nacks_per_packet(3)
                .build(),
        )
        .with(
            rtc::interceptor::Slot::TwccReceiver,
            rtc::interceptor::TwccReceiverBuilder::new()
                .with_interval(Duration::from_millis(25))
                .build(),
        );

    let setting_engine = SettingEngineBuilder::new()
        .with_srtp_replay_protection_window(1024)
        .with_srtcp_replay_protection_window(256)
        .with_dtls_replay_protection_window(256)
        .build();

    let config = RTCConfigurationBuilder::new().with_ice_servers(ice_servers).build();
    let handler: Arc<dyn PeerConnectionEventHandler> = Arc::new(PcHandler { inner: inner.clone() });
    let pc = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media_engine)
        .with_setting_engine(setting_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_runtime(inner.runtime.clone())
        .with_dedicated_reactor_pool_size(1)
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .build()
        .await
        .map_err(|e| format!("peer connection build: {e}"))?;
    let pc = Arc::new(pc);
    *inner.pc.lock().unwrap() = Some(pc.clone() as Arc<dyn PeerConnection>);

    pc.add_transceiver_from_kind(
        RtpCodecKind::Video,
        Some(RTCRtpTransceiverInit {
            direction: RTCRtpTransceiverDirection::Recvonly,
            streams: vec![],
            send_encodings: vec![],
        }),
    )
    .await
    .map_err(|e| format!("add_transceiver Video: {e}"))?;

    // WHY: keep a dormant Sendrecv audio transceiver so mic can toggle/switch live without renegotiation.
    let mut mic_track_for_capture: Option<Arc<TrackLocalStaticSample>> = None;
    let mut audio_transceiver_added = false;
    {
        let ssrc = random_ssrc();
        let mic_track = MediaStreamTrack::new(
            "quasar-mic-stream".to_string(),
            "quasar-mic-track".to_string(),
            "quasar-mic".to_string(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                codec: RTCRtpCodec {
                    mime_type: "audio/opus".to_string(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=0;maxaveragebitrate=128000"
                        .to_string(),
                    rtcp_feedback: vec![],
                },
                ..Default::default()
            }],
        );
        match TrackLocalStaticSample::new(std::time::Instant::now(), mic_track) {
            Ok(track) => {
                let track = Arc::new(track);
                match pc
                    .add_transceiver_from_track(
                        track.clone() as Arc<dyn TrackLocal>,
                        Some(RTCRtpTransceiverInit {
                            direction: RTCRtpTransceiverDirection::Sendrecv,
                            streams: vec![],
                            send_encodings: vec![],
                        }),
                    )
                    .await
                {
                    Ok(_) => {
                        audio_transceiver_added = true;
                        *inner.mic_track.lock().unwrap() = Some(track.clone());
                        if inner.mic_enabled.load(Ordering::Acquire) {
                            mic_track_for_capture = Some(track);
                        }
                    }
                    Err(e) => inner.log(format!("[mic] add_transceiver_from_track failed: {e}")),
                }
            }
            Err(e) => inner.log(format!("[mic] track create failed: {e}")),
        }
    }
    if !audio_transceiver_added {
        pc.add_transceiver_from_kind(
            RtpCodecKind::Audio,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                streams: vec![],
                send_encodings: vec![],
            }),
        )
        .await
        .map_err(|e| format!("add_transceiver Audio: {e}"))?;
    }

    let dc_init = RTCDataChannelInit {
        ordered: false,
        max_retransmits: Some(0),
        ..Default::default()
    };
    let dc = pc
        .create_data_channel("ClientDataChannel", Some(dc_init))
        .await
        .map_err(|e| format!("data channel: {e}"))?;

    {
        let inner2 = inner.clone();
        let dc2 = dc.clone();
        inner.runtime.spawn(Box::pin(async move {
            while let Some(event) = dc2.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        inner2.input.set_dc_open(true);
                        inner2.stats.update(|s| s.dc_open = true);
                        inner2.log("[dc] input data channel open".into());
                    }
                    DataChannelEvent::OnMessage(msg) => {
                        if let Ok(text) = std::str::from_utf8(&msg.data) {
                            if let Ok(val) = serde_json::from_str::<Value>(text) {
                                handle_control_message(&inner2, &val);
                            }
                        }
                    }
                    DataChannelEvent::OnClosing | DataChannelEvent::OnClose => {
                        inner2.input.set_dc_open(false);
                        inner2.stats.update(|s| s.dc_open = false);
                        inner2.log("[dc] input data channel closed".into());
                        break;
                    }
                    _ => {}
                }
            }
        }));
    }

    {
        let mut dc_rx = inner.input.attach_dc_lane();
        let inner_dc = inner.clone();
        let dc3 = dc.clone();
        let motion_interval = read_dc_motion_interval();
        tokio::spawn(async move {
            while let Some(msg) = dc_rx.recv_paced(motion_interval).await {
                if inner_dc.disconnected() {
                    break;
                }
                if !inner_dc.input.is_dc_open() {
                    continue;
                }
                let _ = dc3.try_send_text(&msg).await;
            }
        });
    }

    if let Some(track) = mic_track_for_capture {
        start_mic_capture(&inner, track);
    }

    let offer = pc.create_offer(None).await.map_err(|e| format!("create offer: {e}"))?;
    let munged = prepare_offer_sdp(&offer.sdp, &gateway_codec, inner.allow_av1, inner.allow_hevc);
    let local_offer = RTCSessionDescription::offer(offer.sdp.clone()).map_err(|e| format!("offer build: {e}"))?;
    pc.set_local_description(local_offer).await.map_err(|e| format!("set local: {e}"))?;

    let (_answer_type, answer_sdp) = inner
        .rest
        .call(&inner.peer_id, &session_id, &json!({"type": "offer", "sdp": munged}))
        .await?;
    let (opus_pt, red_pt) = parse_audio_answer_pts(&answer_sdp);
    if opus_pt != 0 {
        inner.audio_opus_pt.store(opus_pt, Ordering::Release);
    }
    inner.audio_red_pt.store(red_pt, Ordering::Release);
    inner.log(format!("[audio] negotiated opus_pt={opus_pt} red_pt={red_pt}"));
    let answer = RTCSessionDescription::answer(answer_sdp).map_err(|e| format!("answer build: {e}"))?;
    pc.set_remote_description(answer).await.map_err(|e| format!("set remote: {e}"))?;
    inner.log("[webrtc] answer applied, streaming setup complete".into());

    {
        let inner2 = inner.clone();
        tokio::spawn(async move {
            let mut seen: HashSet<String> = HashSet::new();
            let mut polls = 0u32;
            while !inner2.ice_connected.load(Ordering::Acquire) && !inner2.disconnected() {
                let candidates = inner2
                    .rest
                    .get_ice_candidates(&inner2.peer_id, &inner2.config.session_id)
                    .await;
                for cand in candidates {
                    let key = cand.to_string();
                    if !seen.insert(key) {
                        continue;
                    }
                    if let Ok(init) = serde_json::from_value::<webrtc::peer_connection::RTCIceCandidateInit>(cand) {
                        let pc_opt = inner2.pc.lock().unwrap().clone();
                        if let Some(pc) = pc_opt {
                            let _ = pc.add_ice_candidate(init).await;
                        }
                    }
                }
                polls = polls.saturating_add(1);
                let delay = if polls <= 20 {
                    Duration::from_millis(100)
                } else {
                    Duration::from_millis(300)
                };
                tokio::time::sleep(delay).await;
            }
        });
    }

    {
        let inner2 = inner.clone();
        tokio::spawn(async move {
            let mut prev: Option<(Instant, u64, u64, u64, u64, u64)> = None;
            let mut last_keepalive: Option<Instant> = None;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if inner2.disconnected() {
                    break;
                }
                let snap = inner2.stats.snapshot();
                if let Some(deadline) = snap.inactivity_deadline {
                    if inner2.input.recently_active(Duration::from_secs(2)) {
                        send_im_here(&inner2, "input detected");
                    } else if !inner2.auto_prevent_inactivity.load(Ordering::Acquire)
                        && Instant::now() >= deadline + Duration::from_secs(3)
                    {
                        inner2
                            .input
                            .send_plain(json!({"type": "settings", "action": "terminating"}));
                        inner2.stats.update(|s| {
                            s.inactivity_deadline = None;
                            if s.end_reason.is_none() {
                                s.end_reason = Some("Ended due to inactivity.".to_string());
                            }
                        });
                        inner2.log("[stream] inactivity failsafe triggered; ending session".into());
                    }
                }
                if inner2.auto_prevent_inactivity.load(Ordering::Acquire) {
                    let idle = inner2.input.idle_duration();
                    let due = last_keepalive
                        .map(|t| t.elapsed() >= Duration::from_secs(60))
                        .unwrap_or(true);
                    if idle >= Duration::from_secs(90) && due {
                        last_keepalive = Some(Instant::now());
                        spawn_anti_idle_pulse(inner2.clone());
                        inner2.log(format!(
                            "[stream] sent non-intrusive anti-idle pulse (idle {}s)",
                            idle.as_secs()
                        ));
                    }
                }
                let pc_opt = inner2.pc.lock().unwrap().clone();
                let Some(pc) = pc_opt else { continue };
                let report = pc
                    .get_stats(Instant::now(), webrtc::peer_connection::StatsSelector::None)
                    .await;
                let mut found: Option<(u64, u64, u64, u64, u64, u64)> = None;
                for stats in report.iter() {
                    if let webrtc::peer_connection::RTCStatsReportEntry::InboundRtp(s) = stats {
                        let media = format!("{:?}", s.received_rtp_stream_stats.rtp_stream_stats.kind);
                        if media.contains("Video") {
                            found = Some((
                                s.bytes_received,
                                s.frames_per_second.round() as u64,
                                s.received_rtp_stream_stats.packets_received,
                                s.received_rtp_stream_stats.packets_lost.max(0) as u64,
                                u64::from(s.nack_count),
                                s.retransmitted_packets_received,
                            ));
                            break;
                        }
                    }
                }
                let Some((bytes, received, pkts_recv, pkts_lost, nacks, rtx)) = found else { continue };
                let decoded = inner2.slot.decoded.load(Ordering::Relaxed);
                let rx_frames_total = inner2.frames_received.load(Ordering::Relaxed);
                inner2.stats.update(|s| {
                    s.frames_decoded_total = decoded;
                    s.nacks_sent = nacks;
                    s.rtx_received = rtx;
                });
                let now = Instant::now();
                if let Some((pt, pb, pd, prx, pr, pl)) = prev {
                    let elapsed = now.duration_since(pt).as_secs_f64().max(0.001);
                    let real_bitrate = (bytes.saturating_sub(pb) * 8) as f64 / elapsed;
                    let decoded_fps = (decoded.saturating_sub(pd) as f64 / elapsed).round() as u64;
                    let local_received_fps = (rx_frames_total.saturating_sub(prx) as f64 / elapsed).round() as u64;
                    // WHY: rtc 0.21 leaves InboundRtpStreamStats.frames_per_second at 0.0; measure RTP frame completions directly.
                    let received_fps = if rx_frames_total > 0 {
                        local_received_fps
                    } else if received > 0 {
                        received
                    } else {
                        decoded_fps
                    };
                    let delta_recv = pkts_recv.saturating_sub(pr);
                    let delta_lost = pkts_lost.saturating_sub(pl);
                    let total_pkts = delta_recv + delta_lost;
                    let loss_pct = if total_pkts > 0 {
                        ((delta_lost as f64 * 100.0) / total_pkts as f64).clamp(0.0, 100.0)
                    } else {
                        0.0
                    };
                    inner2.stats.update(|s| {
                        s.bitrate_bps = real_bitrate as u64;
                        s.decoded_fps = decoded_fps;
                        s.received_fps = received_fps;
                        s.packet_loss_pct = loss_pct;
                    });
                    let ping_tag = inner2.input.record_ping_tag();
                    inner2.input.send_plain(json!({
                        "type": "stream", "action": "bitrate",
                        "realBitrate": real_bitrate as u64,
                        "framerateDecoded": decoded_fps,
                        "framerateReceived": received_fps,
                        "lossPacket": (loss_pct * 100.0).round() / 100.0,
                        "time": ping_tag,
                    }));
                }
                prev = Some((now, bytes, decoded, rx_frames_total, pkts_recv, pkts_lost));
            }
        });
    }

    Ok(())
}

fn send_gateway_status(inner: &Arc<SessionInner>) {
    inner.input.send_plain(json!({"type": "keyboard", "action": "language", "code": 1033}));
    let settings = &inner.config.settings;
    let target_mbps = clamp_bitrate_mbps(inner.target_bitrate_mbps.load(Ordering::Acquire));
    let params = build_gateway_status_params(&GatewayStatusParams {
        max_framerate: settings.max_framerate,
        max_bitrate_bps: target_mbps as u64 * 1_000_000,
        cursor_zip: true,
        filler: settings.filler_enabled,
        network_type: "unknown".to_string(),
        codec: inner.elected,
    });
    inner.input.send_plain(json!({
        "type": "stream", "action": "status", "value": "ok", "params": params,
    }));
    inner.input.send_plain(json!({
        "type": "stream",
        "action": "refreshRate",
        "value": normalize_refresh_rate(settings.max_framerate),
    }));
    if settings.fsr_enabled {
        inner.input.send_plain(json!({"type": "stream", "action": "fsr", "value": true}));
    }
    inner.input.send_event(cursor_missed());
    inner.input.send_event(mouse_connected(false, false, false));
    inner.input.send_event(keyboard_connected());
}

fn decode_cursor_resource(resource: &str, zipped: bool) -> Option<CursorImage> {
    let bytes = decode_cursor_bytes(resource, zipped)?;
    let img = parse_cursor(&bytes)?;
    match img.data {
        CursorImageData::Png(png_bytes) => {
            let decoded = image::load_from_memory(&png_bytes).ok()?.to_rgba8();
            let width = decoded.width();
            let height = decoded.height();
            if width == 0 || height == 0 {
                return None;
            }
            Some(CursorImage {
                hotspot_x: img.hotspot_x.min(width.saturating_sub(1)),
                hotspot_y: img.hotspot_y.min(height.saturating_sub(1)),
                width,
                height,
                data: CursorImageData::Rgba {
                    width,
                    height,
                    pixels: decoded.into_raw(),
                },
            })
        }
        CursorImageData::Rgba { width, height, pixels } => {
            if width == 0 || height == 0 {
                return None;
            }
            Some(CursorImage {
                hotspot_x: img.hotspot_x.min(width.saturating_sub(1)),
                hotspot_y: img.hotspot_y.min(height.saturating_sub(1)),
                width,
                height,
                data: CursorImageData::Rgba { width, height, pixels },
            })
        }
    }
}

fn apply_cursor_message(
    cursor: &StdMutex<CursorShared>,
    cursor_visible: &AtomicBool,
    msg: &Value,
) -> (bool, Option<String>) {
    let decoded_image = msg
        .get("resource")
        .and_then(|v| v.as_str())
        .and_then(|resource| {
            let zipped = msg.get("zipped").and_then(|v| v.as_bool()).unwrap_or(false);
            decode_cursor_resource(resource, zipped)
        })
        .map(Arc::new);

    let mut changed_shape = false;
    let mut request_missing: Option<String> = None;
    let mut guard = cursor.lock().unwrap();
    if let Some(img) = decoded_image {
        if let Some(res_name) = msg.get("name").and_then(|v| v.as_str()).filter(|n| !n.is_empty()) {
            guard.insert_cached(res_name.to_string(), Arc::clone(&img));
            guard.image_name = Some(res_name.to_string());
        }
        guard.image = Some(img);
        changed_shape = true;
    }
    if let Some(name) = msg.get("name").and_then(|v| v.as_str()).filter(|n| !n.is_empty()) {
        if guard.name.as_deref() != Some(name) {
            guard.name = Some(name.to_string());
            changed_shape = true;
        }
        if let Some(cached) = guard.get_cached(name) {
            if guard.image_name.as_deref() != Some(name) {
                guard.image = Some(cached);
                guard.image_name = Some(name.to_string());
                changed_shape = true;
            }
        } else if name != "none" && name != "default" {
            let now = Instant::now();
            let allow = guard
                .miss_cooldown
                .get(name)
                .map(|last| now.duration_since(*last) >= Duration::from_secs(2))
                .unwrap_or(true);
            if allow {
                guard.miss_cooldown.insert(name.to_string(), now);
                request_missing = Some(name.to_string());
            }
        }
    }
    if let Some(x) = msg.get("X").and_then(|v| v.as_f64()) {
        guard.x = x;
    }
    if let Some(y) = msg.get("Y").and_then(|v| v.as_f64()) {
        guard.y = y;
    }
    if let Some(vis) = msg.get("isVisible").and_then(|v| v.as_bool()) {
        if guard.visible != vis {
            guard.visible = vis;
            cursor_visible.store(vis, Ordering::Release);
            changed_shape = true;
        }
    }
    (changed_shape, request_missing)
}

fn handle_cursor_message(inner: &Arc<SessionInner>, msg: &Value) {
    let (changed_shape, request_missing) = apply_cursor_message(&inner.cursor, &inner.cursor_visible, msg);
    if let Some(miss_name) = request_missing {
        inner.input.send_event(cursor_missed_named(&miss_name));
    }
    if changed_shape {
        inner.cursor_generation.fetch_add(1, Ordering::Release);
        let cb = inner.cursor_notify.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

pub struct StreamHandle {
    pub slot: Arc<FrameSlot>,
    pub stats: Arc<SharedStats>,
    pub cursor: Arc<StdMutex<CursorShared>>,
    pub cursor_visible: Arc<AtomicBool>,
    pub cursor_generation: Arc<AtomicU64>,
    pub cursor_notify: CursorNotifySlot,
    pub input: InputSender,
    pub controller_ids: Arc<StdMutex<HashMap<String, u64>>>,
    inner: Arc<SessionInner>,
}

fn spawn_anti_idle_pulse(inner: Arc<SessionInner>) {
    const VK_F15: u64 = 0x7E;
    tokio::spawn(async move {
        if inner.disconnected() {
            return;
        }
        let stamp_before = inner.input.last_input_stamp();
        let vis = inner.cursor_visible.load(Ordering::Acquire);
        let (x, y) = inner.input.last_cursor_pos();

        inner.input.send_plain(json!({"type": "stream", "action": "page", "is_visible": true}));
        inner.input.send_synthetic_op(FastDeviceOp::KeyboardButton {
            code: VK_F15,
            is_pressed: true,
        });
        let nudge_x = if vis { (x + 0.0005).min(0.9995) } else { x };
        inner.input.send_synthetic_op(FastDeviceOp::MouseMove {
            x: nudge_x,
            y,
            offset_x: 1,
            offset_y: 0,
            is_visible: vis,
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        if inner.disconnected() {
            return;
        }
        inner.input.send_synthetic_op(FastDeviceOp::KeyboardButton {
            code: VK_F15,
            is_pressed: false,
        });
        if inner.input.last_input_stamp() == stamp_before {
            inner.input.send_synthetic_op(FastDeviceOp::MouseMove {
                x,
                y,
                offset_x: -1,
                offset_y: 0,
                is_visible: vis,
            });
        }
    });
}

fn send_im_here(inner: &SessionInner, reason: &str) {
    inner
        .input
        .send_plain(json!({"type": "settings", "action": "activity", "value": "I am here"}));
    inner.input.send_event(keyboard_connected());
    inner.input.send_event(mouse_connected(false, false, false));
    inner.input.send_event(cursor_missed());
    inner.stats.update(|s| {
        s.inactivity_deadline = None;
        s.inactivity_total_secs = 0;
    });
    inner.log(format!("[stream] answered inactivity check ({reason})"));
}

pub fn build_bitrate_max_message(mbps: u32) -> Value {
    let clamped = clamp_bitrate_mbps(mbps);
    json!({
        "type": "stream",
        "action": "bitrate_max",
        "value": clamped as u64 * 1_000_000,
    })
}

pub fn build_microphone_toggle_message(enabled: bool) -> Value {
    json!({
        "type": "settings",
        "action": "microphone",
        "value": enabled,
    })
}

impl StreamHandle {
    pub fn session_id(&self) -> &str {
        &self.inner.config.session_id
    }

    pub fn confirm_activity(&self) {
        send_im_here(&self.inner, "user confirmed");
    }

    pub fn set_auto_prevent_inactivity(&self, enabled: bool) {
        self.inner.auto_prevent_inactivity.store(enabled, Ordering::Release);
        self.stats.update(|s| s.auto_prevent_inactivity = enabled);
        if enabled && self.stats.snapshot().inactivity_deadline.is_some() {
            send_im_here(&self.inner, "auto-prevent enabled");
        }
    }

    pub fn set_max_bitrate_mbps(&self, mbps: u32) {
        let clamped = clamp_bitrate_mbps(mbps);
        let prev = self.inner.target_bitrate_mbps.swap(clamped, Ordering::AcqRel);
        if prev == clamped {
            return;
        }
        self.stats.update(|s| s.target_bitrate_mbps = clamped);
        self.input.send_plain(build_bitrate_max_message(clamped));
        self.inner.log(format!("[stream] live bitrate_max -> {clamped} Mbps"));
    }

    pub fn set_mic_muted(&self, muted: bool) {
        let prev = self.inner.mic_muted.swap(muted, Ordering::AcqRel);
        self.stats.update(|s| s.mic_muted = muted);
        if prev != muted && self.inner.mic_enabled.load(Ordering::Acquire) {
            self.input.send_plain(build_microphone_toggle_message(!muted));
            self.inner.log(format!("[mic] muted -> {muted}"));
        }
    }

    pub fn set_mic_enabled(&self, enabled: bool) {
        let prev = self.inner.mic_enabled.swap(enabled, Ordering::AcqRel);
        self.stats.update(|s| s.mic_enabled = enabled);
        if prev == enabled {
            return;
        }
        let inner = self.inner.clone();
        if !enabled {
            inner.input.send_plain(build_microphone_toggle_message(false));
            tokio::task::spawn_blocking(move || {
                stop_mic_capture(&inner);
                inner.log("[mic] capture stopped".into());
            });
            return;
        }
        let track_opt = inner.mic_track.lock().unwrap().clone();
        if let Some(track) = track_opt {
            tokio::task::spawn_blocking(move || {
                if !inner.disconnected() && inner.mic_enabled.load(Ordering::Acquire) {
                    start_mic_capture(&inner, track);
                }
            });
        } else {
            let active = !inner.mic_muted.load(Ordering::Acquire);
            inner.input.send_plain(build_microphone_toggle_message(active));
        }
    }

    pub fn set_audio_output_device(&self, device_id: Option<String>) {
        let normalized = device_id.filter(|s| !s.trim().is_empty());
        {
            let mut slot = self.inner.audio_output_device.lock().unwrap();
            if *slot == normalized {
                return;
            }
            *slot = normalized.clone();
        }
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            if inner.disconnected() {
                return;
            }
            match AudioOutput::start_with_device(normalized.as_deref()) {
                Ok(new_out) => {
                    let old = {
                        let mut guard = inner.audio_out.lock().unwrap();
                        guard.replace(new_out)
                    };
                    if let Some(old) = old {
                        record_audio_stats_before_drop(&inner, &old);
                        drop(old);
                    }
                    inner.log(format!("[audio] switched output device -> {:?}", normalized));
                }
                Err(e) => inner.log(format!("[audio] output switch failed: {e}")),
            }
        });
    }

    pub fn set_audio_input_device(&self, device_id: Option<String>) {
        let normalized = device_id.filter(|s| !s.trim().is_empty());
        {
            let mut slot = self.inner.audio_input_device.lock().unwrap();
            if *slot == normalized {
                return;
            }
            *slot = normalized.clone();
        }
        if !self.inner.mic_enabled.load(Ordering::Acquire) {
            return;
        }
        let inner = self.inner.clone();
        let track_opt = inner.mic_track.lock().unwrap().clone();
        if let Some(track) = track_opt {
            tokio::task::spawn_blocking(move || {
                if !inner.disconnected() && inner.mic_enabled.load(Ordering::Acquire) {
                    start_mic_capture(&inner, track);
                }
            });
        }
    }

    // WHY: omit settings/terminating so the remote VM stays warm for quick resume.
    pub async fn detach(&self) {
        let _ = self.inner.disconnect_tx.send(true);
        self.input.set_dc_open(false);
        self.input.close_dc();
        self.input.close_ws();
        stop_mic_capture(&self.inner);
        let old_out = self.inner.audio_out.lock().unwrap().take();
        if let Some(old) = old_out {
            record_audio_stats_before_drop(&self.inner, &old);
            drop(old);
        }
        let pc_opt = self.inner.pc.lock().unwrap().clone();
        if let Some(pc) = pc_opt {
            let _ = pc.close().await;
        }
    }

    pub async fn terminate(&self) {
        self.input.send_plain(json!({"type": "settings", "action": "terminating"}));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = self.inner.disconnect_tx.send(true);
        self.input.set_dc_open(false);
        self.input.close_dc();
        self.input.close_ws();
        stop_mic_capture(&self.inner);
        let old_out = self.inner.audio_out.lock().unwrap().take();
        if let Some(old) = old_out {
            record_audio_stats_before_drop(&self.inner, &old);
            drop(old);
        }
        self.inner
            .rest
            .hangup(&self.inner.peer_id, &self.inner.config.session_id)
            .await;
        let pc_opt = self.inner.pc.lock().unwrap().clone();
        if let Some(pc) = pc_opt {
            let _ = pc.close().await;
        }
    }
}

pub fn elect_codec(settings: &StreamSettings) -> (VideoCodec, bool, bool) {
    let av1_hw = VtDecoder::supports_av1();
    let hevc_hw = VtDecoder::supports_hevc();
    match settings.encoding {
        EncodingPreset::Av1 => {
            if av1_hw {
                (VideoCodec::Av1, true, false)
            } else {
                (VideoCodec::H264, false, false)
            }
        }
        EncodingPreset::Hevc => {
            if hevc_hw {
                (VideoCodec::Hevc, false, true)
            } else {
                (VideoCodec::H264, false, false)
            }
        }
        EncodingPreset::H264 => (VideoCodec::H264, false, false),
        EncodingPreset::Auto => {
            if av1_hw {
                (VideoCodec::Av1, true, false)
            } else if hevc_hw {
                (VideoCodec::Hevc, false, true)
            } else {
                (VideoCodec::H264, false, false)
            }
        }
    }
}

async fn open_tuned_control_ws(
    host: &str,
    ws_url: &str,
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        Duration,
    ),
    String,
> {
    let (tcp, tcp_rtt) = connect_gateway_tcp(host, Duration::from_secs(6)).await?;

    let _ = tcp.set_nodelay(true);
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let is_ipv6 = tcp.local_addr().map(|a| a.is_ipv6()).unwrap_or(false);
        apply_realtime_socket_opts(tcp.as_raw_fd(), is_ipv6, Some(256 * 1024), Some(256 * 1024));
    }

    let mut ws_cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    ws_cfg.write_buffer_size = 0;

    let (ws_stream, _) = tokio_tungstenite::client_async_tls_with_config(ws_url, tcp, Some(ws_cfg), None)
        .await
        .map_err(|e| format!("control socket handshake failed ({host}): {e}"))?;
    Ok((ws_stream, tcp_rtt))
}

pub async fn connect_stream(config: StreamConfig, log: LogFn) -> Result<StreamHandle, String> {
    let preferred_host = config
        .preferred_gateway
        .as_deref()
        .map(normalize_gateway_host)
        .filter(|h| !h.is_empty());

    let mut candidate_hosts: Vec<String> = config
        .gateways
        .iter()
        .filter_map(first_gateway_value)
        .map(|g| normalize_gateway_host(&g))
        .filter(|g| !g.is_empty())
        .collect();

    if candidate_hosts.is_empty() && preferred_host.is_none() {
        let home = config.home_url.trim_end_matches('/');
        let client = reqwest::Client::builder()
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        if let Ok(resp) = client.get(format!("{home}/api/v1/streaming/gateways")).send().await {
            if let Ok(v) = resp.json::<Value>().await {
                let arr: Vec<Value> = match &v {
                    Value::Array(a) => a.clone(),
                    Value::Object(m) => m.get("data").and_then(|d| d.as_array().cloned()).unwrap_or_default(),
                    _ => Vec::new(),
                };
                candidate_hosts.extend(
                    arr.iter()
                        .filter_map(first_gateway_value)
                        .map(|g| normalize_gateway_host(&g))
                        .filter(|g| !g.is_empty()),
                );
            }
        }
    }

    let ranked_pool = rank_gateways_by_rtt(candidate_hosts).await;
    let mut ordered_candidates: Vec<(String, Option<Duration>)> = Vec::new();
    let mut push_unique = |host: String, rtt: Option<Duration>| {
        if !host.is_empty() && !ordered_candidates.iter().any(|(h, _)| h == &host) {
            ordered_candidates.push((host, rtt));
        }
    };
    if let Some(pref) = &preferred_host {
        let known_rtt = ranked_pool.iter().find(|(h, _)| h == pref).and_then(|(_, r)| *r);
        push_unique(pref.clone(), known_rtt);
        if let Some(sib) = sibling_reserve_gateway(pref) {
            let sib_rtt = ranked_pool.iter().find(|(h, _)| h == &sib).and_then(|(_, r)| *r);
            push_unique(sib, sib_rtt);
        }
    }
    for (host, rtt) in ranked_pool {
        push_unique(host, rtt);
    }

    if ordered_candidates.is_empty() {
        return Err("Boosteroid returned no streaming gateways.".into());
    }

    let (width, height) = resolution_for_preset(config.settings.resolution)
        .unwrap_or_else(|| snap_auto_resolution(config.window_width.max(1280), config.window_height.max(720)));
    let (elected, allow_av1, allow_hevc) = elect_codec(&config.settings);
    let query = config.session_query.trim_start_matches('?');
    let params = control_socket_query(width, height, config.settings.max_framerate, "mac", elected);

    let mut connected_ws = None;
    let mut last_ws_err = String::new();
    for (host, probed_rtt) in ordered_candidates {
        let ws_url = format!("wss://{host}/?{query}&{params}");
        match open_tuned_control_ws(&host, &ws_url).await {
            Ok((ws, connect_rtt)) => {
                connected_ws = Some((host, Some(probed_rtt.unwrap_or(connect_rtt)), ws));
                break;
            }
            Err(e) => {
                log(format!("[stream] gateway candidate failed: {e}"));
                last_ws_err = e;
            }
        }
    }

    let (gateway_host, gateway_rtt, ws_stream) = connected_ws.ok_or_else(|| {
        if last_ws_err.is_empty() {
            "Failed to open control socket to any gateway.".to_string()
        } else {
            last_ws_err
        }
    })?;

    log(format!(
        "[stream] gateway {gateway_host} (tcp_rtt={:?}) session {} elected={elected:?} ({width}x{height}@{})",
        gateway_rtt,
        config.session_id,
        config.settings.max_framerate
    ));

    let runtime: Arc<dyn Runtime> = Arc::new(LowLatencyRuntime::new());
    let (disconnect_tx, disconnect_rx) = watch::channel(false);
    let initial_bitrate_mbps = clamp_bitrate_mbps(config.settings.max_bitrate_mbps);
    let stats = Arc::new(SharedStats::new());
    stats.update(|s| {
        s.session_id = config.session_id.clone();
        s.gateway_host = gateway_host.clone();
        s.gateway_rtt_ms = gateway_rtt.map(|d| d.as_secs_f64() * 1000.0);
        s.codec = format!("{elected:?}");
        s.ws_open = true;
        s.auto_prevent_inactivity = config.auto_prevent_inactivity;
        s.target_bitrate_mbps = initial_bitrate_mbps;
        s.mic_enabled = config.settings.microphone_enabled;
        s.mic_muted = config.microphone_muted;
    });

    let cursor_visible = Arc::new(AtomicBool::new(true));
    let cursor_generation = Arc::new(AtomicU64::new(1));
    let cursor_notify: CursorNotifySlot = Arc::new(StdMutex::new(None));

    let inner = Arc::new(SessionInner {
        rest: GatewayRest::new(&gateway_host),
        peer_id: uuid::Uuid::new_v4().to_string(),
        input: InputSender::new(),
        stats: stats.clone(),
        cursor: Arc::new(StdMutex::new(CursorShared::default())),
        cursor_visible: cursor_visible.clone(),
        cursor_generation: cursor_generation.clone(),
        cursor_notify: cursor_notify.clone(),
        controller_ids: Arc::new(StdMutex::new(HashMap::new())),
        slot: FrameSlot::new(),
        frames_received: AtomicU64::new(0),
        audio_out: StdMutex::new(None),
        audio_last_stats: StdMutex::new(AudioOutputStats::default()),
        audio_reopen_in_flight: AtomicBool::new(false),
        audio_opus_pt: AtomicU8::new(111),
        audio_red_pt: AtomicU8::new(0),
        audio_output_device: StdMutex::new(config.audio_output_device.clone()),
        audio_input_device: StdMutex::new(config.audio_input_device.clone()),
        mic: StdMutex::new(None),
        mic_track: StdMutex::new(None),
        mic_stop_tx: StdMutex::new(None),
        mic_enabled: AtomicBool::new(config.settings.microphone_enabled),
        started_webrtc: AtomicBool::new(false),
        ice_connected: AtomicBool::new(false),
        auto_prevent_inactivity: AtomicBool::new(config.auto_prevent_inactivity),
        target_bitrate_mbps: AtomicU32::new(initial_bitrate_mbps),
        mic_muted: Arc::new(AtomicBool::new(config.microphone_muted)),
        gateway_codec: StdMutex::new(String::new()),
        elected,
        allow_av1,
        allow_hevc,
        pc: StdMutex::new(None),
        runtime,
        disconnect_tx,
        log: log.clone(),
        config: config.clone(),
    });

    let (mut ws_sink, mut ws_source) = ws_stream.split();
    log("[stream] control socket connected (TCP_NODELAY + QoS)".into());

    {
        let mut ws_rx = inner.input.attach_ws_lane();
        tokio::spawn(async move {
            while let Some(first) = ws_rx.recv().await {
                if ws_sink
                    .feed(tokio_tungstenite::tungstenite::Message::Text(first.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                for _ in 0..15 {
                    let Some(more) = ws_rx.try_recv() else { break };
                    if ws_sink
                        .feed(tokio_tungstenite::tungstenite::Message::Text(more.into()))
                        .await
                        .is_err()
                    {
                        let _ = ws_sink.close().await;
                        return;
                    }
                }
                if ws_sink.flush().await.is_err() {
                    break;
                }
            }
            let _ = ws_sink.close().await;
        });
    }

    {
        let inner2 = inner.clone();
        let mut disconnect_rx = disconnect_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    msg = ws_source.next() => {
                        let Some(Ok(message)) = msg else { break };
                        let tokio_tungstenite::tungstenite::Message::Text(text) = message else { continue };
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            inner2.log(format!("[control] non-JSON frame: {}", truncate_utf8(&text, 80)));
                            continue;
                        };
                        handle_control_message(&inner2, &value);
                    }
                    _ = disconnect_rx.changed() => {
                        if *disconnect_rx.borrow() { break; }
                    }
                }
            }
            let local_disconnect = inner2.disconnected();
            inner2.stats.update(|s| {
                s.ws_open = false;
                s.inactivity_deadline = None;
                if !local_disconnect && s.end_reason.is_none() && s.setup_error.is_none() {
                    s.end_reason = Some("Session ended or control connection closed.".to_string());
                }
            });
            inner2.log(format!(
                "[stream] control socket closed (local_disconnect={local_disconnect})"
            ));
        });
    }

    Ok(StreamHandle {
        slot: inner.slot.clone(),
        stats: inner.stats.clone(),
        cursor: inner.cursor.clone(),
        cursor_visible,
        cursor_generation,
        cursor_notify,
        input: inner.input.clone(),
        controller_ids: inner.controller_ids.clone(),
        inner,
    })
}

pub fn parse_activity_timeout_secs(msg: &Value) -> u32 {
    let raw = msg
        .get("time")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
    let secs = match raw {
        Some(0) | None => 120,
        // WHY: gateway activity warnings send minutes for small values (<= 15) and seconds otherwise.
        Some(v) if v <= 15 => v * 60,
        Some(v) => v,
    };
    secs.clamp(10, 900) as u32
}

fn handle_control_message(inner: &Arc<SessionInner>, msg: &Value) {
    let ty = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let action = msg.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match (ty, action) {
        ("settings", "webrtc") => {
            let inner2 = inner.clone();
            let inner_log = inner2.clone();
            tokio::spawn(async move {
                if let Err(e) = start_webrtc(inner2).await {
                    inner_log.stats.update(|s| s.setup_error = Some(e.clone()));
                    inner_log.log(format!("[webrtc] setup failed: {e}"));
                }
            });
        }
        ("stream", "getstatus") => send_gateway_status(inner),
        ("stream", "setstatus") => {
            if let Some(codec) = msg.get("value").and_then(|v| v.get("codec")).and_then(|v| v.as_str()) {
                inner.stats.update(|s| s.codec = codec.to_ascii_uppercase());
                inner.log(format!("[stream] gateway setstatus codec={codec}"));
            }
        }
        ("stream", "bitrate") | ("event", "ping") => {
            if let Some(t) = msg.get("time").and_then(|v| v.as_f64()) {
                let rtt = inner.input.resolve_rtt_ms(t);
                inner.stats.update(|s| {
                    s.gateway_rtt_ms = Some(match s.gateway_rtt_ms {
                        Some(prev) => prev * 0.7 + rtt * 0.3,
                        None => rtt,
                    });
                });
            }
        }
        ("stream", "framerate") => {}
        ("message", "activity") | ("settings", "activity") => {
            let secs = parse_activity_timeout_secs(msg);
            if inner.auto_prevent_inactivity.load(Ordering::Acquire) {
                send_im_here(inner, "auto-prevent inactivity");
                spawn_anti_idle_pulse(inner.clone());
            } else if inner.input.recently_active(Duration::from_secs(30)) {
                send_im_here(inner, "user active");
            } else {
                inner.stats.update(|s| {
                    s.inactivity_deadline = Some(Instant::now() + Duration::from_secs(secs as u64));
                    s.inactivity_total_secs = secs;
                });
                inner.log(format!(
                    "[stream] server inactivity warning received (raw={:?} -> {secs}s)",
                    msg.get("time")
                ));
            }
        }
        ("settings", "terminating")
        | ("message", "terminating")
        | ("message", "disconnect")
        | ("stream", "terminating") => {
            let reason = msg
                .get("value")
                .or_else(|| msg.get("message"))
                .or_else(|| msg.get("reason"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| format!("Session ended: {s}"))
                .unwrap_or_else(|| "Session ended by Boosteroid server.".to_string());
            inner.log(format!("[stream] remote terminate notice: {reason}"));
            inner.stats.update(|s| {
                s.inactivity_deadline = None;
                if s.end_reason.is_none() {
                    s.end_reason = Some(reason);
                }
            });
        }
        ("cursor", _) => handle_cursor_message(inner, msg),
        ("controller", "connected") => {
            if let (Some(name), Some(id)) = (
                msg.get("name").and_then(|v| v.as_str()),
                msg.get("id").and_then(|v| v.as_u64()),
            ) {
                inner.controller_ids.lock().unwrap().insert(name.to_string(), id);
            }
        }
        ("controller", "rumble") => {}
        ("settings", "streamIds") => {
            inner.log("[control] legacy Janus streamIds ignored (WebRTC path active)".into());
        }
        ("mouse", _) | ("keyboard", _) | ("controller", _) => {
            if let Some(t) = msg.get("time").and_then(|v| v.as_f64()) {
                let rtt = inner.input.resolve_rtt_ms(t);
                inner.stats.update(|s| {
                    s.input_rtt_ms = Some(match s.input_rtt_ms {
                        Some(prev) => prev * 0.7 + rtt * 0.3,
                        None => rtt,
                    });
                });
            }
        }
        _ => {
            inner.log(format!("[control] {}", serde_json::to_string(msg).unwrap_or_default()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quasar_protocol::input::mouse_move;

    #[test]
    fn rfc2198_red_contiguous_headers_and_blocks() {
        let red_data = [1u8, 2, 3, 4];
        let prim_data = [9u8, 8, 7];
        let ts_off: u32 = 960;
        let b0 = 0x80 | 111u8;
        let b1 = ((ts_off >> 6) & 0xFF) as u8;
        let b2 = (((ts_off & 0x3F) << 2) as u8) | (((red_data.len() >> 8) & 0x03) as u8);
        let b3 = (red_data.len() & 0xFF) as u8;
        let prim_hdr = 111u8;

        let mut payload = vec![b0, b1, b2, b3, prim_hdr];
        payload.extend_from_slice(&red_data);
        payload.extend_from_slice(&prim_data);

        let parsed = parse_rfc2198_red(&payload).expect("rfc2198");
        assert_eq!(parsed.redundant.len(), 1);
        assert_eq!(parsed.redundant[0].payload_type, 111);
        assert_eq!(parsed.redundant[0].ts_offset, 960);
        assert_eq!(parsed.redundant[0].data, &red_data);
        assert_eq!(parsed.primary_pt, 111);
        assert_eq!(parsed.primary, &prim_data);
    }

    #[test]
    fn input_rtt_tagging_and_monotonic_probe_resolution() {
        let sender = InputSender::new();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        sender.attach_ws(tx);
        for _ in 0..30 {
            sender.send_event(mouse_move(0.5, 0.5, 1, -1, false));
        }
        let mut last = String::new();
        while let Ok(m) = rx.try_recv() {
            last = m;
        }
        let parsed: Value = serde_json::from_str(&last).expect("json");
        let t = parsed["time"].as_f64().expect("30th event should carry RTT time");
        let rtt = sender.resolve_rtt_ms(t);
        assert!((0.0..500.0).contains(&rtt));
    }

    #[test]
    fn send_fast_matches_send_event_and_records_cursor_and_dc() {
        let sender = InputSender::new();
        let mut ws_rx = sender.attach_ws_lane();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.75,
            y: 0.25,
            offset_x: 4,
            offset_y: -3,
            is_visible: false,
        });
        assert_eq!(sender.last_cursor_pos(), (0.75, 0.25));
        assert!(sender.recently_active(Duration::from_secs(5)));

        // Continuous motion is DC-only when dc_open is true (default).
        assert!(ws_rx.try_recv().is_none());
        let dc: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc")).unwrap();
        assert_eq!(dc["type"], "mouse");
        assert_eq!(dc["action"], "move");
        assert_eq!(dc["X"], 0.75);
        assert_eq!(dc["Y"], 0.25);
        assert_eq!(dc["offsetX"], 4);
        assert_eq!(dc["offsetY"], -3);
        assert_eq!(dc["isVisible"], false);
        assert_eq!(dc["from_udp"], true);

        // Discrete events go to both WS and DC with matching id_cmd.
        sender.send_fast(FastDeviceOp::MouseButton { is_pressed: true, btn: 0 });
        let ws: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws")).unwrap();
        let dc_btn: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc btn")).unwrap();
        assert_eq!(ws["type"], "mouse");
        assert_eq!(ws["action"], "button");
        assert_eq!(ws["from_udp"], false);
        assert_eq!(dc_btn["from_udp"], true);
        assert_eq!(ws["id_cmd"], dc_btn["id_cmd"]);
    }

    #[test]
    fn dc_not_queued_before_open() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.send_event(mouse_move(0.1, 0.2, 5, 5, false));
        assert!(dc_rx.try_recv().is_none());

        sender.set_dc_open(true);
        sender.send_event(mouse_move(0.1, 0.2, 5, 5, false));
        let msg = dc_rx.try_recv().expect("sent once open");
        assert!(msg.contains("\"from_udp\":true"));
    }

    #[test]
    fn synthetic_op_does_not_mask_idle_time() {
        let sender = InputSender::new();
        let (ws_tx, mut ws_rx) = mpsc::unbounded_channel::<String>();
        sender.attach_ws(ws_tx);

        assert!(!sender.recently_active(Duration::from_secs(60)));
        sender.send_synthetic_op(FastDeviceOp::MouseMove {
            x: 0.5,
            y: 0.5,
            offset_x: 0,
            offset_y: 0,
            is_visible: true,
        });
        assert!(
            !sender.recently_active(Duration::from_secs(60)),
            "synthetic op must not reset real user activity timer"
        );
        let msg = ws_rx.try_recv().expect("synthetic op sent");
        let parsed: Value = serde_json::from_str(&msg).expect("json");
        assert_eq!(parsed["type"], "mouse");
        assert_eq!(parsed["action"], "move");
        assert_eq!(parsed["offsetX"], 0);
        assert_eq!(parsed["offsetY"], 0);
    }

    #[test]
    fn live_bitrate_and_mic_wire_messages() {
        let low = build_bitrate_max_message(1);
        assert_eq!(low["type"], "stream");
        assert_eq!(low["action"], "bitrate_max");
        assert_eq!(low["value"], 3_000_000);

        let mid = build_bitrate_max_message(45);
        assert_eq!(mid["value"], 45_000_000);

        let high = build_bitrate_max_message(999);
        assert_eq!(high["value"], 80_000_000);

        let mic_on = build_microphone_toggle_message(true);
        assert_eq!(mic_on["type"], "settings");
        assert_eq!(mic_on["action"], "microphone");
        assert_eq!(mic_on["value"], true);

        let mic_off = build_microphone_toggle_message(false);
        assert_eq!(mic_off["value"], false);
    }

    #[test]
    fn activity_timeout_parses_minutes_and_seconds() {
        assert_eq!(parse_activity_timeout_secs(&json!({"time": 2})), 120);
        assert_eq!(parse_activity_timeout_secs(&json!({"time": 1})), 60);
        assert_eq!(parse_activity_timeout_secs(&json!({"time": "5"})), 300);
        assert_eq!(parse_activity_timeout_secs(&json!({"time": 0})), 120);
        assert_eq!(parse_activity_timeout_secs(&json!({})), 120);
        assert_eq!(parse_activity_timeout_secs(&json!({"time": 90})), 90);
        assert_eq!(parse_activity_timeout_secs(&json!({"time": 2000})), 900);
    }

    #[test]
    fn decode_queue_recovers_p_frames_after_overflow_keyframe() {
        let q = DecodeQueue::new();
        let (kf_tx, mut kf_rx) = mpsc::channel::<&'static str>(32);

        q.mark_decoder_ready();
        for i in 0..MAX_DECODE_QUEUE {
            q.push_frame(
                DecodeWork::Frame {
                    data: vec![i as u8],
                    pts: i as i64,
                    is_keyframe: false,
                    params_gen: 1,
                    params: None,
                },
                false,
                false,
                &kf_tx,
            );
        }
        q.push_frame(
            DecodeWork::Frame {
                data: vec![99],
                pts: 99,
                is_keyframe: false,
                params_gen: 1,
                params: None,
            },
            false,
            false,
            &kf_tx,
        );
        assert_eq!(kf_rx.try_recv().ok(), Some("decode queue overflow"));

        q.push_frame(
            DecodeWork::Frame {
                data: vec![100],
                pts: 100,
                is_keyframe: false,
                params_gen: 1,
                params: None,
            },
            false,
            false,
            &kf_tx,
        );
        assert_eq!(kf_rx.try_recv().ok(), Some("waiting for keyframe"));

        q.push_frame(
            DecodeWork::Frame {
                data: vec![101],
                pts: 101,
                is_keyframe: true,
                params_gen: 1,
                params: None,
            },
            true,
            false,
            &kf_tx,
        );
        q.push_frame(
            DecodeWork::Frame {
                data: vec![102],
                pts: 102,
                is_keyframe: false,
                params_gen: 1,
                params: None,
            },
            false,
            false,
            &kf_tx,
        );
        assert!(kf_rx.try_recv().is_err(), "P-frame after recovery IDR must not stay locked out");
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 101, is_keyframe: true, .. }));
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 102, is_keyframe: false, .. }));
    }

    fn queue_frame(q: &DecodeQueue, pts: i64, is_keyframe: bool, kf_tx: &mpsc::Sender<&'static str>) {
        let frame = DecodeWork::Frame { data: vec![pts as u8], pts, is_keyframe, params_gen: 1, params: None };
        q.push_frame(frame, is_keyframe, false, kf_tx);
    }

    #[test]
    fn decode_queue_reset_keeps_queued_keyframe_and_followers() {
        let q = DecodeQueue::new();
        let (kf_tx, mut kf_rx) = mpsc::channel::<&'static str>(8);
        q.mark_decoder_ready();
        queue_frame(&q, 20, true, &kf_tx);
        queue_frame(&q, 21, false, &kf_tx);
        q.push_reset();

        assert!(q.clear_to_keyframe(true));
        assert!(!q.decoder_ready.load(Ordering::Acquire));
        queue_frame(&q, 22, false, &kf_tx);
        assert!(kf_rx.try_recv().is_err());
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 20, is_keyframe: true, .. }));
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 21, .. }));
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 22, .. }));
    }

    #[test]
    fn decode_queue_reset_without_keyframe_still_waits_for_one() {
        let q = DecodeQueue::new();
        let (kf_tx, mut kf_rx) = mpsc::channel::<&'static str>(8);
        q.mark_decoder_ready();
        queue_frame(&q, 30, false, &kf_tx);

        assert!(!q.clear_to_keyframe(true));
        assert!(q.state.lock().unwrap().items.is_empty());
        queue_frame(&q, 31, false, &kf_tx);
        assert_eq!(kf_rx.try_recv().ok(), Some("waiting for keyframe"));

        queue_frame(&q, 32, true, &kf_tx);
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 32, .. }));
        assert!(!q.clear_to_keyframe(true), "a consumed keyframe must not be reused");
        q.shutdown();
        assert!(!q.clear_to_keyframe(true));
        assert!(matches!(q.pop(), DecodeWork::Shutdown));
    }

    #[test]
    fn loss_recovery_times_first_loss_to_keyframe() {
        let t0 = Instant::now();
        let mut r = LossRecovery::default();
        r.on_keyframe(t0);
        assert_eq!((r.count, r.avg_ms()), (0, 0));
        r.on_loss(t0);
        r.on_loss(t0 + Duration::from_millis(50));
        r.on_keyframe(t0 + Duration::from_millis(120));
        r.on_loss(t0 + Duration::from_millis(1000));
        r.on_keyframe(t0 + Duration::from_millis(1080));
        assert_eq!((r.count, r.avg_ms(), r.max.as_millis()), (2, 100, 120));
    }

    #[test]
    fn decode_queue_push_reset_preserves_queued_frames() {
        let q = DecodeQueue::new();
        let (kf_tx, _kf_rx) = mpsc::channel::<&'static str>(8);
        q.mark_decoder_ready();
        q.push_frame(
            DecodeWork::Frame {
                data: vec![1],
                pts: 10,
                is_keyframe: false,
                params_gen: 1,
                params: None,
            },
            false,
            false,
            &kf_tx,
        );
        q.push_reset();
        assert!(matches!(q.pop(), DecodeWork::ForceReset));
        assert!(matches!(q.pop(), DecodeWork::Frame { pts: 10, .. }));
    }

    #[test]
    fn decode_queue_caps_at_four_and_overflows_on_fifth_p_frame() {
        const _: () = assert!(MAX_DECODE_QUEUE <= 4);

        let q = DecodeQueue::new();
        let (kf_tx, mut kf_rx) = mpsc::channel::<&'static str>(8);
        q.mark_decoder_ready();

        for pts in 1..=4 {
            queue_frame(&q, pts, false, &kf_tx);
            assert!(kf_rx.try_recv().is_err(), "frame {pts} should not overflow decode queue");
        }
        assert_eq!(q.state.lock().unwrap().items.len(), 4);

        queue_frame(&q, 5, false, &kf_tx);
        assert_eq!(kf_rx.try_recv().ok(), Some("decode queue overflow"));
        assert!(q.state.lock().unwrap().items.is_empty());
        assert!(q.state.lock().unwrap().need_keyframe);
    }

    fn make_cur_with_png_bytes(dir_w: u8, dir_h: u8, hx: u16, hy: u16, png_bytes: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend(0u16.to_le_bytes());
        data.extend(2u16.to_le_bytes());
        data.extend(1u16.to_le_bytes());
        data.push(dir_w);
        data.push(dir_h);
        data.push(0);
        data.push(0);
        data.extend(hx.to_le_bytes());
        data.extend(hy.to_le_bytes());
        data.extend((png_bytes.len() as u32).to_le_bytes());
        data.extend(22u32.to_le_bytes());
        data.extend(png_bytes);
        data
    }

    fn encode_rgba_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
        let mut out = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut out);
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        out
    }

    #[test]
    fn cursor_message_decodes_png_to_cached_rgba_and_clamps_hotspot() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let png = encode_rgba_png(4, 3, [10, 20, 30, 255]);
        // Directory advertises 32x32 with hotspot (12, 9), larger than the actual 4x3 PNG.
        let cur = make_cur_with_png_bytes(32, 32, 12, 9, &png);
        let b64 = STANDARD.encode(&cur);

        let cursor = StdMutex::new(CursorShared::default());
        let visible = AtomicBool::new(true);

        let msg = json!({
            "type": "cursor",
            "name": "arrow",
            "resource": b64,
            "zipped": false,
        });
        let (changed, missing) = apply_cursor_message(&cursor, &visible, &msg);
        assert!(changed);
        assert_eq!(missing, None);

        let first_arc = {
            let guard = cursor.lock().unwrap();
            assert_eq!(guard.name.as_deref(), Some("arrow"));
            assert_eq!(guard.image_name.as_deref(), Some("arrow"));
            let cached = guard.cache.get("arrow").expect("cached arrow cursor");
            assert_eq!(cached.width, 4);
            assert_eq!(cached.height, 3);
            assert_eq!(cached.hotspot_x, 3);
            assert_eq!(cached.hotspot_y, 2);
            match &cached.data {
                CursorImageData::Rgba { width, height, pixels } => {
                    assert_eq!((*width, *height), (4, 3));
                    assert_eq!(pixels.len(), 4 * 3 * 4);
                    assert_eq!(&pixels[0..4], &[10, 20, 30, 255]);
                }
                CursorImageData::Png(_) => panic!("expected PNG cursor to be decoded to RGBA"),
            }
            Arc::clone(cached)
        };

        // Switch away and back by name only: must reuse the exact Arc<CursorImage> without copying pixels.
        let _ = apply_cursor_message(&cursor, &visible, &json!({ "type": "cursor", "name": "default" }));
        let (changed_back, missing_back) =
            apply_cursor_message(&cursor, &visible, &json!({ "type": "cursor", "name": "arrow" }));
        assert!(changed_back);
        assert_eq!(missing_back, None);
        let guard = cursor.lock().unwrap();
        let active = guard.image.as_ref().expect("active arrow cursor");
        assert!(Arc::ptr_eq(&first_arc, active), "cache hit should reuse Arc<CursorImage>");
    }

    #[test]
    fn cursor_message_drops_malformed_png_without_panicking() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let cur = make_cur_with_png_bytes(16, 16, 1, 1, b"\x89PNG\r\n\x1a\nnot-a-valid-png");
        let b64 = STANDARD.encode(&cur);

        let cursor = StdMutex::new(CursorShared::default());
        let visible = AtomicBool::new(true);

        let msg = json!({
            "type": "cursor",
            "name": "broken",
            "resource": b64,
            "zipped": false,
        });
        let (_changed, missing) = apply_cursor_message(&cursor, &visible, &msg);
        assert_eq!(missing.as_deref(), Some("broken"));
        let guard = cursor.lock().unwrap();
        assert!(guard.image.is_none());
        assert!(!guard.cache.contains_key("broken"));
    }

    #[test]
    fn cursor_shared_cache_evicts_lru_beyond_capacity() {
        let mut shared = CursorShared::default();
        let make_img = |val: u8| {
            Arc::new(CursorImage {
                hotspot_x: 0,
                hotspot_y: 0,
                width: 1,
                height: 1,
                data: CursorImageData::Rgba {
                    width: 1,
                    height: 1,
                    pixels: vec![val, 0, 0, 255],
                },
            })
        };

        for i in 0..CURSOR_CACHE_CAPACITY {
            shared.insert_cached(format!("cur_{i}"), make_img(i as u8));
        }
        assert_eq!(shared.cache.len(), CURSOR_CACHE_CAPACITY);

        // Touch cur_0 so cur_1 becomes the least-recently-used entry.
        assert!(shared.get_cached("cur_0").is_some());
        shared.insert_cached("cur_overflow".to_string(), make_img(255));

        assert_eq!(shared.cache.len(), CURSOR_CACHE_CAPACITY);
        assert!(shared.cache.contains_key("cur_0"), "recently used entry must stay");
        assert!(!shared.cache.contains_key("cur_1"), "least-recently-used entry must be evicted");
        assert!(shared.cache.contains_key("cur_overflow"));
    }

    #[test]
    fn continuous_motion_routes_dc_only_when_open_and_ws_fallback_when_closed() {
        let sender = InputSender::new();
        let mut ws_rx = sender.attach_ws_lane();
        let mut dc_rx = sender.attach_dc_lane();

        // dc_open == true -> MouseMove and ControllerAxes go only to DC.
        sender.set_dc_open(true);
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.4,
            y: 0.6,
            offset_x: 3,
            offset_y: -2,
            is_visible: false,
        });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 0, value: 16000 });
        assert!(ws_rx.try_recv().is_none(), "continuous motion must not enqueue on ws_tx when dc_open");

        let m1: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc move")).unwrap();
        let m2: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc axis")).unwrap();
        assert_eq!(m1["action"], "move");
        assert_eq!(m1["from_udp"], true);
        assert_eq!(m2["action"], "axes");
        assert_eq!(m2["from_udp"], true);
        assert!(dc_rx.try_recv().is_none());

        // Runtime fallback toggle duplicates continuous motion onto WS as well.
        sender.set_duplicate_motion_to_ws(true);
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.5,
            y: 0.5,
            offset_x: 1,
            offset_y: 1,
            is_visible: true,
        });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 1, value: -8000 });
        let ws_mv: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws dup move")).unwrap();
        let ws_ax: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws dup axis")).unwrap();
        let dc_mv: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc dup move")).unwrap();
        let dc_ax: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc dup axis")).unwrap();
        assert_eq!(ws_mv["from_udp"], false);
        assert_eq!(ws_ax["from_udp"], false);
        assert_eq!(dc_mv["from_udp"], true);
        assert_eq!(dc_ax["from_udp"], true);
        sender.set_duplicate_motion_to_ws(false);

        // dc_open == false -> continuous motion falls back to WS.
        sender.set_dc_open(false);
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.2,
            y: 0.3,
            offset_x: 7,
            offset_y: -4,
            is_visible: true,
        });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 2, axes: 3, value: 4096 });
        assert!(dc_rx.try_recv().is_none());
        let fb_mv: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws fallback move")).unwrap();
        let fb_ax: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws fallback axis")).unwrap();
        assert_eq!(fb_mv["action"], "move");
        assert_eq!(fb_mv["from_udp"], false);
        assert_eq!(fb_ax["action"], "axes");
        assert_eq!(fb_ax["from_udp"], false);
    }

    #[test]
    fn discrete_events_mandatorily_mirror_to_dc_high_priority_and_survive_bursty_motion() {
        let sender = InputSender::new();
        let mut ws_rx = sender.attach_ws_lane();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        // Flood 1000 Hz bursty motion interspersed with all 5 discrete variants.
        let discrete_ops = [
            FastDeviceOp::MouseButton { is_pressed: true, btn: 0 },
            FastDeviceOp::KeyboardButton { code: 0x57, is_pressed: true },
            FastDeviceOp::MouseWheel { delta_y: 1 },
            FastDeviceOp::ControllerButton { id: 1, button: 0, value: 1.0 },
            FastDeviceOp::ControllerPad { id: 1, hat: 4 },
        ];

        for i in 0..500 {
            sender.send_fast(FastDeviceOp::MouseMove {
                x: 0.5,
                y: 0.5,
                offset_x: 1,
                offset_y: -1,
                is_visible: false,
            });
            sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 0, value: i });
            if i < discrete_ops.len() as i32 {
                sender.send_fast(discrete_ops[i as usize]);
            }
        }

        // All 5 discrete events must arrive on WS with zero motion frames.
        let mut ws_msgs = Vec::new();
        while let Some(m) = ws_rx.try_recv() {
            ws_msgs.push(serde_json::from_str::<Value>(&m).unwrap());
        }
        assert_eq!(ws_msgs.len(), 5);
        for msg in &ws_msgs {
            assert_eq!(msg["from_udp"], false);
            assert_ne!(msg["action"], "move");
            assert_ne!(msg["action"], "axes");
        }

        // On DC, all 5 discrete events must survive (zero drops) and drain ahead of trailing motion.
        let mut dc_msgs = Vec::new();
        while let Some(m) = dc_rx.try_recv() {
            dc_msgs.push(serde_json::from_str::<Value>(&m).unwrap());
        }
        let dc_discrete: Vec<&Value> = dc_msgs
            .iter()
            .filter(|v| v["action"] != "move" && v["action"] != "axes")
            .collect();
        assert_eq!(dc_discrete.len(), 5, "bursty motion must never drop or evict discrete events");
        for msg in &dc_discrete {
            assert_eq!(msg["from_udp"], true);
        }

        // The last two DC messages should be the trailing coalesced MouseMove and ControllerAxes.
        let last_two = &dc_msgs[dc_msgs.len() - 2..];
        assert_eq!(last_two[0]["action"], "move");
        assert_eq!(last_two[1]["action"], "axes");
        assert_eq!(last_two[1]["value"], 499);
    }

    #[test]
    fn mouse_move_coalesces_deltas_when_is_visible_matches_and_preserves_rtt_tag() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        // Send 32 matching MouseMove events so the 30th carries an RTT probe tag and 31-32 coalesce after it.
        for i in 1..=32i64 {
            sender.send_fast(FastDeviceOp::MouseMove {
                x: i as f64 / 100.0,
                y: (i * 2) as f64 / 100.0,
                offset_x: 2,
                offset_y: -3,
                is_visible: false,
            });
        }

        let msg: Value = serde_json::from_str(&dc_rx.try_recv().expect("single coalesced move")).unwrap();
        assert!(dc_rx.try_recv().is_none(), "all 32 matching moves should coalesce into 1");
        assert_eq!(msg["X"], 0.32);
        assert_eq!(msg["Y"], 0.64);
        assert_eq!(msg["offsetX"], 64);
        assert_eq!(msg["offsetY"], -96);
        assert_eq!(msg["isVisible"], false);
        assert_eq!(msg["from_udp"], true);
        let t = msg["time"].as_f64().expect("coalesced move must preserve RTT probe tag");
        let rtt = sender.resolve_rtt_ms(t);
        assert!((0.0..500.0).contains(&rtt));
    }

    #[test]
    fn mouse_move_flushes_on_is_visible_transition_without_coalescing_across_boundary() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        // Two unlocked moves (is_visible: true).
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.1,
            y: 0.2,
            offset_x: 5,
            offset_y: 6,
            is_visible: true,
        });
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.3,
            y: 0.4,
            offset_x: 7,
            offset_y: -2,
            is_visible: true,
        });
        // Cursor locks (is_visible: false) — must flush the visible move first!
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.3,
            y: 0.4,
            offset_x: 10,
            offset_y: 20,
            is_visible: false,
        });
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.3,
            y: 0.4,
            offset_x: -3,
            offset_y: 5,
            is_visible: false,
        });

        let first: Value = serde_json::from_str(&dc_rx.try_recv().expect("flushed visible move")).unwrap();
        let second: Value = serde_json::from_str(&dc_rx.try_recv().expect("locked move")).unwrap();
        assert!(dc_rx.try_recv().is_none());

        assert_eq!(first["isVisible"], true);
        assert_eq!(first["X"], 0.3);
        assert_eq!(first["Y"], 0.4);
        assert_eq!(first["offsetX"], 12);
        assert_eq!(first["offsetY"], 4);

        assert_eq!(second["isVisible"], false);
        assert_eq!(second["offsetX"], 7);
        assert_eq!(second["offsetY"], 25);
    }

    #[test]
    fn mouse_button_and_wheel_flush_pending_move_ahead_while_keyboard_does_not() {
        let sender = InputSender::new();
        let mut ws_rx = sender.attach_ws_lane();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        // 1. DC active: MouseMove -> MouseMove -> MouseButton flushes move ahead of button on DC.
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.2, y: 0.2, offset_x: 3, offset_y: 1, is_visible: true });
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.6, y: 0.7, offset_x: 4, offset_y: 2, is_visible: true });
        sender.send_fast(FastDeviceOp::MouseButton { is_pressed: true, btn: 0 });

        let dc1: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc flushed move")).unwrap();
        let dc2: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc button")).unwrap();
        assert!(dc_rx.try_recv().is_none());
        assert_eq!(dc1["action"], "move");
        assert_eq!(dc1["X"], 0.6);
        assert_eq!(dc1["offsetX"], 7);
        assert_eq!(dc1["offsetY"], 3);
        assert_eq!(dc2["action"], "button");

        // WS only receives the button (no motion frame when dc_open == true).
        let ws1: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws button")).unwrap();
        assert_eq!(ws1["action"], "button");
        assert!(ws_rx.try_recv().is_none());

        // 2. DC active: MouseMove -> MouseWheel flushes move ahead of wheel on DC.
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.8, y: 0.1, offset_x: -2, offset_y: 5, is_visible: true });
        sender.send_fast(FastDeviceOp::MouseWheel { delta_y: -1 });
        let dc_mv: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc flushed move before wheel")).unwrap();
        let dc_wh: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc wheel")).unwrap();
        assert_eq!(dc_mv["action"], "move");
        assert_eq!(dc_wh["action"], "wheel");
        let _ = ws_rx.try_recv(); // drain wheel from ws

        // 3. DC active: MouseMove -> KeyboardButton -> MouseMove must NOT flush move ahead of key.
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.1, y: 0.1, offset_x: 2, offset_y: 0, is_visible: false });
        sender.send_fast(FastDeviceOp::KeyboardButton { code: 0x41, is_pressed: true });
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.2, y: 0.2, offset_x: 3, offset_y: 0, is_visible: false });

        let dc_k1: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc key first")).unwrap();
        let dc_m1: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc coalesced move after key")).unwrap();
        assert!(dc_rx.try_recv().is_none());
        assert_eq!(dc_k1["type"], "keyboard");
        assert_eq!(dc_k1["action"], "button");
        assert_eq!(dc_m1["action"], "move");
        assert_eq!(dc_m1["offsetX"], 5, "moves before and after KeyboardButton should coalesce");
        let _ = ws_rx.try_recv(); // drain key from ws

        // 4. Fallback mode (dc_open == false): MouseMove -> MouseButton flushes move ahead on ws_tx.
        sender.set_dc_open(false);
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.4, y: 0.5, offset_x: 6, offset_y: -1, is_visible: true });
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.5, y: 0.6, offset_x: 4, offset_y: 2, is_visible: true });
        sender.send_fast(FastDeviceOp::MouseButton { is_pressed: true, btn: 2 });

        let ws_mv: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws flushed move")).unwrap();
        let ws_btn: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws button")).unwrap();
        assert!(ws_rx.try_recv().is_none());
        assert_eq!(ws_mv["action"], "move");
        assert_eq!(ws_mv["offsetX"], 10);
        assert_eq!(ws_mv["offsetY"], 1);
        assert_eq!(ws_mv["from_udp"], false);
        assert_eq!(ws_btn["action"], "button");
        assert_eq!(ws_btn["btn"], 2);

        // 5. Fallback mode (dc_open == false): MouseMove -> MouseWheel flushes move ahead on ws_tx.
        sender.send_fast(FastDeviceOp::MouseMove { x: 0.7, y: 0.8, offset_x: -3, offset_y: 4, is_visible: true });
        sender.send_fast(FastDeviceOp::MouseWheel { delta_y: 1 });
        let ws_mv2: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws flushed move before wheel")).unwrap();
        let ws_wh2: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws wheel")).unwrap();
        assert!(ws_rx.try_recv().is_none());
        assert_eq!(ws_mv2["action"], "move");
        assert_eq!(ws_mv2["from_udp"], false);
        assert_eq!(ws_wh2["action"], "wheel");
        assert_eq!(ws_wh2["from_udp"], false);
    }

    #[test]
    fn synthetic_keepalive_routes_to_active_transport_without_masking_idle() {
        let sender = InputSender::new();
        let mut ws_rx = sender.attach_ws_lane();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        assert!(!sender.recently_active(Duration::from_secs(60)));
        sender.send_synthetic_op(FastDeviceOp::KeyboardButton { code: 0x7E, is_pressed: true });
        sender.send_synthetic_op(FastDeviceOp::MouseMove {
            x: 0.5,
            y: 0.5,
            offset_x: 1,
            offset_y: 0,
            is_visible: true,
        });
        assert!(!sender.recently_active(Duration::from_secs(60)));

        // WS gets only the synthetic KeyboardButton, DC gets both KeyboardButton and MouseMove.
        let ws_key: Value = serde_json::from_str(&ws_rx.try_recv().expect("ws key")).unwrap();
        assert_eq!(ws_key["type"], "keyboard");
        assert_eq!(ws_key["from_udp"], false);
        assert!(ws_rx.try_recv().is_none());

        let dc_key: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc key")).unwrap();
        let dc_mv: Value = serde_json::from_str(&dc_rx.try_recv().expect("dc move")).unwrap();
        assert_eq!(dc_key["type"], "keyboard");
        assert_eq!(dc_key["from_udp"], true);
        assert_eq!(dc_mv["action"], "move");
        assert_eq!(dc_mv["from_udp"], true);
    }

    #[test]
    fn controller_axes_coalesce_independently_per_id_and_axis() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 0, value: 100 });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 1, value: -200 });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 2, axes: 0, value: 300 });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 0, value: 500 });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 2, value: 32767 });
        sender.send_fast(FastDeviceOp::ControllerAxes { id: 1, axes: 1, value: -900 });

        let mut received = Vec::new();
        while let Some(m) = dc_rx.try_recv() {
            let v: Value = serde_json::from_str(&m).unwrap();
            received.push((
                v["id"].as_u64().unwrap(),
                v["axes"].as_u64().unwrap() as usize,
                v["value"].as_i64().unwrap() as i32,
            ));
        }

        assert_eq!(
            received,
            vec![
                (1, 0, 500),
                (1, 1, -900),
                (2, 0, 300),
                (1, 2, 32767),
            ]
        );
    }

    #[test]
    fn parse_env_bool_handles_truthy_and_falsy_values() {
        for v in ["1", "true", "TRUE", "yes", "On", " true "] {
            assert!(parse_env_bool(v), "expected {v:?} to be true");
        }
        for v in ["", "0", "false", "no", "off", "random"] {
            assert!(!parse_env_bool(v), "expected {v:?} to be false");
        }
    }

    #[tokio::test]
    async fn input_lane_receiver_wakes_immediately_and_closes_cleanly() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);

        let sender_bg = sender.clone();
        let producer = tokio::spawn(async move {
            sender_bg.send_fast(FastDeviceOp::MouseMove {
                x: 0.5,
                y: 0.5,
                offset_x: 3,
                offset_y: 4,
                is_visible: false,
            });
            sender_bg.close_dc();
        });

        let msg = dc_rx.recv().await.expect("should receive motion message");
        let v: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["action"], "move");
        assert_eq!(v["offsetX"], 3);
        assert_eq!(v["offsetY"], 4);

        producer.await.unwrap();
        assert!(dc_rx.recv().await.is_none(), "receiver must return None after close_dc");
    }

    #[tokio::test]
    async fn dc_motion_pacing_leading_edge_and_coalescing() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);
        let interval = Duration::from_millis(20);

        let t0 = Instant::now();
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.1,
            y: 0.1,
            offset_x: 2,
            offset_y: -1,
            is_visible: false,
        });
        let first: Value = serde_json::from_str(&dc_rx.recv_paced(interval).await.expect("leading edge")).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(10), "leading edge motion must send immediately");
        assert_eq!(first["offsetX"], 2);
        assert_eq!(first["offsetY"], -1);

        let burst_start = Instant::now();
        for i in 1..=10i64 {
            sender.send_fast(FastDeviceOp::MouseMove {
                x: 0.1 + i as f64 * 0.01,
                y: 0.2,
                offset_x: 3,
                offset_y: -2,
                is_visible: false,
            });
        }
        let coalesced: Value = serde_json::from_str(&dc_rx.recv_paced(interval).await.expect("paced burst")).unwrap();
        assert!(burst_start.elapsed() >= Duration::from_millis(15), "subsequent burst should wait for pacing window");
        assert_eq!(coalesced["offsetX"], 30);
        assert_eq!(coalesced["offsetY"], -20);
        assert!(dc_rx.try_recv().is_none());
    }

    #[tokio::test]
    async fn dc_motion_pacing_discrete_bypasses_and_flushes_immediately() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);
        let interval = Duration::from_millis(80);

        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.2,
            y: 0.2,
            offset_x: 1,
            offset_y: 1,
            is_visible: false,
        });
        let _ = dc_rx.recv_paced(interval).await.expect("leading move");

        let t0 = Instant::now();
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.5,
            y: 0.5,
            offset_x: 7,
            offset_y: -4,
            is_visible: false,
        });
        sender.send_fast(FastDeviceOp::MouseButton { is_pressed: true, btn: 0 });

        let mv: Value = serde_json::from_str(&dc_rx.recv_paced(interval).await.expect("flushed move")).unwrap();
        let btn: Value = serde_json::from_str(&dc_rx.recv_paced(interval).await.expect("button")).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(25), "discrete click must flush pending move immediately");
        assert_eq!(mv["action"], "move");
        assert_eq!(mv["offsetX"], 7);
        assert_eq!(mv["offsetY"], -4);
        assert_eq!(btn["action"], "button");
    }

    #[tokio::test]
    async fn dc_motion_pacing_visibility_flip_not_delayed() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);
        let interval = Duration::from_millis(80);

        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.1,
            y: 0.1,
            offset_x: 1,
            offset_y: 0,
            is_visible: true,
        });
        let _ = dc_rx.recv_paced(interval).await.expect("leading move");

        let t0 = Instant::now();
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.3,
            y: 0.3,
            offset_x: 4,
            offset_y: 2,
            is_visible: true,
        });
        sender.send_fast(FastDeviceOp::MouseMove {
            x: 0.3,
            y: 0.3,
            offset_x: 9,
            offset_y: -3,
            is_visible: false,
        });

        let flushed: Value = serde_json::from_str(&dc_rx.recv_paced(interval).await.expect("flushed flip")).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(25), "visibility flip must flush immediately");
        assert_eq!(flushed["isVisible"], true);
        assert_eq!(flushed["offsetX"], 4);
        assert_eq!(flushed["offsetY"], 2);
    }

    #[tokio::test]
    async fn dc_motion_pacing_gamepad_axes_drain_full_snapshot_together() {
        let sender = InputSender::new();
        let mut dc_rx = sender.attach_dc_lane();
        sender.set_dc_open(true);
        let interval = Duration::from_millis(80);

        for axis in 0..4usize {
            sender.send_fast(FastDeviceOp::ControllerAxes {
                id: 1,
                axes: axis,
                value: (axis as i32 + 1) * 1000,
            });
        }

        let t0 = Instant::now();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let v: Value = serde_json::from_str(&dc_rx.recv_paced(interval).await.expect("axis")).unwrap();
            seen.push((v["axes"].as_u64().unwrap(), v["value"].as_i64().unwrap()));
        }
        assert!(t0.elapsed() < Duration::from_millis(25), "all axes from one poll tick must drain together");
        assert_eq!(seen, vec![(0, 1000), (1, 2000), (2, 3000), (3, 4000)]);
    }

    #[test]
    fn received_frame_counter_handles_marker_and_missing_marker_ts_change() {
        let mut c = ReceivedFrameCounter::default();
        assert_eq!(c.on_packet(100, false), 0);
        assert_eq!(c.on_packet(100, true), 1);
        assert_eq!(c.on_packet(100, true), 0);
        assert_eq!(c.on_packet(90, true), 0);
        assert_eq!(c.on_packet(200, false), 0);
        assert_eq!(c.on_packet(300, false), 1);
        assert_eq!(c.on_packet(300, true), 1);
        assert_eq!(c.on_packet(400, false), 0);
        assert_eq!(c.on_packet(500, true), 2);
        let mut wrap = ReceivedFrameCounter::default();
        assert_eq!(wrap.on_packet(u32::MAX - 10, true), 1);
        assert_eq!(wrap.on_packet(5, true), 1);
        assert_eq!(wrap.on_packet(u32::MAX - 10, true), 0);
    }

    #[test]
    fn parse_motion_interval_ms_clamps_and_handles_zero() {
        assert_eq!(parse_motion_interval_ms("0"), Some(Duration::ZERO));
        assert_eq!(parse_motion_interval_ms("4"), Some(Duration::from_millis(4)));
        assert_eq!(parse_motion_interval_ms(" 250 "), Some(Duration::from_millis(50)));
        assert_eq!(parse_motion_interval_ms("invalid"), None);
    }

    #[test]
    fn audio_reorder_queue_delivers_in_order_heals_reorder_wraps_and_times_out() {
        let mut q = AudioReorderQueue::new();
        let t0 = Instant::now();
        let mk = |seq: u16, ts: u32| AudioPacketItem {
            seq,
            timestamp: ts,
            payload_type: 111,
            payload: bytes::Bytes::from_static(b"opus"),
        };

        q.push(mk(100, 960), t0);
        let p0 = q.pop_ready().expect("in-order immediate");
        assert_eq!((p0.packet.seq, p0.seq_gap), (100, 0));
        assert!(q.stall_deadline().is_none());

        q.push(mk(102, 2880), t0 + Duration::from_millis(1));
        assert!(q.pop_ready().is_none());
        assert!(q.stall_deadline().is_some());

        q.push(mk(101, 1920), t0 + Duration::from_millis(4));
        let p1 = q.pop_ready().expect("healed 101");
        let p2 = q.pop_ready().expect("drained 102");
        assert_eq!((p1.packet.seq, p1.seq_gap), (101, 0));
        assert_eq!((p2.packet.seq, p2.seq_gap), (102, 0));
        assert_eq!(q.stats.gaps_opened, 1);
        assert_eq!(q.stats.gaps_healed, 1);
        assert!(q.stall_deadline().is_none());

        q.push(mk(100, 960), t0 + Duration::from_millis(5));
        assert!(q.pop_ready().is_none());
        assert_eq!(q.stats.late_packets, 1);

        q.push(mk(104, 4800), t0 + Duration::from_millis(10));
        assert!(q.pop_ready().is_none());
        q.flush_stalled(t0 + Duration::from_millis(23));
        let p4 = q.pop_ready().expect("flushed after 12 ms stall");
        assert_eq!((p4.packet.seq, p4.seq_gap), (104, 1));

        let mut wrap = AudioReorderQueue::new();
        wrap.push(mk(u16::MAX, 960), t0);
        assert_eq!(wrap.pop_ready().unwrap().packet.seq, u16::MAX);
        wrap.push(mk(1, 2880), t0 + Duration::from_millis(1));
        wrap.push(mk(0, 1920), t0 + Duration::from_millis(3));
        assert_eq!((wrap.pop_ready().unwrap().packet.seq, wrap.pop_ready().unwrap().packet.seq), (0, 1));
    }

    #[test]
    fn missing_audio_packets_validates_timestamp_and_bounds_concealment() {
        assert_eq!(compute_missing_audio_packets(0, None, 960, 960), Some(0));
        assert_eq!(compute_missing_audio_packets(0, Some(960), 1920, 960), Some(0));
        assert_eq!(compute_missing_audio_packets(0, Some(1920), 1920, 960), None);
        assert_eq!(compute_missing_audio_packets(1, Some(1920), 3840, 960), Some(1));
        assert_eq!(compute_missing_audio_packets(2, Some(1920), 4800, 960), Some(2));
        assert_eq!(compute_missing_audio_packets(5, Some(1920), 2880, 960), Some(0));
        assert_eq!(compute_missing_audio_packets(0, Some(1920), 49920, 960), Some(0));

        assert_eq!(concealment_frames_to_emit(0, 256, 256), 0);
        assert_eq!(concealment_frames_to_emit(1, 256, 256), 1);
        assert_eq!(concealment_frames_to_emit(2, 256, 256), 1);
        assert_eq!(concealment_frames_to_emit(2, 2000, 256), 0);
        assert_eq!(concealment_frames_to_emit(3, 0, 256), 0);
        assert_eq!(concealment_frames_to_emit(6, 0, 256), 0);
    }

    #[test]
    fn parse_audio_answer_pts_handles_red_and_opus_only_answers() {
        let with_red = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 H264/90000\r\nm=audio 9 UDP/TLS/RTP/SAVPF 63 111\r\na=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\na=rtpmap:111 opus/48000/2\r\n";
        assert_eq!(parse_audio_answer_pts(with_red), (111, 63));

        let opus_only = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=rtpmap:63 red/48000/2\r\n";
        assert_eq!(parse_audio_answer_pts(opus_only), (111, 0));
    }

    fn build_red_payload(redundant: &[(u8, u32, &[u8])], primary_pt: u8, primary: &[u8]) -> bytes::Bytes {
        let mut out = Vec::new();
        for &(pt, ts_offset, data) in redundant {
            out.push(0x80 | (pt & 0x7F));
            out.push(((ts_offset >> 6) & 0xFF) as u8);
            out.push((((ts_offset & 0x3F) << 2) as u8) | (((data.len() >> 8) & 0x03) as u8));
            out.push((data.len() & 0xFF) as u8);
        }
        out.push(primary_pt & 0x7F);
        for &(_, _, data) in redundant {
            out.extend_from_slice(data);
        }
        out.extend_from_slice(primary);
        bytes::Bytes::from(out)
    }

    #[test]
    fn red_bypass_releases_single_and_multi_block_gaps_and_drops_late_originals() {
        let mut q = AudioReorderQueue::new();
        let mut overflow = Vec::new();
        let t0 = Instant::now();
        let mk_red = |seq: u16, ts: u32, blocks: &[(u8, u32, &[u8])], primary: &[u8]| AudioPacketItem {
            seq,
            timestamp: ts,
            payload_type: 63,
            payload: build_red_payload(blocks, 111, primary),
        };

        q.push(mk_red(100, 960, &[], b"p100"), t0);
        assert_eq!(q.pop_ready().unwrap().packet.seq, 100);
        let mut last_ts = Some(960u32);

        q.push(mk_red(102, 2880, &[(111, 960, b"r101")], b"p102"), t0 + Duration::from_millis(40));
        assert!(q.pop_ready().is_none());
        assert!(q.try_bypass_red_stall(
            t0 + Duration::from_millis(40),
            last_ts,
            960,
            111,
            63,
            true,
            &mut overflow,
        ));
        assert!(q.stall_deadline().is_none());
        let p102 = q.pop_ready().expect("single-loss RED immediate bypass");
        assert_eq!((p102.packet.seq, p102.seq_gap), (102, 1));
        assert_eq!(q.stats.gaps_opened, 1);
        last_ts = Some(p102.packet.timestamp);

        q.push(mk_red(101, 1920, &[(111, 960, b"r100")], b"p101"), t0 + Duration::from_millis(43));
        assert!(q.pop_ready().is_none());
        assert_eq!(q.stats.late_packets, 1);

        q.push(
            mk_red(105, 5760, &[(111, 1920, b"r103"), (111, 960, b"r104")], b"p105"),
            t0 + Duration::from_millis(100),
        );
        assert!(q.try_bypass_red_stall(
            t0 + Duration::from_millis(100),
            last_ts,
            960,
            111,
            63,
            true,
            &mut overflow,
        ));
        let p105 = q.pop_ready().expect("two-block RED immediate bypass");
        assert_eq!((p105.packet.seq, p105.seq_gap), (105, 2));
        last_ts = Some(p105.packet.timestamp);

        q.push(
            mk_red(
                109,
                9600,
                &[(111, 2880, b"r106"), (111, 1920, b"r107"), (111, 960, b"r108")],
                b"p109",
            ),
            t0 + Duration::from_millis(180),
        );
        assert!(q.try_bypass_red_stall(
            t0 + Duration::from_millis(180),
            last_ts,
            960,
            111,
            63,
            true,
            &mut overflow,
        ));
        let p109 = q.pop_ready().expect("three-block RED immediate bypass");
        assert_eq!((p109.packet.seq, p109.seq_gap), (109, 3));
        assert!(q.stall_deadline().is_none());

        let wrap_prev = u32::MAX - 500;
        let wrap_ts = wrap_prev.wrapping_add(1920);
        let wrap_pkt = mk_red(111, wrap_ts, &[(111, 960, b"r110")], b"p111");
        assert!(red_packet_covers_gap(&wrap_pkt, 1, Some(wrap_prev), 960, 111, 63, true, &mut overflow));
    }

    #[test]
    fn red_bypass_preserves_stall_for_partial_invalid_buffered_and_non_red_and_chains_recovery() {
        let mut overflow = Vec::new();
        let t0 = Instant::now();
        let mk_red = |seq: u16, ts: u32, blocks: &[(u8, u32, &[u8])], primary: &[u8]| AudioPacketItem {
            seq,
            timestamp: ts,
            payload_type: 63,
            payload: build_red_payload(blocks, 111, primary),
        };
        let mk_opus = |seq: u16, ts: u32| AudioPacketItem {
            seq,
            timestamp: ts,
            payload_type: 111,
            payload: bytes::Bytes::from_static(b"opus"),
        };

        let mut q = AudioReorderQueue::new();
        q.push(mk_red(100, 960, &[], b"p100"), t0);
        assert_eq!(q.pop_ready().unwrap().packet.seq, 100);
        let mut last_ts = Some(960u32);

        q.push(mk_red(103, 3840, &[(111, 960, b"r102")], b"p103"), t0 + Duration::from_millis(60));
        assert!(!q.try_bypass_red_stall(
            t0 + Duration::from_millis(60),
            last_ts,
            960,
            111,
            63,
            true,
            &mut overflow,
        ));
        assert!(q.stall_deadline().is_some());

        q.push(mk_red(101, 1920, &[(111, 960, b"r100")], b"p101"), t0 + Duration::from_millis(63));
        let p101 = q.pop_ready().expect("101 arrives in order");
        assert_eq!((p101.packet.seq, p101.seq_gap), (101, 0));
        assert!(q.pop_ready().is_none());
        last_ts = Some(p101.packet.timestamp);

        assert!(q.try_bypass_red_stall(
            t0 + Duration::from_millis(63),
            last_ts,
            960,
            111,
            63,
            true,
            &mut overflow,
        ));
        let p103 = q.pop_ready().expect("buffered 103 bypasses once 101 narrows gap to 1");
        assert_eq!((p103.packet.seq, p103.seq_gap), (103, 1));
        assert!(q.stall_deadline().is_none());

        let mut q2 = AudioReorderQueue::new();
        q2.push(mk_red(100, 960, &[], b"p100"), t0);
        let _ = q2.pop_ready();
        q2.push(mk_red(103, 3840, &[(111, 960, b"r102")], b"p103"), t0 + Duration::from_millis(1));
        assert!(!q2.try_bypass_red_stall(t0 + Duration::from_millis(1), Some(960), 960, 111, 63, true, &mut overflow));
        q2.push(mk_red(102, 2880, &[(111, 960, b"r101")], b"p102"), t0 + Duration::from_millis(2));
        assert!(q2.try_bypass_red_stall(t0 + Duration::from_millis(2), Some(960), 960, 111, 63, true, &mut overflow));
        let first = q2.pop_ready().expect("102 bypasses");
        let second = q2.pop_ready().expect("103 drains consecutively");
        assert_eq!((first.packet.seq, first.seq_gap), (102, 1));
        assert_eq!((second.packet.seq, second.seq_gap), (103, 0));
        assert!(q2.stall_deadline().is_none());

        let mut q3 = AudioReorderQueue::new();
        q3.push(mk_opus(100, 960), t0);
        let _ = q3.pop_ready();
        q3.push(mk_opus(102, 2880), t0 + Duration::from_millis(1));
        assert!(!q3.try_bypass_red_stall(t0 + Duration::from_millis(1), Some(960), 960, 111, 63, true, &mut overflow));
        q3.push(
            mk_red(103, 3840, &[(111, 1920, b"r101"), (111, 960, b"r102")], b"p103"),
            t0 + Duration::from_millis(2),
        );
        assert!(!q3.try_bypass_red_stall(t0 + Duration::from_millis(2), Some(960), 960, 111, 63, true, &mut overflow));
        assert!(q3.stall_deadline().is_some());
        q3.push(mk_opus(101, 1920), t0 + Duration::from_millis(4));
        assert_eq!(q3.pop_ready().unwrap().packet.seq, 101);
        assert_eq!(q3.pop_ready().unwrap().packet.seq, 102);
        assert_eq!(q3.pop_ready().unwrap().packet.seq, 103);
        assert_eq!(q3.stats.gaps_healed, 1);

        let dup_offset = mk_red(103, 3840, &[(111, 960, b"a"), (111, 960, b"b")], b"p103");
        assert!(!red_packet_covers_gap(&dup_offset, 2, Some(960), 960, 111, 63, true, &mut overflow));

        let empty_red = mk_red(102, 2880, &[(111, 960, b"")], b"p102");
        assert!(!red_packet_covers_gap(&empty_red, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let empty_primary = mk_red(102, 2880, &[(111, 960, b"r101")], b"");
        assert!(!red_packet_covers_gap(&empty_primary, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let wrong_red_pt = mk_red(102, 2880, &[(13, 960, b"cn")], b"p102");
        assert!(!red_packet_covers_gap(&wrong_red_pt, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let wrong_primary_pt = AudioPacketItem {
            seq: 102,
            timestamp: 2880,
            payload_type: 63,
            payload: build_red_payload(&[(111, 960, b"r101")], 13, b"cn"),
        };
        assert!(!red_packet_covers_gap(&wrong_primary_pt, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let stale_block = mk_red(102, 2880, &[(111, 1920, b"r100")], b"p102");
        assert!(!red_packet_covers_gap(&stale_block, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let zero_offset = mk_red(102, 2880, &[(111, 0, b"r102")], b"p102");
        assert!(!red_packet_covers_gap(&zero_offset, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let malformed = AudioPacketItem {
            seq: 102,
            timestamp: 2880,
            payload_type: 63,
            payload: bytes::Bytes::from_static(&[0x80 | 111, 0x0F]),
        };
        assert!(!red_packet_covers_gap(&malformed, 1, Some(960), 960, 111, 63, true, &mut overflow));

        let over_cap = mk_red(
            105,
            5760,
            &[(111, 3840, b"1"), (111, 2880, b"2"), (111, 1920, b"3"), (111, 960, b"4")],
            b"p105",
        );
        assert!(!red_packet_covers_gap(&over_cap, 4, Some(960), 960, 111, 63, true, &mut overflow));

        let mixed_ptime = mk_red(103, 2880, &[(111, 480, b"r102")], b"p103");
        assert!(!red_packet_covers_gap(&mixed_ptime, 2, Some(960), 960, 111, 63, true, &mut overflow));

        let valid_single = mk_red(102, 2880, &[(111, 960, b"r101")], b"p102");
        assert!(!red_packet_covers_gap(&valid_single, 1, None, 960, 111, 63, true, &mut overflow));

        let opus_pkt = mk_opus(102, 2880);
        assert!(!red_packet_covers_gap(&opus_pkt, 1, Some(960), 960, 111, 0, false, &mut overflow));

        let empty = RedBlock { payload_type: 0, ts_offset: 0, data: &[] };
        let input = [
            RedBlock { payload_type: 111, ts_offset: 960, data: b"new" },
            RedBlock { payload_type: 111, ts_offset: 1920, data: b"old" },
            RedBlock { payload_type: 111, ts_offset: 960, data: b"dup" },
        ];
        let mut selected = [empty; 4];
        let count = select_recoverable_red_blocks(&input, 111, 3840, 960, &mut selected);
        assert_eq!(count, 2);
        assert_eq!(selected[0].ts_offset, 1920);
        assert_eq!(selected[1].ts_offset, 960);
    }
}
