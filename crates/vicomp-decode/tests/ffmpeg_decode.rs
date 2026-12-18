//! End-to-end checks of the ffmpeg-CLI decoder against real clips.
//!
//! Each test skips (passes) unless its env var points at a video file (and, for the
//! format-verification tests, `mediainfo` is also on PATH), so CI without media/tools
//! stays green. Run locally with:
//!
//! ```sh
//! VICOMP_TEST_CLIP=/path/to/clip.mp4 cargo test -p vicomp-decode --test ffmpeg_decode -- --nocapture
//! ```
//!
//! See `assets/README.md` for the format-verification clips
//! (`VICOMP_TEST_CLIP_420_10B`/`_422_10B`/`_444_12B`) and how they were made.

use vicomp_decode::ffmpeg_cli::{FfmpegCliDecoder, FfmpegTools};
use vicomp_decode::{ChromaSubsampling, ColorRange, ColorSpace, Decoder, PipeFormat, PixelFormat, PixelLayout};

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
    eprintln!("using ffmpeg={}", tools.ffmpeg.display());

    // 8-bit limited-range BT.709 yuv420p — no prober involved here.
    let pipe = PipeFormat::default();
    let format = pipe.format;
    let mut dec = FfmpegCliDecoder::open(tools, clip, pipe).expect("open+probe");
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
    assert_eq!(f0.byte_size(), format.frame_bytes(info.width, info.height));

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

/// Independently re-verifies the pipe's byte alignment by spawning `ffmpeg` itself,
/// bypassing `FfmpegCliDecoder`/`Decoder::frame_at` entirely. `frame_at` can't be
/// used for this: it intentionally freezes on the last successfully-read frame once
/// the target runs past the stream's end (so playback doesn't go blank if the clock
/// overruns by a hair), so a target past the last frame still returns `Some`, not
/// `None` — it can't tell us whether the pipe actually ran dry where expected.
///
/// Reads the *entire* raw stream and asserts its length is an exact, non-zero
/// multiple of `format.frame_bytes()`. A naive "decoded frame's `byte_size()` equals
/// `format.frame_bytes()`" check is tautological (`Frame::from_planar` rebuilds its
/// plane sizes from the very `format` we asked for, so it can't detect ffmpeg
/// silently emitting something else) — this check reads the raw bytes independently
/// and can actually catch it: if ffmpeg didn't honor `-pix_fmt` (e.g. a build whose
/// libx264 silently clamps everything to 8-bit 4:2:0 regardless of what's
/// requested — exactly what produced the mislabeled clips originally dropped into
/// `assets/`, see `assets/README.md`), the real per-frame size no longer divides
/// evenly into what we asked for.
fn assert_pipe_byte_aligned(tools: &FfmpegTools, clip: &std::path::Path, format: PixelFormat, width: u32, height: u32) {
    let output = std::process::Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-loglevel", "error", "-i"])
        .arg(clip)
        .args(["-an", "-f", "rawvideo", "-pix_fmt", format.ffmpeg_pix_fmt(), "-fps_mode", "passthrough", "-"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn ffmpeg");
    assert!(output.status.success(), "ffmpeg exited with an error decoding {}", clip.display());
    let frame_bytes = format.frame_bytes(width, height);
    assert!(!output.stdout.is_empty(), "ffmpeg produced no output at all for {}", clip.display());
    assert_eq!(
        output.stdout.len() % frame_bytes,
        0,
        "{}: pipe output ({} bytes) isn't a multiple of frame_bytes() ({frame_bytes}) — ffmpeg \
         likely didn't honor -pix_fmt {}",
        clip.display(),
        output.stdout.len(),
        format.ffmpeg_pix_fmt(),
    );
}

/// Shared body for the three format-verification tests below: probe `env_var` with
/// the real MediaInfo prober, derive the pipe format exactly as the app does, decode
/// one frame through the normal `Decoder` path, and independently re-verify the raw
/// pipe's byte alignment (see [`assert_pipe_byte_aligned`]).
fn verify_format_clip(env_var: &str, expected: PixelFormat) {
    let Some(clip) = std::env::var_os(env_var) else {
        eprintln!("{env_var} not set — skipping format-verification test");
        return;
    };
    let Some(tools) = FfmpegTools::locate() else {
        eprintln!("ffmpeg not found on PATH — skipping format-verification test");
        return;
    };
    let Some(prober) = vicomp_decode::default_prober() else {
        eprintln!("mediainfo not found on PATH — skipping format-verification test");
        return;
    };
    let clip = std::path::PathBuf::from(clip);

    let info = prober.probe(&clip).expect("mediainfo probe");
    eprintln!(
        "{env_var}: codec={} bit_depth={:?} chroma_subsampling={:?} color_space={:?}",
        info.codec, info.bit_depth, info.chroma_subsampling, info.color_space
    );

    let pipe = PipeFormat::from_video_info(&info);
    let format = pipe.format;
    assert_eq!(format, expected, "{env_var}: MediaInfo-derived format didn't match expectation");

    let mut dec = FfmpegCliDecoder::open(tools.clone(), &clip, pipe).expect("open+probe");
    let d = dec.info().clone();

    let frame = dec.frame_at(0.0).expect("decode t=0").expect("frame at t=0 — short read from ffmpeg?");
    assert_eq!(frame.format, format);
    assert_eq!(frame.byte_size(), format.frame_bytes(d.width, d.height));

    assert_pipe_byte_aligned(&tools, &clip, format, d.width, d.height);

    eprintln!("OK: {env_var} decoded as {format:?} ({} bytes/frame)", frame.byte_size());
}

/// The colour range/matrix a source declares must reach the decoded frames, since the
/// raw pipe carries no colour tags of its own and the renderer reads them off the
/// `Frame` to pick its YUV→RGB math. Regression test: these were previously hardcoded
/// to `default()` in `read_next`, so a full-range or BT.601 source rendered as if it
/// were limited-range BT.709 (washed out / wrong hues).
///
/// Unlike the tests above this one needs no external asset — it synthesizes both clips
/// with the ffmpeg it already located, using `ffv1` in Matroska so no third-party
/// encoder (libx264 &c.) has to be present in the user's build.
#[test]
fn colour_range_and_matrix_reach_decoded_frames() {
    let Some(tools) = FfmpegTools::locate() else {
        eprintln!("ffmpeg not found — skipping colour-propagation test");
        return;
    };
    let Some(prober) = vicomp_decode::default_prober() else {
        eprintln!("mediainfo not found — skipping colour-propagation test");
        return;
    };

    let dir = std::env::temp_dir().join("vicomp-colour-propagation-test");
    std::fs::create_dir_all(&dir).expect("create temp dir");

    // (filename, extra ffmpeg colour flags, expected range, expected space)
    let cases: [(&str, &[&str], ColorRange, ColorSpace); 3] = [
        (
            "full_709.mkv",
            &["-color_range", "pc", "-colorspace", "bt709"],
            ColorRange::Full,
            ColorSpace::Bt709,
        ),
        (
            "limited_601.mkv",
            &["-color_range", "tv", "-colorspace", "smpte170m"],
            ColorRange::Limited,
            ColorSpace::Bt601,
        ),
        // Untagged: must fall back to limited/709 rather than inheriting anything.
        ("untagged.mkv", &[], ColorRange::Limited, ColorSpace::Bt709),
    ];

    for (name, colour_flags, want_range, want_space) in cases {
        let clip = dir.join(name);
        let status = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=160x120:rate=25:duration=1"])
            .args(["-pix_fmt", "yuv420p", "-c:v", "ffv1"])
            .args(colour_flags)
            .arg(&clip)
            .status()
            .expect("spawn ffmpeg to synthesize the clip");
        assert!(status.success(), "{name}: ffmpeg failed to write the test clip");

        let info = prober.probe(&clip).expect("mediainfo probe");
        eprintln!("{name}: probed range={:?} matrix={:?}", info.color.range, info.color.matrix);

        let pipe = PipeFormat::from_video_info(&info);
        let mut dec = FfmpegCliDecoder::open(tools.clone(), &clip, pipe).expect("open+probe");
        let frame = dec.frame_at(0.0).expect("decode t=0").expect("frame at t=0");

        assert_eq!(frame.range, want_range, "{name}: frame range didn't follow the source");
        assert_eq!(frame.space, want_space, "{name}: frame matrix didn't follow the source");

        // The decoder's own ffmpeg-stderr probe parses the codec name by splitting
        // the "Video:" line on ' ', ',' and '('. Geometry failures make `open` error
        // outright, but a mangled codec name fails silently, so assert it directly.
        assert_eq!(dec.info().codec, "ffv1", "{name}: codec name mis-parsed from ffmpeg stderr");
        eprintln!("OK: {name} decoded as {:?} / {:?}", frame.range, frame.space);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn format_pipeline_respects_420_10bit_source() {
    verify_format_clip(
        "VICOMP_TEST_CLIP_420_10B",
        PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C420), bits: 10 },
    );
}

#[test]
fn format_pipeline_respects_422_10bit_source() {
    verify_format_clip(
        "VICOMP_TEST_CLIP_422_10B",
        PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C422), bits: 10 },
    );
}

#[test]
fn format_pipeline_respects_444_12bit_source() {
    verify_format_clip(
        "VICOMP_TEST_CLIP_444_12B",
        PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C444), bits: 12 },
    );
}
