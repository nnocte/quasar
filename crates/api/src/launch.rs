use crate::auth::*;
use crate::client::*;
use futures_util::{SinkExt, StreamExt};
use quasar_protocol::launch::*;
use serde_json::Value;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderValue, USER_AGENT};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

const QUEUE_WS_HOST: &str = "cloud.boosteroid.com";
const QUEUE_WS_PORT: u16 = 443;
const QUEUE_WS_REJECTED_CLOSE_CODE: u16 = 4400;
const QUEUE_PING_INTERVAL: Duration = Duration::from_secs(5);
const QUEUE_PONG_TIMEOUT: Duration = Duration::from_secs(20);
const QUEUE_INITIAL_ADDED_TIMEOUT: Duration = Duration::from_secs(20);
const QUEUE_AFTER_ADDED_TIMEOUT: Duration = Duration::from_secs(30);
const QUEUE_STATE_TIMEOUT: Duration = Duration::from_secs(75);
const QUEUE_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(90);
const QUEUE_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const QUEUE_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueStateInfo {
    pub position: Option<u32>,
    pub eta_secs: Option<u32>,
    pub reconnecting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchStage {
    TerminatingPrevious,
    Resuming,
    ConnectingRealtime,
    Enqueued,
    Queued(QueueStateInfo),
    WaitingForMachine,
    Starting,
    FetchingDetails,
}

#[derive(Debug, Clone)]
pub struct LaunchResult {
    pub session_id: String,
    pub preferred_gateway: Option<String>,
    pub gateways: Vec<Value>,
    pub session_queries: Vec<String>,
}

fn top_keys(v: &Value) -> Vec<String> {
    match v {
        Value::Object(m) => m.keys().cloned().collect(),
        Value::Array(_) => vec!["<array>".to_string()],
        _ => vec!["<scalar>".to_string()],
    }
}

pub async fn connect_tcp_v4_first(host: &str, port: u16, timeout: Duration) -> Result<tokio::net::TcpStream, String> {
    let mut addrs: Vec<SocketAddr> = tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| format!("DNS lookup timed out ({host}:{port})"))?
        .map_err(|e| format!("DNS lookup failed ({host}:{port}): {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("DNS resolved zero addresses ({host}:{port})"));
    }
    addrs.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });

    let mut last_err = String::new();
    for addr in addrs {
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(tcp)) => {
                let _ = tcp.set_nodelay(true);
                return Ok(tcp);
            }
            Ok(Err(e)) => last_err = format!("{addr}: {e}"),
            Err(_) => last_err = format!("{addr}: timed out"),
        }
    }
    Err(format!("TCP connect failed ({host}:{port}): {last_err}"))
}

// === Queue Realtime WebSocket Transport ===

#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueWsItem {
    Event(QueueWsEvent),
    Disconnected {
        close_code: Option<u16>,
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct WsConnectError {
    message: String,
    auth_rejected: bool,
    fatal_auth: bool,
}

trait QueueWsConnector {
    fn reconnect(
        &mut self,
        force_refresh: bool,
    ) -> impl Future<Output = Result<QueueWsHandle, WsConnectError>> + Send;
}

struct LiveQueueWsConnector<'a> {
    client: &'a BoosteroidClient,
    session: &'a mut AuthSession,
    user_id: &'a str,
}

impl QueueWsConnector for LiveQueueWsConnector<'_> {
    fn reconnect(
        &mut self,
        force_refresh: bool,
    ) -> impl Future<Output = Result<QueueWsHandle, WsConnectError>> + Send {
        connect_queue_ws_with_auth(self.client, self.session, self.user_id, force_refresh)
    }
}

struct QueueWsHandle {
    rx: mpsc::Receiver<QueueWsItem>,
    cancel: watch::Sender<bool>,
}

impl Drop for QueueWsHandle {
    fn drop(&mut self) {
        let _ = self.cancel.send(true);
    }
}

impl QueueWsHandle {
    async fn connect(user_id: &str, access_token: &str) -> Result<Self, WsConnectError> {
        let url = format!(
            "wss://{QUEUE_WS_HOST}/ws?uid={}&token={}",
            percent_encode(user_id),
            percent_encode(access_token)
        );
        let mut req = url.into_client_request().map_err(|e| WsConnectError {
            message: format!("Invalid queue socket request: {e}"),
            auth_rejected: false,
            fatal_auth: false,
        })?;
        if let Ok(ua) = HeaderValue::from_str(DESKTOP_MAC_USER_AGENT) {
            req.headers_mut().insert(USER_AGENT, ua);
        }

        let tcp = connect_tcp_v4_first(QUEUE_WS_HOST, QUEUE_WS_PORT, Duration::from_secs(8))
            .await
            .map_err(|message| WsConnectError {
                message,
                auth_rejected: false,
                fatal_auth: false,
            })?;

        let (mut socket, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None),
        )
        .await
        .map_err(|_| WsConnectError {
            message: "Queue WebSocket handshake timed out.".into(),
            auth_rejected: false,
            fatal_auth: false,
        })?
        .map_err(|e| {
            let auth_rejected = matches!(&e, WsError::Http(resp) if matches!(resp.status().as_u16(), 401 | 403));
            WsConnectError {
                message: format!("Queue WebSocket handshake failed: {e}"),
                auth_rejected,
                fatal_auth: false,
            }
        })?;

        let (tx, rx) = mpsc::channel::<QueueWsItem>(64);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);

        tokio::spawn(async move {
            let mut ping = tokio::time::interval(QUEUE_PING_INTERVAL);
            ping.tick().await;
            let mut last_rx = Instant::now();

            loop {
                tokio::select! {
                    msg = socket.next() => {
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                last_rx = Instant::now();
                                match parse_queue_ws_message(&text) {
                                    Some(QueueWsEvent::Other) => {
                                        if let Ok(v) = serde_json::from_str::<Value>(&text) {
                                            log::info!(
                                                "[launch] queue ws other type={:?} action={:?}",
                                                v.get("type").and_then(|x| x.as_str()),
                                                v.get("action").and_then(|x| x.as_str())
                                            );
                                        }
                                    }
                                    Some(ev) => {
                                        if tx.send(QueueWsItem::Event(ev)).await.is_err() {
                                            break;
                                        }
                                    }
                                    None => {
                                        log::info!("[launch] queue ws unparsed text len={}", text.len());
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(payload))) => {
                                last_rx = Instant::now();
                                if socket.send(Message::Pong(payload)).await.is_err() {
                                    let _ = tx.send(QueueWsItem::Disconnected {
                                        close_code: None,
                                        reason: "Failed to send pong".into(),
                                    }).await;
                                    break;
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {
                                last_rx = Instant::now();
                                if tx.send(QueueWsItem::Event(QueueWsEvent::Pong)).await.is_err() {
                                    break;
                                }
                            }
                            Some(Ok(Message::Close(frame))) => {
                                let close_code = frame.as_ref().map(|f| u16::from(f.code));
                                let reason = frame
                                    .as_ref()
                                    .map(|f| f.reason.to_string())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "Server closed queue socket".into());
                                let _ = tx.send(QueueWsItem::Disconnected { close_code, reason }).await;
                                break;
                            }
                            Some(Ok(_)) => {
                                last_rx = Instant::now();
                            }
                            Some(Err(e)) => {
                                let _ = tx.send(QueueWsItem::Disconnected {
                                    close_code: None,
                                    reason: e.to_string(),
                                }).await;
                                break;
                            }
                            None => {
                                let _ = tx.send(QueueWsItem::Disconnected {
                                    close_code: None,
                                    reason: "Queue socket closed".into(),
                                }).await;
                                break;
                            }
                        }
                    }
                    _ = ping.tick() => {
                        if last_rx.elapsed() >= QUEUE_PONG_TIMEOUT {
                            let _ = tx.send(QueueWsItem::Disconnected {
                                close_code: None,
                                reason: "Queue heartbeat timed out".into(),
                            }).await;
                            break;
                        }
                        if socket.send(Message::Text("{\"type\":\"ping\"}".into())).await.is_err() {
                            let _ = tx.send(QueueWsItem::Disconnected {
                                close_code: None,
                                reason: "Failed to send queue ping".into(),
                            }).await;
                            break;
                        }
                    }
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            let _ = socket.close(None).await;
        });

        Ok(Self { rx, cancel: cancel_tx })
    }
}

// === Event-Driven Queue Wait State Machine ===

#[derive(Debug, Clone, Copy)]
struct QueueTimings {
    initial_added_timeout: Duration,
    after_added_timeout: Duration,
    state_timeout: Duration,
    disconnect_timeout: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl Default for QueueTimings {
    fn default() -> Self {
        Self {
            initial_added_timeout: QUEUE_INITIAL_ADDED_TIMEOUT,
            after_added_timeout: QUEUE_AFTER_ADDED_TIMEOUT,
            state_timeout: QUEUE_STATE_TIMEOUT,
            disconnect_timeout: QUEUE_DISCONNECT_TIMEOUT,
            initial_backoff: QUEUE_RECONNECT_INITIAL_BACKOFF,
            max_backoff: QUEUE_RECONNECT_MAX_BACKOFF,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueueWaitFailure {
    status: u16,
    message: String,
    should_dequeue: bool,
}

async fn wait_for_queue_offer<C, FStage>(
    mut ws: Option<QueueWsHandle>,
    app_id: u64,
    timings: QueueTimings,
    connector: &mut C,
    mut on_stage: FStage,
) -> Result<String, QueueWaitFailure>
where
    C: QueueWsConnector,
    FStage: FnMut(LaunchStage),
{
    let mut added_deadline: Option<Instant> = Some(Instant::now() + timings.initial_added_timeout);
    let mut state_deadline: Option<Instant> = None;
    let mut last_position: Option<u32> = None;
    let mut last_eta_secs: Option<u32> = None;
    let mut was_reconnecting = false;
    let mut disconnected_since: Option<Instant> = None;
    let mut next_reconnect_at: Option<Instant> = None;
    let mut reconnect_backoff = timings.initial_backoff;
    let mut force_refresh_next = false;

    loop {
        let now = Instant::now();

        if ws.is_none() {
            if let Some(since) = disconnected_since {
                if now.saturating_duration_since(since) >= timings.disconnect_timeout {
                    return Err(QueueWaitFailure {
                        status: 504,
                        message: "Lost connection to the Boosteroid queue service. Please try again.".into(),
                        should_dequeue: true,
                    });
                }
            }
            let reconnect_at = next_reconnect_at.unwrap_or(now);
            let disconnect_deadline = disconnected_since.unwrap_or(now) + timings.disconnect_timeout;
            let sleep_until = reconnect_at.min(disconnect_deadline);
            tokio::time::sleep_until(sleep_until).await;

            if Instant::now() >= disconnect_deadline {
                return Err(QueueWaitFailure {
                    status: 504,
                    message: "Lost connection to the Boosteroid queue service. Please try again.".into(),
                    should_dequeue: true,
                });
            }

            let do_refresh = std::mem::take(&mut force_refresh_next);
            match connector.reconnect(do_refresh).await {
                Ok(new_ws) => {
                    log::info!("[launch] queue ws reconnected");
                    ws = Some(new_ws);
                    next_reconnect_at = None;
                    let reconnect_now = Instant::now();
                    if state_deadline.is_some() {
                        state_deadline = Some(reconnect_now + timings.state_timeout);
                    } else if added_deadline.is_some() {
                        added_deadline = Some(reconnect_now + timings.after_added_timeout);
                    }
                }
                Err(e) => {
                    log::info!("[launch] queue ws reconnect failed: {}", e.message);
                    if e.fatal_auth {
                        return Err(QueueWaitFailure {
                            status: 401,
                            message: "Session expired while waiting in queue. Please sign in again.".into(),
                            should_dequeue: false,
                        });
                    }
                    if e.auth_rejected {
                        force_refresh_next = true;
                    }
                    next_reconnect_at = Some(Instant::now() + reconnect_backoff);
                    reconnect_backoff = (reconnect_backoff * 2).min(timings.max_backoff);
                }
            }
            continue;
        }

        let watchdog_deadline = match (added_deadline, state_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let rx_item = {
            let handle = ws.as_mut().expect("ws present");
            match watchdog_deadline {
                Some(dl) => {
                    tokio::select! {
                        biased;
                        item = handle.rx.recv() => Some(item),
                        _ = tokio::time::sleep_until(dl) => None,
                    }
                }
                None => Some(handle.rx.recv().await),
            }
        };

        let Some(maybe_item) = rx_item else {
            return Err(QueueWaitFailure {
                status: 504,
                message: "This queue is no longer active. Please try again.".into(),
                should_dequeue: true,
            });
        };

        match maybe_item {
            Some(QueueWsItem::Event(QueueWsEvent::Pong)) => {
                reconnect_backoff = timings.initial_backoff;
                disconnected_since = None;
                if was_reconnecting {
                    was_reconnecting = false;
                    on_stage(LaunchStage::Queued(QueueStateInfo {
                        position: last_position,
                        eta_secs: last_eta_secs,
                        reconnecting: false,
                    }));
                }
            }
            Some(QueueWsItem::Event(QueueWsEvent::QueueAdded)) => {
                log::info!("[launch] queue event: added");
                reconnect_backoff = timings.initial_backoff;
                disconnected_since = None;
                was_reconnecting = false;
                if state_deadline.is_none() {
                    added_deadline = Some(Instant::now() + timings.after_added_timeout);
                }
                if last_position.is_none() {
                    on_stage(LaunchStage::Queued(QueueStateInfo {
                        position: None,
                        eta_secs: None,
                        reconnecting: false,
                    }));
                }
            }
            Some(QueueWsItem::Event(QueueWsEvent::QueueState { position, eta_secs })) => {
                log::info!("[launch] queue event: state position={position} eta_secs={eta_secs}");
                added_deadline = None;
                state_deadline = Some(Instant::now() + timings.state_timeout);
                last_position = Some(position);
                last_eta_secs = Some(eta_secs);
                reconnect_backoff = timings.initial_backoff;
                disconnected_since = None;
                was_reconnecting = false;
                on_stage(LaunchStage::Queued(QueueStateInfo {
                    position: Some(position),
                    eta_secs: Some(eta_secs),
                    reconnecting: false,
                }));
            }
            Some(QueueWsItem::Event(QueueWsEvent::QueueStart {
                token,
                app_id: offer_app_id,
            })) => {
                if let Some(offer_id) = offer_app_id {
                    if offer_id != app_id {
                        log::info!(
                            "[launch] ignoring queue offer for app_id={offer_id} while launching app_id={app_id}"
                        );
                        continue;
                    }
                }
                log::info!("[launch] queue event: start offer received (token_len={})", token.len());
                return Ok(token);
            }
            Some(QueueWsItem::Event(QueueWsEvent::QueueCanceled)) => {
                log::info!("[launch] queue event: canceled");
                return Err(QueueWaitFailure {
                    status: 409,
                    message: "Queue was cancelled.".into(),
                    should_dequeue: false,
                });
            }
            Some(QueueWsItem::Event(QueueWsEvent::QueueRemoved { reason })) => {
                log::info!("[launch] queue event: removed reason={reason:?}");
                let message = match reason {
                    Some(r) => format!("Removed from queue: {r}"),
                    None => "You were removed from the queue.".into(),
                };
                return Err(QueueWaitFailure {
                    status: 403,
                    message,
                    should_dequeue: false,
                });
            }
            Some(QueueWsItem::Event(QueueWsEvent::QueueUnavailable { reason })) => {
                log::info!("[launch] queue event: unavailable reason={reason:?}");
                let message = match reason {
                    Some(r) => format!("Queue unavailable: {r}"),
                    None => "No virtual machines are currently available in your selected region.".into(),
                };
                return Err(QueueWaitFailure {
                    status: 503,
                    message,
                    should_dequeue: false,
                });
            }
            Some(QueueWsItem::Event(QueueWsEvent::SessionCreated)) => {
                log::info!("[launch] queue event: session created elsewhere");
                return Err(QueueWaitFailure {
                    status: 409,
                    message: "A game session was launched on another device.".into(),
                    should_dequeue: false,
                });
            }
            Some(QueueWsItem::Event(QueueWsEvent::WebsocketClosed { reason })) => {
                log::info!("[launch] queue ws closed by server: {reason}");
                ws = None;
                let unauth = reason.eq_ignore_ascii_case("Unauthenticated");
                if unauth {
                    force_refresh_next = true;
                }
                disconnected_since.get_or_insert_with(Instant::now);
                let delay = if unauth {
                    Duration::from_millis(300)
                } else {
                    reconnect_backoff
                };
                next_reconnect_at = Some(Instant::now() + delay);
                if !unauth {
                    reconnect_backoff = (reconnect_backoff * 2).min(timings.max_backoff);
                }
                was_reconnecting = true;
                on_stage(LaunchStage::Queued(QueueStateInfo {
                    position: last_position,
                    eta_secs: last_eta_secs,
                    reconnecting: true,
                }));
            }
            Some(QueueWsItem::Event(QueueWsEvent::SessionStarted | QueueWsEvent::Other)) => {}
            Some(QueueWsItem::Disconnected { close_code, reason }) => {
                log::info!("[launch] queue ws disconnected code={close_code:?} reason={reason}");
                ws = None;
                if close_code == Some(QUEUE_WS_REJECTED_CLOSE_CODE) {
                    return Err(QueueWaitFailure {
                        status: 403,
                        message: "Queue connection was rejected by Boosteroid (code 4400).".into(),
                        should_dequeue: true,
                    });
                }
                disconnected_since.get_or_insert_with(Instant::now);
                next_reconnect_at = Some(Instant::now() + reconnect_backoff);
                reconnect_backoff = (reconnect_backoff * 2).min(timings.max_backoff);
                was_reconnecting = true;
                on_stage(LaunchStage::Queued(QueueStateInfo {
                    position: last_position,
                    eta_secs: last_eta_secs,
                    reconnecting: true,
                }));
            }
            None => {
                ws = None;
                disconnected_since.get_or_insert_with(Instant::now);
                next_reconnect_at = Some(Instant::now() + reconnect_backoff);
                reconnect_backoff = (reconnect_backoff * 2).min(timings.max_backoff);
                was_reconnecting = true;
                on_stage(LaunchStage::Queued(QueueStateInfo {
                    position: last_position,
                    eta_secs: last_eta_secs,
                    reconnecting: true,
                }));
            }
        }
    }
}

// === Error Normalization & Session Details ===

fn map_launch_api_error(mut err: ApiError) -> ApiError {
    if err.status == 429 {
        return err;
    }
    match err.code() {
        Some(340001) => {
            err.message = "An active Boosteroid subscription is required to play.".into();
        }
        Some(340003) => {
            err.message = "Your Boosteroid account is temporarily restricted from starting sessions. Please wait a few minutes and try again.".into();
        }
        Some(340004) => {
            err.message = "This game or region is currently under maintenance.".into();
        }
        Some(340005) => {
            err.message = "Your queue offer expired or a session was started on another device. Please try launching again.".into();
        }
        _ => {}
    }
    err
}

fn is_fatal_details_error(e: &ApiError) -> bool {
    matches!(e.status, 401 | 403 | 404 | 429) || matches!(e.code(), Some(340001 | 340003 | 340004))
}

async fn resolve_user_id(client: &BoosteroidClient, session: &mut AuthSession) -> Result<String, ApiError> {
    if let Some(id) = session.user.as_ref().and_then(|u| u.id.clone()).filter(|s| !s.is_empty()) {
        return Ok(id);
    }
    if let Some(user) = extract_user_from_access_token(&session.access_token) {
        if let Some(id) = user.id.clone().filter(|s| !s.is_empty()) {
            if session.user.is_none() {
                session.user = Some(user);
            }
            return Ok(id);
        }
    }
    let raw = client.get_user(session).await?;
    if let Some(user) = User::from_value(&raw) {
        if let Some(id) = user.id.clone().filter(|s| !s.is_empty()) {
            session.user = Some(user);
            return Ok(id);
        }
    }
    Err(ApiError {
        status: 401,
        message: "Could not determine Boosteroid user id for queue connection. Please sign in again.".into(),
        details: None,
        error_code: None,
    })
}

async fn connect_queue_ws_with_auth(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    user_id: &str,
    force_refresh: bool,
) -> Result<QueueWsHandle, WsConnectError> {
    if force_refresh && !session.refresh_token.is_empty() {
        if let Err(e) = client.force_refresh_session(session).await {
            let fatal_auth = matches!(e.status, 400 | 401 | 403);
            return Err(WsConnectError {
                message: format!("Token refresh failed: {e}"),
                auth_rejected: true,
                fatal_auth,
            });
        }
    } else if let Err(e) = client.ensure_valid_token(session).await {
        let fatal_auth = matches!(e.status, 400 | 401 | 403);
        return Err(WsConnectError {
            message: format!("Token check failed: {e}"),
            auth_rejected: true,
            fatal_auth,
        });
    }

    match QueueWsHandle::connect(user_id, &session.access_token).await {
        Ok(handle) => Ok(handle),
        Err(first_err) if first_err.auth_rejected && !force_refresh && !session.refresh_token.is_empty() => {
            if let Err(e) = client.force_refresh_session(session).await {
                let fatal_auth = matches!(e.status, 400 | 401 | 403);
                return Err(WsConnectError {
                    message: format!("Token refresh failed after queue auth rejection: {e}"),
                    auth_rejected: true,
                    fatal_auth,
                });
            }
            QueueWsHandle::connect(user_id, &session.access_token).await
        }
        Err(e) => Err(e),
    }
}

async fn wait_for_details(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    session_id: &str,
) -> Result<Option<Value>, ApiError> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut latest = None;
    let mut attempt = 0u32;
    while Instant::now() < deadline {
        match client.get_session_details(session, session_id).await {
            Ok(details) => {
                if find_nested_string(&details, &["queryString", "query", "sessionQuery"]).is_some() {
                    return Ok(Some(details));
                }
                latest = Some(details);
            }
            Err(e) if is_fatal_details_error(&e) => {
                return Err(map_launch_api_error(e));
            }
            Err(e) => {
                log::info!("[launch] get_session_details attempt {attempt} transient error: {e}");
            }
        }
        attempt = attempt.saturating_add(1);
        let wait_dur = match attempt {
            1 => Duration::from_millis(500),
            2 => Duration::from_millis(1000),
            3 => Duration::from_millis(1500),
            _ => Duration::from_millis(2000),
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(wait_dur.min(remaining)).await;
    }
    Ok(latest)
}

pub async fn resume_active_session<F>(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    session_id: &str,
    mut on_stage: F,
) -> Result<LaunchResult, ApiError>
where
    F: FnMut(LaunchStage) + Send,
{
    let _ = client.ensure_valid_token(session).await;
    on_stage(LaunchStage::Resuming);
    let details = client.get_session_details(session, session_id).await?;
    let details_query = find_nested_string(&details, &["queryString", "query", "sessionQuery"]).ok_or_else(|| ApiError {
        status: 404,
        message: "Active session has no resumable gateway query.".into(),
        details: Some(details.clone()),
        error_code: None,
    })?;

    let preferred_gateway = find_nested_string(&details, &["gw", "gateway"]);
    let mut gateways = find_nested_gateways(&details, &["gateways", "gateway", "gw"]);
    if gateways.is_empty() {
        gateways = client.get_gateways(session).await.unwrap_or_default();
    }

    let session_queries = uniq(vec![details_query, streaming_query_for_session(session_id, None)]);
    Ok(LaunchResult {
        session_id: session_id.to_string(),
        preferred_gateway,
        gateways,
        session_queries,
    })
}

pub async fn launch_streaming_session_with_options<F>(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    app_id: u64,
    force_new: bool,
    mut on_stage: F,
) -> Result<LaunchResult, ApiError>
where
    F: FnMut(LaunchStage) + Send,
{
    client.ensure_valid_token(session).await?;

    if force_new {
        on_stage(LaunchStage::TerminatingPrevious);
        if let Some(active) = client.check_active_session(session).await {
            log::info!(
                "[launch] force_new: finishing previous session {} (app={:?}, status={})",
                active.session_id,
                active.app_id,
                active.status
            );
            if let Err(e) = client.finish_session(session, &active.session_id).await {
                log::info!("[launch] force_new: finish_session returned {e}");
            }
        }
        let _ = client.dequeue(session).await;
        tokio::time::sleep(Duration::from_millis(450)).await;
    } else if let Some(active) = client.check_active_session(session).await {
        let same_game = active.app_id.map(|id| id == app_id).unwrap_or(true);
        if same_game {
            log::info!(
                "[launch] found live session {} (app={:?}, status={}), attempting resume",
                active.session_id,
                active.app_id,
                active.status
            );
            match resume_active_session(client, session, &active.session_id, &mut on_stage).await {
                Ok(resumed) => {
                    log::info!("[launch] resumed warm session {}", resumed.session_id);
                    return Ok(resumed);
                }
                Err(e) => {
                    log::info!(
                        "[launch] live session {} not resumable ({e}), launching fresh",
                        active.session_id
                    );
                }
            }
        }
    }

    on_stage(LaunchStage::ConnectingRealtime);
    let user_id = resolve_user_id(client, session).await?;
    let ws = connect_queue_ws_with_auth(client, session, &user_id, false)
        .await
        .map_err(|e| ApiError {
            status: if e.auth_rejected { 401 } else { 502 },
            message: format!("Could not connect to Boosteroid queue service: {}", e.message),
            details: None,
            error_code: None,
        })?;

    on_stage(LaunchStage::Enqueued);
    let enqueue_result = client.enqueue(session, app_id).await;

    let start_payload: Value = match enqueue_result {
        Err(e) if e.code() == Some(340006) => {
            drop(ws);
            on_stage(LaunchStage::Starting);
            client.start_v1(session, app_id).await.map_err(map_launch_api_error)?
        }
        Err(e) => {
            drop(ws);
            return Err(map_launch_api_error(e));
        }
        Ok(enqueue_payload) => {
            log::info!(
                "[launch] enqueue ok keys={:?}",
                top_keys(&enqueue_payload),
            );
            let session_token = if let Some(tok) = extract_direct_enqueue_token(&enqueue_payload) {
                drop(ws);
                tok
            } else {
                // WHY: pure event-driven WS wait with zero REST polling prevents rate-limit timeouts during queues.
                let mut connector = LiveQueueWsConnector {
                    client,
                    session,
                    user_id: &user_id,
                };
                let wait_res = wait_for_queue_offer(
                    Some(ws),
                    app_id,
                    QueueTimings::default(),
                    &mut connector,
                    &mut on_stage,
                )
                .await;
                match wait_res {
                    Ok(tok) => tok,
                    Err(fail) => {
                        if fail.should_dequeue {
                            let _ = client.dequeue(session).await;
                        }
                        return Err(ApiError {
                            status: fail.status,
                            message: fail.message,
                            details: None,
                            error_code: None,
                        });
                    }
                }
            };

            on_stage(LaunchStage::Starting);
            match client.start_v2(session, &session_token).await {
                Ok(payload) => payload,
                Err(e) if e.code() == Some(340006) => {
                    client.start_v1(session, app_id).await.map_err(map_launch_api_error)?
                }
                Err(e) => return Err(map_launch_api_error(e)),
            }
        }
    };

    let start_url = find_nested_string(&start_payload, &["url", "redirectUrl", "streamingUrl"]);
    let session_id = find_nested_string(&start_payload, &["sessionId", "sessionID", "sid"])
        .or_else(|| start_url.as_deref().and_then(extract_session_id_from_url))
        .ok_or_else(|| ApiError {
            status: 502,
            message: "Boosteroid did not return a streaming session id.".into(),
            details: Some(start_payload.clone()),
            error_code: None,
        })?;

    let mut gateways = find_nested_gateways(&start_payload, &["gateways", "gateway", "gw"]);
    if gateways.is_empty() {
        gateways = client.get_gateways(session).await.unwrap_or_default();
    }

    on_stage(LaunchStage::FetchingDetails);
    let session_details = wait_for_details(client, session, &session_id).await?;
    let details_query = session_details
        .as_ref()
        .and_then(|d| find_nested_string(d, &["queryString", "query", "sessionQuery"]));
    let start_query = find_nested_string(&start_payload, &["queryString", "query", "sessionQuery"]);
    let preferred_gateway = session_details
        .as_ref()
        .and_then(|d| find_nested_string(d, &["gw", "gateway"]));
    let details_gateways = session_details
        .as_ref()
        .map(|d| find_nested_gateways(d, &["gateways", "gateway", "gw"]))
        .unwrap_or_default();

    let mut session_queries: Vec<String> = Vec::new();
    if let Some(q) = &details_query {
        session_queries.push(q.clone());
    }
    if let Some(q) = &start_query {
        session_queries.push(q.clone());
    }
    session_queries.extend(extract_session_queries(&start_payload));
    session_queries.push(streaming_query_for_session(&session_id, start_url.as_deref()));
    session_queries = uniq(session_queries);

    if !details_gateways.is_empty() {
        let mut merged = details_gateways;
        merged.extend(gateways);
        gateways = merged;
    }

    if !session_queries.iter().any(|q| q != &format!("?sessionId={session_id}")) {
        return Err(ApiError {
            status: 502,
            message: "Boosteroid did not return a gateway stream query for the launched machine.".into(),
            details: Some(serde_json::json!({
                "sessionId": session_id,
                "sessionDetails": session_details,
                "startPayload": start_payload,
            })),
            error_code: None,
        });
    }

    Ok(LaunchResult {
        session_id,
        preferred_gateway,
        gateways,
        session_queries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct NoopConnector;

    impl QueueWsConnector for NoopConnector {
        async fn reconnect(&mut self, _force_refresh: bool) -> Result<QueueWsHandle, WsConnectError> {
            unreachable!("should not reconnect")
        }
    }

    struct ScriptedConnector {
        refreshed: Arc<AtomicUsize>,
        next_items: Option<Vec<QueueWsItem>>,
    }

    impl QueueWsConnector for ScriptedConnector {
        async fn reconnect(&mut self, force_refresh: bool) -> Result<QueueWsHandle, WsConnectError> {
            if force_refresh {
                self.refreshed.fetch_add(1, Ordering::SeqCst);
            }
            let items = self.next_items.take().unwrap_or_default();
            Ok(mock_ws(items))
        }
    }

    fn mock_ws(items: Vec<QueueWsItem>) -> QueueWsHandle {
        let (tx, rx) = mpsc::channel(32);
        let (cancel, _cancel_rx) = watch::channel(false);
        tokio::spawn(async move {
            for item in items {
                if tx.send(item).await.is_err() {
                    break;
                }
            }
            std::future::pending::<()>().await;
        });
        QueueWsHandle { rx, cancel }
    }

    fn fast_timings() -> QueueTimings {
        QueueTimings {
            initial_added_timeout: Duration::from_millis(120),
            after_added_timeout: Duration::from_millis(150),
            state_timeout: Duration::from_millis(150),
            disconnect_timeout: Duration::from_millis(200),
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(60),
        }
    }

    #[tokio::test]
    async fn queue_wait_handles_full_queue_progression_and_start() {
        let ws = mock_ws(vec![
            QueueWsItem::Event(QueueWsEvent::QueueAdded),
            QueueWsItem::Event(QueueWsEvent::QueueState {
                position: 18,
                eta_secs: 420,
            }),
            QueueWsItem::Event(QueueWsEvent::QueueState {
                position: 0,
                eta_secs: 0,
            }),
            QueueWsItem::Event(QueueWsEvent::QueueStart {
                token: "offer-other-app".into(),
                app_id: Some(999),
            }),
            QueueWsItem::Event(QueueWsEvent::QueueStart {
                token: "offer-my-app-123".into(),
                app_id: Some(42),
            }),
        ]);
        let mut stages = Vec::new();
        let mut connector = NoopConnector;
        let res = wait_for_queue_offer(Some(ws), 42, fast_timings(), &mut connector, |s| stages.push(s)).await;
        assert_eq!(res.as_deref(), Ok("offer-my-app-123"));
        assert_eq!(
            stages,
            vec![
                LaunchStage::Queued(QueueStateInfo {
                    position: None,
                    eta_secs: None,
                    reconnecting: false,
                }),
                LaunchStage::Queued(QueueStateInfo {
                    position: Some(18),
                    eta_secs: Some(420),
                    reconnecting: false,
                }),
                LaunchStage::Queued(QueueStateInfo {
                    position: Some(0),
                    eta_secs: Some(0),
                    reconnecting: false,
                }),
            ]
        );
    }

    #[tokio::test]
    async fn queue_wait_reconnects_and_refreshes_on_unauthenticated_close() {
        let ws1 = mock_ws(vec![
            QueueWsItem::Event(QueueWsEvent::QueueState {
                position: 5,
                eta_secs: 180,
            }),
            QueueWsItem::Event(QueueWsEvent::WebsocketClosed {
                reason: "Unauthenticated".into(),
            }),
        ]);
        let refreshed = Arc::new(AtomicUsize::new(0));
        let mut connector = ScriptedConnector {
            refreshed: refreshed.clone(),
            next_items: Some(vec![
                QueueWsItem::Event(QueueWsEvent::Pong),
                QueueWsItem::Event(QueueWsEvent::QueueStart {
                    token: "fresh-token-999".into(),
                    app_id: Some(42),
                }),
            ]),
        };
        let mut stages = Vec::new();
        let res = wait_for_queue_offer(
            Some(ws1),
            42,
            QueueTimings {
                disconnect_timeout: Duration::from_secs(2),
                state_timeout: Duration::from_secs(2),
                ..fast_timings()
            },
            &mut connector,
            |s| stages.push(s),
        )
        .await;
        assert_eq!(res.as_deref(), Ok("fresh-token-999"));
        assert_eq!(refreshed.load(Ordering::SeqCst), 1);
        assert!(stages.contains(&LaunchStage::Queued(QueueStateInfo {
            position: Some(5),
            eta_secs: Some(180),
            reconnecting: true,
        })));
        assert!(stages.contains(&LaunchStage::Queued(QueueStateInfo {
            position: Some(5),
            eta_secs: Some(180),
            reconnecting: false,
        })));
    }

    #[tokio::test]
    async fn queue_wait_stops_immediately_on_removed_unavailable_and_4400() {
        let ws_removed = mock_ws(vec![QueueWsItem::Event(QueueWsEvent::QueueRemoved {
            reason: Some("Admin maintenance".into()),
        })]);
        let mut connector = NoopConnector;
        let err = wait_for_queue_offer(Some(ws_removed), 42, fast_timings(), &mut connector, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.status, 403);
        assert!(err.message.contains("Admin maintenance"));
        assert!(!err.should_dequeue);

        let ws_unavail = mock_ws(vec![QueueWsItem::Event(QueueWsEvent::QueueUnavailable {
            reason: None,
        })]);
        let err = wait_for_queue_offer(Some(ws_unavail), 42, fast_timings(), &mut connector, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert!(!err.should_dequeue);

        let ws_4400 = mock_ws(vec![QueueWsItem::Disconnected {
            close_code: Some(4400),
            reason: "Rejected".into(),
        }]);
        let err = wait_for_queue_offer(Some(ws_4400), 42, fast_timings(), &mut connector, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.status, 403);
        assert!(err.should_dequeue);
    }

    #[tokio::test]
    async fn queue_wait_times_out_and_requests_dequeue_when_state_stalls() {
        let ws = mock_ws(vec![QueueWsItem::Event(QueueWsEvent::QueueState {
            position: 12,
            eta_secs: 600,
        })]);
        let mut connector = NoopConnector;
        let err = wait_for_queue_offer(Some(ws), 42, fast_timings(), &mut connector, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.status, 504);
        assert!(err.should_dequeue);
    }

    #[tokio::test]
    async fn queue_wait_stays_alive_across_multiple_state_updates_beyond_single_window() {
        let (tx, rx) = mpsc::channel(32);
        let (cancel, _cancel_rx) = watch::channel(false);
        let ws = QueueWsHandle { rx, cancel };
        tokio::spawn(async move {
            for pos in [3u32, 2, 1, 0] {
                let _ = tx
                    .send(QueueWsItem::Event(QueueWsEvent::QueueState {
                        position: pos,
                        eta_secs: pos * 60,
                    }))
                    .await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            let _ = tx
                .send(QueueWsItem::Event(QueueWsEvent::QueueStart {
                    token: "long-wait-token".into(),
                    app_id: Some(7),
                }))
                .await;
        });
        let mut connector = NoopConnector;
        let res = wait_for_queue_offer(Some(ws), 7, fast_timings(), &mut connector, |_| {}).await;
        assert_eq!(res.as_deref(), Ok("long-wait-token"));
    }
}
