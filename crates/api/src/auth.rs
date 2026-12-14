use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const UPSTREAM_BASE_URL: &str = "https://cloud.boosteroid.com";
pub const QR_CLIENT_ID: u64 = 6;
pub const ENTRYPOINT_COOKIE: &str = "boosteroid_entrypoint_source=1;boosteroid_entrypoint_page=1";
pub const DESKTOP_MAC_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const QR_SYNC_USER_AGENT: &str = "BoosteroidAndroidTVClient tv.1.2.9; Android 11; SHIELD Android TV";

#[derive(Debug, Clone)]
pub struct User {
    pub id: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub avatar: Option<String>,
    pub birth_day: Option<u32>,
    pub birth_month: Option<u32>,
    pub birth_year: Option<u32>,
    pub birthdate_raw: Option<String>,
    pub gender: Option<String>,
    pub possibility: bool,
    pub time_left: Option<String>,
    pub only_my_region: Option<bool>,
    pub preferred_playgrounds: Vec<u64>,
    pub has_type_premium: bool,
}

impl User {
    pub fn formatted_birthdate(&self) -> Option<String> {
        if let (Some(y), Some(m), Some(d)) = (self.birth_year, self.birth_month, self.birth_day) {
            if y > 1900 && (1..=12).contains(&m) && (1..=31).contains(&d) {
                return Some(format!("{y:04}-{m:02}-{d:02}"));
            }
        }
        self.birthdate_raw
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn formatted_gender(&self) -> Option<String> {
        let raw = self.gender.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        Some(match raw.to_ascii_lowercase().as_str() {
            "man" | "male" | "m" => "Male".to_string(),
            "woman" | "female" | "f" => "Female".to_string(),
            "nonbinary" | "non-binary" | "non_binary" | "other" => "Non-binary".to_string(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            }
        })
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = match v {
            Value::Object(map) => {
                if map.get("id").is_none() && map.get("sub").is_none() && map.get("email").is_none() {
                    if let Some(inner @ Value::Object(_)) = map.get("user").or_else(|| map.get("profile")) {
                        inner.clone()
                    } else {
                        v.clone()
                    }
                } else {
                    v.clone()
                }
            }
            Value::Null => return None,
            other => other.clone(),
        };
        let get_str = |k: &str| -> Option<String> {
            match obj.get(k) {
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() { None } else { Some(t.to_string()) }
                }
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            }
        };
        let get_u32 = |keys: &[&str]| -> Option<u32> {
            keys.iter().find_map(|k| match obj.get(*k) {
                Some(Value::Number(n)) => n
                    .as_u64()
                    .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f.round() as u64))
                    .and_then(|x| u32::try_from(x).ok()),
                Some(Value::String(s)) => s
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .or_else(|| s.trim().parse::<f64>().ok().filter(|f| *f >= 0.0).map(|f| f.round() as u32)),
                _ => None,
            })
        };
        let extract_avatar = || -> Option<String> {
            let raw = get_str("avatar")
                .or_else(|| get_str("avatarUrl"))
                .or_else(|| get_str("avatar_url"))
                .or_else(|| {
                    obj.get("avatar").and_then(|a| a.as_object()).and_then(|m| {
                        ["url", "src", "path", "original"]
                            .iter()
                            .find_map(|k| m.get(*k).and_then(|x| x.as_str()).map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                })?;
            if raw.starts_with("http://") || raw.starts_with("https://") {
                Some(raw)
            } else if raw.starts_with("//") {
                Some(format!("https:{raw}"))
            } else if raw.starts_with('/') {
                Some(format!("{UPSTREAM_BASE_URL}{raw}"))
            } else {
                Some(raw)
            }
        };
        let id = get_str("id").or_else(|| get_str("sub"));
        let email = get_str("email");
        if id.is_none() && email.is_none() {
            return None;
        }
        let only_my_region = obj
            .get("onlyMyRegion")
            .and_then(|x| x.as_bool())
            .or_else(|| obj.get("only_my_region").and_then(|x| x.as_bool()));
        let preferred_playgrounds = obj
            .get("preferredPlaygrounds")
            .or_else(|| obj.get("preferred_playgrounds"))
            .and_then(|x| x.as_array())
            .map(|arr| arr.iter().filter_map(|i| i.as_u64()).collect())
            .unwrap_or_default();
        let has_type_premium = obj
            .get("categoryParameters")
            .and_then(|c| c.get("hasTypePremium"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let possibility = obj
            .get("possibility")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let time_left = get_str("timeLeft").or_else(|| get_str("time_left"));
        let birth_day = get_u32(&["dayOfBirth", "day_of_birth", "birthDay", "bday"]);
        let birth_month = get_u32(&["monthOfBirth", "month_of_birth", "birthMonth", "bmonth"]);
        let birth_year = get_u32(&["yearOfBirth", "year_of_birth", "birthYear", "byear"]);
        let birthdate_raw = get_str("birthDate")
            .or_else(|| get_str("birth_date"))
            .or_else(|| get_str("birthdate"))
            .or_else(|| get_str("birthday"))
            .or_else(|| get_str("dateOfBirth"))
            .or_else(|| get_str("date_of_birth"))
            .or_else(|| get_str("dob"));
        let gender = get_str("gender");
        let name = get_str("name").or_else(|| get_str("nickname"));
        Some(Self {
            id,
            email,
            name,
            avatar: extract_avatar(),
            birth_day,
            birth_month,
            birth_year,
            birthdate_raw,
            gender,
            possibility,
            time_left,
            only_my_region,
            preferred_playgrounds,
            has_type_premium,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionInfo {
    pub plan_name: String,
    pub status: String,
    pub next_payment_datetime: Option<String>,
    pub has_expiration: bool,
    pub is_auto_renewal: bool,
    pub is_cancelled: bool,
}

impl SubscriptionInfo {
    pub fn from_active_list(subs: &[Value]) -> Option<Self> {
        if subs.is_empty() {
            return None;
        }
        let chosen = subs
            .iter()
            .find(|s| {
                s.get("status")
                    .and_then(|v| v.as_str())
                    .map(|st| st.eq_ignore_ascii_case("ACTIVE"))
                    .unwrap_or(false)
            })
            .unwrap_or(&subs[0]);
        Self::from_value(chosen)
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let str_at = |m: &serde_json::Map<String, Value>, k: &str| -> Option<String> {
            m.get(k)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let status = str_at(obj, "status")
            .unwrap_or_else(|| "ACTIVE".to_string())
            .to_ascii_uppercase();
        let plan_name = obj
            .get("billingTariff")
            .and_then(|t| t.as_object())
            .and_then(|m| str_at(m, "title").or_else(|| str_at(m, "name")))
            .or_else(|| {
                obj.get("billingPlan")
                    .and_then(|p| p.as_object())
                    .and_then(|m| str_at(m, "title").or_else(|| str_at(m, "name")))
            })
            .or_else(|| str_at(obj, "planName"))
            .or_else(|| str_at(obj, "title"))
            .or_else(|| str_at(obj, "name"))
            .unwrap_or_else(|| "Active Plan".to_string());

        let is_active = obj.get("isActive").and_then(|x| x.as_bool()).unwrap_or(true);
        let is_live = obj.get("isLive").and_then(|x| x.as_bool()).unwrap_or(true);
        let is_auto_renewal = obj.get("isAutoRenewal").and_then(|x| x.as_bool()).unwrap_or(false);
        let is_selfpay = obj
            .get("billingPlan")
            .and_then(|p| p.get("paymentSystemTitle"))
            .and_then(|x| x.as_str())
            .map(|s| s.eq_ignore_ascii_case("selfpay"))
            .unwrap_or(false);
        let is_cancelled = status == "CANCELLED";
        let has_expiration = (!is_active && is_live) || is_selfpay || !is_auto_renewal || is_cancelled;

        let next_payment_datetime = str_at(obj, "nextPaymentDatetime")
            .or_else(|| str_at(obj, "expirationDate"))
            .or_else(|| str_at(obj, "expiredAt"))
            .or_else(|| str_at(obj, "endDate"));

        Some(Self {
            plan_name,
            status,
            next_payment_datetime,
            has_expiration,
            is_auto_renewal,
            is_cancelled,
        })
    }

    pub fn formatted_expiration_date(&self) -> Option<String> {
        let raw = self.next_payment_datetime.as_deref()?;
        Some(format_subscription_date(raw))
    }

    pub fn remaining_countdown(&self, now: SystemTime) -> Option<String> {
        let raw = self.next_payment_datetime.as_deref()?;
        format_remaining_time(raw, now)
    }
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

pub fn parse_subscription_datetime_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 10 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut hour: i64 = 0;
    let mut min: i64 = 0;
    let mut sec: i64 = 0;
    if s.len() >= 19 && (bytes[10] == b' ' || bytes[10] == b'T') && bytes[13] == b':' && bytes[16] == b':' {
        hour = s[11..13].parse().ok()?;
        min = s[14..16].parse().ok()?;
        sec = s[17..19].parse().ok()?;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

pub fn format_subscription_date(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        let year = &s[0..4];
        let month_num: u32 = s[5..7].parse().unwrap_or(0);
        let day_num: u32 = s[8..10].parse().unwrap_or(0);
        let month_name = match month_num {
            1 => "Jan",
            2 => "Feb",
            3 => "Mar",
            4 => "Apr",
            5 => "May",
            6 => "Jun",
            7 => "Jul",
            8 => "Aug",
            9 => "Sep",
            10 => "Oct",
            11 => "Nov",
            12 => "Dec",
            _ => return s.to_string(),
        };
        if s.len() >= 16 && (s.as_bytes()[10] == b' ' || s.as_bytes()[10] == b'T') {
            return format!("{month_name} {day_num}, {year} ({})", &s[11..16]);
        }
        return format!("{month_name} {day_num}, {year}");
    }
    s.to_string()
}

pub fn format_remaining_time(raw: &str, now: SystemTime) -> Option<String> {
    let target_secs = parse_subscription_datetime_unix(raw)?;
    let now_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let diff = target_secs - now_secs;
    if diff <= 0 {
        return Some("Expired".to_string());
    }
    let days = diff / 86_400;
    let hours = (diff % 86_400) / 3_600;
    let mins = (diff % 3_600) / 60;
    if days > 0 {
        let d_lbl = if days == 1 { "day" } else { "days" };
        if hours > 0 {
            let h_lbl = if hours == 1 { "hr" } else { "hrs" };
            Some(format!("{days} {d_lbl}, {hours} {h_lbl} left"))
        } else {
            Some(format!("{days} {d_lbl} left"))
        }
    } else if hours > 0 {
        let h_lbl = if hours == 1 { "hour" } else { "hours" };
        Some(format!("{hours} {h_lbl}, {mins} min left"))
    } else {
        Some(format!("{} min left", mins.max(1)))
    }
}

#[derive(Debug, Clone)]
pub struct AuthSession {
    pub access_token: String,
    pub refresh_token: String,
    pub user_data: Option<Value>,
    pub user: Option<User>,
    pub session_id: Option<String>,
    pub expires_at: Option<SystemTime>,
}

impl AuthSession {
    pub fn auth_data_token(&self) -> String {
        if let Some(Value::String(s)) = &self.user_data {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(Value::Object(map)) = &self.user_data {
            for key in ["boosteroid_auth", "boosteroidAuth", "authorization_data", "authorizationData"] {
                if let Some(Value::String(s)) = map.get(key) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
        String::new()
    }

    pub fn update_auth_data_from_response(&mut self, resp: &Value) {
        if let Some(ad) = resp
            .get("meta")
            .and_then(|m| m.get("authorizationData"))
            .and_then(|v| v.as_str())
            .or_else(|| resp.get("authorizationData").and_then(|v| v.as_str()))
        {
            let trimmed = ad.trim();
            if !trimmed.is_empty() {
                self.user_data = Some(Value::String(trimmed.to_string()));
            }
        }
    }

    pub fn is_expired(&self) -> bool {
        match self.expires_at {
            Some(t) => SystemTime::now() + Duration::from_secs(300) >= t,
            None => false,
        }
    }
}

pub fn desktop_request_headers() -> Vec<(String, String)> {
    vec![
        ("User-Agent".into(), DESKTOP_MAC_USER_AGENT.into()),
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "application/json".into()),
        ("Cookie".into(), ENTRYPOINT_COOKIE.into()),
    ]
}

pub fn qr_sync_headers() -> Vec<(String, String)> {
    vec![
        ("User-Agent".into(), QR_SYNC_USER_AGENT.into()),
        ("Device-Name".into(), "SHIELD Android TV".into()),
        ("Device-Uniq-Id".into(), String::new()),
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "application/json".into()),
        ("Nonce".into(), "0".into()),
        ("Cookie".into(), ENTRYPOINT_COOKIE.into()),
    ]
}

pub fn bare_jwt(access_token: &str) -> String {
    let plus_as_space = access_token.replace('+', " ");
    let decoded = quasar_protocol::launch::percent_decode(&plus_as_space);
    let trimmed = decoded.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("Bearer ") {
        trimmed[7..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn normalize_authorization_value(access_token: &str) -> String {
    let plus_as_space = access_token.replace('+', " ");
    let decoded = quasar_protocol::launch::percent_decode(&plus_as_space);
    let trimmed = decoded.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("Bearer ") {
        let rest = trimmed[7..].trim_start();
        return format!("Bearer {rest}");
    }
    let is_jwt = {
        let parts: Vec<&str> = trimmed.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    };
    if is_jwt {
        format!("Bearer {trimmed}")
    } else {
        trimmed.to_string()
    }
}

pub fn parse_expires_at(value: Option<&Value>) -> Option<SystemTime> {
    let v = value?;
    let now = SystemTime::now();
    match v {
        Value::Number(n) => {
            let as_i64 = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            if as_i64 > 1_000_000_000 {
                Some(UNIX_EPOCH + Duration::from_secs(as_i64 as u64))
            } else if as_i64 > 0 {
                Some(now + Duration::from_secs(as_i64 as u64))
            } else {
                None
            }
        }
        Value::String(s) => {
            if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                return s.parse::<i64>().ok().and_then(|n| {
                    if n > 1_000_000_000 {
                        Some(UNIX_EPOCH + Duration::from_secs(n as u64))
                    } else if n > 0 {
                        Some(now + Duration::from_secs(n as u64))
                    } else {
                        None
                    }
                });
            }
            None
        }
        _ => None,
    }
}

pub fn jwt_expires_at(access_token: &str) -> Option<SystemTime> {
    let token = bare_jwt(access_token);
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = base64_url_decode(payload_b64)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    let exp = value
        .get("exp")?
        .as_i64()
        .or_else(|| value.get("exp")?.as_f64().map(|f| f as i64))?;
    if exp > 0 {
        Some(UNIX_EPOCH + Duration::from_secs(exp as u64))
    } else {
        None
    }
}

pub fn extract_user_from_access_token(access_token: &str) -> Option<User> {
    let token = bare_jwt(access_token);
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = base64_url_decode(payload_b64)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    let mut user_obj = serde_json::Map::new();
    if let Some(sub) = value.get("sub") {
        user_obj.insert("id".into(), sub.clone());
    }
    if let Some(email) = value.get("email") {
        user_obj.insert("email".into(), email.clone());
    }
    if let Some(name) = value.get("name") {
        user_obj.insert("name".into(), name.clone());
    }
    User::from_value(&Value::Object(user_obj))
}

fn base64_url_decode(input: &str) -> Option<Vec<u8>> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let normalized: String = input
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let padded = format!("{}{}", normalized, "=".repeat((4 - normalized.len() % 4) % 4));
    STANDARD.decode(padded).ok()
}

pub fn create_session_from_auth_payload(payload: &Value) -> Result<AuthSession, String> {
    let obj = quasar_protocol::launch::unwrap_record(payload);
    let access_raw = obj
        .get("accessToken")
        .or_else(|| obj.get("access_token"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let access_token = bare_jwt(access_raw);
    let refresh_token = obj
        .get("refreshToken")
        .or_else(|| obj.get("refresh_token"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if access_token.is_empty() && refresh_token.is_empty() {
        return Err("Auth response did not include usable Boosteroid tokens.".into());
    }
    let meta_auth = payload
        .get("meta")
        .and_then(|m| m.get("authorizationData"))
        .and_then(|v| v.as_str())
        .or_else(|| obj.get("authorizationData").and_then(|v| v.as_str()));
    let user_data = meta_auth
        .map(|s| Value::String(s.to_string()))
        .or_else(|| obj.get("user_data").cloned());
    let user = obj
        .get("user")
        .and_then(User::from_value)
        .or_else(|| user_data.as_ref().and_then(User::from_value))
        .or_else(|| extract_user_from_access_token(&access_token));
    let expires_at = parse_expires_at(obj.get("expiresIn").or_else(|| obj.get("expires_in")))
        .or_else(|| jwt_expires_at(&access_token));
    Ok(AuthSession {
        access_token,
        refresh_token,
        user_data,
        user,
        session_id: obj.get("session_id").and_then(|v| v.as_str()).map(|s| s.to_string()),
        expires_at,
    })
}

pub struct TokenStore;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredSession {
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    access_expires_at: u64,
    user_data: Option<serde_json::Value>,
    session_id: Option<String>,
    #[serde(default)]
    saved_at: u64,
}

impl TokenStore {
    pub fn save(session: &AuthSession) -> Result<(), String> {
        let stored = StoredSession {
            refresh_token: session.refresh_token.clone(),
            access_token: session.access_token.clone(),
            access_expires_at: session
                .expires_at
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
            user_data: session.user_data.clone(),
            session_id: session.session_id.clone(),
            saved_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        let json = serde_json::to_string(&stored).map_err(|e| e.to_string())?;
        Self::save_file(&json)
    }

    pub fn load() -> Option<AuthSession> {
        Self::load_file().and_then(|json| Self::session_from_json(&json))
    }

    fn session_from_json(json: &str) -> Option<AuthSession> {
        let stored: StoredSession = serde_json::from_str(json).ok()?;
        let access_clean = bare_jwt(&stored.access_token);
        let expires_at = if stored.access_expires_at > 0 {
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(stored.access_expires_at))
        } else if !access_clean.is_empty() {
            jwt_expires_at(&access_clean)
        } else {
            None
        };
        Some(AuthSession {
            access_token: access_clean,
            refresh_token: stored.refresh_token,
            user_data: stored.user_data,
            user: None,
            session_id: stored.session_id,
            expires_at,
        })
    }

    pub fn clear() {
        let _ = std::fs::remove_file(Self::file_path());
    }

    fn file_path() -> std::path::PathBuf {
        let home = if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            std::path::PathBuf::from(h)
        } else {
            #[cfg(unix)]
            {
                let mut found = std::path::PathBuf::new();
                unsafe {
                    let pw = libc::getpwuid(libc::getuid());
                    if !pw.is_null() && !(*pw).pw_dir.is_null() {
                        if let Ok(s) = std::ffi::CStr::from_ptr((*pw).pw_dir).to_str() {
                            if !s.is_empty() {
                                found = std::path::PathBuf::from(s);
                            }
                        }
                    }
                }
                found
            }
            #[cfg(not(unix))]
            {
                std::path::PathBuf::new()
            }
        };
        let canonical = home.join(".local").join("share").join("quasar").join("session.json");
        if canonical.exists() {
            return canonical;
        }
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            let xdg_path = std::path::PathBuf::from(xdg).join("quasar").join("session.json");
            if xdg_path.exists() {
                return xdg_path;
            }
        }
        canonical
    }

    fn save_file(json: &str) -> Result<(), String> {
        let path = Self::file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn load_file() -> Option<String> {
        std::fs::read_to_string(Self::file_path()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_auth_variants() {
        assert_eq!(normalize_authorization_value("abc.def.ghi"), "Bearer abc.def.ghi");
        assert_eq!(normalize_authorization_value("Bearer  abc"), "Bearer abc");
        assert_eq!(normalize_authorization_value("Bearer+abc.def.ghi"), "Bearer abc.def.ghi");
        assert_eq!(normalize_authorization_value("  plain-token "), "plain-token");
    }

    #[test]
    fn expires_parsing() {
        let future = parse_expires_at(Some(&json!(2_100_000_000))).unwrap();
        assert!(future > SystemTime::now());
        assert!(parse_expires_at(Some(&json!(3600))).unwrap() > SystemTime::now());
        assert!(parse_expires_at(Some(&json!("garbage"))).is_none());
    }

    #[test]
    fn v2_and_qr_payload_session() {
        let payload = json!({
            "data": {
                "accessToken": "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOjQyLCJlbWFpbCI6InUuZXhhbXBsZSJ9.sig",
                "refreshToken": "refresh-1234567890",
                "expiresIn": 3600
            },
            "meta": {
                "authorizationData": "auth-meta-token"
            }
        });
        let s = create_session_from_auth_payload(&payload).expect("session");
        assert_eq!(s.user.as_ref().and_then(|u| u.id.as_deref()), Some("42"));
        assert_eq!(s.user.as_ref().and_then(|u| u.email.as_deref()), Some("u.example"));
        assert_eq!(s.auth_data_token(), "auth-meta-token");
    }

    #[test]
    fn user_profile_and_subscription_parsing_match_boosteroid_contract() {
        let user_val = json!({
            "id": 99,
            "name": "Player",
            "email": "player@example.com",
            "avatar": "https://cdn.boosteroid.com/av.jpg?crop=100,100,0,0",
            "dayOfBirth": 12,
            "monthOfBirth": 4,
            "yearOfBirth": 1998,
            "gender": "man",
            "possibility": true,
            "timeLeft": "2h 15m"
        });
        let user = User::from_value(&user_val).expect("user");
        assert_eq!(user.name.as_deref(), Some("Player"));
        assert_eq!(user.formatted_birthdate().as_deref(), Some("1998-04-12"));
        assert_eq!(user.formatted_gender().as_deref(), Some("Male"));
        assert!(user.possibility);
        assert_eq!(user.time_left.as_deref(), Some("2h 15m"));

        let subs = vec![
            json!({
                "status": "CANCELLED",
                "billingTariff": { "title": "Standard" },
                "nextPaymentDatetime": "2026-01-01 00:00:00"
            }),
            json!({
                "status": "ACTIVE",
                "isActive": true,
                "isLive": true,
                "isAutoRenewal": false,
                "billingTariff": { "title": "Ultra Pro" },
                "nextPaymentDatetime": "2027-06-15 12:00:00"
            }),
        ];
        let sub = SubscriptionInfo::from_active_list(&subs).expect("active sub");
        assert_eq!(sub.plan_name, "Ultra Pro");
        assert_eq!(sub.status, "ACTIVE");
        assert!(sub.has_expiration);
        assert_eq!(sub.formatted_expiration_date().as_deref(), Some("Jun 15, 2027 (12:00)"));

        let now_unix = parse_subscription_datetime_unix("2027-06-05 06:00:00").unwrap() as u64;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(now_unix);
        assert_eq!(sub.remaining_countdown(now).as_deref(), Some("10 days, 6 hrs left"));
    }
}
