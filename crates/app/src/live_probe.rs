use quasar_api::auth::*;
use quasar_api::client::*;
use quasar_api::launch::*;
use quasar_protocol::input::{keyboard_button, mouse_move};
use quasar_protocol::stream_options::{EncodingPreset, QualityPreset, ResolutionPreset, StreamSettings};
use quasar_stream::session::{connect_stream, StreamConfig};
use std::sync::Arc;
use std::time::Duration;

pub async fn run_live_probe() -> i32 {
    let client = BoosteroidClient::new();
    let mut session = match TokenStore::load() {
        Some(s) if !s.refresh_token.is_empty() => s,
        _ => {
            eprintln!("[probe] no stored session file");
            return 2;
        }
    };
    if let Err(e) = client.refresh_session(&mut session).await {
        eprintln!("[probe] refresh failed: {e}");
        return 4;
    }
    let user = client.get_user(&mut session).await.ok();
    eprintln!("[probe] user={:?}", user.as_ref().and_then(User::from_value).and_then(|u| u.email));
    let installed = match client.get_installed(&mut session, &[]).await {
        Ok(items) => items,
        Err(e) => {
            eprintln!("[probe] installed games failed: {e}");
            return 4;
        }
    };
    let app_id: u64 = match std::env::var("QUASAR_LIVE_APP_ID").ok().and_then(|s| s.parse().ok()) {
        Some(id) => id,
        None => {
            let first = installed
                .first()
                .and_then(|v| v.get("id").and_then(|x| x.as_u64()).or_else(|| v.get("appId").and_then(|x| x.as_u64())));
            match first {
                Some(id) => id,
                None => {
                    eprintln!("[probe] no installed games to launch");
                    return 4;
                }
            }
        }
    };
    let app_name = installed
        .iter()
        .find(|v| v.get("id").and_then(|x| x.as_u64()) == Some(app_id))
        .and_then(|v| v.get("name").and_then(|x| x.as_str()))
        .unwrap_or("?")
        .to_string();
    eprintln!("[probe] launching app_id={app_id} name={app_name}");

    let launch = match tokio::time::timeout(
        Duration::from_secs(300),
        launch_streaming_session_with_options(&client, &mut session, app_id, false, |stage| {
            eprintln!("[probe] stage {stage:?}");
        }),
    )
    .await
    {
        Ok(Ok(l)) => l,
        Ok(Err(e)) => {
            eprintln!("[probe] launch failed: {e} (details={:?})", e.details);
            return 4;
        }
        Err(_) => {
            eprintln!("[probe] launch timed out after 300s");
            return 4;
        }
    };

    let settings = StreamSettings {
        max_bitrate_mbps: 20,
        max_framerate: 60,
        resolution: ResolutionPreset::P720,
        encoding: EncodingPreset::Auto,
        fsr_enabled: false,
        microphone_enabled: false,
        filler_enabled: false,
        quality: QualityPreset::Balanced,
    };
    let cfg = StreamConfig {
        session_id: launch.session_id.clone(),
        session_query: launch.session_queries.first().cloned().unwrap_or_default(),
        preferred_gateway: launch.preferred_gateway.clone(),
        gateways: launch.gateways.clone(),
        home_url: UPSTREAM_BASE_URL.to_string(),
        settings,
        window_width: 1280,
        window_height: 720,
        auto_prevent_inactivity: false,
        audio_output_device: None,
        audio_input_device: None,
        microphone_muted: false,
    };
    let log_fn: quasar_stream::session::LogFn = Arc::new(|msg| eprintln!("[stream] {msg}"));
    let handle = match connect_stream(cfg, log_fn).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[probe] connect_stream failed: {e}");
            return 4;
        }
    };

    let input_sender = handle.input.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(8)).await;
        input_sender.send_event(keyboard_button(65, true));
        tokio::time::sleep(Duration::from_millis(120)).await;
        input_sender.send_event(keyboard_button(65, false));
        input_sender.send_event(mouse_move(0.5, 0.5, 0, 0, true));
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut last_print = tokio::time::Instant::now() - Duration::from_secs(10);
    let mut frame_check_done = false;
    let mut final_stats = None;
    let reset_test = std::env::var_os("QUASAR_LIVE_RESET_TEST").is_some();
    let mut forced_reset = false;
    let mut reset_baseline = 0u64;
    let mut reset_started: Option<tokio::time::Instant> = None;
    let mut reset_recovered = false;
    loop {
        if tokio::time::Instant::now() > deadline {
            break;
        }
        let snap = handle.stats.snapshot();
        let decoded = handle.slot.decoded.load(std::sync::atomic::Ordering::Relaxed);
        if last_print.elapsed() >= Duration::from_secs(5) {
            last_print = tokio::time::Instant::now();
            eprintln!(
                "[probe] pc={} {}x{} codec={} bitrate={}kbps dec_fps={} recv_fps={} loss={:.2}% decoded={} dropped_stale={} rtt_ms={:?} gw_rtt_ms={:?} dc={} ws={}",
                snap.pc_state,
                snap.width,
                snap.height,
                snap.codec,
                snap.bitrate_bps / 1000,
                snap.decoded_fps,
                snap.received_fps,
                snap.packet_loss_pct,
                decoded,
                handle.slot.dropped_stale.load(std::sync::atomic::Ordering::Relaxed),
                snap.input_rtt_ms,
                snap.gateway_rtt_ms,
                snap.dc_open,
                snap.ws_open,
            );
        }
        if !frame_check_done && decoded >= 30 {
            frame_check_done = true;
            if let Some(frame) = handle.slot.take_latest() {
                if let Ok(mut renderer) = quasar_media::metal_renderer::MetalRenderer::new() {
                    if let Ok(tex) = renderer.render_offscreen(&frame, frame.width, frame.height) {
                        let px = renderer.readback_bgra(&tex);
                        let n = (px.len() / 4).max(1) as f64;
                        let mean: f64 = px.iter().step_by(4).map(|&v| v as f64).sum::<f64>() / n;
                        let var: f64 = px.iter().step_by(4).map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / n;
                        eprintln!(
                            "[probe] frame pixels mean={mean:.1} stddev={:.1} zerocopy={}",
                            var.sqrt(),
                            renderer.zero_copy_textures
                        );
                    }
                }
                quasar_media::vt_decoder::release_frame(&frame);
            }
        }
        final_stats = Some((snap.clone(), decoded));
        if reset_test && !forced_reset && decoded >= 60 && snap.width > 0 {
            reset_baseline = decoded;
            handle.slot.force_reset.store(true, std::sync::atomic::Ordering::Relaxed);
            forced_reset = true;
            reset_started = Some(tokio::time::Instant::now());
        }
        if reset_test && forced_reset {
            if decoded > reset_baseline + 30 {
                reset_recovered = true;
                tokio::time::sleep(Duration::from_secs(2)).await;
                break;
            }
            if reset_started.map(|t| t.elapsed() > Duration::from_secs(20)).unwrap_or(false) {
                break;
            }
        } else if decoded >= 180 && snap.width > 0 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let (snap, decoded) = final_stats.unwrap_or_default();
    eprintln!(
        "[probe] FINAL pc={} {}x{} codec={} bitrate={}kbps dec_fps={} loss={:.2}% frames={} rtt_ms={:?} dc={}",
        snap.pc_state,
        snap.width,
        snap.height,
        snap.codec,
        snap.bitrate_bps / 1000,
        snap.decoded_fps,
        snap.packet_loss_pct,
        decoded,
        snap.input_rtt_ms,
        snap.dc_open
    );
    handle.detach().await;
    if reset_test {
        if reset_recovered { 0 } else { 3 }
    } else if decoded >= 60 && snap.width > 0 {
        0
    } else {
        3
    }
}
