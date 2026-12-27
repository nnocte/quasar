use crate::auth::*;
use quasar_protocol::launch::{first_gateway_value, percent_encode};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub const QR_LOGIN_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrLoginError {
    Cancelled,
    Expired,
}

impl std::fmt::Display for QrLoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QrLoginError::Cancelled => write!(f, "QR login cancelled."),
            QrLoginError::Expired => write!(f, "QR code expired. Generate a new code to sign in."),
        }
    }
}

impl std::error::Error for QrLoginError {}

#[derive(Debug, Clone)]
pub struct PlaygroundLocation {
    pub id: u64,
    pub title: String,
    pub country: String,
    pub active: bool,
    pub up: bool,
    pub gateway_hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSessionInfo {
    pub session_id: String,
    pub app_id: Option<u64>,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct PaginatedApps {
    pub items: Vec<Value>,
    pub current_page: u32,
    pub last_page: u32,
    pub total: u64,
}

fn is_terminal_session_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "en"
            | "sa"
            | "saving"
            | "finished"
            | "finish"
            | "closed"
            | "close"
            | "terminated"
            | "terminating"
            | "ended"
            | "end"
            | "cancelled"
            | "canceled"
            | "failed"
            | "error"
            | "expired"
            | "stopped"
            | "inactive"
            | "done"
            | "completed"
            | "0"
    )
}

fn is_live_session_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "li" | "live" | "running" | "active" | "streaming" | "connected" | "warm"
    )
}

fn parse_active_session_record(value: &Value, from_live_endpoint: bool) -> Option<ActiveSessionInfo> {
    let session_id = quasar_protocol::launch::find_nested_string(
        value,
        &["sessionId", "sessionID", "sid", "session_id"],
    )
    .or_else(|| {
        quasar_protocol::launch::find_nested_string(value, &["url", "redirectUrl", "streamingUrl"])
            .as_deref()
            .and_then(quasar_protocol::launch::extract_session_id_from_url)
    })?;
    if session_id.trim().is_empty() {
        return None;
    }

    let status = quasar_protocol::launch::find_nested_string(value, &["status", "state", "sessionStatus"])
        .or_else(|| {
            value
                .get("status")
                .or_else(|| value.get("state"))
                .and_then(|v| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();

    if !status.is_empty() && is_terminal_session_status(&status) {
        return None;
    }
    if from_live_endpoint {
        // WHY: /last-session/live omits status when live, but may still return non-live codes like "UN"/"SA".
        if !status.is_empty() && !is_live_session_status(&status) {
            return None;
        }
    } else if !is_live_session_status(&status) {
        return None;
    }

    let app_id = find_nested_u64(value, &["appId", "app_id", "applicationId", "application_id"]);
    Some(ActiveSessionInfo {
        session_id,
        app_id,
        status: if status.is_empty() { "LI".to_string() } else { status },
    })
}

fn find_nested_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    match value {
        Value::Object(map) => {
            for k in keys {
                if let Some(v) = map.get(*k) {
                    if let Some(n) = v.as_u64() {
                        return Some(n);
                    }
                    if let Some(s) = v.as_str() {
                        if let Ok(n) = s.trim().parse::<u64>() {
                            return Some(n);
                        }
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = find_nested_u64(v, keys) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| find_nested_u64(item, keys)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub details: Option<Value>,
    pub error_code: Option<u64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "API {}: {}", self.status, self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub fn code(&self) -> Option<u64> {
        self.error_code.or_else(|| {
            let text = format!(
                "{} {}",
                self.message,
                self.details.as_ref().map(|d| d.to_string()).unwrap_or_default()
            );
            quasar_protocol::launch::extract_error_code(&text)
        })
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

fn err_from(status: u16, body: Option<&Value>, retry_after_secs: Option<u64>) -> ApiError {
    let (mut message, details) = match body {
        Some(v @ Value::Object(_)) => {
            let msg = v
                .get("message")
                .and_then(|x| x.as_str())
                .or_else(|| v.get("error_message").and_then(|x| x.as_str()))
                .or_else(|| v.get("error").and_then(|e| e.get("message")).and_then(|x| x.as_str()))
                .or_else(|| v.get("error").and_then(|x| x.as_str()))
                .unwrap_or("Unexpected upstream error")
                .to_string();
            let det = v.get("errors").cloned().or_else(|| v.get("error").cloned());
            (msg, det)
        }
        _ => ("Unexpected upstream error".to_string(), None),
    };
    if status == 429 && (message.is_empty() || message == "Unexpected upstream error") {
        message = match retry_after_secs {
            Some(secs) if secs > 0 => {
                format!("Rate limited by Boosteroid. Please wait {secs}s before trying again.")
            }
            _ => "Rate limited by Boosteroid. Please wait a few minutes before trying again.".to_string(),
        };
    }
    let code_text = format!("{} {}", message, body.map(|b| b.to_string()).unwrap_or_default());
    ApiError {
        status,
        message,
        details,
        error_code: quasar_protocol::launch::extract_error_code(&code_text),
    }
}

fn unwrap_array(data: &Value) -> Vec<Value> {
    match data {
        Value::Array(items) => items.clone(),
        Value::Object(map) => {
            for key in ["data", "applications", "items", "results"] {
                if let Some(Value::Array(items)) = map.get(key) {
                    return items.clone();
                }
            }
            for v in map.values() {
                let inner = unwrap_array(v);
                if !inner.is_empty() {
                    return inner;
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn append_query(pathname: &str, query: &[(String, String)]) -> String {
    if query.is_empty() {
        return pathname.to_string();
    }
    let qs: Vec<String> = query
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect();
    format!("{pathname}?{}", qs.join("&"))
}

#[derive(Clone)]
pub struct BoosteroidClient {
    http: reqwest::Client,
    refresh_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl Default for BoosteroidClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BoosteroidClient {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .pool_idle_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("reqwest client");
        Self { http, refresh_locks: Arc::new(Mutex::new(HashMap::new())) }
    }

    fn auth_headers(&self, session: &AuthSession) -> Vec<(String, String)> {
        let mut headers = desktop_request_headers();
        if !session.access_token.is_empty() {
            headers.push((
                "Authorization".to_string(),
                normalize_authorization_value(&session.access_token),
            ));
        }
        let auth_data = session.auth_data_token();
        if !auth_data.is_empty() {
            headers.push(("Authorization-Data".to_string(), auth_data));
        }
        headers
    }

    pub async fn ensure_valid_token(&self, session: &mut AuthSession) -> ApiResult<()> {
        if (session.access_token.is_empty() || session.is_expired()) && !session.refresh_token.is_empty() {
            self.refresh_session(session).await?;
        }
        Ok(())
    }

    async fn request(
        &self,
        session: &mut AuthSession,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ApiResult<Value> {
        self.ensure_valid_token(session).await?;
        match self.request_mut_once(session, method.clone(), path, body.clone()).await {
            Ok(v) => Ok(v),
            Err(e) if e.status == 401 && !session.refresh_token.is_empty() => {
                self.force_refresh_session(session).await?;
                self.request_mut_once(session, method, path, body).await
            }
            Err(e) => Err(e),
        }
    }

    async fn request_mut_once(
        &self,
        session: &mut AuthSession,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ApiResult<Value> {
        let v = self.request_once(session, method, path, body).await?;
        session.update_auth_data_from_response(&v);
        Ok(v)
    }

    async fn request_once(
        &self,
        session: &AuthSession,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ApiResult<Value> {
        let url = format!("{UPSTREAM_BASE_URL}{path}");
        let mut req = self.http.request(method, &url);
        for (k, v) in self.auth_headers(session) {
            req = req.header(k, v);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| ApiError {
            status: 0,
            message: format!("request failed: {e}"),
            details: None,
            error_code: None,
        })?;
        let status = resp.status().as_u16();
        let retry_after_secs = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let parsed: Option<Value> = resp.json::<Value>().await.ok();
        if (200..300).contains(&(status as i32)) {
            Ok(parsed.unwrap_or(Value::Null))
        } else {
            Err(err_from(status, parsed.as_ref(), retry_after_secs))
        }
    }

    async fn refresh_lock_for(&self, refresh_token: &str) -> Arc<Mutex<()>> {
        let key = {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut h = DefaultHasher::new();
            refresh_token.hash(&mut h);
            h.finish().to_string()
        };
        let mut map = self.refresh_locks.lock().await;
        map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    pub async fn refresh_session(&self, session: &mut AuthSession) -> ApiResult<()> {
        self.refresh_session_inner(session, false).await
    }

    pub async fn force_refresh_session(&self, session: &mut AuthSession) -> ApiResult<()> {
        self.refresh_session_inner(session, true).await
    }

    async fn refresh_session_inner(&self, session: &mut AuthSession, force: bool) -> ApiResult<()> {
        let lock = self.refresh_lock_for(&session.refresh_token.clone()).await;
        let _guard = lock.lock().await;
        if !force && !session.access_token.is_empty() && !session.is_expired() {
            return Ok(());
        }

        let mut v2_req = self
            .http
            .post(format!("{UPSTREAM_BASE_URL}/api/v2/auth/refresh-token"))
            .json(&serde_json::json!({"refreshToken": session.refresh_token}));
        for (k, v) in desktop_request_headers() {
            v2_req = v2_req.header(k, v);
        }
        if let Ok(resp) = v2_req.send().await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<Value>().await {
                    if let Ok(upgraded) = create_session_from_auth_payload(&parsed) {
                        if !upgraded.access_token.is_empty() {
                            session.access_token = upgraded.access_token;
                            if !upgraded.refresh_token.is_empty() {
                                session.refresh_token = upgraded.refresh_token;
                            }
                            if upgraded.user_data.is_some() {
                                session.user_data = upgraded.user_data;
                            }
                            session.expires_at = upgraded.expires_at;
                            let _ = TokenStore::save(session);
                            return Ok(());
                        }
                    }
                }
            }
        }

        let mut v1_req = self
            .http
            .post(format!("{UPSTREAM_BASE_URL}/api/v1/auth/refresh-token"))
            .json(&serde_json::json!({"refresh_token": session.refresh_token}));
        for (k, v) in desktop_request_headers() {
            v1_req = v1_req.header(k, v);
        }
        let resp = v1_req.send().await.map_err(|e| ApiError {
            status: 0,
            message: format!("refresh failed: {e}"),
            details: None,
            error_code: None,
        })?;
        let status = resp.status().as_u16();
        let retry_after_secs = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let parsed: Option<Value> = resp.json::<Value>().await.ok();
        if !(200..300).contains(&(status as i32)) {
            let e = err_from(status, parsed.as_ref(), retry_after_secs);
            log::info!("[api] refresh failed status={} code={:?} msg={}", e.status, e.code(), e.message);
            return Err(e);
        }
        let raw_val = parsed.unwrap_or(Value::Null);
        let upgraded = create_session_from_auth_payload(&raw_val).map_err(|m| ApiError {
            status: 502,
            message: m,
            details: None,
            error_code: None,
        })?;
        if upgraded.access_token.is_empty() {
            return Err(ApiError {
                status: 502,
                message: "refresh response missing access_token".into(),
                details: None,
                error_code: None,
            });
        }
        session.access_token = upgraded.access_token;
        if !upgraded.refresh_token.is_empty() {
            session.refresh_token = upgraded.refresh_token;
        }
        if upgraded.user_data.is_some() {
            session.user_data = upgraded.user_data;
        }
        session.expires_at = upgraded.expires_at;
        let _ = TokenStore::save(session);
        Ok(())
    }

    pub async fn qr_login<F>(
        &self,
        on_validation_url: F,
        cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<AuthSession, QrLoginError>
    where
        F: FnMut(String),
    {
        self.qr_login_with_timeout(QR_LOGIN_TIMEOUT, on_validation_url, cancelled)
            .await
    }

    pub async fn qr_login_with_timeout<F>(
        &self,
        timeout: Duration,
        mut on_validation_url: F,
        mut cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<AuthSession, QrLoginError>
    where
        F: FnMut(String),
    {
        if *cancelled.borrow() {
            return Err(QrLoginError::Cancelled);
        }
        let auth_code = uuid::Uuid::new_v4().to_string();
        let validation_url = format!("{UPSTREAM_BASE_URL}/api/v1/auth/login/qr-code/validate?auth-code={auth_code}");
        on_validation_url(validation_url);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if *cancelled.borrow() {
                return Err(QrLoginError::Cancelled);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(QrLoginError::Expired);
            }
            let mut req = self
                .http
                .post(format!("{UPSTREAM_BASE_URL}/api/v1/auth/login/qr-code/sync"))
                .timeout(Duration::from_secs(20))
                .json(&serde_json::json!({"auth-code": auth_code, "clientId": QR_CLIENT_ID}));
            for (k, v) in qr_sync_headers() {
                req = req.header(k, v);
            }
            let send_res = tokio::select! {
                biased;
                res = cancelled.changed() => {
                    if res.is_err() || *cancelled.borrow() {
                        return Err(QrLoginError::Cancelled);
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(QrLoginError::Expired);
                }
                resp = req.send() => resp,
            };
            if let Ok(resp) = send_res {
                if resp.status().as_u16() == 200 {
                    let json_res = tokio::select! {
                        biased;
                        res = cancelled.changed() => {
                            if res.is_err() || *cancelled.borrow() {
                                return Err(QrLoginError::Cancelled);
                            }
                            continue;
                        }
                        parsed = resp.json::<Value>() => parsed,
                    };
                    if let Ok(payload) = json_res {
                        if let Ok(mut session) = create_session_from_auth_payload(&payload) {
                            {
                                let mut probe = session.clone();
                                probe.access_token.clear();
                                probe.expires_at = None;
                                if self.refresh_session(&mut probe).await.is_ok() {
                                    session = probe;
                                }
                            }
                            if let Ok(user) = self.get_user(&mut session).await {
                                session.user = User::from_value(&user);
                            }
                            let _ = TokenStore::save(&session);
                            return Ok(session);
                        }
                    }
                }
            }
            tokio::select! {
                biased;
                res = cancelled.changed() => {
                    if res.is_err() || *cancelled.borrow() {
                        return Err(QrLoginError::Cancelled);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(QrLoginError::Expired);
                }
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }

    pub async fn logout(&self, session: &mut AuthSession) {
        let _ = self
            .request_once(
                session,
                reqwest::Method::POST,
                "/api/v2/auth/logout",
                Some(serde_json::json!({})),
            )
            .await;
        TokenStore::clear();
    }

    pub async fn get_user(&self, session: &mut AuthSession) -> ApiResult<Value> {
        // WHY: /api/v1/user returns full profile fields in a single RTT, falling back to /api/v2/user.
        if let Ok(v1) = self.request(session, reqwest::Method::GET, "/api/v1/user", None).await {
            let rec = quasar_protocol::launch::unwrap_record(&v1);
            if rec.is_object() {
                return Ok(rec);
            }
        }
        let data = self.request(session, reqwest::Method::GET, "/api/v2/user", None).await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn get_playgrounds(&self, session: &mut AuthSession) -> ApiResult<Vec<PlaygroundLocation>> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/streaming/playgrounds", None)
            .await?;
        let items = unwrap_array(&data);
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(id) = item.get("id").and_then(|v| v.as_u64()) else { continue };
            let title = item
                .get("title")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("Server")
                .to_string();
            let country = item
                .get("location")
                .and_then(|l| l.get("country"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let active = item.get("active").and_then(|v| v.as_bool()).unwrap_or(true);
            let up = item
                .get("status")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("UP"))
                .unwrap_or(true);
            let gateway_hosts = item
                .get("gateways")
                .and_then(|g| g.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(first_gateway_value)
                        .map(|raw| {
                            raw.trim()
                                .trim_start_matches("https://")
                                .trim_start_matches("http://")
                                .trim_start_matches("wss://")
                                .trim_start_matches("ws://")
                                .split('/')
                                .next()
                                .unwrap_or("")
                                .split(':')
                                .next()
                                .unwrap_or("")
                                .to_ascii_lowercase()
                        })
                        .filter(|h| !h.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            out.push(PlaygroundLocation { id, title, country, active, up, gateway_hosts });
        }
        Ok(out)
    }

    pub async fn update_preferred_playgrounds(
        &self,
        session: &mut AuthSession,
        preferred_ids: &[u64],
    ) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::PATCH,
                "/api/v1/user/update/preferred-playgrounds",
                Some(serde_json::json!({"preferredPlaygrounds": preferred_ids})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn update_streaming_regions(
        &self,
        session: &mut AuthSession,
        only_my_region: bool,
    ) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::PATCH,
                "/api/v1/user/update/streaming-regions",
                Some(serde_json::json!({"onlyMyRegion": only_my_region})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn get_installed(&self, session: &mut AuthSession, query: &[(String, String)]) -> ApiResult<Vec<Value>> {
        let path = append_query("/api/v1/boostore/applications/installed", query);
        let data = self.request(session, reqwest::Method::GET, &path, None).await?;
        Ok(unwrap_array(&data))
    }

    pub async fn get_catalog_page(
        &self,
        session: &mut AuthSession,
        query: &[(String, String)],
    ) -> ApiResult<PaginatedApps> {
        let path = append_query("/api/v1/boostore/applications", query);
        let data = self.request(session, reqwest::Method::GET, &path, None).await?;
        let items = unwrap_array(&data);
        let meta = data.get("meta");
        let current_page = meta
            .and_then(|m| m.get("current_page"))
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;
        let last_page = meta
            .and_then(|m| m.get("last_page"))
            .and_then(|v| v.as_u64())
            .unwrap_or(current_page as u64) as u32;
        let total = meta
            .and_then(|m| m.get("total"))
            .and_then(|v| v.as_u64())
            .unwrap_or(items.len() as u64);
        Ok(PaginatedApps {
            items,
            current_page,
            last_page: last_page.max(current_page),
            total,
        })
    }

    pub async fn search_catalog(&self, session: &mut AuthSession, query: &[(String, String)]) -> ApiResult<Vec<Value>> {
        let path = append_query("/api/v1/boostore/applications/search", query);
        let data = self.request(session, reqwest::Method::GET, &path, None).await?;
        Ok(unwrap_array(&data))
    }

    pub async fn get_collections(&self, session: &mut AuthSession) -> ApiResult<Vec<Value>> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/boostore/applications/collections", None)
            .await?;
        Ok(unwrap_array(&data))
    }

    pub async fn get_genres(&self, session: &mut AuthSession) -> ApiResult<Vec<Value>> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/boostore/applications/genres", None)
            .await?;
        Ok(unwrap_array(&data))
    }

    pub async fn get_platforms(&self, session: &mut AuthSession) -> ApiResult<Vec<Value>> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/boostore/applications/platforms", None)
            .await?;
        Ok(unwrap_array(&data))
    }

    pub async fn get_order_by(&self, session: &mut AuthSession) -> ApiResult<Vec<Value>> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/boostore/applications/filters/order-by", None)
            .await?;
        Ok(unwrap_array(&data))
    }

    pub async fn install(&self, session: &mut AuthSession, app_id: u64) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::PATCH,
                &format!("/api/v1/boostore/applications/installed/{app_id}"),
                Some(serde_json::json!({})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn uninstall(&self, session: &mut AuthSession, app_id: u64) -> ApiResult<Value> {
        let data = self
            .request(session, reqwest::Method::DELETE, &format!("/api/v1/boostore/applications/installed/{app_id}"), None)
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn get_active_subscriptions(&self, session: &mut AuthSession) -> ApiResult<Vec<Value>> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/payments/subscriptions/active", None)
            .await?;
        Ok(unwrap_array(&data))
    }

    pub async fn get_gateways(&self, session: &mut AuthSession) -> ApiResult<Vec<Value>> {
        let data = self.request(session, reqwest::Method::GET, "/api/v1/streaming/gateways", None).await?;
        Ok(match &data {
            Value::Array(items) => items.clone(),
            Value::Object(m) => match m.get("data") {
                Some(Value::Array(items)) => items.clone(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
    }

    pub async fn get_session_details(&self, session: &mut AuthSession, session_id: &str) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::POST,
                &format!("/api/v1/streaming/session/details?sessionId={}", percent_encode(session_id)),
                Some(Value::Null),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn enqueue(&self, session: &mut AuthSession, app_id: u64) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::POST,
                "/api/v2/streaming/session/enqueue",
                Some(serde_json::json!({"appId": app_id})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn dequeue(&self, session: &mut AuthSession) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::POST,
                "/api/v2/streaming/session/dequeue",
                Some(serde_json::json!({})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn get_last_session(&self, session: &mut AuthSession) -> ApiResult<Value> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/streaming/user/last-session", None)
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn get_last_session_live(&self, session: &mut AuthSession) -> ApiResult<Value> {
        let data = self
            .request(session, reqwest::Method::GET, "/api/v1/streaming/user/last-session/live", None)
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn finish_session(&self, session: &mut AuthSession, session_id: &str) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::POST,
                "/api/v1/streaming/session/finish",
                Some(serde_json::json!({"sessionId": session_id})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn check_active_session(&self, session: &mut AuthSession) -> Option<ActiveSessionInfo> {
        if let Ok(live) = self.get_last_session_live(session).await {
            if let Some(info) = parse_active_session_record(&live, true) {
                return Some(info);
            }
        }
        if let Ok(last) = self.get_last_session(session).await {
            if let Some(info) = parse_active_session_record(&last, false) {
                return Some(info);
            }
        }
        None
    }

    pub async fn start_v1(&self, session: &mut AuthSession, app_id: u64) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::POST,
                "/api/v1/streaming/session/start",
                Some(serde_json::json!({"appId": app_id})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }

    pub async fn start_v2(&self, session: &mut AuthSession, session_token: &str) -> ApiResult<Value> {
        let data = self
            .request(
                session,
                reqwest::Method::POST,
                "/api/v2/streaming/session/start",
                Some(serde_json::json!({"sessionToken": session_token})),
            )
            .await?;
        Ok(quasar_protocol::launch::unwrap_record(&data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwrap_array_shapes() {
        assert_eq!(unwrap_array(&serde_json::json!({"data": [1, 2]})).len(), 2);
        assert_eq!(unwrap_array(&serde_json::json!([1, 2, 3])).len(), 3);
        assert!(unwrap_array(&serde_json::json!({"x": 1})).is_empty());
    }

    #[test]
    fn query_append_percent_encodes_special_chars() {
        assert_eq!(append_query("/p", &[("a".into(), "1".into())]), "/p?a=1");
        assert_eq!(
            append_query("/s", &[("name".into(), "Baldur's Gate 3 & More".into())]),
            "/s?name=Baldur%27s%20Gate%203%20%26%20More"
        );
        assert_eq!(append_query("/p", &[]), "/p");
    }

    #[test]
    fn active_session_parser_filters_terminal_statuses() {
        let live = serde_json::json!({"sessionId": "abc-123", "appId": 42, "status": "running"});
        let parsed = parse_active_session_record(&live, true).expect("live session");
        assert_eq!(parsed.session_id, "abc-123");
        assert_eq!(parsed.app_id, Some(42));
        assert_eq!(parsed.status, "running");

        let live_code = serde_json::json!({"sessionId": "abc-li", "appId": 42, "status": "LI"});
        assert!(parse_active_session_record(&live_code, true).is_some());
        assert!(parse_active_session_record(&live_code, false).is_some());

        for non_live in ["EN", "en", "SA", "saving", "UN", "finished", "ended", "terminated"] {
            let rec = serde_json::json!({"sessionId": "abc-123", "appId": 42, "status": non_live});
            assert!(
                parse_active_session_record(&rec, true).is_none(),
                "status {non_live} must not be treated as live"
            );
            assert!(
                parse_active_session_record(&rec, false).is_none(),
                "status {non_live} must not be treated as active"
            );
        }

        let live_no_status = serde_json::json!({"sessionId": "xyz-999", "appId": "77"});
        let parsed_live = parse_active_session_record(&live_no_status, true).expect("live endpoint without status");
        assert_eq!(parsed_live.app_id, Some(77));
        assert!(parse_active_session_record(&live_no_status, false).is_none());
    }

    #[tokio::test]
    async fn qr_login_handles_cancel_and_immediate_expiration() {
        let client = BoosteroidClient::new();

        let (tx_cancel, rx_cancel) = tokio::sync::watch::channel(true);
        let mut emitted = None;
        let res = client
            .qr_login_with_timeout(QR_LOGIN_TIMEOUT, |u| emitted = Some(u), rx_cancel)
            .await;
        drop(tx_cancel);
        assert!(matches!(res, Err(QrLoginError::Cancelled)));
        assert!(emitted.is_none());

        let (_tx_exp, rx_exp) = tokio::sync::watch::channel(false);
        let mut emitted_exp = None;
        let res_exp = client
            .qr_login_with_timeout(Duration::ZERO, |u| emitted_exp = Some(u), rx_exp)
            .await;
        assert!(matches!(res_exp, Err(QrLoginError::Expired)));
        let url = emitted_exp.expect("validation URL should be emitted before expiry check");
        assert!(url.starts_with(&format!("{UPSTREAM_BASE_URL}/api/v1/auth/login/qr-code/validate?auth-code=")));
    }
}
