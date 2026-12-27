use serde_json::Value;
use std::collections::HashSet;

pub fn uniq(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::with_capacity(values.len());
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        if !seen.contains(&v) {
            seen.insert(v.clone());
            out.push(v);
        }
    }
    out
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn walk<F: FnMut(&Value, &str)>(value: &Value, key: &str, visit: &mut F) {
    match value {
        Value::Array(items) => {
            for item in items {
                walk(item, key, visit);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                walk(v, k, visit);
            }
        }
        other => visit(other, key),
    }
}

pub fn is_uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let hex = |c: u8| c.is_ascii_hexdigit();
    if b.len() < 36 {
        return false;
    }
    let mut i = 0usize;
    while i + 36 <= b.len() {
        let start_ok = i == 0 || !word(b[i - 1]);
        let groups: [(usize, usize); 5] = [(0, 8), (9, 4), (14, 4), (19, 4), (24, 12)];
        let mut ok = start_ok;
        if ok {
            for (off, len) in groups {
                if !(i + off..i + off + len).all(|j| hex(b[j])) {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            ok = b[i + 8] == b'-' && b[i + 13] == b'-' && b[i + 18] == b'-' && b[i + 23] == b'-';
            ok = ok && (b'1'..=b'5').contains(&b[i + 14]);
            ok = ok && matches!(b[i + 19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B');
        }
        if ok {
            let end = i + 36;
            ok = end >= b.len() || !word(b[end]);
        }
        if ok {
            return true;
        }
        i += 1;
    }
    false
}

pub fn normalize_status(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_uppercase(),
        Value::Null => String::new(),
        other => other.to_string().trim().to_uppercase(),
    }
}

pub fn is_not_ready_session_status(status: &str) -> bool {
    if status.is_empty() {
        return false;
    }
    matches!(
        status,
        "EN" | "QUEUE"
            | "QUEUED"
            | "WAIT"
            | "WAITING"
            | "PENDING"
            | "INIT"
            | "INITIALIZING"
            | "STARTING"
            | "CREATING"
            | "NEW"
            | "END"
            | "ENDED"
            | "FINISHED"
            | "TERMINATED"
            | "TIMEOUT"
            | "EXPIRED"
            | "FAILED"
            | "ERROR"
            | "CANCELLED"
            | "CANCELED"
            | "CLOSED"
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionEntry {
    pub session_id: String,
    pub status: String,
    pub app_id: String,
}

pub fn extract_session_entries(payload: &Value) -> Vec<SessionEntry> {
    let mut entries = Vec::new();
    fn visit(value: &Value, entries: &mut Vec<SessionEntry>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, entries);
                }
            }
            Value::Object(map) => {
                let mut ids: Vec<String> = Vec::new();
                for key in ["sessionId", "sessionID", "sid"] {
                    if let Some(Value::String(s)) = map.get(key) {
                        if is_uuid_like(s) {
                            ids.push(s.trim().to_string());
                        }
                    }
                }
                if !ids.is_empty() {
                    let raw_app = map
                        .get("appId")
                        .or_else(|| map.get("applicationId"))
                        .or_else(|| map.get("gameId"));
                    let app_id = match raw_app {
                        None | Some(Value::Null) => String::new(),
                        Some(Value::String(s)) => s.trim().to_string(),
                        Some(Value::Number(n)) => n.to_string(),
                        Some(Value::Bool(b)) => b.to_string(),
                        Some(_) => String::new(),
                    };
                    let status_val = map
                        .get("status")
                        .or_else(|| map.get("sessionStatus")
                        .or_else(|| map.get("state"))
                        .or_else(|| map.get("stage")))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let status = normalize_status(&status_val);
                    for session_id in ids {
                        entries.push(SessionEntry {
                            session_id,
                            status: status.clone(),
                            app_id: app_id.clone(),
                        });
                    }
                }
                for v in map.values() {
                    visit(v, entries);
                }
            }
            _ => {}
        }
    }
    visit(payload, &mut entries);
    entries
}

pub fn extract_session_tokens(payload: &Value) -> Vec<String> {
    let mut tokens = Vec::new();
    walk(payload, "", &mut |leaf, key| {
        if let Value::String(s) = leaf {
            if (key.eq_ignore_ascii_case("token") || key.eq_ignore_ascii_case("sessiontoken"))
                && s.trim().len() >= 8
            {
                tokens.push(s.trim().to_string());
            }
        }
    });
    uniq(tokens)
}

pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let h = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(x), Some(y)) = (h(b[i + 1]), h(b[i + 2])) {
                    out.push(x * 16 + y);
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_query_params(query: &str) -> Vec<(String, String)> {
    let q = query.strip_prefix('?').unwrap_or(query);
    let mut out = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() && q.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((k, v)) => out.push((percent_decode(k), percent_decode(v))),
            None => out.push((percent_decode(pair), String::new())),
        }
    }
    out
}

pub fn query_param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

pub fn normalize_query_candidate(value: &str) -> String {
    let s = value.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.starts_with('?') {
        return s.to_string();
    }
    if let Some(idx) = s.find('?') {
        return s[idx..].to_string();
    }
    if s.contains('=') {
        return format!("?{s}");
    }
    String::new()
}

pub fn get_session_id_from_query(query: &str) -> Option<String> {
    let normalized = normalize_query_candidate(query);
    if normalized.is_empty() {
        return None;
    }
    let params = parse_query_params(&normalized);
    for key in ["sessionId", "sessionid", "session"] {
        if let Some(v) = query_param(&params, key) {
            return Some(v.to_string());
        }
    }
    None
}

pub fn extract_session_queries(payload: &Value) -> Vec<String> {
    let mut queries = Vec::new();
    walk(payload, "", &mut |leaf, _key| {
        if let Value::String(s) = leaf {
            let q = normalize_query_candidate(s);
            if !q.is_empty() && get_session_id_from_query(&q).is_some() {
                queries.push(q);
            }
        }
    });
    uniq(queries)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSignals {
    pub session_tokens: Vec<String>,
    pub session_queries: Vec<String>,
    pub queued_session_ids: Vec<String>,
}

pub fn collect_session_signals(app_id: u64, payloads: &[Value]) -> SessionSignals {
    let app_id_text = app_id.to_string();
    let mut session_tokens: Vec<String> = Vec::new();
    let mut session_queries: Vec<String> = Vec::new();
    let mut queued: Vec<String> = Vec::new();
    let mut blocked: HashSet<String> = HashSet::new();

    for payload in payloads {
        for entry in extract_session_entries(payload) {
            if !entry.app_id.is_empty() && entry.app_id != app_id_text {
                continue;
            }
            if is_not_ready_session_status(&entry.status) {
                queued.push(entry.session_id.clone());
                blocked.insert(entry.session_id);
            } else {
                session_queries.push(format!("?sessionId={}", entry.session_id));
            }
        }
        session_tokens.extend(extract_session_tokens(payload));
        session_queries.extend(extract_session_queries(payload));
    }

    let session_queries: Vec<String> = uniq(session_queries)
        .into_iter()
        .filter(|q| match get_session_id_from_query(q) {
            Some(id) => !blocked.contains(&id),
            None => true,
        })
        .collect();

    SessionSignals {
        session_tokens: uniq(session_tokens),
        session_queries,
        queued_session_ids: uniq(queued),
    }
}

pub fn find_nested_string(value: &Value, keys: &[&str]) -> Option<String> {
    fn rec(value: &Value, keys: &[&str], depth: usize) -> Option<String> {
        if depth > 5 {
            return None;
        }
        if let Value::Object(map) = value {
            for (k, v) in map {
                if keys.contains(&k.as_str()) {
                    if let Value::String(s) = v {
                        if !s.is_empty() {
                            return Some(s.clone());
                        }
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = rec(v, keys, depth + 1) {
                    return Some(found);
                }
            }
        } else if let Value::Array(items) = value {
            for v in items {
                if let Some(found) = rec(v, keys, depth + 1) {
                    return Some(found);
                }
            }
        }
        None
    }
    rec(value, keys, 0)
}

pub fn find_nested_gateways(value: &Value, keys: &[&str]) -> Vec<Value> {
    fn rec(value: &Value, keys: &[&str], depth: usize) -> Vec<Value> {
        if depth > 5 {
            return Vec::new();
        }
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    if keys.contains(&k.as_str()) {
                        return match v {
                            Value::Array(items) => items.clone(),
                            Value::Object(_) => vec![v.clone()],
                            Value::String(s) if !s.is_empty() => vec![v.clone()],
                            _ => continue,
                        };
                    }
                }
                for v in map.values() {
                    let found = rec(v, keys, depth + 1);
                    if !found.is_empty() {
                        return found;
                    }
                }
                Vec::new()
            }
            Value::Array(items) => {
                for v in items {
                    let found = rec(v, keys, depth + 1);
                    if !found.is_empty() {
                        return found;
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
    rec(value, keys, 0)
}

pub fn first_gateway_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Object(map) => {
            for key in ["address", "gw", "gateway", "url"] {
                if let Some(Value::String(s)) = map.get(key) {
                    if !s.trim().is_empty() {
                        return Some(s.clone());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

pub fn extract_error_code(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let needle = b"error_code";
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            if j < bytes.len() && bytes[j] == b'"' {
                j += 1;
            }
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
            }
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - start >= 4 {
                return text[start..j].parse::<u64>().ok();
            }
            i = j.max(i + needle.len());
            continue;
        }
        i += 1;
    }
    None
}

pub fn extract_session_id_from_url(url: &str) -> Option<String> {
    let qpos = url.find('?')?;
    let params = parse_query_params(&url[qpos..]);
    query_param(&params, "sessionId").map(|s| s.to_string())
}

pub fn streaming_query_for_session(session_id: &str, start_url: Option<&str>) -> String {
    if let Some(u) = start_url {
        if let Some(qpos) = u.find('?') {
            let q = &u[qpos..];
            if get_session_id_from_query(q).is_some() {
                return q.to_string();
            }
        }
    }
    format!("?sessionId={session_id}")
}

pub fn unwrap_record(data: &Value) -> Value {
    if let Value::Object(map) = data {
        if let Some(inner @ Value::Object(_)) = map.get("data") {
            return inner.clone();
        }
    }
    data.clone()
}

// === Queue Realtime WebSocket Protocol ===

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueWsEvent {
    Pong,
    QueueAdded,
    QueueState {
        position: u32,
        eta_secs: u32,
    },
    QueueStart {
        token: String,
        app_id: Option<u64>,
    },
    QueueCanceled,
    QueueRemoved {
        reason: Option<String>,
    },
    QueueUnavailable {
        reason: Option<String>,
    },
    SessionCreated,
    SessionStarted,
    WebsocketClosed {
        reason: String,
    },
    Other,
}

fn json_to_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64)),
        Value::String(s) => {
            let t = s.trim();
            t.parse::<u64>()
                .ok()
                .or_else(|| t.parse::<f64>().ok().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64))
        }
        _ => None,
    }
}

fn json_to_u32(v: &Value) -> Option<u32> {
    json_to_u64(v).map(|n| n.min(u32::MAX as u64) as u32)
}

fn json_non_empty_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_reason(value: Option<&Value>) -> Option<String> {
    let v = value?;
    if let Some(s) = json_non_empty_str(v) {
        return Some(s);
    }
    v.as_object()
        .and_then(|m| m.get("reason").or_else(|| m.get("message")))
        .and_then(json_non_empty_str)
}

pub fn parse_queue_ws_message(text: &str) -> Option<QueueWsEvent> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("pong") {
        return Some(QueueWsEvent::Pong);
    }
    let root: Value = serde_json::from_str(trimmed).ok()?;
    let obj = root.as_object()?;
    let msg_type = obj.get("type").and_then(|v| v.as_str()).map(str::trim)?.to_ascii_lowercase();
    if msg_type == "pong" {
        return Some(QueueWsEvent::Pong);
    }
    let action = obj
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    let value = obj.get("value");

    match msg_type.as_str() {
        "queues" | "queue" => match action.as_str() {
            "added" => Some(QueueWsEvent::QueueAdded),
            "state" => {
                let v = value?.as_object()?;
                let position = v.get("position").and_then(json_to_u32)?;
                let eta_secs = v.get("eta").and_then(json_to_u32).unwrap_or(0);
                Some(QueueWsEvent::QueueState { position, eta_secs })
            }
            "start" => {
                let v = value?.as_object()?;
                let token = v
                    .get("token")
                    .or_else(|| v.get("sessionToken"))
                    .and_then(json_non_empty_str)?;
                let app_id = v
                    .get("appId")
                    .or_else(|| v.get("app_id"))
                    .and_then(json_to_u64);
                Some(QueueWsEvent::QueueStart { token, app_id })
            }
            "canceled" | "cancelled" => Some(QueueWsEvent::QueueCanceled),
            "removed" => Some(QueueWsEvent::QueueRemoved {
                reason: extract_reason(value),
            }),
            "unavailable" => Some(QueueWsEvent::QueueUnavailable {
                reason: extract_reason(value),
            }),
            _ => Some(QueueWsEvent::Other),
        },
        "session" => match action.as_str() {
            "created" => Some(QueueWsEvent::SessionCreated),
            "started" => Some(QueueWsEvent::SessionStarted),
            _ => Some(QueueWsEvent::Other),
        },
        "websocket" => match action.as_str() {
            "closed" => Some(QueueWsEvent::WebsocketClosed {
                reason: extract_reason(value).unwrap_or_default(),
            }),
            _ => Some(QueueWsEvent::Other),
        },
        _ => Some(QueueWsEvent::Other),
    }
}

pub fn extract_direct_enqueue_token(payload: &Value) -> Option<String> {
    let check_obj = |obj: &serde_json::Map<String, Value>| -> Option<String> {
        for key in ["sessionToken", "session_token", "token"] {
            if let Some(s) = obj.get(key).and_then(json_non_empty_str) {
                if s.len() >= 8 {
                    return Some(s);
                }
            }
        }
        None
    };
    let obj = payload.as_object()?;
    if let Some(tok) = check_obj(obj) {
        return Some(tok);
    }
    obj.get("data").and_then(|v| v.as_object()).and_then(check_obj)
}

pub fn format_queue_eta(eta_secs: u32) -> String {
    if eta_secs < 60 {
        return "< 1 min".to_string();
    }
    let total_mins = (eta_secs + 30) / 60;
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    match (hours, mins) {
        (0, m) => format!("~{m} min"),
        (1, 0) => "~1 hr".to_string(),
        (h, 0) => format!("~{h} hrs"),
        (1, m) => format!("~1 hr {m} min"),
        (h, m) => format!("~{h} hrs {m} min"),
    }
}

pub fn format_elapsed_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn uuid_like_matches() {
        assert!(is_uuid_like("af050fd9-9227-4b1e-9ebb-0a82868912b7"));
        assert!(is_uuid_like("x af050fd9-9227-4b1e-9ebb-0a82868912b7 y"));
        assert!(!is_uuid_like("af050fd9-9227-7b1e-9ebb-0a82868912b7"));
        assert!(!is_uuid_like("af050fd9-9227-4b1e-cebb-0a82868912b7"));
        assert!(!is_uuid_like("not-a-uuid"));
    }

    #[test]
    fn utf8_truncation_never_panics_mid_codepoint() {
        let s = "Cyberpunk 2077™ — Phantom Liberty";
        for n in 0..=s.len() + 5 {
            let cut = truncate_utf8(s, n);
            assert!(cut.len() <= n);
        }
    }

    #[test]
    fn tokens_extracted_by_key() {
        let v = json!({"sessionToken":"abcdefghij","token":"short","nested":[{"Token":"12345678"}]});
        assert_eq!(extract_session_tokens(&v), vec!["abcdefghij", "12345678"]);
    }

    #[test]
    fn signals_block_queued_sessions() {
        let queued = "11111111-1111-4111-8111-111111111111";
        let ready = "22222222-2222-4222-8222-222222222222";
        let v = json!([
            {"sessionId": queued, "status":"QUEUE", "appId": 42},
            {"sessionId": ready, "status":"READY", "appId": 42},
            {"sessionId": "33333333-3333-4333-8333-333333333333", "status":"READY", "appId": 7},
        ]);
        let s = collect_session_signals(42, &[v]);
        assert_eq!(s.queued_session_ids, vec![queued]);
        assert!(s.session_queries.contains(&format!("?sessionId={ready}")));
        assert!(!s.session_queries.iter().any(|q| q.contains(queued)));
        assert!(!s.session_queries.iter().any(|q| q.contains("33333333")));
    }

    #[test]
    fn queries_extracted_from_urls_and_raw() {
        let v = json!({"url":"https://cloud.boosteroid.com/static/streaming/streaming.html?sessionId=abc-123&x=1", "q":"sessionId=zzz"});
        let qs = extract_session_queries(&v);
        assert!(qs.iter().any(|q| q.contains("sessionId=abc-123")));
        assert!(qs.iter().any(|q| q == "?sessionId=zzz"));
    }

    #[test]
    fn nested_string_and_gateways() {
        let v = json!({"a":{"b":{"queryString":"?sessionId=s1"}}, "gateways":["gw1.example.com"]});
        assert_eq!(find_nested_string(&v, &["queryString", "query"]).as_deref(), Some("?sessionId=s1"));
        assert_eq!(find_nested_gateways(&v, &["gateways", "gateway"]).len(), 1);
        assert_eq!(first_gateway_value(&json!({"gw":"wss://x.example.com/"})).as_deref(), Some("wss://x.example.com/"));
    }

    #[test]
    fn error_code_parsing() {
        assert_eq!(extract_error_code("{\"error_code\": 340006, \"message\":\"x\"}"), Some(340006));
        assert_eq!(extract_error_code("\"error_code\" : 340005"), Some(340005));
        assert_eq!(extract_error_code("no code here 123"), None);
        assert_eq!(extract_error_code("\"error_code\": 123"), None);
    }

    #[test]
    fn streaming_query_prefers_start_url() {
        assert_eq!(
            streaming_query_for_session("sid1", Some("https://h/x?sessionId=sid1&token=t")),
            "?sessionId=sid1&token=t"
        );
        assert_eq!(streaming_query_for_session("sid1", None), "?sessionId=sid1");
        assert_eq!(streaming_query_for_session("sid1", Some("https://h/x?other=1")), "?sessionId=sid1");
    }

    #[test]
    fn parses_boosteroid_queue_ws_events() {
        assert_eq!(parse_queue_ws_message("pong"), Some(QueueWsEvent::Pong));
        assert_eq!(parse_queue_ws_message(r#"{"type":"pong"}"#), Some(QueueWsEvent::Pong));
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"queues","action":"added","value":{"appId":682}}"#),
            Some(QueueWsEvent::QueueAdded)
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"queue","action":"added"}"#),
            Some(QueueWsEvent::QueueAdded)
        );
        assert_eq!(
            parse_queue_ws_message(
                r#"{"type":"queues","action":"state","value":{"position":47,"appId":682,"eta":840}}"#
            ),
            Some(QueueWsEvent::QueueState {
                position: 47,
                eta_secs: 840,
            })
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"queues","action":"state","value":{"position":"0","eta":"0"}}"#),
            Some(QueueWsEvent::QueueState {
                position: 0,
                eta_secs: 0,
            })
        );
        assert_eq!(
            parse_queue_ws_message(
                r#"{"type":"queues","action":"start","value":{"token":"tok-1234567890","appId":421}}"#
            ),
            Some(QueueWsEvent::QueueStart {
                token: "tok-1234567890".into(),
                app_id: Some(421),
            })
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"queues","action":"canceled"}"#),
            Some(QueueWsEvent::QueueCanceled)
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"queues","action":"removed","value":{"reason":"Maintenance"}}"#),
            Some(QueueWsEvent::QueueRemoved {
                reason: Some("Maintenance".into()),
            })
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"queues","action":"unavailable","value":{"reason":"Region full"}}"#),
            Some(QueueWsEvent::QueueUnavailable {
                reason: Some("Region full".into()),
            })
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"session","action":"created"}"#),
            Some(QueueWsEvent::SessionCreated)
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"session","action":"started"}"#),
            Some(QueueWsEvent::SessionStarted)
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"websocket","action":"closed","value":"Unauthenticated"}"#),
            Some(QueueWsEvent::WebsocketClosed {
                reason: "Unauthenticated".into(),
            })
        );
        assert_eq!(
            parse_queue_ws_message(r#"{"type":"games","action":"maintanence"}"#),
            Some(QueueWsEvent::Other)
        );
        assert_eq!(parse_queue_ws_message("not json"), None);
    }

    #[test]
    fn direct_enqueue_token_only_reads_explicit_fields() {
        assert_eq!(
            extract_direct_enqueue_token(&json!({"sessionToken": "tok-12345678"})).as_deref(),
            Some("tok-12345678")
        );
        assert_eq!(
            extract_direct_enqueue_token(&json!({"data": {"token": "tok-abcdef12"}})).as_deref(),
            Some("tok-abcdef12")
        );
        assert_eq!(
            extract_direct_enqueue_token(&json!({"nested": {"unrelated": {"token": "should-ignore"}}})),
            None
        );
    }

    #[test]
    fn formats_eta_and_elapsed_cleanly() {
        assert_eq!(format_queue_eta(0), "< 1 min");
        assert_eq!(format_queue_eta(45), "< 1 min");
        assert_eq!(format_queue_eta(60), "~1 min");
        assert_eq!(format_queue_eta(750), "~13 min");
        assert_eq!(format_queue_eta(3600), "~1 hr");
        assert_eq!(format_queue_eta(4500), "~1 hr 15 min");
        assert_eq!(format_queue_eta(7200), "~2 hrs");
        assert_eq!(format_queue_eta(7500), "~2 hrs 5 min");

        assert_eq!(format_elapsed_duration(0), "0s");
        assert_eq!(format_elapsed_duration(59), "59s");
        assert_eq!(format_elapsed_duration(60), "1m 00s");
        assert_eq!(format_elapsed_duration(125), "2m 05s");
        assert_eq!(format_elapsed_duration(3665), "1h 01m");
    }
}
