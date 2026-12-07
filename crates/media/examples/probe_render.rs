use quasar_media::metal_renderer::{release_test_frame, MetalRenderer};

fn main() {
    let mut renderer = MetalRenderer::new().expect("renderer");
    let frame = renderer.make_test_frame(320, 240).expect("test frame");
    let texture = renderer.render_offscreen(&frame, 320, 240).expect("render");
    let pixels = renderer.readback_bgra(&texture);
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 320 + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    let left = px(16, 120);
    let mid = px(160, 120);
    let right = px(304, 120);
    println!("left={left:?} mid={mid:?} right={right:?}");
    println!("zero_copy_textures={} uploaded={}", renderer.zero_copy_textures, renderer.uploaded_textures);
    release_test_frame(&frame);
    let ok = mid[0] > 110
        && mid[0] < 145
        && (mid[0] as i32 - mid[1] as i32).abs() <= 3
        && (mid[1] as i32 - mid[2] as i32).abs() <= 3
        && mid[3] == 255
        && right[0] > left[0] + 100;
    if !ok {
        eprintln!("FAIL: unexpected pixels");
        std::process::exit(1);
    }
    println!("PASS");
}
