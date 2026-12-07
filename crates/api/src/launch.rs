use crate::auth::*;
use crate::client::*;
use quasar_protocol::launch::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, Clone, PartialEq)]
pub enum LaunchStage {
    TerminatingPrevious,
    Resuming,
    ConnectingRealtime,
    Enqueued,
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

struct RealtimeQueueListener {
    messages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    notify: Arc<Notify>,
    cancel: tokio::sync::watch::Sender<bool>,
}

impl RealtimeQueueListener {
    async fn start(client: &BoosteroidClient, session: &mut AuthSession) -> Option<Self> {
        let _ = client.ensure_valid_token(session).await;
        let user_id = session.user.as_ref().and_then(|u| u.id.clone())?;
        let token = session.access_token.clone();
        if token.is_empty() || user_id.is_empty() {
            return None;
        }
        let url = format!(
            "wss://cloud.boosteroid.com/ws?uid={}&token={}",
            percent_encode(&user_id),
            percent_encode(&token)
        );
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
        let messages = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let notify = Arc::new(Notify::new());
        let messages_task = messages.clone();
        let notify_task = notify.clone();
        tokio::spawn(async move {
            let tcp = match connect_tcp_v4_first("cloud.boosteroid.com", 443, Duration::from_secs(4)).await {
                Ok(s) => s,
                Err(e) => {
                    log::info!("[launch] realtime tcp connect failed: {e}");
                    let _ = connected_tx.send(());
                    return;
                }
            };
            let ws = tokio_tungstenite::client_async_tls_with_config(&url, tcp, None, None).await;
            let mut socket = match ws {
                Ok((s, _)) => {
                    let _ = connected_tx.send(());
                    s
                }
                Err(e) => {
                    log::info!("[launch] realtime ws connect failed: {e}");
                    let _ = connected_tx.send(());
                    return;
                }
            };
            let mut ping = tokio::time::interval(Duration::from_secs(5));
            ping.tick().await;
            loop {
                tokio::select! {
                    msg = socket.next() => {
                        match msg {
                            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                                    messages_task.lock().await.push(v);
                                    notify_task.notify_waiters();
                                }
                            }
                            Some(Ok(_)) => {}
                            _ => break,
                        }
                    }
                    _ = ping.tick() => {
                        let _ = socket.send(tokio_tungstenite::tungstenite::Message::Text("{\"type\":\"ping\"}".into())).await;
                    }
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() { break; }
                    }
                }
            }
            let _ = socket.close(None).await;
        });
        let _ = tokio::time::timeout(Duration::from_millis(800), connected_rx).await;
        Some(Self { messages, notify, cancel: cancel_tx })
    }

    async fn payloads(&self) -> Vec<Value> {
        self.messages.lock().await.clone()
    }

    fn close(&self) {
        let _ = self.cancel.send(true);
    }
}

async fn discover_signals(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    app_id: u64,
    seed: &Value,
    realtime: &[Value],
) -> SessionSignals {
    let mut payloads: Vec<Value> = Vec::with_capacity(realtime.len() + 4);
    payloads.push(seed.clone());
    payloads.extend(realtime.iter().cloned());

    let immediate = collect_session_signals(app_id, &payloads);
    if !immediate.session_tokens.is_empty()
        || immediate.session_queries.iter().any(|q| get_session_id_from_query(q).is_some())
    {
        return immediate;
    }

    let _ = client.ensure_valid_token(session).await;
    let snap = session.clone();
    let (r_live, r_last, r_active) = tokio::join!(
        client.request_readonly(&snap, reqwest::Method::GET, "/api/v1/streaming/user/last-session/live"),
        client.request_readonly(&snap, reqwest::Method::GET, "/api/v1/streaming/user/last-session"),
        client.request_readonly(&snap, reqwest::Method::GET, "/api/v1/streaming/user/active-sessions"),
    );
    for v in [r_live, r_last, r_active].into_iter().flatten() {
        payloads.push(unwrap_record(&v));
    }
    collect_session_signals(app_id, &payloads)
}

async fn wait_for_startable(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    app_id: u64,
    enqueue_payload: &Value,
    realtime: &RealtimeQueueListener,
    on_stage: &mut (dyn FnMut(LaunchStage) + Send),
) -> SessionSignals {
    let mut best = collect_session_signals(app_id, std::slice::from_ref(enqueue_payload));
    if !best.session_tokens.is_empty()
        || best.session_queries.iter().any(|q| get_session_id_from_query(q).is_some())
    {
        return best;
    }

    on_stage(LaunchStage::WaitingForMachine);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut attempt = 0u32;
    while tokio::time::Instant::now() < deadline {
        let realtime_payloads = realtime.payloads().await;
        let signals = discover_signals(client, session, app_id, enqueue_payload, &realtime_payloads).await;
        let has_query_with_id = signals.session_queries.iter().any(|q| get_session_id_from_query(q).is_some());
        if !signals.session_tokens.is_empty() || has_query_with_id {
            return signals;
        }
        if !signals.queued_session_ids.is_empty() {
            best = signals;
        }
        attempt = attempt.saturating_add(1);
        let wait_dur = if attempt <= 4 {
            Duration::from_millis(600)
        } else {
            Duration::from_millis(1500)
        };
        tokio::select! {
            _ = realtime.notify.notified() => {}
            _ = tokio::time::sleep(wait_dur) => {}
        }
    }
    best
}

async fn wait_for_details(
    client: &BoosteroidClient,
    session: &mut AuthSession,
    session_id: &str,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut latest = None;
    let mut attempt = 0u32;
    while tokio::time::Instant::now() < deadline {
        if let Ok(details) = client.get_session_details(session, session_id).await {
            if find_nested_string(&details, &["queryString", "query", "sessionQuery"]).is_some() {
                return Some(details);
            }
            latest = Some(details);
        }
        attempt = attempt.saturating_add(1);
        let wait_dur = if attempt <= 6 {
            Duration::from_millis(350)
        } else {
            Duration::from_millis(1000)
        };
        tokio::time::sleep(wait_dur).await;
    }
    latest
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
    let _ = client.ensure_valid_token(session).await;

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
    let realtime = RealtimeQueueListener::start(client, session).await;
    let dummy_realtime;
    let realtime_ref: &RealtimeQueueListener = match &realtime {
        Some(r) => r,
        None => {
            dummy_realtime = RealtimeQueueListener {
                messages: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                notify: Arc::new(Notify::new()),
                cancel: tokio::sync::watch::channel(false).0,
            };
            &dummy_realtime
        }
    };

    let mut start_payload: Option<Value> = None;
    let mut use_v1_fallback = false;
    let mut failure: Option<ApiError> = None;

    let launch_flow = async {
        on_stage(LaunchStage::Enqueued);
        let enqueue_payload = client.enqueue(session, app_id).await?;
        log::info!(
            "[launch] enqueue ok keys={:?} preview={}",
            top_keys(&enqueue_payload),
            match &enqueue_payload {
                Value::String(s) => format!("len={} head={}", s.len(), truncate_utf8(s, 80)),
                other if other.is_object() => "<object>".to_string(),
                other if other.is_array() => "<array>".to_string(),
                _ => "<scalar>".to_string(),
            }
        );
        let signals = wait_for_startable(client, session, app_id, &enqueue_payload, realtime_ref, &mut on_stage).await;
        on_stage(LaunchStage::Starting);

        for (ti, token) in signals.session_tokens.iter().enumerate() {
            log::info!("[launch] start_v2 attempt {ti} token_len={}", token.len());
            match client.start_v2(session, app_id, token).await {
                Ok(payload) => {
                    start_payload = Some(payload);
                    break;
                }
                Err(e) => match e.code() {
                    Some(340005) => {
                        let _ = client.dequeue(session).await;
                        let next_enqueue = client.enqueue(session, app_id).await?;
                        let next_signals = wait_for_startable(client, session, app_id, &next_enqueue, realtime_ref, &mut on_stage).await;
                        for next_token in &next_signals.session_tokens {
                            if let Ok(payload) = client.start_v2(session, app_id, next_token).await {
                                start_payload = Some(payload);
                                break;
                            }
                        }
                        if start_payload.is_some() {
                            break;
                        }
                    }
                    Some(340006) => {
                        use_v1_fallback = true;
                        break;
                    }
                    Some(340007) => continue,
                    _ => {
                        if e.status == 400 {
                            continue;
                        }
                        return Err(e);
                    }
                },
            }
        }
        if start_payload.is_none() && !use_v1_fallback {
            if let Some(direct_id) = signals
                .session_queries
                .iter()
                .filter_map(|q| get_session_id_from_query(q))
                .next()
            {
                start_payload = Some(serde_json::json!({"sessionId": direct_id}));
            }
        }
        Ok::<(), ApiError>(())
    };

    match launch_flow.await {
        Ok(()) => {}
        Err(e) => {
            if e.code() == Some(340006) {
                use_v1_fallback = true;
            } else {
                failure = Some(e);
            }
        }
    }
    if let Some(r) = &realtime {
        r.close();
    }
    if let Some(e) = failure {
        return Err(e);
    }
    if start_payload.is_none() && use_v1_fallback {
        start_payload = Some(client.start_v1(session, app_id).await?);
    }
    let start_payload = start_payload.ok_or_else(|| ApiError {
        status: 504,
        message: "Timed out waiting for Boosteroid to provide a startable virtual machine.".into(),
        details: None,
        error_code: None,
    })?;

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
    let session_details = wait_for_details(client, session, &session_id).await;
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
