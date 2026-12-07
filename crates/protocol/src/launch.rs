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
}
