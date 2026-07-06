//! End-to-end check of the ffmpeg-CLI decoder against a real clip.
//!
//! Skips (passes) unless a real `ffmpeg` is on PATH and `VICOMP_TEST_CLIP` points
//! at a video file, so CI without media/tools stays green. Run locally with:
//!
//! ```sh
//! VICOMP_TEST_CLIP=/path/to/clip.mp4 cargo test -p vicomp-decode --test ffmpeg_decode -- --nocapture
//! ```

use vicomp_decode::ffmpeg_cli::{FfmpegCliDecoder, FfmpegTools};
use vicomp_decode::Decoder;

#[test]
fn decodes_real_clip_forward_and_backward() {
    let Some(clip) = std::env::var_os("VICOMP_TEST_CLIP") else {
        eprintln!("VICOMP_TEST_CLIP not set — skipping real-decode test");
        return;
    };
    let Some(tools) = FfmpegTools::locate() else {
        eprintln!("ffmpeg not found on PATH — skipping real-decode test");
        return;
    };
    eprintln!(
        "using ffmpeg={} ffprobe={:?}",
        tools.ffmpeg.display(),
        tools.ffprobe
    );

    let mut dec = FfmpegCliDecoder::open(tools, clip).expect("open+probe");
    let info = dec.info().clone();
    eprintln!(
        "probed {}x{} @ {:.3} fps, {:.2}s, codec={}",
        info.width, info.height, info.fps, info.duration, info.codec
    );
    assert!(info.width > 0 && info.height > 0 && info.fps > 0.0);

    // Frame at t=0.
    let f0 = dec.frame_at(0.0).expect("decode t=0").expect("frame at t=0");
    assert_eq!((f0.width, f0.height), (info.width, info.height));
    assert!((f0.pts - 0.0).abs() < 1e-6);
    assert_eq!(f0.byte_size(), {
        let (w, h) = (info.width as usize, info.height as usize);
        w * h + 2 * (w.div_ceil(2) * h.div_ceil(2))
    });

    // Sequential forward read to ~1s.
    let target = 1.0_f64.min(info.duration - 1.0 / info.fps).max(0.0);
    let f1 = dec.frame_at(target).expect("decode fwd").expect("frame fwd");
    let expected_idx = (target * info.fps + 1e-6).floor();
    assert!((f1.pts - expected_idx / info.fps).abs() < 1e-6, "pts {} idx {}", f1.pts, expected_idx);

    // Backward jump forces a reseek/respawn.
    let fb = dec.frame_at(0.0).expect("decode back").expect("frame back");
    assert!((fb.pts - 0.0).abs() < 1e-6);

    eprintln!("OK: forward + backward frame-accurate decode via ffmpeg CLI");
}
