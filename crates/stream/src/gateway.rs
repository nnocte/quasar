use quasar_protocol::launch::{percent_encode, truncate_utf8, uniq};
use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

pub fn normalize_gateway_host(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("wss://")
        .trim_start_matches("ws://")
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn sibling_reserve_gateway(host: &str) -> Option<String> {
    let norm = normalize_gateway_host(host);
    let dot = norm.find('.')?;
    let first = &norm[..dot];
    let rest = &norm[dot..];
    let alpha_len = first.chars().take_while(|c| c.is_ascii_alphabetic()).count();
    if alpha_len == 0 || alpha_len >= first.len() {
        return None;
    }
    let region = &first[..alpha_len];
    let num: u32 = first[alpha_len..].parse().ok()?;
    let sib = if num.is_multiple_of(2) {
        num.saturating_add(1)
    } else if num > 1 {
        num - 1
    } else {
        2
    };
    Some(format!("{region}{sib}{rest}"))
}

pub async fn connect_gateway_tcp(host: &str, timeout: Duration) -> Result<(tokio::net::TcpStream, Duration), String> {
    if host.is_empty() {
        return Err("empty gateway host".into());
    }
    let mut addrs: Vec<std::net::SocketAddr> = tokio::time::timeout(timeout, tokio::net::lookup_host((host, 443u16)))
        .await
        .map_err(|_| format!("DNS lookup timed out ({host})"))?
        .map_err(|e| format!("DNS lookup failed ({host}): {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("DNS resolved zero addresses ({host})"));
    }
    addrs.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });

    let mut last_err = String::new();
    for addr in addrs {
        let start = Instant::now();
        match tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let rtt = start.elapsed();
                let _ = stream.set_nodelay(true);
                return Ok((stream, rtt));
            }
            Ok(Err(e)) => last_err = format!("{addr}: {e}"),
            Err(_) => last_err = format!("{addr}: timed out"),
        }
    }
    Err(format!("TCP connect failed ({host}): {last_err}"))
}

pub async fn probe_gateway_rtt(host: &str, timeout: Duration) -> Option<Duration> {
    connect_gateway_tcp(host, timeout).await.ok().map(|(s, rtt)| {
        drop(s);
        rtt
    })
}

pub async fn rank_gateways_by_rtt(hosts: Vec<String>) -> Vec<(String, Option<Duration>)> {
    let unique = uniq(hosts.into_iter().map(|h| normalize_gateway_host(&h)).filter(|h| !h.is_empty()).collect());
    if unique.is_empty() {
        return Vec::new();
    }
    let mut tasks = Vec::with_capacity(unique.len());
    for host in unique {
        tasks.push(tokio::spawn(async move {
            let rtt = probe_gateway_rtt(&host, Duration::from_millis(1200)).await;
            (host, rtt)
        }));
    }
    let mut results = Vec::with_capacity(tasks.len());
    for t in tasks {
        if let Ok(pair) = t.await {
            results.push(pair);
        }
    }
    results.sort_by(|a, b| match (a.1, b.1) {
        (Some(ra), Some(rb)) => ra.cmp(&rb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    results
}

#[derive(Clone)]
pub struct GatewayRest {
    http: reqwest::Client,
    pub api_base: String,
}

impl GatewayRest {
    pub fn new(gateway_host: &str) -> Self {
        let host = normalize_gateway_host(gateway_host);
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .pool_idle_timeout(Duration::from_secs(60))
            .timeout(Duration::from_secs(12))
            .build()
            .expect("http");
        Self {
            http,
            api_base: format!("https://{host}/webrtc"),
        }
    }

    pub async fn get_params_codec(&self, session_id: &str) -> String {
        let url = format!("{}/api/getParams?sessionId={}", self.api_base, percent_encode(session_id));
        match self.http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(v) = resp.json::<Value>().await {
                    v.get("codec").and_then(|c| c.as_str()).unwrap_or("").to_string()
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        }
    }

    pub async fn get_ice_servers(&self, session_id: &str) -> Vec<IceServerConfig> {
        let url = format!("{}/api/getIceServers?sessionId={}", self.api_base, percent_encode(session_id));
        let fallback = || {
            vec![
                IceServerConfig {
                    urls: vec!["stun:stun.l.google.com:19302".into()],
                    username: None,
                    credential: None,
                },
                IceServerConfig {
                    urls: vec!["stun:stun2.l.google.com:19302".into()],
                    username: None,
                    credential: None,
                },
            ]
        };
        let resp = match self.http.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            _ => return fallback(),
        };
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return fallback(),
        };
        let list = extract_ice_list(&payload);
        let parsed: Vec<IceServerConfig> = list.iter().filter_map(parse_ice_server).collect();
        if parsed.is_empty() {
            fallback()
        } else {
            parsed
        }
    }

    pub async fn call(&self, peer_id: &str, session_id: &str, offer: &Value) -> Result<(String, String), String> {
        let url = format!(
            "{}/api/call?peerid={}&sessionId={}",
            self.api_base,
            percent_encode(peer_id),
            percent_encode(session_id)
        );
        let resp = self
            .http
            .post(&url)
            .json(offer)
            .send()
            .await
            .map_err(|e| format!("call failed: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&(status as i32)) {
            return Err(format!(
                "WebRTC offer rejected ({status}): {}",
                truncate_utf8(&text, 240)
            ));
        }
        let payload: Value = serde_json::from_str(&text).map_err(|e| format!("answer parse: {e}"))?;
        let answer = payload.get("data").or_else(|| payload.get("answer")).unwrap_or(&payload);
        let ty = answer.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let sdp = answer.get("sdp").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if ty.is_empty() || sdp.is_empty() {
            return Err("Invalid WebRTC answer from Boosteroid gateway.".into());
        }
        Ok((ty, sdp))
    }

    pub async fn add_ice_candidate(&self, peer_id: &str, session_id: &str, candidate: &Value) {
        let url = format!(
            "{}/api/addIceCandidate?peerid={}&sessionId={}",
            self.api_base,
            percent_encode(peer_id),
            percent_encode(session_id)
        );
        let _ = self.http.post(&url).json(candidate).send().await;
    }

    pub async fn get_ice_candidates(&self, peer_id: &str, session_id: &str) -> Vec<Value> {
        let url = format!(
            "{}/api/getIceCandidate?peerid={}&sessionId={}",
            self.api_base,
            percent_encode(peer_id),
            percent_encode(session_id)
        );
        let resp = match self.http.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            _ => return Vec::new(),
        };
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };
        extract_candidates(&payload)
    }

    pub async fn hangup(&self, peer_id: &str, session_id: &str) {
        let url = format!(
            "{}/api/hangup?peerid={}&sessionId={}",
            self.api_base,
            percent_encode(peer_id),
            percent_encode(session_id)
        );
        let _ = self.http.get(&url).send().await;
    }
}

fn extract_ice_list(payload: &Value) -> Vec<Value> {
    match payload {
        Value::Array(items) => items.clone(),
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("iceServers") {
                return items.clone();
            }
            if let Some(data) = map.get("data") {
                match data {
                    Value::Array(items) => return items.clone(),
                    Value::Object(inner) => {
                        if let Some(Value::Array(items)) = inner.get("iceServers") {
                            return items.clone();
                        }
                    }
                    _ => {}
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn parse_ice_server(v: &Value) -> Option<IceServerConfig> {
    let urls = match v.get("urls")? {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect(),
        _ => return None,
    };
    if urls.is_empty() {
        return None;
    }
    Some(IceServerConfig {
        urls,
        username: v.get("username").and_then(|x| x.as_str()).map(|s| s.to_string()),
        credential: v.get("credential").and_then(|x| x.as_str()).map(|s| s.to_string()),
    })
}

pub fn extract_candidates(payload: &Value) -> Vec<Value> {
    match payload {
        Value::Array(items) => items.clone(),
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("data") {
                return items.clone();
            }
            if let Some(c) = map.get("candidate") {
                return vec![c.clone()];
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ice_shapes() {
        let v = json!({"iceServers": [{"urls": "stun:x:19302", "username": "u", "credential": "c"}]});
        let list = extract_ice_list(&v);
        let parsed = parse_ice_server(&list[0]).unwrap();
        assert_eq!(parsed.urls, vec!["stun:x:19302"]);
        assert_eq!(parsed.username.as_deref(), Some("u"));
    }

    #[test]
    fn candidates_shapes() {
        assert_eq!(extract_candidates(&json!([1, 2])).len(), 2);
        assert_eq!(extract_candidates(&json!({"candidate": {"candidate": "c"}})).len(), 1);
    }

    #[test]
    fn host_normalization() {
        assert_eq!(normalize_gateway_host("wss://gw-eu-1.boosteroid.com:443/ws"), "gw-eu-1.boosteroid.com");
        assert_eq!(normalize_gateway_host(" https://gw.example.com/ "), "gw.example.com");
    }
}
