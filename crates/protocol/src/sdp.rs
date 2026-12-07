use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
struct Allowed {
    media_type: String,
    codec: String,
}

fn parse_allowed(entries: &[&str]) -> Vec<Allowed> {
    let mut out = Vec::new();
    for entry in entries {
        if let Some((ty, codec)) = entry.split_once('/') {
            out.push(Allowed {
                media_type: ty.to_ascii_lowercase(),
                codec: codec.to_ascii_lowercase(),
            });
        }
    }
    out
}

fn find_param<'a>(fmtp: &'a str, name: &str) -> Option<&'a str> {
    let lower = fmtp.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let boundary_ok = pos == 0 || matches!(lower.as_bytes()[pos - 1], b';' | b' ' | b'\t');
        let after = pos + needle.len();
        if boundary_ok {
            if let Some(rest) = fmtp.get(after..)?.strip_prefix('=') {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '/'))
                    .unwrap_or(rest.len());
                return Some(&rest[..end]);
            }
        }
        search_from = after;
    }
    None
}

pub fn filter_allowed_codecs(sdp: &str, allowed_codecs: &[&str]) -> String {
    if sdp.is_empty() || allowed_codecs.is_empty() {
        return sdp.to_string();
    }
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let normalized = parse_allowed(allowed_codecs);

    let lines: Vec<&str> = sdp.split(eol).collect();
    let mut sections: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in lines {
        if line.starts_with("m=") && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push(line);
    }
    if !current.is_empty() {
        sections.push(current);
    }

    let mut out_sections: Vec<String> = Vec::new();
    for section in &sections {
        let first = section.first().copied().unwrap_or("");
        if !first.starts_with("m=") {
            out_sections.push(section.join(eol));
            continue;
        }
        let media_type = first[2..].split(' ').next().unwrap_or("");
        if media_type != "audio" && media_type != "video" {
            out_sections.push(section.join(eol));
            continue;
        }

        let mut codec_map: Vec<(String, String)> = Vec::new();
        let mut fmtp_map: HashMap<String, String> = HashMap::new();
        let mut rtx_assoc: Vec<(String, String)> = Vec::new();
        let mut redundancy: Vec<(String, Vec<String>)> = Vec::new();

        for line in &section[1..] {
            if let Some(rest) = line.strip_prefix("a=rtpmap:") {
                let mut parts = rest.splitn(2, ' ');
                let pt = parts.next().unwrap_or("").trim().to_string();
                let mut codec = parts.next().unwrap_or("").split('/').next().unwrap_or("").to_ascii_lowercase();
                if codec == "hevc" {
                    codec = "h265".to_string();
                }
                if !pt.is_empty() && !codec.is_empty() {
                    codec_map.push((pt, codec));
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("a=fmtp:") {
                let rest = rest.trim();
                let space = rest.find(' ').unwrap_or(rest.len());
                let pt = rest[..space].trim().to_string();
                let params = rest[space..].trim().to_string();
                if let Some(apt) = find_param(&params, "apt") {
                    rtx_assoc.push((pt.clone(), apt.to_string()));
                } else if !params.is_empty()
                    && params.chars().all(|c| c.is_ascii_digit() || c == '/')
                    && params.contains('/')
                {
                    redundancy.push((pt.clone(), params.split('/').map(|s| s.to_string()).collect()));
                }
                fmtp_map.insert(pt, params);
            }
        }

        let codec_of = |pt: &str, map: &[(String, String)]| -> Option<String> {
            map.iter().find(|(p, _)| p == pt).map(|(_, c)| c.clone())
        };

        let mut allowed_payloads: HashSet<String> = HashSet::new();
        for (pt, codec) in &codec_map {
            if codec == "rtx" {
                continue;
            }
            if normalized.iter().any(|a| {
                a.media_type == media_type
                    && (a.codec == codec.as_str() || (a.codec == "hevc" && codec == "h265"))
            }) {
                allowed_payloads.insert(pt.clone());
            }
        }

        for (pt, params) in &fmtp_map {
            let codec = codec_of(pt, &codec_map);
            if codec.as_deref() == Some("h264") {
                if let Some(profile) = find_param(params, "profile-level-id") {
                    if profile.len() >= 2 {
                        if let Ok(v) = u32::from_str_radix(&profile[..2], 16) {
                            if v >= 0x64 {
                                allowed_payloads.remove(pt);
                                continue;
                            }
                        }
                    }
                }
                if let Some(mode) = find_param(params, "packetization-mode") {
                    if mode == "0" {
                        allowed_payloads.remove(pt);
                        continue;
                    }
                }
            }
            if codec.as_deref() == Some("av1") {
                if let Some(profile) = find_param(params, "profile").or_else(|| find_param(params, "profile-id")) {
                    if profile.parse::<i64>().unwrap_or(0) != 0 {
                        allowed_payloads.remove(pt);
                    }
                }
            }
        }

        for (rtx_pt, primary) in &rtx_assoc {
            if allowed_payloads.contains(primary) {
                allowed_payloads.insert(rtx_pt.clone());
            }
        }
        for (pt, primaries) in &redundancy {
            if primaries.iter().all(|p| allowed_payloads.contains(p)) {
                allowed_payloads.insert(pt.clone());
            }
        }

        if allowed_payloads.is_empty() {
            out_sections.push(section.join(eol));
            continue;
        }

        let mut ordered: Vec<String> = Vec::new();
        for a in &normalized {
            let want = if a.codec == "hevc" { "h265" } else { a.codec.as_str() };
            for (pt, codec) in &codec_map {
                if a.media_type == media_type && want == codec.as_str() && allowed_payloads.contains(pt) && !ordered.contains(pt) {
                    ordered.push(pt.clone());
                }
            }
        }
        for (pt, _) in &codec_map {
            if allowed_payloads.contains(pt) && !ordered.contains(pt) {
                ordered.push(pt.clone());
            }
        }

        let m_parts: Vec<&str> = first.split(' ').collect();
        let mut filtered: Vec<String> = Vec::new();
        if m_parts.len() >= 3 {
            filtered.push(format!("{} {}", m_parts[..3].join(" "), ordered.join(" ")));
        } else {
            filtered.push(first.to_string());
        }
        for line in &section[1..] {
            if line.starts_with("a=rtpmap:") || line.starts_with("a=fmtp:") || line.starts_with("a=rtcp-fb:") {
                let after_colon = line.split_once(':').map(|x| x.1).unwrap_or("");
                let pt = after_colon.split(' ').next().unwrap_or("").trim();
                if !allowed_payloads.contains(pt) {
                    continue;
                }
            }
            filtered.push(line.to_string());
        }
        out_sections.push(filtered.join(eol));
    }
    out_sections.join(eol)
}

pub fn configure_audio_offer(sdp: &str) -> String {
    if sdp.is_empty() {
        return String::new();
    }
    let eol = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = sdp.split(eol).collect();
    let has_trailing_eol = sdp.ends_with(eol);
    let slice = if has_trailing_eol && lines.last() == Some(&"") {
        &lines[..lines.len() - 1]
    } else {
        &lines[..]
    };

    let mut sections: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for &line in slice {
        if line.starts_with("m=") && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push(line);
    }
    if !current.is_empty() {
        sections.push(current);
    }

    let mut out_sections: Vec<String> = Vec::with_capacity(sections.len());
    for section in sections {
        let first = section.first().copied().unwrap_or("");
        if !first.starts_with("m=audio") {
            out_sections.push(section.join(eol));
            continue;
        }
        let mut red_pts: Vec<String> = Vec::new();
        let mut opus_pts: Vec<String> = Vec::new();
        for &line in &section[1..] {
            if let Some(rest) = line.strip_prefix("a=rtpmap:") {
                let mut parts = rest.splitn(2, ' ');
                let pt = parts.next().unwrap_or("").trim();
                let codec = parts
                    .next()
                    .unwrap_or("")
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !pt.is_empty() {
                    if codec == "red" && !red_pts.iter().any(|p| p == pt) {
                        red_pts.push(pt.to_string());
                    } else if codec == "opus" && !opus_pts.iter().any(|p| p == pt) {
                        opus_pts.push(pt.to_string());
                    }
                }
            }
        }

        let m_parts: Vec<&str> = first.split_whitespace().collect();
        let mut next_lines: Vec<String> = Vec::with_capacity(section.len() + 2);
        if m_parts.len() >= 3 {
            let mut ordered: Vec<String> = Vec::new();
            for pt in red_pts.iter().chain(opus_pts.iter()) {
                if !ordered.contains(pt) {
                    ordered.push(pt.clone());
                }
            }
            for &pt in &m_parts[3..] {
                if !ordered.iter().any(|p| p == pt) {
                    ordered.push(pt.to_string());
                }
            }
            next_lines.push(format!("{} {}", m_parts[..3].join(" "), ordered.join(" ")));
        } else {
            next_lines.push(first.to_string());
        }

        let mut has_ptime = false;
        let mut has_maxptime = false;
        for &line in &section[1..] {
            if let Some(rest) = line.strip_prefix("a=fmtp:") {
                let rest_trim = rest.trim();
                let sp = rest_trim.find(' ').unwrap_or(rest_trim.len());
                let pt = rest_trim[..sp].trim();
                if opus_pts.iter().any(|p| p == pt) {
                    let raw_params = rest_trim[sp..].trim();
                    let mut kept: Vec<&str> = raw_params
                        .split(';')
                        .map(|p| p.trim())
                        .filter(|p| {
                            !p.is_empty()
                                && !p.to_ascii_lowercase().starts_with("stereo=")
                                && !p.to_ascii_lowercase().starts_with("sprop-stereo=")
                                && !p.to_ascii_lowercase().starts_with("maxaveragebitrate=")
                                && !p.to_ascii_lowercase().starts_with("usedtx=")
                        })
                        .collect();
                    kept.push("stereo=1");
                    kept.push("sprop-stereo=0");
                    kept.push("maxaveragebitrate=128000");
                    next_lines.push(format!("a=fmtp:{pt} {}", kept.join(";")));
                    continue;
                }
            } else if line.starts_with("a=ptime:") {
                next_lines.push("a=ptime:20".to_string());
                has_ptime = true;
                continue;
            } else if line.starts_with("a=maxptime:") {
                next_lines.push("a=maxptime:20".to_string());
                has_maxptime = true;
                continue;
            }
            next_lines.push(line.to_string());
        }
        if !has_ptime {
            next_lines.push("a=ptime:20".to_string());
        }
        if !has_maxptime {
            next_lines.push("a=maxptime:20".to_string());
        }
        out_sections.push(next_lines.join(eol));
    }

    let mut joined = out_sections.join(eol);
    if has_trailing_eol {
        joined.push_str(eol);
    }
    joined
}

pub fn prepare_offer_sdp(sdp: &str, gateway_codec: &str, active_av1: bool, allow_hevc: bool) -> String {
    let gw = gateway_codec.trim().to_ascii_uppercase();
    let allow_av1 = active_av1 && gw != "H264";
    let mut allowed: Vec<&str> = Vec::new();
    if allow_hevc {
        allowed.push("video/H265");
    }
    if allow_av1 {
        allowed.push("video/AV1");
    }
    allowed.extend(["video/H264", "video/rtx", "video/flexfec-03", "audio/red", "audio/opus"]);

    let filtered = filter_allowed_codecs(sdp, &allowed);
    let filtered = configure_audio_offer(&filtered);

    let strip_urns = [
        "urn:ietf:params:rtp-hdrext:ssrc-audio-level",
        "urn:ietf:params:rtp-hdrext:sdes:mid",
        "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id",
        "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id",
        "urn:ietf:params:rtp-hdrext:toffset",
        "urn:3gpp:video-orientation",
    ];
    let eol = if filtered.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(filtered.len());
    let mut rest = filtered.as_str();
    loop {
        match rest.find(eol) {
            Some(end) => {
                let line = &rest[..end];
                let is_extmap_strip = line.starts_with("a=extmap:")
                    && strip_urns.iter().any(|u| line.trim_end().ends_with(u));
                if !is_extmap_strip {
                    out.push_str(line);
                    out.push_str(eol);
                }
                rest = &rest[end + eol.len()..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\nm=video 9 UDP/TLS/RTP/SAVPF 96 97 98 99 126\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 profile-level-id=42001f;packetization-mode=1\r\na=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=96\r\na=rtpmap:98 H264/90000\r\na=fmtp:98 profile-level-id=640028;packetization-mode=1\r\na=rtpmap:99 AV1/90000\r\na=fmtp:99 profile=0\r\na=rtpmap:126 H265/90000\r\na=fmtp:126 level-id=180;profile-id=1;tier-flag=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 useinbandfec=1\r\na=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\n";

    #[test]
    fn filters_high_profile_and_orders() {
        let out = filter_allowed_codecs(SAMPLE, &["video/H264", "video/rtx", "audio/red", "audio/opus"]);
        assert!(out.contains("m=video 9 UDP/TLS/RTP/SAVPF 96 97"));
        assert!(!out.contains("rtpmap:98"));
        assert!(!out.contains("rtpmap:99"));
        assert!(!out.contains("rtpmap:126"));
        assert!(out.contains("m=audio 9 UDP/TLS/RTP/SAVPF 63 111"));
    }

    #[test]
    fn av1_allowed_and_twcc_and_ptime_preserved() {
        let out = prepare_offer_sdp(SAMPLE, "", true, false);
        assert!(out.contains("rtpmap:99 AV1/90000"));
        assert!(out.contains("useinbandfec=1;stereo=1;sprop-stereo=0;maxaveragebitrate=128000"));
        assert!(out.contains("a=ptime:20"));
        assert!(out.contains("a=maxptime:20"));
        assert!(out.contains("m=audio 9 UDP/TLS/RTP/SAVPF 63 111"));
        assert!(out.contains("draft-holmer-rmcat-transport-wide-cc-extensions-01"));
        assert!(!out.contains("sdes:mid"));
        assert!(!out.contains("rtpmap:98"));
    }

    #[test]
    fn gateway_h264_blocks_av1_but_allows_forced_hevc_with_h264_fallback() {
        let out = prepare_offer_sdp(SAMPLE, "H264", true, true);
        assert!(!out.contains("rtpmap:99"));
        assert!(out.contains("m=video 9 UDP/TLS/RTP/SAVPF 126 96 97"));
    }

    #[test]
    fn gateway_h265_allows_hevc() {
        let out = prepare_offer_sdp(SAMPLE, "H265", false, true);
        assert!(out.contains("rtpmap:126 H265/90000"));
        assert!(!out.contains("rtpmap:99"));
    }
}
