use quasar_media::depacketize::AccessUnit;
use quasar_media::vt_decoder::VtDecoder;
use std::time::Instant;

fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else if i + 4 <= data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            starts.push((i, i + 4));
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for (idx, (_, nal_start)) in starts.iter().enumerate() {
        let end = if idx + 1 < starts.len() { starts[idx + 1].0 } else { data.len() };
        nals.push(&data[*nal_start..end]);
    }
    nals
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: probe_decode <file.h264>");
    let bench_iters: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let data = std::fs::read(path).expect("read sample");
    let nals = split_annexb(&data);
    let mut sps: Option<&[u8]> = None;
    let mut pps: Option<&[u8]> = None;
    let mut aus: Vec<AccessUnit> = Vec::new();
    let mut current: Vec<Vec<u8>> = Vec::new();
    let flush = |current: &mut Vec<Vec<u8>>, aus: &mut Vec<AccessUnit>| {
        if !current.is_empty() {
            let is_key = current.iter().any(|n| !n.is_empty() && (n[0] & 0x1F) == 5);
            aus.push(AccessUnit::from_nals(std::mem::take(current), 0, is_key));
        }
    };
    for nal in &nals {
        if nal.is_empty() {
            continue;
        }
        match nal[0] & 0x1F {
            7 => sps = Some(nal),
            8 => pps = Some(nal),
            9 => flush(&mut current, &mut aus),
            1 | 5 | 6 => current.push(nal.to_vec()),
            _ => {}
        }
    }
    flush(&mut current, &mut aus);
    let (sps, pps) = (sps.expect("no SPS in sample"), pps.expect("no PPS in sample"));
    println!("sample: {} nals, {} access units, sps={}B pps={}B", nals.len(), aus.len(), sps.len(), pps.len());

    let mut decoder = VtDecoder::new_h264(sps, pps, quasar_media::vt_decoder::FrameSlot::new()).expect("VT session");
    let props = decoder.property_statuses();
    println!(
        "format dimensions: {:?}, properties: real_time={} output_pool_min_buffers={}",
        decoder.dimensions(),
        props.real_time,
        props.output_pool_min_buffers
    );

    let start = Instant::now();
    for (i, au) in aus.iter().enumerate() {
        match decoder.decode(au.sample_data()) {
            Ok(()) => {}
            Err(e) => {
                println!("au {i} error: {e} (nals={})", au.nal_count);
                std::process::exit(2);
            }
        }
    }
    decoder.wait_for_pending();
    let elapsed = start.elapsed();
    let decoded = decoder.slot.decoded.load(std::sync::atomic::Ordering::Relaxed);
    let frame = decoder.slot.take_latest();
    match &frame {
        Some(f) => println!(
            "decoded {} frames in {:?} ({:.1} fps wall) latest {}x{} fmt={:#010x}",
            decoded,
            elapsed,
            decoded as f64 / elapsed.as_secs_f64(),
            f.width,
            f.height,
            f.pixel_format
        ),
        None => println!("decoded counter={decoded} but no frame in slot"),
    }
    if decoded == 0 {
        eprintln!("FAIL: no frames decoded");
        std::process::exit(1);
    }

    if bench_iters > 0 {
        decoder.slot.decoded.store(0, std::sync::atomic::Ordering::Relaxed);
        let sample = aus[aus.len() - 1].sample_data();
        let t0 = Instant::now();
        for _ in 0..bench_iters {
            decoder.decode(sample).expect("bench decode");
        }
        decoder.wait_for_pending();
        let dt = t0.elapsed();
        let n = decoder.slot.decoded.load(std::sync::atomic::Ordering::Relaxed);
        println!(
            "bench: {} iterations submitted, {} decoded callbacks in {:?} = {:.1} fps, dropped_stale={}",
            bench_iters,
            n,
            dt,
            n as f64 / dt.as_secs_f64(),
            decoder.slot.dropped_stale.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
    println!("PASS");
}
