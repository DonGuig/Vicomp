//! Vicomp — side-by-side video comparison. Phase 1 (first slice): open up to two
//! videos (decoded by the bundled ffmpeg) and play them side by side, synchronized
//! by the master clock with a per-source time offset.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use vicomp_audio::{db_to_gain, ActiveSource, AudioEngine, MIN_DB};
use vicomp_core::{frame_index_at, DropMeter, Loupe, PlaybackClock, Seconds, VideoInfo, ViewMode};
use vicomp_decode::ffmpeg_cli::{FfmpegCliDecoder, FfmpegTools};
use vicomp_decode::{default_prober, Decoder, Frame, FrameWorker, Prober};
use vicomp_render::{fit_quad_scale, CompositorResources, LoupeView, VideoCallback};

const SLOT_NAMES: [&str; 2] = ["A", "B"];

/// The one colour that means "something is wrong": the toast's border, and the reason
/// shown in a pane that can't be decoded. Warm enough to read as a warning against the dark chrome without the alarm of pure red.
const WARNING: egui::Color32 = egui::Color32::from_rgb(230, 120, 90);

/// Toasted when no ffmpeg was resolved. A packaged build ships one next to the
/// executable, so there this can only mean a damaged install; a dev build gets told
/// where to put one instead.
#[cfg(debug_assertions)]
const NO_FFMPEG: &str = "No ffmpeg found: put one in app/vicomp/vendor/ffmpeg/ or on PATH";
#[cfg(not(debug_assertions))]
const NO_FFMPEG: &str = "No ffmpeg found next to Vicomp: the installation is incomplete";

/// Global OS cursor position, queried directly instead of through winit's
/// event queue. Needed only for drag-and-drop: winit's file-drag handling
/// discards the cursor position on both platforms (macOS's `draggingEntered:`
/// carries no coordinates at all; Windows' `IDropTarget` receives one but
/// winit never forwards it), so `egui::PointerState` goes stale for the
/// entire duration of an OS-level file drag. Polling the OS ourselves is the
/// only way to know which pane a dragged file is actually over.
mod cursor_pos {
    #[cfg(target_os = "macos")]
    mod imp {
        use std::os::raw::c_void;

        #[repr(C)]
        struct CGPoint {
            x: f64,
            y: f64,
        }

        // CGEventGetLocation reports in the same top-left-origin, y-down
        // "point" space (unscaled by backing/Retina factor) that winit's
        // window positions use, so no unit conversion is needed here.
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventCreate(source: *const c_void) -> *const c_void;
            fn CGEventGetLocation(event: *const c_void) -> CGPoint;
            fn CFRelease(cf: *const c_void);
        }

        /// Global mouse position in logical screen points.
        pub fn global_mouse_pos_logical(_scale_factor: f64) -> (f64, f64) {
            unsafe {
                let event = CGEventCreate(std::ptr::null());
                let p = CGEventGetLocation(event);
                CFRelease(event);
                (p.x, p.y)
            }
        }
    }

    #[cfg(target_os = "windows")]
    mod imp {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

        /// Global mouse position in logical screen points. `GetCursorPos`
        /// reports physical pixels, so divide out the window's scale factor
        /// to land in the same logical space winit's window positions use.
        pub fn global_mouse_pos_logical(scale_factor: f64) -> (f64, f64) {
            let mut p = POINT { x: 0, y: 0 };
            unsafe {
                GetCursorPos(&mut p);
            }
            (p.x as f64 / scale_factor, p.y as f64 / scale_factor)
        }
    }

    pub use imp::global_mouse_pos_logical;
}

/// Format seconds as `mm:ss.ms`, or `HH:mm:ss.ms` when `with_hours` is set.
fn format_timecode(seconds: f64, with_hours: bool) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as i64;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let s = total_secs % 60;
    let total_mins = total_secs / 60;
    let m = total_mins % 60;
    let h = total_mins / 60;
    if with_hours {
        format!("{h:02}:{m:02}:{s:02}.{ms:03}")
    } else {
        format!("{m:02}:{s:02}.{ms:03}")
    }
}

/// Display unit for a source's offset control in its settings popup — a pure
/// presentation choice; the underlying `offset`/`offset_edit` is always seconds.
#[derive(Clone, Copy, PartialEq)]
enum OffsetUnit {
    Seconds,
    Frames,
}

/// Every selectable layout mode, in the order shown in the toolbar dropdown.
/// Adding a mode later is one array entry plus one `paint_view_mode_icon` arm.
const VIEW_MODES: [(ViewMode, &str); 2] =
    [(ViewMode::SideBySide, "Side by side"), (ViewMode::Split, "Split")];

/// Corner brackets for the toolbar's full-screen button: four L-shaped elbows,
/// pointing outwards to enter and inwards to leave. The pair is the one pictogram
/// for this that needs no label, and painting it by hand keeps it in step with the
/// other toolbar glyphs instead of pulling in an icon font for a single symbol.
fn paint_fullscreen_icon(painter: &egui::Painter, rect: egui::Rect, fullscreen: bool) {
    let icon = egui::Rect::from_center_size(rect.center(), egui::vec2(15.0, 13.0));
    let stroke = egui::Stroke::new(1.4, egui::Color32::from_gray(230));
    // Arms run along the icon's edges when entering; when leaving, each elbow is
    // pulled in by `inset` and its arms point back out at the edge it came from.
    let arm = 4.0;
    let inset = if fullscreen { 3.0 } else { 0.0 };
    for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        // The elbow itself: the icon's corner, moved toward the centre when leaving.
        let vx = icon.center().x + sx * (icon.width() / 2.0 - inset);
        let vy = icon.center().y + sy * (icon.height() / 2.0 - inset);
        let vertex = egui::pos2(vx, vy);
        // Entering, the arms run inwards from the corner; leaving, outwards from the
        // pulled-in elbow — which is what flips the whole glyph's meaning.
        let dir = if fullscreen { 1.0 } else { -1.0 };
        painter.line_segment([vertex, egui::pos2(vx + sx * dir * arm, vy)], stroke);
        painter.line_segment([vertex, egui::pos2(vx, vy + sy * dir * arm)], stroke);
    }
}

/// Playback speeds offered by the toolbar's speed menu. A fixed list rather than a
/// free slider: comparisons are run at a handful of familiar rates, and exact
/// values are easier to land on and to read back.
const SPEED_PRESETS: [f64; 8] = [0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

/// Menu text for a playback speed: `0.75×`, `1×` — `f64`'s `Display` already drops
/// a trailing `.0`.
fn speed_label(rate: f64) -> String {
    format!("{rate}×")
}

/// Down-chevron marking a split button's dropdown half. Brightens while its menu
/// is open so the button shows the menu's state, not just its own.
fn paint_dropdown_arrow(painter: &egui::Painter, rect: egui::Rect, open: bool) {
    let colour = if open { egui::Color32::WHITE } else { egui::Color32::from_gray(170) };
    let c = rect.center();
    let (w, h) = (3.5, 2.5);
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(c.x - w, c.y - h),
            egui::pos2(c.x + w, c.y - h),
            egui::pos2(c.x, c.y + h),
        ],
        colour,
        egui::Stroke::NONE,
    ));
}

/// Magnifier glyph for the loupe toolbar button: a circle plus a handle, dimmed
/// when the loupe is off so the button's state reads at a glance.
fn paint_loupe_icon(painter: &egui::Painter, rect: egui::Rect, enabled: bool) {
    let colour = if enabled { egui::Color32::WHITE } else { egui::Color32::from_gray(140) };
    let stroke = egui::Stroke::new(1.4, colour);
    let c = rect.center() - egui::vec2(1.5, 1.0);
    let r = rect.height().min(rect.width()).min(16.0) * 0.30;
    painter.circle_stroke(c, r, stroke);
    // Handle, running down-right from the rim at 45°.
    let off = r * std::f32::consts::FRAC_1_SQRT_2;
    painter.line_segment([c + egui::vec2(off, off), c + egui::vec2(off + 4.0, off + 4.0)], stroke);
}

/// Small wireframe icon representing a `ViewMode`, centered within `rect`.
/// Shared by the toolbar button's closed face and each dropdown row, so the
/// two stay visually identical and a future mode only needs one new arm.
fn paint_view_mode_icon(painter: &egui::Painter, rect: egui::Rect, mode: ViewMode) {
    let icon = egui::Rect::from_center_size(
        rect.center(),
        egui::vec2(rect.width().min(22.0), rect.height().min(14.0)),
    );
    let stroke = egui::Stroke::new(1.2, egui::Color32::from_gray(230));
    match mode {
        ViewMode::SideBySide => {
            let gap = 3.0;
            let half_w = (icon.width() - gap) / 2.0;
            let left = egui::Rect::from_min_size(icon.left_top(), egui::vec2(half_w, icon.height()));
            let right = egui::Rect::from_min_size(
                icon.left_top() + egui::vec2(half_w + gap, 0.0),
                egui::vec2(half_w, icon.height()),
            );
            painter.rect_stroke(left, 1.0, stroke, egui::StrokeKind::Inside);
            painter.rect_stroke(right, 1.0, stroke, egui::StrokeKind::Inside);
        }
        ViewMode::Split => {
            painter.rect_stroke(icon, 1.0, stroke, egui::StrokeKind::Inside);
            let x = icon.left() + icon.width() * 0.6;
            painter.line_segment([egui::pos2(x, icon.top()), egui::pos2(x, icon.bottom())], stroke);
        }
    }
}

/// Parse `ss`, `mm:ss`, or `HH:mm:ss` timecodes (seconds may carry a
/// fractional part) back into seconds. Returns `None` for anything else.
fn parse_timecode(text: &str) -> Option<f64> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut fields = Vec::with_capacity(parts.len());
    for part in &parts {
        fields.push(part.trim().parse::<f64>().ok()?);
    }
    let seconds = match fields.as_slice() {
        [s] => *s,
        [m, s] => m * 60.0 + s,
        [h, m, s] => h * 3600.0 + m * 60.0 + s,
        _ => return None,
    };
    seconds.is_finite().then_some(seconds.max(0.0))
}

/// Runtime window/Dock icon. macOS draws it exactly as given — no mask, no inset —
/// so it gets a copy with Apple's rounded-square grid baked in (generated by
/// `assets/make-macos-icon.swift`); the full-bleed master read as oversized and
/// square-cornered beside every other Dock icon. Windows keeps the master.
#[cfg(target_os = "macos")]
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon-macos-1024.png");
#[cfg(not(target_os = "macos"))]
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon-1024.png");

/// The macOS menu bar. macOS expects an app to have one, and "where is full screen?"
/// is a question users take to the menu before the toolbar. Windows gets the toolbar
/// button and Ctrl+F only — a menu strip there would be a new surface over the video
/// for the sake of a single command.
#[cfg(target_os = "macos")]
mod macos_menu {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use eframe::egui;
    use muda::accelerator::{Accelerator, Code, Modifiers};
    use muda::{AboutMetadata, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};

    /// Held by the app for the whole run: dropping the [`Menu`] would take the menu
    /// bar down with it, and the item is kept so its wording can follow the window.
    pub struct AppMenu {
        _menu: Menu,
        fullscreen: MenuItem,
    }

    impl AppMenu {
        /// Word the item for what it will *do* next, the way every other macOS app
        /// does. Driven from the window's real state, so entering full screen by any
        /// other route (the green button, ⌃⌘F) still leaves the menu telling the truth.
        pub fn set_fullscreen(&self, fullscreen: bool) {
            self.fullscreen
                .set_text(if fullscreen { "Exit Full Screen" } else { "Enter Full Screen" });
        }
    }

    /// Build and install the menu bar, routing its one actionable item into
    /// `requested`. Returns `None` if AppKit refuses any part of it — a missing menu
    /// is a degraded app, not a dead one, since the toolbar button does the same job.
    ///
    /// The standard application menu is rebuilt here because installing our own menu
    /// bar *replaces* whatever was there: without these items ⌘Q, Hide and About
    /// would simply vanish.
    pub fn install(ctx: &egui::Context, requested: Arc<AtomicBool>) -> Option<AppMenu> {
        // ⌘F rather than macOS's own ⌃⌘F: Vicomp is a viewing tool with no "find",
        // so the shorter chord is free and is what the app's users reach for.
        let accel = Accelerator::new(Modifiers::META, Code::KeyF);
        let fullscreen = MenuItem::new("Enter Full Screen", true, Some(accel));
        let about = AboutMetadata {
            name: Some("Vicomp".into()),
            version: Some(env!("CARGO_PKG_VERSION").into()),
            // Otherwise macOS adds the bundle's build number, a mere timestamp, after it.
            short_version: Some(String::new()),
            copyright: Some("© 2026 Guillaume Couturier\nFree software under the GNU GPL, version 3 or later".into()),
            // MediaInfo's license asks for its sentence, word for word.
            credits: Some(
                "Side-by-side video comparison\n\
                 https://github.com/DonGuig/Vicomp\n\n\
                 Plays video with FFmpeg.\n\
                 This product uses MediaInfo library, Copyright (c) 2002-2025 MediaArea.net SARL.\n\n\
                 License texts: Contents/Resources/licenses in the app"
                    .into(),
            ),
            ..Default::default()
        };
        let app_menu = Submenu::with_items(
            "Vicomp",
            true,
            &[
                &PredefinedMenuItem::about(Some("About Vicomp"), Some(about)) as &dyn IsMenuItem,
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::services(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::hide(None),
                &PredefinedMenuItem::hide_others(None),
                &PredefinedMenuItem::show_all(None),
                &PredefinedMenuItem::separator(),
                &PredefinedMenuItem::quit(None),
            ],
        )
        .ok()?;
        let view_menu = Submenu::with_items("View", true, &[&fullscreen as &dyn IsMenuItem]).ok()?;
        let menu = Menu::with_items(&[&app_menu as &dyn IsMenuItem, &view_menu]).ok()?;
        menu.init_for_nsapp();

        // A menu click travels AppKit's own path and never reaches the window, so
        // nothing would otherwise wake the UI: the flag would sit set until some
        // unrelated event happened to drive a frame. Hence the explicit repaint.
        let id = fullscreen.id().clone();
        let ctx = ctx.clone();
        muda::MenuEvent::set_event_handler(Some(move |event: muda::MenuEvent| {
            if event.id == id {
                requested.store(true, Ordering::Relaxed);
                ctx.request_repaint();
            }
        }));
        Some(AppMenu { _menu: menu, fullscreen })
    }
}

fn main() -> eframe::Result {
    let wgpu_options = eframe::WgpuConfiguration {
        wgpu_setup: eframe::egui_wgpu::WgpuSetup::CreateNew(eframe::egui_wgpu::WgpuSetupCreateNew {
            // 10/12-bit sources need R16Unorm textures, which need this feature —
            // request it only when the adapter actually supports it, so
            // `request_device` never fails on hardware that doesn't (`App::new`
            // reads back what was actually granted and clamps format selection to
            // 8-bit if it wasn't).
            device_descriptor: std::sync::Arc::new(|adapter| {
                let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
                    eframe::wgpu::Limits::downlevel_webgl2_defaults()
                } else {
                    eframe::wgpu::Limits::default()
                };
                let required_features = if adapter
                    .features()
                    .contains(eframe::wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
                {
                    eframe::wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
                } else {
                    eframe::wgpu::Features::empty()
                };
                eframe::wgpu::DeviceDescriptor {
                    label: Some("vicomp wgpu device"),
                    required_features,
                    required_limits: eframe::wgpu::Limits { max_texture_dimension_2d: 8192, ..base_limits },
                    ..Default::default()
                }
            }),
            ..eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle()
        }),
        ..Default::default()
    };
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options,
        viewport: egui::ViewportBuilder::default()
            .with_title(concat!("Vicomp ", env!("CARGO_PKG_VERSION")))
            .with_inner_size([1400.0, 720.0])
            .with_icon(eframe::icon_data::from_png_bytes(APP_ICON_PNG).expect("bundled icon PNG is valid")),
        ..Default::default()
    };
    eframe::run_native("Vicomp", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

/// Paint a line-style loudspeaker icon (cone + three sound waves) inside `rect`,
/// centered and aspect-preserved. When `slashed`, a diagonal bar is drawn across it
/// (the "sound off" variant). `color` carries state: bright for on/off, greyed when
/// the source has no audio track. Hand-drawn rather than a font glyph so it matches
/// the app's other custom overlay controls at any size.
fn paint_sound_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32, slashed: bool) {
    // Map a unit [0,1]² design box onto the largest centered square that fits.
    let size = rect.width().min(rect.height());
    let origin = rect.center() - egui::vec2(size / 2.0, size / 2.0);
    let p = |x: f32, y: f32| origin + egui::vec2(x * size, y * size);
    let sw = (size * 0.0675).max(1.0);
    let stroke = egui::Stroke::new(sw, color);

    // Speaker: rectangular back + triangular cone, as a closed outline.
    let cone = vec![
        p(0.06, 0.40),
        p(0.24, 0.40),
        p(0.44, 0.19),
        p(0.44, 0.81),
        p(0.24, 0.60),
        p(0.06, 0.60),
    ];
    painter.add(egui::Shape::closed_line(cone, stroke));

    // Three concentric waves opening to the right of the cone mouth.
    let center = p(0.44, 0.50);
    for &r in &[0.15f32, 0.25, 0.35] {
        let radius = r * size;
        let pts: Vec<egui::Pos2> = (0..=16)
            .map(|i| {
                // Sweep ~±52° about the +x axis (y is down, but the arc is symmetric).
                let t = -0.92 + (i as f32 / 16.0) * 1.84;
                center + egui::vec2(t.cos() * radius, t.sin() * radius)
            })
            .collect();
        painter.add(egui::Shape::line(pts, stroke));
    }

    if slashed {
        painter.add(egui::Shape::line_segment(
            [p(0.85, 0.11), p(0.15, 0.89)],
            egui::Stroke::new(sw * 1.15, color),
        ));
    }
}

/// One loaded video: its decode worker, the frame currently on screen, and its
/// alignment offset on the master timeline (see `PlaybackClock::source_pts`).
struct Source {
    /// Runs the actual `Decoder` on its own thread, so a heavy decode/reseek never
    /// blocks the UI thread — see `FrameWorker`'s doc comment.
    worker: FrameWorker,
    /// Rich metadata from the prober (MediaInfo), for the info overlay *and* for the
    /// geometry/fps/duration the UI thread needs — `decoder.info()` now lives on the
    /// worker thread and isn't reachable from here, so this is authoritative instead.
    info: VideoInfo,
    /// Display name for the hover overlay (the opened file's name).
    name: String,
    /// The file this slot was opened from — the audio engine opens its own ffmpeg
    /// on it when this source is the audible one.
    path: PathBuf,
    current: Option<Arc<Frame>>,
    offset: Seconds,
    /// Per-source output volume in decibels, adjusted from the hover panel under
    /// this pane's speaker toggle. `MIN_DB` (the slider's bottom) means −∞ / muted.
    /// Only heard when this source is the audio-active one; kept per-source so
    /// switching which pane you hear preserves each one's level.
    volume_db: f32,
    /// Value shown in the offset drag control. Applied to `offset` only when the
    /// drag ends — retargeting the decoder at every intermediate value would
    /// force a re-seek per mouse move and make playback stagger.
    offset_edit: Seconds,
    /// Frame index most recently sent to the worker, so `update_frames` doesn't
    /// resend the same request every repaint while parked on one frame (paused, or
    /// between this source's own frame boundaries).
    last_sent_index: Option<i64>,
    /// Why there is no picture, while decoding is failing.
    error: Option<String>,
    /// Whether the timeline is currently outside this source's own span.
    out_of_bounds: bool,
    drops: DropMeter,
    /// This source's dropped-frames notice, refreshed every second while it lasts.
    /// Kept here rather than in `App::toast` because it is shown under its own video,
    /// and must neither push out a failure nor the other source's notice.
    drop_notice: Option<Toast>,
}

/// A transient message over the video area.
struct Toast {
    msg: String,
    raised: std::time::Instant,
}

impl Toast {
    /// Seconds at full opacity, then seconds spent fading to nothing.
    const HOLD: f32 = 4.0;
    const FADE: f32 = 0.8;

    fn new(msg: impl Into<String>) -> Self {
        Self { msg: msg.into(), raised: std::time::Instant::now() }
    }

    fn expired(&self) -> bool {
        self.raised.elapsed().as_secs_f32() >= Self::HOLD + Self::FADE
    }

    /// Paint as a pill, holding steady before fading out. `place` gets the pill's size
    /// and returns its top-left corner. Only painted, never interactive, so it can't
    /// swallow a click meant for whatever is underneath it.
    fn paint(&self, painter: &egui::Painter, max_width: f32, place: impl FnOnce(egui::Vec2) -> egui::Pos2) {
        if self.expired() {
            return;
        }
        let age = self.raised.elapsed().as_secs_f32();
        let alpha = ((Self::HOLD + Self::FADE - age) / Self::FADE).clamp(0.0, 1.0);
        // Nothing else necessarily drives a repaint while paused, so the toast has
        // to ask for its own: one frame at the end of the hold, then continuously
        // through the fade. Without this it would sit there until the next mouse
        // move, which reads as the app being stuck.
        if age < Self::HOLD {
            painter.ctx().request_repaint_after(std::time::Duration::from_secs_f32(Self::HOLD - age));
        } else {
            painter.ctx().request_repaint();
        }
        let scale = |a: f32| (a * alpha) as u8;
        let padding = egui::vec2(12.0, 7.0);
        let text = egui::Color32::from_rgba_unmultiplied(255, 220, 210, scale(255.0));
        // Failures can quote a whole file path; wrap rather than run off the side.
        let galley = painter.layout(
            self.msg.clone(),
            egui::TextStyle::Body.resolve(&painter.ctx().global_style()),
            text,
            (max_width - 2.0 * padding.x).max(40.0),
        );
        let size = galley.size() + 2.0 * padding;
        let pill = egui::Rect::from_min_size(place(size), size);
        painter.rect(
            pill,
            6.0,
            egui::Color32::from_rgba_unmultiplied(48, 20, 16, scale(235.0)),
            egui::Stroke::new(1.0, WARNING.gamma_multiply(alpha)),
            egui::StrokeKind::Inside,
        );
        painter.galley(pill.min + padding, galley, text);
    }
}

/// Where the top of a notice of height `height` goes for a video whose picture ends at
/// `picture_bottom` in a pane ending at `pane_bottom`: just beneath the picture or, when
/// the picture leaves no room there, inside it.
fn notice_top(picture_bottom: f32, pane_bottom: f32, height: f32) -> f32 {
    const GAP: f32 = 8.0;
    /// Clears the info bar at its tallest, whether or not it is up, so that the notice
    /// doesn't jump when the mouse enters the picture.
    const INFO_BAR: f32 = 44.0;
    if pane_bottom - picture_bottom >= height + 2.0 * GAP {
        picture_bottom + GAP
    } else {
        picture_bottom - INFO_BAR - GAP - height
    }
}

struct App {
    /// Cloned at startup so `set_source` can hand each decode worker a `wake`
    /// closure that requests a repaint — `egui::Context` is a cheap `Arc`-backed
    /// clone, safe to send into a worker thread.
    egui_ctx: egui::Context,
    clock: PlaybackClock,
    /// Index = compositor slot: 0 = A (left), 1 = B (right).
    sources: [Option<Source>; 2],
    /// Subtracted from the clock's position before adding a source's own offset,
    /// so the earliest-starting source (the one with the largest offset) is pinned
    /// to timeline position 0. Keeps a positive offset from cropping that source's
    /// lead-in instead of stretching the timeline. See `recompute_duration`.
    master_shift: Seconds,
    /// The ffmpeg binary Vicomp decodes through (video and audio), resolved once at
    /// startup: the copy bundled with the app, else `PATH`. `None` only in a dev
    /// checkout with neither, where opening a file just toasts the reason.
    ffmpeg: Option<FfmpegTools>,
    /// Metadata prober (MediaInfo), resolved once at startup.
    prober: Option<Box<dyn Prober>>,
    /// Whether the wgpu device actually granted `TEXTURE_FORMAT_16BIT_NORM` (`main`
    /// only requests it when the adapter supports it, so this can be `false` on
    /// unusual hardware). Clamps `PipeFormat::from_video_info` to 8-bit when unset,
    /// since an `R16Unorm` texture can't be created without the feature.
    supports_16bit: bool,
    /// Transient failure message floated over the video area, with the instant it
    /// was raised so it can time itself out. Only problems land here — anything
    /// persistent (source metadata) has its own permanent surface.
    toast: Option<Toast>,
    /// Text buffer for the editable timecode box. Synced from the clock every
    /// frame except while the box has keyboard focus, so typing isn't clobbered.
    time_edit: String,
    /// Toggle for the expanded detail row under the hover info bar — shared
    /// across all slots, so expanding one video's bar expands every other
    /// loaded video's bar too (they're being compared, after all).
    info_expanded: bool,
    /// Per-slot toggle for the floating offset-settings popup opened by the
    /// gear button in the video pane's top-right corner.
    settings_open: [bool; 2],
    /// Per-slot display unit for that popup's offset control.
    offset_unit: [OffsetUnit; 2],
    /// Layout mode for the video area: side-by-side panes or an overlaid,
    /// divider-revealed split. See `ViewMode`.
    view_mode: ViewMode,
    /// Divider position in `0.0..=1.0` across the video canvas width, used
    /// only in `ViewMode::Split`.
    split: f32,
    /// Whether the toolbar's view-mode dropdown is open.
    view_mode_menu_open: bool,
    /// Cursor-following magnifier over the video. Placement is derived per frame
    /// from the pointer, so only the settings live here.
    loupe: Loupe,
    /// Whether the toolbar's loupe-magnification dropdown is open.
    loupe_menu_open: bool,
    /// When the pointer last moved. In full screen the toolbar rides on this: it
    /// shows itself on movement and hides again once this goes stale, so a still
    /// mouse means nothing but picture.
    pointer_stirred_at: std::time::Instant,
    /// Last pointer position seen, purely to notice that it changed.
    last_pointer: Option<egui::Pos2>,
    /// Where the full-screen toolbar overlay was drawn last frame, so hovering it
    /// keeps it up — reaching for a button must not make the button leave.
    /// `Rect::NOTHING` whenever the overlay isn't on screen.
    toolbar_overlay_rect: egui::Rect,
    /// Where the window was on the last pass, to notice it being moved or resized.
    last_window_rect: Option<egui::Rect>,
    /// Set by the macOS menu item's handler, on AppKit's thread, and consumed on the
    /// next frame. An `AtomicBool` rather than a channel because there is exactly one
    /// actionable item in the menu, and "it was picked" is all it has to say.
    #[cfg(target_os = "macos")]
    fullscreen_requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The macOS menu bar, kept alive for the run. `None` if AppKit refused it.
    #[cfg(target_os = "macos")]
    menu: Option<macos_menu::AppMenu>,
    /// Last full-screen state pushed into the menu item's wording, so it is only
    /// rewritten when it actually changes rather than every frame.
    #[cfg(target_os = "macos")]
    menu_fullscreen: bool,
    /// Audio output, slaved to the clock. `None` if no output device was available
    /// at startup — the app then just runs silently.
    audio: Option<AudioEngine>,
    /// Which slot's audio is routed to output, or `None` for all-muted. Exactly one
    /// pane is audible at a time (audio solo); clicking the active pane's speaker
    /// mutes everything.
    audio_active_slot: Option<usize>,
    /// Per-slot latch keeping a pane's volume panel open while its slider is being
    /// dragged, even if the pointer strays off the panel mid-drag.
    vol_active: [bool; 2],
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Dark only, whatever the system uses: the overlays are drawn for it, and bright
        // chrome around a picture skews how its tones are judged. egui's theme stops at
        // the window's contents, so the title bar (and on macOS the rest of the app's
        // windows) has to be told separately.
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));

        // Reuse eframe's wgpu device to build the compositor's GPU resources, and
        // stash them where the paint callbacks can reach them.
        let render_state = cc
            .wgpu_render_state
            .as_ref()
            .expect("Vicomp requires the wgpu backend");
        let resources = CompositorResources::new(&render_state.device, render_state.target_format);
        // `main`'s device_descriptor only requests TEXTURE_FORMAT_16BIT_NORM when the
        // adapter supports it, so read back what was actually granted rather than
        // assuming the request succeeded.
        let supports_16bit = render_state
            .device
            .features()
            .contains(eframe::wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        render_state
            .renderer
            .write()
            .callback_resources
            .insert(resources);

        let ffmpeg = FfmpegTools::locate();
        let prober = default_prober();
        #[cfg(target_os = "macos")]
        let fullscreen_requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[cfg(target_os = "macos")]
        let menu = macos_menu::install(&cc.egui_ctx, fullscreen_requested.clone());

        Self {
            egui_ctx: cc.egui_ctx.clone(),
            clock: PlaybackClock::new(0.0),
            sources: [None, None],
            master_shift: 0.0,
            // A release always finds its bundled copy; say so up front in a dev
            // checkout that has none, rather than only on the first failed open.
            toast: ffmpeg.is_none().then(|| Toast::new(NO_FFMPEG)),
            ffmpeg,
            prober,
            supports_16bit,
            time_edit: String::new(),
            info_expanded: false,
            settings_open: [false, false],
            offset_unit: [OffsetUnit::Seconds, OffsetUnit::Seconds],
            view_mode: ViewMode::default(),
            split: 0.5,
            view_mode_menu_open: false,
            loupe: Loupe::default(),
            loupe_menu_open: false,
            pointer_stirred_at: std::time::Instant::now(),
            last_pointer: None,
            toolbar_overlay_rect: egui::Rect::NOTHING,
            last_window_rect: None,
            #[cfg(target_os = "macos")]
            fullscreen_requested,
            #[cfg(target_os = "macos")]
            menu,
            #[cfg(target_os = "macos")]
            menu_fullscreen: false,
            audio: AudioEngine::new(),
            audio_active_slot: None,
            vol_active: [false, false],
        }
    }

    fn open_file(&mut self, slot: usize) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Video", &["mp4", "mov", "mkv", "m4v", "avi", "webm", "mxf"])
            .pick_file()
        else {
            return;
        };
        self.load_path(slot, path);
    }

    /// Shared by the file dialog and drag-and-drop: decode-open `path` and
    /// install it into `slot`, replacing whatever was there before.
    fn load_path(&mut self, slot: usize, path: std::path::PathBuf) {
        let Some(tools) = self.ffmpeg.clone() else {
            self.toast(NO_FFMPEG);
            return;
        };
        // Probe first (MediaInfo) so its bit-depth/chroma-subsampling can choose the
        // raw pipe format, and its colour range/matrix the YUV→RGB math, before ffmpeg
        // is even spawned. The byte layout that comes back over the pipe is fixed
        // entirely by the `-pix_fmt` *we* request, so a wrong/missing probe only costs
        // precision (falls back to 8-bit 4:2:0 limited BT.709), never a decode mismatch.
        let probed = self.prober.as_ref().and_then(|p| p.probe(&path).ok());
        let mut pipe =
            probed.as_ref().map(vicomp_decode::PipeFormat::from_video_info).unwrap_or_default();
        if !self.supports_16bit {
            pipe.format.bits = 8;
        }
        match FfmpegCliDecoder::open(tools, &path, pipe) {
            Ok(dec) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("?")
                    .to_string();
                // Metadata comes from the prober (MediaInfo); fall back to the
                // decoder's own decode-geometry info when no prober is available or
                // the probe fails, so the info bar always has valid numbers.
                let info = probed
                    .map(|mut info| {
                        // Keep decode-truth geometry authoritative if MediaInfo left
                        // any decode-critical field unknown (e.g. VFR with no fps).
                        let d = dec.info();
                        if info.width == 0 || info.height == 0 {
                            info.width = d.width;
                            info.height = d.height;
                        }
                        if info.fps <= 0.0 {
                            info.fps = d.fps;
                        }
                        if info.duration <= 0.0 {
                            info.duration = d.duration;
                        }
                        info
                    })
                    .unwrap_or_else(|| dec.info().clone());
                self.set_source(slot, Box::new(dec), info, name, path);
            }
            Err(e) => self.toast(format!("Open {} failed: {e}", SLOT_NAMES[slot])),
        }
    }

    /// Install a decoder into `slot`. Keeps the clock position, so loading B
    /// doesn't restart A. Starts playback, so opening a video immediately plays it.
    /// Replacing an already-loaded slot drops (and joins) the old `FrameWorker`
    /// first, so its ffmpeg subprocess is cleanly killed before the new one spawns.
    fn set_source(&mut self, slot: usize, decoder: Box<dyn Decoder>, info: VideoInfo, name: String, path: PathBuf) {
        let ctx = self.egui_ctx.clone();
        let worker = FrameWorker::spawn(decoder, move || ctx.request_repaint());
        self.sources[slot] = Some(Source {
            worker,
            info,
            name,
            path,
            current: None,
            offset: 0.0,
            volume_db: 0.0,
            offset_edit: 0.0,
            last_sent_index: None,
            error: None,
            out_of_bounds: false,
            drops: DropMeter::default(),
            drop_notice: None,
        });
        self.recompute_duration();
        self.clock.play();
    }

    /// Float a failure message over the video area. Always replaces whatever was
    /// showing: with no log anywhere to scroll back through, the newest failure is
    /// the only one worth the space.
    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(Toast::new(msg));
    }

    /// Paint the pending toast, if any, above the bottom edge of the main window, on
    /// its own foreground layer so it covers everything else.
    fn show_toast(&mut self, ctx: &egui::Context) {
        self.toast.take_if(|t| t.expired());
        if let Some(toast) = &self.toast {
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("toast")));
            toast.paint(&painter, screen.width().min(584.0), |size| {
                egui::pos2(screen.center().x - size.x / 2.0, screen.bottom() - 20.0 - size.y)
            });
        }
    }

    /// Timeline spans to the latest source end, and position 0 is pinned to
    /// whichever source starts earliest (the one with the largest offset) — so a
    /// positive offset stretches the timeline exactly like a negative one, instead
    /// of cropping that source's lead-in.
    fn recompute_duration(&mut self) {
        self.master_shift = self
            .sources
            .iter()
            .flatten()
            .map(|s| s.offset)
            .fold(0.0_f64, f64::max);
        let end = self
            .sources
            .iter()
            .flatten()
            .map(|s| s.info.duration - s.offset)
            .fold(0.0_f64, f64::max)
            + self.master_shift;
        self.clock.set_duration(end);
    }

    /// Frame-step reference: the highest fps among loaded sources, so a step
    /// never overshoots the shortest frame duration of any of them.
    fn reference_fps(&self) -> f64 {
        let max_fps = self
            .sources
            .iter()
            .flatten()
            .map(|s| s.info.fps)
            .fold(0.0_f64, f64::max);
        if max_fps > 0.0 {
            max_fps
        } else {
            25.0
        }
    }

    /// For every source: send its decode worker the frame index for the current
    /// master time plus that source's offset (skipping the send if it's the same
    /// index already sent), then pick up whatever frame the worker has most recently
    /// finished decoding. Never blocks — decode happens on each source's own
    /// `FrameWorker` thread, so a slow reseek or a heavy 4K frame can't stall the UI.
    fn update_frames(&mut self) {
        let master = self.clock.now() - self.master_shift;
        // Raised after the loop rather than inside it: `self.toast()` takes
        // `&mut self`, which the `iter_mut()` borrow below rules out.
        let mut decode_err = None;
        // Windows holds up redraws while a window is dragged: passes went from 9 ms apart
        // to 50 ms when measured, whatever the present mode. Those frames really are
        // lost, but that says nothing about the video, so they aren't reported.
        let window_rect = self.egui_ctx.input(|i| i.viewport().outer_rect);
        let window_moved = std::mem::replace(&mut self.last_window_rect, window_rect) != window_rect;
        let (playing, rate, now) = (self.clock.is_playing(), self.clock.rate(), std::time::Instant::now());
        for (slot, src) in self.sources.iter_mut().enumerate() {
            let Some(src) = src else { continue };
            let target = master + src.offset;
            src.out_of_bounds = target < 0.0 || target > src.info.duration;
            // Read every pass so that drops nobody should count don't pile up.
            let undisplayed = src.worker.take_dropped();
            if src.out_of_bounds || !playing || window_moved {
                src.drops.reset();
            } else if let Some(n) = src.drops.observe(now, target, rate, src.info.fps, undisplayed) {
                let frames = if n == 1 { "frame" } else { "frames" };
                src.drop_notice = Some(Toast::new(format!("{n} {frames} dropped in the last second")));
            }
            if target > src.info.duration {
                // Past this source's own end (it's shorter than others) — show
                // black instead of freezing on the last frame.
                src.current = None;
                continue;
            }
            if target < 0.0 {
                // Before this source's own start (delayed by a negative offset) —
                // show black, but still pre-warm the decoder at frame 0 (once; the
                // `last_sent_index` guard below prevents resending every repaint)
                // so its ffmpeg process is already spawned and seeked by the time
                // playback actually reaches this source's start. Without this, the
                // first-ever request lands exactly when the timeline crosses in,
                // which is a cold spawn+seek — the same catch-up stutter as a
                // mid-playback rewind, just triggered by starting instead of seeking.
                if src.last_sent_index != Some(0) {
                    src.worker.request(0.0);
                    src.last_sent_index = Some(0);
                }
                if let Some(e) = src.worker.take_error() {
                    decode_err = Some(format!("{}: {e}", SLOT_NAMES[slot]));
                    src.error = Some(e);
                }
                src.current = None;
                continue;
            }
            let idx = frame_index_at(target, src.info.fps);
            if src.last_sent_index != Some(idx) {
                src.worker.request(target);
                src.last_sent_index = Some(idx);
            }
            // Pull the worker's latest frame every pass regardless of whether a
            // request was just sent — a frame decoded between passes (its `wake`
            // triggered this repaint) needs to be picked up even when this pass
            // didn't itself send a new request. If this source was just pre-warmed
            // above, its frame 0 is very likely already sitting here, ready — no
            // decode latency at all right at the crossing point.
            if let Some(frame) = src.worker.take_frame() {
                src.current = Some(frame);
                src.error = None;
            }
            // After the frame: the worker withdraws its frame when it fails, so an
            // error here means the one on screen is stale, not merely late.
            if let Some(e) = src.worker.take_error() {
                decode_err = Some(format!("{}: {e}", SLOT_NAMES[slot]));
                src.current = None;
                src.error = Some(e);
            }
        }
        if let Some(msg) = decode_err {
            self.toast(msg);
        }
    }

    /// Drive the audio engine to match the clock and the current audio selection.
    /// Called once per frame after `update_frames`. Audio slaves to the same
    /// per-source position the video uses (`clock.now() - master_shift + offset`)
    /// and plays only at 1× while playing; the engine handles the actual streaming
    /// and re-locking on its own thread.
    fn sync_audio(&mut self) {
        if self.audio.is_none() {
            return;
        }
        // Resolve the audible source into owned parameters first, so the borrows of
        // `self.sources`/`self.clock`/`self.ffmpeg` end before we take `&mut self.audio`.
        let ffmpeg_path = self.ffmpeg.as_ref().map(|f| f.ffmpeg.clone());
        let playing_1x = self.clock.is_playing() && (self.clock.rate() - 1.0).abs() < 1e-9;
        let master = self.clock.now() - self.master_shift;
        let mut active = None;
        let mut expected = 0.0;
        let mut gain = 0.0;
        // Muted unless the active source is loaded, has audio, and the master time
        // falls within that source's own timeline. Outside its bounds the picture is
        // "video out of bounds" (black), so the audio must be silent too — clamping
        // to the start/end here instead would make the engine re-seek to that fixed
        // point every frame, replaying the same few milliseconds in a loop.
        let mut in_bounds = false;
        if let (Some(slot), Some(ffmpeg)) = (self.audio_active_slot, ffmpeg_path) {
            if let Some(src) = self.sources[slot].as_ref() {
                if src.info.has_audio {
                    let target = master + src.offset;
                    // A 0/unknown duration means "no known end", so only floor at 0.
                    let past_end = src.info.duration > 0.0 && target > src.info.duration;
                    in_bounds = target >= 0.0 && !past_end;
                    expected = target.max(0.0);
                    gain = db_to_gain(src.volume_db);
                    active = Some(ActiveSource { slot, media: src.path.clone(), ffmpeg });
                }
            }
        }
        // Out of bounds keeps the source selected (no ffmpeg teardown thrash) but
        // silent and position-frozen; it re-locks when the timeline crosses back in.
        self.audio.as_mut().unwrap().update(active, expected, playing_1x && in_bounds, gain);
    }
    /// The toolbar: view-mode button, two centered rows (transport, seek/timecode),
    /// and the loupe/full-screen cluster on the right. Drawn into whatever
    /// `ui` it is handed — a top panel in a window, a floating overlay in full
    /// screen — so the two placements can never drift apart.
    fn show_toolbar(&mut self, ui: &mut egui::Ui) {
        // Both toolbar rows (transport controls, seek/timecode) are scaled up
        // 25% from egui's defaults, purely via this panel's local style — the
        // rest of the app (video overlays, popups) is untouched. Row
        // height and font sizes drive layout below, so scaling them here is
        // enough to grow both rows and everything sized off them together.
        const TOOLBAR_SCALE: f32 = 1.1;
        // The transport and seek rows are centered on *this* rect, i.e. the
        // window, rather than on the space left over beside the view-mode and
        // loupe buttons — otherwise every control added to the left edge shoves
        // them further right. Captured before the nested layouts, where
        // `max_rect` would only report the inner column's width.
        let toolbar_rect = ui.max_rect();
        let style = ui.style_mut();
        for font_id in style.text_styles.values_mut() {
            font_id.size *= TOOLBAR_SCALE;
        }
        style.spacing.interact_size *= TOOLBAR_SCALE;
        style.spacing.button_padding *= TOOLBAR_SCALE;
        style.spacing.item_spacing *= TOOLBAR_SCALE;

        let view_btn_width = 40.0 * TOOLBAR_SCALE;
        let row_h = ui.spacing().interact_size.y;
        let total_h = row_h * 2.0 + ui.spacing().item_spacing.y;

        ui.horizontal(|ui| {
            // View-mode button: left column, spanning the full height of the
            // two rows to its right (both the transport row and the seek row).
            let mode_label = VIEW_MODES
                .iter()
                .find(|(mode, _)| *mode == self.view_mode)
                .map(|(_, label)| *label)
                .unwrap_or_default();
            let btn_resp = ui
                .add_sized(
                    [view_btn_width, total_h],
                    egui::Button::new("")
                        .fill(egui::Color32::from_black_alpha(130))
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(4.0),
                )
                // Reports the mode currently in effect, not just what the button
                // does — the hand-painted icon is the only other clue, and the
                // two modes' glyphs are easy to confuse at toolbar size.
                .on_hover_text(format!("View mode: {mode_label}"));
            paint_view_mode_icon(ui.painter(), btn_resp.rect, self.view_mode);
            if btn_resp.hovered() {
                ui.painter().rect_stroke(
                    btn_resp.rect,
                    4.0,
                    egui::Stroke::new(1.0, egui::Color32::WHITE),
                    egui::StrokeKind::Inside,
                );
            }
            if btn_resp.clicked() {
                self.view_mode_menu_open ^= true;
            }
            if self.view_mode_menu_open {
                // A real `Area` (not a hand-painted overlay like the gear
                // popup) is required here: the gear popup lives inside the
                // last-drawn `CentralPanel`, so it's naturally on top, but
                // this menu is anchored from the *first*-drawn top panel —
                // without a dedicated foreground layer, the central panel's
                // video content would paint over it.
                let area_resp = egui::Area::new(egui::Id::new("view_mode_menu"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(btn_resp.rect.left_bottom() + egui::vec2(0.0, 4.0))
                    .show(ui.ctx(), |ui| {
                        let menu_row_h = 24.0;
                        let menu_size = egui::vec2(140.0, menu_row_h * VIEW_MODES.len() as f32);
                        let (menu_rect, _) = ui.allocate_exact_size(menu_size, egui::Sense::hover());
                        ui.painter()
                            .rect_filled(menu_rect, 4.0, egui::Color32::from_black_alpha(230));
                        ui.painter().rect_stroke(
                            menu_rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::from_gray(90)),
                            egui::StrokeKind::Inside,
                        );
                        for (i, (mode, label)) in VIEW_MODES.iter().enumerate() {
                            let row_rect = egui::Rect::from_min_size(
                                menu_rect.left_top() + egui::vec2(0.0, i as f32 * menu_row_h),
                                egui::vec2(menu_rect.width(), menu_row_h),
                            );
                            let resp =
                                ui.interact(row_rect, ui.id().with(("view_mode_row", i)), egui::Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(row_rect, 0.0, egui::Color32::from_gray(55));
                            }
                            let icon_rect = egui::Rect::from_min_size(
                                row_rect.left_top() + egui::vec2(8.0, (menu_row_h - 14.0) / 2.0),
                                egui::vec2(26.0, 14.0),
                            );
                            paint_view_mode_icon(ui.painter(), icon_rect, *mode);
                            ui.painter().text(
                                row_rect.left_center() + egui::vec2(42.0, 0.0),
                                egui::Align2::LEFT_CENTER,
                                *label,
                                egui::TextStyle::Body.resolve(ui.style()),
                                egui::Color32::from_gray(230),
                            );
                            if resp.clicked() {
                                self.view_mode = *mode;
                                self.view_mode_menu_open = false;
                            }
                        }
                    });
                // Unlike the gear button's settings popup (which only ever
                // closes via its own toggle), this dropdown also folds back
                // in on a click anywhere else — the button and the menu
                // itself are exempted so opening/selecting don't immediately
                // re-close it on the same click.
                let clicked_outside = ui.input(|i| i.pointer.any_click())
                    && ui.input(|i| i.pointer.interact_pos()).is_some_and(|pos| {
                        !btn_resp.rect.contains(pos) && !area_resp.response.rect.contains(pos)
                    });
                if clicked_outside {
                    self.view_mode_menu_open = false;
                }
            }

            // Loupe toggle + magnification dropdown, mirroring the view-mode
            // control immediately to its left (same button chrome, same
            // `Area`-on-Foreground reasoning, same click-outside-to-close).
            // A split button: the magnifier toggles the loupe, and a narrow
            // arrow strip beside it opens the magnification menu. Both are
            // ordinary left-clicks — the dropdown needs a visible affordance
            // rather than hiding on a right-click nobody would guess at. One
            // rect is allocated and divided by hand so the two halves sit flush
            // against each other, which `item_spacing` would otherwise prevent.
            const LOUPE_ARROW_W: f32 = 14.0;
            let (loupe_whole, _) = ui.allocate_exact_size(
                egui::vec2(view_btn_width + LOUPE_ARROW_W, total_h),
                egui::Sense::hover(),
            );
            let icon_rect =
                egui::Rect::from_min_size(loupe_whole.min, egui::vec2(view_btn_width, total_h));
            let arrow_rect = egui::Rect::from_min_size(
                loupe_whole.min + egui::vec2(view_btn_width, 0.0),
                egui::vec2(LOUPE_ARROW_W, total_h),
            );
            let loupe_toggle = ui
                .interact(icon_rect, ui.id().with("loupe_toggle"), egui::Sense::click())
                // Names the shortcut, which is otherwise undiscoverable — the
                // toolbar is the only place the loupe advertises itself.
                .on_hover_text("Loupe (Z)");
            let loupe_arrow =
                ui.interact(arrow_rect, ui.id().with("loupe_arrow"), egui::Sense::click());

            ui.painter().rect_filled(loupe_whole, 4.0, egui::Color32::from_black_alpha(130));
            paint_loupe_icon(ui.painter(), icon_rect, self.loupe.enabled);
            // Hairline between the two halves, so the arrow reads as its own
            // target rather than decoration on the toggle.
            ui.painter().line_segment(
                [
                    egui::pos2(arrow_rect.left(), arrow_rect.top() + 4.0),
                    egui::pos2(arrow_rect.left(), arrow_rect.bottom() - 4.0),
                ],
                egui::Stroke::new(1.0, egui::Color32::from_gray(90)),
            );
            paint_dropdown_arrow(ui.painter(), arrow_rect, self.loupe_menu_open);
            // Highlight only the half under the pointer, so it is obvious which
            // of the two actions a click will hit.
            for (r, hovered) in [(icon_rect, loupe_toggle.hovered()), (arrow_rect, loupe_arrow.hovered())] {
                if hovered {
                    ui.painter().rect_stroke(
                        r,
                        4.0,
                        egui::Stroke::new(1.0, egui::Color32::WHITE),
                        egui::StrokeKind::Inside,
                    );
                }
            }
            if loupe_toggle.clicked() {
                self.loupe.enabled ^= true;
                self.loupe_menu_open = false;
            }
            if loupe_arrow.clicked() {
                self.loupe_menu_open ^= true;
            }
            if self.loupe_menu_open {
                let nearest = self.loupe.nearest_preset();
                let area_resp = egui::Area::new(egui::Id::new("loupe_menu"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(loupe_whole.left_bottom() + egui::vec2(0.0, 4.0))
                    .show(ui.ctx(), |ui| {
                        let menu_row_h = 24.0;
                        let menu_size =
                            egui::vec2(110.0, menu_row_h * Loupe::PRESETS.len() as f32);
                        let (menu_rect, _) = ui.allocate_exact_size(menu_size, egui::Sense::hover());
                        ui.painter()
                            .rect_filled(menu_rect, 4.0, egui::Color32::from_black_alpha(230));
                        ui.painter().rect_stroke(
                            menu_rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::from_gray(90)),
                            egui::StrokeKind::Inside,
                        );
                        for (i, zoom) in Loupe::PRESETS.iter().enumerate() {
                            let row_rect = egui::Rect::from_min_size(
                                menu_rect.left_top() + egui::vec2(0.0, i as f32 * menu_row_h),
                                egui::vec2(menu_rect.width(), menu_row_h),
                            );
                            let resp =
                                ui.interact(row_rect, ui.id().with(("loupe_row", i)), egui::Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(row_rect, 0.0, egui::Color32::from_gray(55));
                            }
                            // Tick the preset the current (possibly wheel-set)
                            // magnification sits nearest, so the menu reflects
                            // free zooming rather than only menu selections.
                            if (*zoom - nearest).abs() < f32::EPSILON {
                                ui.painter().text(
                                    row_rect.left_center() + egui::vec2(10.0, 0.0),
                                    egui::Align2::LEFT_CENTER,
                                    "\u{2713}",
                                    egui::TextStyle::Body.resolve(ui.style()),
                                    egui::Color32::WHITE,
                                );
                            }
                            ui.painter().text(
                                row_rect.left_center() + egui::vec2(30.0, 0.0),
                                egui::Align2::LEFT_CENTER,
                                format!("{zoom:.0}\u{00d7}"),
                                egui::TextStyle::Body.resolve(ui.style()),
                                egui::Color32::from_gray(230),
                            );
                            if resp.clicked() {
                                self.loupe.set_zoom(*zoom);
                                // Choosing a magnification implies wanting to see it.
                                self.loupe.enabled = true;
                                self.loupe_menu_open = false;
                            }
                        }
                    });
                let clicked_outside = ui.input(|i| i.pointer.any_click())
                    && ui.input(|i| i.pointer.interact_pos()).is_some_and(|pos| {
                        !loupe_whole.contains(pos) && !area_resp.response.rect.contains(pos)
                    });
                if clicked_outside {
                    self.loupe_menu_open = false;
                }
            }

            ui.vertical(|ui| {
                // Same manual-centering technique as the seek row below: a nested
                // `ui.horizontal` always starts flush against the left edge, so the
                // only way to center it is to precompute its total width up front
                // and prepend a leading `add_space`. That space is measured from
                // `toolbar_rect`'s centre — the window's — so the row stays put as
                // buttons are added to the left edge, rather than being pushed
                // right along with the shrinking leftover column.
                let btn_font = egui::TextStyle::Button.resolve(ui.style());
                let btn_pad = ui.spacing().button_padding.x * 2.0;
                let text_w = |s: &str| {
                    ui.ctx().fonts_mut(|f| {
                        f.layout_no_wrap(s.to_string(), btn_font.clone(), egui::Color32::WHITE).size().x
                    })
                };
                let play_w = text_w("⏸").max(text_w("▶")) + btn_pad;
                let restart_w = text_w("⏮") + btn_pad;
                let back_w = text_w("−1f") + btn_pad;
                let fwd_w = text_w("+1f") + btn_pad;
                let body_font = egui::TextStyle::Body.resolve(ui.style());
                let body_w = |s: &str| {
                    ui.ctx().fonts_mut(|f| {
                        f.layout_no_wrap(s.to_string(), body_font.clone(), egui::Color32::WHITE).size().x
                    })
                };
                // Sized for the widest preset label, so the combo box (and with it
                // this row's centring) doesn't jitter as the speed changes.
                let speed_w = SPEED_PRESETS
                    .iter()
                    .map(|r| body_w(&speed_label(*r)))
                    .fold(0.0, f32::max)
                    + ui.spacing().icon_width
                    + ui.spacing().icon_spacing
                    + btn_pad;
                let label_w = body_w("speed");
                const SEPARATOR_WIDTH: f32 = 6.0 * TOOLBAR_SCALE;
                let spacing = ui.spacing().item_spacing.x;
                let content_width = play_w
                    + restart_w
                    + back_w
                    + fwd_w
                    + SEPARATOR_WIDTH
                    + speed_w
                    + label_w
                    + spacing * 6.0;
                let pad =
                    (toolbar_rect.center().x - content_width / 2.0 - ui.max_rect().left()).max(0.0);

                ui.horizontal(|ui| {
                    ui.add_space(pad);

                    let playing = self.clock.is_playing();
                    if ui.button(if playing { "⏸" } else { "▶" }).clicked() {
                        self.clock.toggle();
                    }
                    if ui.button("⏮").clicked() {
                        self.clock.seek(0.0);
                    }
                    let fps = self.reference_fps();
                    if ui.button("−1f").clicked() {
                        self.clock.step_frames(-1, fps);
                    }
                    if ui.button("+1f").clicked() {
                        self.clock.step_frames(1, fps);
                    }

                    ui.separator();
                    let mut rate = self.clock.rate();
                    egui::ComboBox::new("playback_speed", "speed")
                        .width(speed_w)
                        .selected_text(speed_label(rate))
                        .show_ui(ui, |ui| {
                            for preset in SPEED_PRESETS {
                                ui.selectable_value(&mut rate, preset, speed_label(preset));
                            }
                        });
                    if rate != self.clock.rate() {
                        self.clock.set_rate(rate);
                    }
                });

                let dur = self.clock.duration().max(1e-6);
                let with_hours = dur >= 3600.0;

                // A nested `ui.horizontal` (which is what `Slider` and this whole row
                // use) always starts flush against the left edge of its parent — egui
                // only knows its width *after* laying it out, so wrapping it in
                // `vertical_centered` can't recenter it. Instead, size everything up
                // front and center by hand with a leading `add_space`.
                const SLIDER_WIDTH: f32 = 400.0 * TOOLBAR_SCALE;
                let time_font = egui::TextStyle::Monospace.resolve(ui.style());
                // Widest timecode ever shown ("HH:mm:ss.ms"); a touch of padding for
                // the text edit's own inner margin so digits don't touch the frame.
                let time_box_width = ui.ctx().fonts_mut(|f| {
                    f.layout_no_wrap("00:00:00.000".to_string(), time_font.clone(), egui::Color32::WHITE)
                        .size()
                        .x
                }) + 10.0;
                let spacing = ui.spacing().item_spacing.x;
                let content_width = time_box_width + SLIDER_WIDTH + time_box_width + 2.0 * spacing;
                let pad =
                    (toolbar_rect.center().x - content_width / 2.0 - ui.max_rect().left()).max(0.0);

                let time_edit_id = egui::Id::new("timecode_edit");
                let editing = ui.memory(|m| m.has_focus(time_edit_id));
                if !editing {
                    self.time_edit = format_timecode(self.clock.now(), with_hours);
                }

                let mut pos = self.clock.now();
                let mut seek_to = None;
                let row_height = ui.spacing().interact_size.y;
                ui.horizontal(|ui| {
                    ui.add_space(pad);

                    let edit_resp = ui.add_sized(
                        [time_box_width, row_height],
                        egui::TextEdit::singleline(&mut self.time_edit)
                            .id(time_edit_id)
                            .font(egui::TextStyle::Monospace),
                    );
                    if edit_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if let Some(t) = parse_timecode(&self.time_edit) {
                            seek_to = Some(t.clamp(0.0, dur));
                        }
                    }

                    ui.spacing_mut().slider_width = SLIDER_WIDTH;
                    let resp = ui.add(
                        egui::Slider::new(&mut pos, 0.0..=dur)
                            .show_value(false)
                            .handle_shape(egui::style::HandleShape::Circle)
                            .trailing_fill(true),
                    );
                    if resp.changed() {
                        seek_to = Some(pos);
                    }

                    ui.add_sized(
                        [time_box_width, row_height],
                        egui::Label::new(egui::RichText::new(format_timecode(dur, with_hours)).font(time_font)),
                    );
                });
                if let Some(t) = seek_to {
                    self.clock.seek(t);
                }
            });

            // Full-screen toggle: pinned to the far right of the toolbar, spanning
            // both rows like the view-mode button mirrors it on the left. It acts on
            // the window rather than on playback, so it sits apart from the transport
            // controls; consuming the leftover width in a right-to-left layout keeps
            // it against the panel edge without disturbing the centered transport.
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), total_h),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    // State comes from the viewport, not a field, so the icon is
                    // right no matter how full screen was entered.
                    let fullscreen = ui.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));
                    let chord = if cfg!(target_os = "macos") { "\u{2318}F" } else { "Ctrl+F" };
                    let fullscreen_tip = if fullscreen {
                        format!("Exit full screen ({chord})")
                    } else {
                        format!("Full screen ({chord})")
                    };
                    let fullscreen_btn = ui
                        .add_sized(
                            [view_btn_width, total_h],
                            egui::Button::new("")
                                .fill(egui::Color32::from_black_alpha(130))
                                .stroke(egui::Stroke::NONE)
                                .corner_radius(4.0),
                        )
                        .on_hover_text(fullscreen_tip);
                    paint_fullscreen_icon(ui.painter(), fullscreen_btn.rect, fullscreen);
                    if fullscreen_btn.hovered() {
                        ui.painter().rect_stroke(
                            fullscreen_btn.rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::WHITE),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if fullscreen_btn.clicked() {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
                    }
                },
            );
        });
    }

}

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, frame: &mut eframe::Frame) {
        // Transport shortcuts, gated on nothing having keyboard focus (read before
        // any widget is drawn this frame, so it reflects last frame's end state) so
        // typing in the timecode box or an offset field isn't hijacked.
        if root.memory(|m| m.focused()).is_none() {
            let fps = self.reference_fps();
            root.input(|i| {
                if i.key_pressed(egui::Key::Space) {
                    self.clock.toggle();
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    self.clock.step_frames(-1, fps);
                }
                if i.key_pressed(egui::Key::ArrowRight) {
                    self.clock.step_frames(1, fps);
                }
                if i.key_pressed(egui::Key::Enter) {
                    self.clock.seek(0.0);
                }
                // Z toggles the loupe, matching the toolbar button rather than only
                // switching it on — otherwise the key that summons it could not also
                // put it away, and you would have to reach for the mouse.
                if i.key_pressed(egui::Key::Z) {
                    self.loupe.enabled ^= true;
                    self.loupe_menu_open = false;
                }
                // Escape dismisses the loupe. It is a transient inspection overlay,
                // so the same key that closes a dialog should put it away. Kept
                // alongside Z because Escape is unambiguously "off" — useful when you
                // have lost track of whether the loupe is up.
                if i.key_pressed(egui::Key::Escape) {
                    self.loupe.enabled = false;
                    self.loupe_menu_open = false;
                }
            });
        }

        // Wheel and trackpad pinch drive the magnification while the loupe is up.
        // Only while it is up: otherwise these would silently accumulate, and the
        // loupe would reappear at some magnification the user never chose. Pan is
        // deliberately absent — the disc tracks the cursor, so there is nothing to
        // pan.
        if self.loupe.enabled {
            /// Per wheel notch. egui reports ~50 logical units for one detent.
            const ZOOM_STEP: f32 = 1.2;
            let (scroll, pinch) = root.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            if scroll.abs() > f32::EPSILON {
                self.loupe.zoom_by(ZOOM_STEP.powf(scroll / 50.0));
            }
            if (pinch - 1.0).abs() > f32::EPSILON {
                self.loupe.zoom_by(pinch);
            }
        }

        self.update_frames();
        self.sync_audio();

        // Full screen hides the toolbar until the mouse moves, so the video owns the
        // whole display. Windowed, it is an ordinary top panel; full screen, the same
        // widgets are drawn into a floating overlay further down, which is why the
        // video underneath never resizes as the toolbar comes and goes.
        //
        // The state is read back from the viewport rather than tracked in a field, so
        // entering full screen by any other route — the green button, macOS's own
        // ⌃⌘F — is just as authoritative as Vicomp's own command.
        let fullscreen = root.ctx().input(|i| i.viewport().fullscreen.unwrap_or(false));

        // Two of the three ways in funnel through here: the macOS menu item (set from
        // AppKit's thread) and the keyboard. The toolbar button sends its own command
        // as it is clicked. ⌘F is read outside the focus gate the transport keys sit
        // behind — it is a command, not typing, so it should work from the timecode
        // box too. On macOS the menu's accelerator consumes ⌘F before egui ever sees
        // it, which is why this doesn't double-toggle there.
        // The swap runs every frame regardless of the keyboard, so a menu pick can't
        // linger to a later frame.
        #[cfg(target_os = "macos")]
        let menu_requested = self.fullscreen_requested.swap(false, std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(target_os = "macos"))]
        let menu_requested = false;
        let toggle_fullscreen =
            menu_requested || root.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F));
        if toggle_fullscreen {
            root.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        #[cfg(target_os = "macos")]
        if self.menu_fullscreen != fullscreen {
            self.menu_fullscreen = fullscreen;
            if let Some(menu) = &self.menu {
                menu.set_fullscreen(fullscreen);
            }
        }

        // What keeps the full-screen toolbar up: the mouse having moved recently, the
        // pointer resting on the toolbar itself (reaching for a button must not make
        // the button leave), or a dropdown of its own standing open.
        /// Seconds the toolbar stays up after the mouse stops, then seconds spent
        /// fading out. It fades rather than cutting because a control vanishing on a
        /// frame boundary reads as a glitch, while a fade reads as the app getting
        /// out of the way.
        const TOOLBAR_LINGER: f32 = 1.0;
        const TOOLBAR_FADE: f32 = 0.45;
        let pointer = root.ctx().input(|i| i.pointer.latest_pos());
        if pointer.is_some() && pointer != self.last_pointer {
            self.last_pointer = pointer;
            self.pointer_stirred_at = std::time::Instant::now();
        }
        let still_for = self.pointer_stirred_at.elapsed().as_secs_f32();
        let held_open = self.view_mode_menu_open
            || self.loupe_menu_open
            || pointer.is_some_and(|p| self.toolbar_overlay_rect.contains(p));
        // Anything holding the toolbar open pins it back at full opacity, so a fade
        // already under way snaps back the moment the mouse moves.
        let toolbar_alpha = if held_open {
            1.0
        } else {
            ((TOOLBAR_LINGER + TOOLBAR_FADE - still_for) / TOOLBAR_FADE).clamp(0.0, 1.0)
        };
        let toolbar_visible = !fullscreen || toolbar_alpha > 0.0;
        if fullscreen && !held_open {
            // Nothing else need happen between now and the fade, so ask for the
            // frames that carry it out: one at the end of the linger, then every
            // frame while it is actually fading. Otherwise the toolbar would sit
            // there, half-faded, until some unrelated repaint came along.
            if still_for < TOOLBAR_LINGER {
                root.ctx()
                    .request_repaint_after(std::time::Duration::from_secs_f32(TOOLBAR_LINGER - still_for));
            } else if toolbar_alpha > 0.0 {
                root.ctx().request_repaint();
            }
        }
        if !fullscreen {
            egui::Panel::top("toolbar").show(root, |ui| self.show_toolbar(ui));
        }

        egui::CentralPanel::default().show(root, |ui| {
            let rect = ui.available_rect_before_wrap();
            // The gap between panes shows through in this lighter gray, so the two
            // zones read as separate even before anything is loaded.
            ui.painter().rect_filled(rect, 0.0, egui::Color32::from_gray(45));

            // Copied out so the closures below borrow this local instead of
            // `self` — `pane_at` is called once per slot on every iteration of
            // the loop further down, interleaved with `&mut self` calls (opening
            // files, committing offset edits); capturing `self.view_mode`
            // directly would keep an immutable borrow of `self` alive across
            // those and fail to compile.
            let view_mode = self.view_mode;

            // Two fixed zones, A left and B right, regardless of what's loaded.
            // The divider gap only exists while a slot is still empty; once both
            // videos are in, the panes sit flush so no line cuts between them.
            // In `Split` mode there's no gap concept — the two zones are a plain
            // left/right split of the shared canvas at the drag divider.
            let gap: f32 = if view_mode == ViewMode::SideBySide && !self.sources.iter().all(|s| s.is_some()) {
                2.0
            } else {
                0.0
            };
            let cols = self.sources.len() as f32;
            let side_by_side_pane_w = (rect.width() - gap * (cols - 1.0)) / cols;
            // While the loupe is up in Split mode the divider rides the cursor, so the
            // disc is always bisected: everything left of the cursor is source A,
            // everything right is source B, and the two magnified halves meet exactly
            // at the point being inspected. That is the whole reason a single shared
            // disc is useful in Split at all — parked at `self.split` it would only
            // ever straddle both sources by coincidence.
            //
            // `self.split` itself is deliberately left alone, so dismissing the loupe
            // hands the user back the divider position they had chosen.
            let split_frac = if view_mode == ViewMode::Split && self.loupe.enabled {
                ui.input(|i| i.pointer.hover_pos())
                    .filter(|p| rect.contains(*p))
                    .map(|p| ((p.x - rect.left()) / rect.width().max(1.0)).clamp(0.05, 0.95))
                    .unwrap_or(self.split)
            } else {
                self.split
            };
            let split_x = rect.left() + rect.width() * split_frac;
            // `pane_at` is an *interaction* region: it drives hover-gating for the
            // replace/gear buttons and info bar, drop-target hit-testing, and the
            // empty-slot "Open Video…" button placement — in `SideBySide` that
            // coincides with the visual pane; in `Split` it's just the half of the
            // shared canvas on this slot's side of the divider.
            let pane_at = |slot: usize| match view_mode {
                ViewMode::SideBySide => egui::Rect::from_min_size(
                    egui::pos2(rect.left() + slot as f32 * (side_by_side_pane_w + gap), rect.top()),
                    egui::vec2(side_by_side_pane_w, rect.height()),
                ),
                ViewMode::Split => {
                    if slot == 0 {
                        egui::Rect::from_min_max(rect.left_top(), egui::pos2(split_x, rect.bottom()))
                    } else {
                        egui::Rect::from_min_max(egui::pos2(split_x, rect.top()), rect.right_bottom())
                    }
                }
            };
            // The letterboxed rect the picture actually occupies, sized from the
            // stream dimensions (valid even with no frame on screen). In
            // `SideBySide` this fits within the slot's own pane; in `Split` both
            // slots fit against the *shared full canvas*, so they're overlaid at
            // the same geometry and only differ in which half of them is visible.
            // Only used before the main loop (for `show_info` below) — the loop
            // itself recomputes this inline, since holding onto this closure
            // (it borrows `self.sources`) across the loop would conflict with
            // the `&mut self` calls in there, same as `pane_at` above.
            let video_rect_at = |slot: usize| -> Option<egui::Rect> {
                let src = self.sources[slot].as_ref()?;
                let info = &src.info;
                let fit_within = match view_mode {
                    ViewMode::SideBySide => pane_at(slot),
                    ViewMode::Split => rect,
                };
                let fit_aspect = fit_within.width() / fit_within.height().max(1.0);
                let video_aspect = info.width as f32 / info.height.max(1) as f32;
                let scale = fit_quad_scale(fit_aspect, video_aspect);
                Some(egui::Rect::from_center_size(
                    fit_within.center(),
                    egui::vec2(fit_within.width() * scale[0], fit_within.height() * scale[1]),
                ))
            };
            // Region used to anchor and hover-gate the replace/gear buttons and
            // the info overlay: the picture itself in `SideBySide` (unchanged),
            // but the slot's own half in `Split` — anchoring those to the shared
            // full-canvas `video_rect_at` there would land both slots' UI on top
            // of each other. Same "only used before the loop" caveat as above.
            let hover_rect_at = |slot: usize| -> Option<egui::Rect> {
                match view_mode {
                    ViewMode::SideBySide => video_rect_at(slot),
                    ViewMode::Split => Some(pane_at(slot)),
                }
            };
            // Loupe placement, resolved once for the whole canvas: find the picture
            // the cursor is actually over and record the point in *its* uv space.
            // Every pane is then given that same normalized point, which is what
            // makes side-by-side panes magnify the same detail of each source. In
            // `Split` both slots share one picture rect, so this resolves to a single
            // disc on the shared canvas that the divider bisects.
            let loupe_uv: Option<[f32; 2]> = if self.loupe.enabled {
                ui.input(|i| i.pointer.hover_pos())
                    .filter(|pos| rect.contains(*pos))
                    .and_then(|pos| {
                        (0..2).find_map(|slot| {
                            let vr = video_rect_at(slot)?;
                            vr.contains(pos).then(|| {
                                [
                                    (pos.x - vr.left()) / vr.width().max(1.0),
                                    (pos.y - vr.top()) / vr.height().max(1.0),
                                ]
                            })
                        })
                    })
            } else {
                None
            };
            // Hovering any video picture (not the letterbox around it) reveals the
            // info bar on every pane, so both sources can be compared at a glance.
            let show_info = (0..self.sources.len())
                .any(|slot| hover_rect_at(slot).is_some_and(|r| ui.rect_contains_pointer(r)));

            // Drag-and-drop: winit discards the cursor position during an OS-level
            // file drag on both platforms (see `cursor_pos`), so egui's own pointer
            // state is stale for the whole drag. Query the OS directly instead, and
            // only while a drag is actually in flight — this bypasses egui/winit
            // entirely, so it's the one place in the app that needs the raw window.
            let dragging_files = ui.input(|i| !i.raw.hovered_files.is_empty());
            let dropped_path = ui.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
            let drop_target = if dragging_files || dropped_path.is_some() {
                frame.winit_window().and_then(|window| {
                    let origin = window.inner_position().ok()?;
                    let scale = window.scale_factor();
                    let (mx, my) = cursor_pos::global_mouse_pos_logical(scale);
                    let p = egui::pos2(
                        mx as f32 - (origin.x as f64 / scale) as f32,
                        my as f32 - (origin.y as f64 / scale) as f32,
                    );
                    (0..self.sources.len()).find(|&s| pane_at(s).contains(p))
                })
            } else {
                None
            };
            if let (Some(path), Some(slot)) = (dropped_path, drop_target) {
                self.load_path(slot, path);
            }

            // Split-mode divider drag: handled before the per-slot loop (rather
            // than after, alongside the line's painting) so `dragging_divider`
            // is known in time to hide that loop's video overlays while it's
            // in progress — otherwise they'd fight the divider for attention
            // right as the user is trying to compare the two halves.
            let dragging_divider = view_mode == ViewMode::Split && !self.loupe.enabled && {
                let x = split_x;
                let drag_rect =
                    egui::Rect::from_min_size(egui::pos2(x - 5.0, rect.top()), egui::vec2(10.0, rect.height()));
                let resp = ui.interact(drag_rect, ui.id().with("split_divider"), egui::Sense::drag());
                if resp.hovered() || resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if resp.dragged() {
                    self.split = (self.split + resp.drag_delta().x / rect.width().max(1.0)).clamp(0.05, 0.95);
                }
                resp.dragged()
            };
            // Pane-anchored overlays — the empty-slot "Open Video…" button, and each
            // slot's replace/gear/speaker buttons and info bar — are hidden while the
            // user is concentrating on the picture rather than on the chrome around
            // it. That covers a divider drag in progress, and the loupe in either view
            // mode: it is a focused inspection tool, and hover-triggered buttons
            // appearing over the frame compete with the very detail being inspected.
            // In Split the loupe also drives the divider, so leaving them visible had
            // them re-anchoring and jittering on every redraw.
            let pane_overlays_hidden = dragging_divider || self.loupe.enabled;

            for slot in 0..self.sources.len() {
                let pane = pane_at(slot);
                ui.painter().rect_filled(pane, 0.0, egui::Color32::from_gray(15));
                let drop_hover = dragging_files && drop_target == Some(slot);
                if self.sources[slot].is_none() {
                    // Hidden along with the replace/gear/info overlays below whenever
                    // the panes are shifting under them — see `pane_overlays_hidden`.
                    if !pane_overlays_hidden {
                        // Sober, muted-blue "Open Video…" button, sized well above the
                        // rest of the UI's buttons so it reads as the primary way in.
                        // Painted by hand rather than via `egui::Button`: the fill needs
                        // to switch between a transparent and a solid blue depending on
                        // hover, which the button widget's single static `.fill()` can't
                        // express — we need the hover state before we know what to paint.
                        let button_rect = egui::Rect::from_center_size(pane.center(), egui::vec2(112.0, 29.0));
                        let id = ui.id().with(("open_video_button", slot));
                        let resp = ui.interact(button_rect, id, egui::Sense::click());
                        let blue = egui::Color32::from_rgb(48, 78, 102);
                        let fill = if resp.hovered() {
                            blue
                        } else {
                            egui::Color32::from_rgba_unmultiplied(48, 78, 102, 110)
                        };
                        ui.painter().rect_filled(button_rect, 6.0, fill);
                        ui.painter().rect_stroke(
                            button_rect,
                            6.0,
                            egui::Stroke::new(1.0, blue),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            button_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "Open Video…",
                            egui::FontId::proportional(12.0),
                            egui::Color32::from_gray(235),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            self.open_file(slot);
                        }
                    }
                    if drop_hover {
                        ui.painter().rect_filled(
                            pane,
                            0.0,
                            egui::Color32::from_rgba_unmultiplied(70, 130, 180, 100),
                        );
                    }
                    continue;
                }
                let src = self.sources[slot].as_ref().unwrap();
                let info = &src.info;
                // Geometry comes from the stream dimensions, so the info bar stays
                // anchored where the picture sits even when no frame is on screen.
                // Fit is against the slot's own pane in `SideBySide`; in `Split`
                // both slots fit against the shared full canvas so they overlay
                // at identical geometry (see `video_rect_at` above).
                let fit_within = match view_mode {
                    ViewMode::SideBySide => pane,
                    ViewMode::Split => rect,
                };
                let fit_aspect = fit_within.width() / fit_within.height().max(1.0);
                let video_aspect = info.width as f32 / info.height.max(1) as f32;
                let scale = fit_quad_scale(fit_aspect, video_aspect);
                // Region that anchors/hover-gates the info bar and the
                // replace/gear buttons — the picture itself in `SideBySide`, but
                // this slot's own half in `Split` (computed inline, rather than
                // via the `hover_rect_at` closure above, to avoid holding a
                // borrow of `self` across this loop's `&mut self` calls).
                // The letterboxed picture for *this* slot. In `SideBySide` this is
                // the same rect as `anchor` below; in `Split` it is the shared
                // full-canvas picture, which `anchor` deliberately is not.
                let picture = egui::Rect::from_center_size(
                    fit_within.center(),
                    egui::vec2(fit_within.width() * scale[0], fit_within.height() * scale[1]),
                );
                // The disc is sized against the pane so it stays a constant
                // on-screen size, but the shader works in the picture's uv space —
                // and a letterboxed picture is shorter than its pane.
                let loupe_view = match loupe_uv {
                    Some(center) => LoupeView {
                        center,
                        radius: self.loupe.radius_uv(view_mode, fit_within.height(), picture.height()),
                        zoom: self.loupe.zoom,
                        // Keeps the disc round on screen: uv is 0..1 on both axes,
                        // the picture almost never is.
                        aspect: picture.width() / picture.height().max(1.0),
                    },
                    None => LoupeView::default(),
                };
                let anchor = match view_mode {
                    ViewMode::SideBySide => egui::Rect::from_center_size(
                        fit_within.center(),
                        egui::vec2(fit_within.width() * scale[0], fit_within.height() * scale[1]),
                    ),
                    ViewMode::Split => pane,
                };
                if let Some(frame) = src.current.clone() {
                    // Always hand the frame over; the compositor skips re-uploading an
                    // already-resident pts, so this is cheap on repeated repaints.
                    match view_mode {
                        ViewMode::SideBySide => {
                            ui.painter().add(eframe::egui_wgpu::Callback::new_paint_callback(
                                pane,
                                VideoCallback::new(slot, Some(frame), scale, loupe_view),
                            ));
                        }
                        ViewMode::Split => {
                            // `rect` (the full canvas) is passed as the callback's
                            // viewport so both slots letterbox identically and
                            // overlay; clipping to just this slot's half comes from
                            // the enclosing `Painter`'s clip rect instead, which
                            // egui_wgpu applies independently of the callback's own
                            // viewport rect.
                            ui.painter().with_clip_rect(pane).add(eframe::egui_wgpu::Callback::new_paint_callback(
                                rect,
                                VideoCallback::new(slot, Some(frame), scale, loupe_view),
                            ));
                        }
                    }
                    // White rim around the disc, painted after the callback so it
                    // sits over the video. egui strokes it antialiased, which is
                    // both crisper and far simpler than ringing it in the shader.
                    // In `Split` both slots share one picture rect, so only slot 0
                    // draws or the same circle gets stroked twice.
                    if let Some(uv) = loupe_uv {
                        let draw = view_mode == ViewMode::SideBySide || slot == 0;
                        if draw {
                            let centre = picture.min
                                + egui::vec2(uv[0] * picture.width(), uv[1] * picture.height());
                            ui.painter().circle_stroke(
                                centre,
                                self.loupe.radius_frac_for(view_mode) * fit_within.height(),
                                egui::Stroke::new(1.5, egui::Color32::WHITE),
                            );
                        }
                    }
                } else {
                    // No picture. Say which of the three reasons it is: they call for
                    // quite different reactions.
                    let (text, color) = match &src.error {
                        _ if src.out_of_bounds => ("Video out of bounds", egui::Color32::from_gray(150)),
                        Some(e) => (e.as_str(), WARNING),
                        None => ("Loading…", egui::Color32::from_gray(150)),
                    };
                    let galley = ui.painter().layout(
                        text.to_owned(),
                        egui::TextStyle::Body.resolve(ui.style()),
                        color,
                        (pane.width() - 40.0).max(60.0),
                    );
                    ui.painter().galley(pane.center() - galley.size() / 2.0, galley, color);
                }

                // Beneath this slot's own video. In `Split` both share one picture, so
                // each notice is centred under its own half, and clipped to it.
                if let Some(notice) = &src.drop_notice {
                    notice.paint(&ui.painter().with_clip_rect(pane), anchor.width() - 16.0, |size| {
                        egui::pos2(
                            anchor.center().x - size.x / 2.0,
                            notice_top(picture.bottom(), pane.bottom(), size.y),
                        )
                    });
                }

                // Small, sober "replace" button in the corner, shown only while
                // hovering this pane's picture — the loaded-slot counterpart to the
                // big empty-slot button, without competing with it visually.
                // Deferred: `src` still borrows `self.sources[slot]` below, so the
                // actual `open_file` call happens once that borrow ends.
                let mut replace_clicked = false;
                let mut toggle_expanded = false;
                let mut toggle_settings = false;
                let mut pending_offset_edit: Option<Seconds> = None;
                let mut pending_offset_commit = false;
                // Audio controls (deferred, like the offset ones): the speaker toggle
                // solos/mutes this pane, and its hover panel sets this source's volume.
                let mut toggle_audio = false;
                let mut pending_volume_db: Option<f32> = None;
                let mut pending_vol_active: Option<bool> = None;
                // Both corner buttons share one `margin`, used both as their
                // distance from `anchor`'s edges and as the minimum gap between
                // them — so as `anchor` narrows (e.g. the split divider dragged
                // close to an edge), the gear button drops out first, then the
                // replace button, rather than letting them overlap.
                let margin = 8.0;
                let replace_w = 96.0;
                let gear_w = 24.0;
                let has_room_for_replace = anchor.width() >= margin * 2.0 + replace_w;
                let has_room_for_gear = anchor.width() >= margin * 3.0 + replace_w + gear_w;
                if ui.rect_contains_pointer(anchor) && !pane_overlays_hidden && has_room_for_replace {
                    let btn_rect = egui::Rect::from_min_size(
                        anchor.left_top() + egui::vec2(margin, margin),
                        egui::vec2(replace_w, 24.0),
                    );
                    let resp = ui.put(
                        btn_rect,
                        egui::Button::new(
                            egui::RichText::new("Open Video…")
                                .size(11.0)
                                .color(egui::Color32::from_gray(230)),
                        )
                        .fill(egui::Color32::from_black_alpha(130))
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(4.0),
                    );
                    // Solid white outline on hover only, so the button reads as
                    // "sober" at rest and gives clear feedback when it's live.
                    if resp.hovered() {
                        ui.painter().rect_stroke(
                            btn_rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::WHITE),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if resp.clicked() {
                        replace_clicked = true;
                    }
                }

                // Gear button opening the offset-settings popup, mirrored into the
                // opposite (top-right) corner from the replace button above. Kept
                // visible whenever the popup is open, even off-hover, so dragging
                // the offset value doesn't yank the panel out from under the pointer
                // the moment the mouse strays off the picture.
                if !pane_overlays_hidden && has_room_for_gear && (ui.rect_contains_pointer(anchor) || self.settings_open[slot]) {
                    let gear_rect = egui::Rect::from_min_size(
                        anchor.right_top() + egui::vec2(-margin - gear_w, margin),
                        egui::vec2(gear_w, 24.0),
                    );
                    let resp = ui.put(
                        gear_rect,
                        egui::Button::new(
                            egui::RichText::new("⚙").size(13.0).color(egui::Color32::from_gray(230)),
                        )
                        .fill(egui::Color32::from_black_alpha(130))
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(4.0),
                    );
                    if resp.hovered() {
                        ui.painter().rect_stroke(
                            gear_rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::WHITE),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if resp.clicked() {
                        toggle_settings = true;
                    }

                    if self.settings_open[slot] {
                        // Placed beside the gear rather than under it, so it opens
                        // *into* the picture instead of down across it. Narrower than
                        // it used to be: the contents are one drag field plus a 36px
                        // unit combo, which never needed 172px. The left edge is
                        // clamped inside the picture, which only bites on a pane too
                        // narrow to seat the panel and the gear side by side.
                        const PANEL: egui::Vec2 = egui::vec2(140.0, 52.0);
                        let panel_rect = egui::Rect::from_min_size(
                            egui::pos2(
                                (gear_rect.left() - 4.0 - PANEL.x).max(anchor.left() + margin),
                                gear_rect.top(),
                            ),
                            PANEL,
                        );
                        ui.painter()
                            .rect_filled(panel_rect, 4.0, egui::Color32::from_black_alpha(210));
                        ui.painter().rect_stroke(
                            panel_rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::from_gray(90)),
                            egui::StrokeKind::Inside,
                        );
                        ui.scope_builder(
                            egui::UiBuilder::new().max_rect(panel_rect.shrink(6.0)),
                            |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                ui.label(
                                    egui::RichText::new("Time offset")
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(210)),
                                );
                                ui.horizontal(|ui| {
                                    // This source's own fps (MediaInfo, decoder-filled if
                                    // absent) — falls back to 25 only for the rare
                                    // VFR/unknown case where neither reports one.
                                    let fps = if src.info.fps > 0.0 { src.info.fps } else { 25.0 };
                                    let resp = match self.offset_unit[slot] {
                                        OffsetUnit::Seconds => {
                                            let mut val = src.offset_edit;
                                            let r = ui.add(
                                                egui::DragValue::new(&mut val)
                                                    .speed(0.01)
                                                    .fixed_decimals(3)
                                                    .suffix(" s"),
                                            );
                                            if val != src.offset_edit {
                                                pending_offset_edit = Some(val);
                                            }
                                            r
                                        }
                                        OffsetUnit::Frames => {
                                            // Rounded to the nearest whole frame for display
                                            // and dragging; the stored value stays exact
                                            // seconds until this control changes it.
                                            let mut frames = (src.offset_edit * fps).round();
                                            let r = ui.add(
                                                egui::DragValue::new(&mut frames)
                                                    .speed(1.0)
                                                    .fixed_decimals(0)
                                                    .suffix(" f"),
                                            );
                                            if (frames / fps - src.offset_edit).abs() > 1e-9 {
                                                pending_offset_edit = Some(frames / fps);
                                            }
                                            r
                                        }
                                    };
                                    // Commit on drag release; typed edits (no drag) commit
                                    // as they land — same rule the old bottom-bar control used.
                                    if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                                        pending_offset_commit = true;
                                    }

                                    let mut unit = self.offset_unit[slot];
                                    egui::ComboBox::from_id_salt(("offset_unit", slot))
                                        .selected_text(match unit {
                                            OffsetUnit::Seconds => "s",
                                            OffsetUnit::Frames => "f",
                                        })
                                        .width(36.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut unit, OffsetUnit::Seconds, "Seconds");
                                            ui.selectable_value(&mut unit, OffsetUnit::Frames, "Frames");
                                        });
                                    self.offset_unit[slot] = unit;
                                });
                            },
                        );
                    }
                }

                // Speaker toggle, stacked under the gear in the top-right corner:
                // solos this pane's audio (or mutes all if it's already the active
                // one). The audible pane keeps its speaker shown even off-hover so
                // there's always a visible indicator of which sound you're hearing;
                // hidden while the gear popup is open, since that drops into the same
                // spot. Greyed and inert for sources with no audio track.
                let speaker_rect = egui::Rect::from_min_size(
                    anchor.right_top() + egui::vec2(-margin - gear_w, margin + 24.0 + 6.0),
                    egui::vec2(gear_w, 24.0),
                );
                let is_active = self.audio_active_slot == Some(slot);
                // Shown only while hovering this pane (like the replace/gear buttons),
                // plus while its own volume slider is mid-drag so it isn't yanked away.
                let show_speaker = !pane_overlays_hidden
                    && has_room_for_gear
                    && !self.settings_open[slot]
                    && (ui.rect_contains_pointer(anchor) || self.vol_active[slot]);
                if show_speaker {
                    let has_audio = src.info.has_audio;
                    // Colour carries state; the slash marks "sound off" (this pane is
                    // not the audible one, or it has no track to play).
                    let color = if !has_audio {
                        egui::Color32::from_gray(110)
                    } else if is_active {
                        egui::Color32::from_gray(235)
                    } else {
                        egui::Color32::from_gray(200)
                    };
                    let slashed = !is_active;
                    // Backing chip, then the hand-drawn icon on top, matching the
                    // gear/replace buttons' look.
                    ui.painter()
                        .rect_filled(speaker_rect, 4.0, egui::Color32::from_black_alpha(130));
                    let resp = ui.interact(
                        speaker_rect,
                        ui.id().with(("audio_speaker", slot)),
                        egui::Sense::click(),
                    );
                    paint_sound_icon(ui.painter(), speaker_rect.shrink(3.0), color, slashed);
                    if has_audio {
                        if resp.hovered() {
                            ui.painter().rect_stroke(
                                speaker_rect,
                                4.0,
                                egui::Stroke::new(1.0, egui::Color32::WHITE),
                                egui::StrokeKind::Inside,
                            );
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            toggle_audio = true;
                        }
                    }

                    // Volume panel, revealed while the pointer is over the speaker or
                    // the panel, or while its slider is being dragged. Independent of
                    // the gear popup — volume lives here, not in the gear settings.
                    // Beside the speaker, matching the gear panel above it. Kept at
                    // its original width — the slider needs the travel to be usable,
                    // unlike the gear panel's drag field.
                    const PANEL: egui::Vec2 = egui::vec2(168.0, 46.0);
                    let panel_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            (speaker_rect.left() - 4.0 - PANEL.x).max(anchor.left() + margin),
                            speaker_rect.top(),
                        ),
                        PANEL,
                    );
                    let show_panel = src.info.has_audio
                        && (ui.rect_contains_pointer(speaker_rect)
                            || ui.rect_contains_pointer(panel_rect)
                            || self.vol_active[slot]);
                    if show_panel {
                        ui.painter()
                            .rect_filled(panel_rect, 4.0, egui::Color32::from_black_alpha(210));
                        ui.painter().rect_stroke(
                            panel_rect,
                            4.0,
                            egui::Stroke::new(1.0, egui::Color32::from_gray(90)),
                            egui::StrokeKind::Inside,
                        );
                        ui.scope_builder(
                            egui::UiBuilder::new().max_rect(panel_rect.shrink(6.0)),
                            |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                ui.label(
                                    egui::RichText::new("Volume")
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(210)),
                                );
                                ui.horizontal(|ui| {
                                    // MIN_DB (slider bottom) reads as −∞; both the
                                    // slider and the numeric field edit the same dB
                                    // value, committed via the deferred write below.
                                    let mut db = src.volume_db;
                                    let fmt = |v: f64, _: std::ops::RangeInclusive<usize>| {
                                        if v <= MIN_DB as f64 {
                                            "−∞ dB".to_string()
                                        } else {
                                            format!("{v:.1} dB")
                                        }
                                    };
                                    let s = ui.add(
                                        egui::Slider::new(&mut db, MIN_DB..=12.0).show_value(false),
                                    );
                                    let d = ui.add(
                                        egui::DragValue::new(&mut db)
                                            .range(MIN_DB..=12.0)
                                            .speed(0.5)
                                            .custom_formatter(fmt),
                                    );
                                    if db != src.volume_db {
                                        pending_volume_db = Some(db);
                                    }
                                    // Latch the panel open across a drag even if the
                                    // pointer strays off it.
                                    let editing = s.dragged() || d.dragged() || s.has_focus() || d.has_focus();
                                    pending_vol_active = Some(editing);
                                });
                            },
                        );
                    } else if self.vol_active[slot] {
                        // Not shown and not editing: clear the latch.
                        pending_vol_active = Some(false);
                    }
                }
                if drop_hover {
                    ui.painter().rect_filled(
                        pane,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(70, 130, 180, 100),
                    );
                }

                if show_info && !pane_overlays_hidden {
                    // Displayed metadata comes from the prober (MediaInfo), which is
                    // richer than the decoder's decode-geometry info.
                    let meta = &src.info;
                    let fps = if (meta.fps - meta.fps.round()).abs() < 1e-3 {
                        format!("{:.0}", meta.fps)
                    } else {
                        format!("{:.3}", meta.fps)
                    };
                    let depth = meta
                        .bit_depth
                        .map(|b| format!("  {b}-bit"))
                        .unwrap_or_default();
                    let text = format!(
                        "{}  —  {}×{} @ {fps}fps  {}{depth}  {}",
                        src.name,
                        meta.width,
                        meta.height,
                        meta.codec,
                        format_timecode(meta.duration, true)
                    );

                    // MediaInfo reports profile and level as separate fields; combine
                    // them with the conventional H.264/HEVC "Profile@Lx.y" notation.
                    let profile = meta.format_profile.clone().map(|p| match &meta.format_level {
                        Some(level) => format!("{p}@L{level}"),
                        None => p,
                    });

                    // Extra reference fields for the expandable detail row, in the
                    // fixed order requested: profile, max bitrate, color space,
                    // chroma subsampling, color primaries. Absent ones are skipped
                    // rather than shown as placeholders, since coverage varies by
                    // source and by prober backend.
                    let detail_parts: Vec<String> = [
                        profile,
                        meta.max_bitrate
                            .map(|bps| format!("{:.1} Mb/s (max)", bps as f64 / 1_000_000.0)),
                        meta.color_space.clone(),
                        meta.chroma_subsampling.clone(),
                        meta.color.primaries.clone(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    let detail_text = (!detail_parts.is_empty()).then(|| detail_parts.join("   •   "));

                    let mut font = egui::TextStyle::Small.resolve(ui.style());
                    font.size += 2.0;
                    let line_h = ui.ctx().fonts_mut(|f| f.row_height(&font));
                    let v_pad = 8.0_f32; // total breathing room at the block's top and bottom edges
                    let can_expand_full = detail_text.is_some();
                    let arrow_w = 20.0_f32;
                    let text_pad = 8.0_f32; // horizontal breathing room, both sides
                    let measure = |s: &str| {
                        ui.ctx()
                            .fonts_mut(|f| f.layout_no_wrap(s.to_string(), font.clone(), egui::Color32::WHITE).size().x)
                    };

                    // Two fallbacks as `anchor` narrows — this is what happens to
                    // the losing side once the split divider is dragged close to
                    // an edge: first drop the expand arrow and trim down to just
                    // the file name, then hide the bar entirely once even that
                    // doesn't fit.
                    let full_needed_w = measure(&text) + text_pad + if can_expand_full { arrow_w } else { 0.0 };
                    let name_needed_w = measure(&src.name) + text_pad;
                    let (display_text, can_expand) = if full_needed_w <= anchor.width() {
                        (text.as_str(), can_expand_full)
                    } else if name_needed_w <= anchor.width() {
                        (src.name.as_str(), false)
                    } else {
                        ("", false)
                    };
                    let fits = !display_text.is_empty();
                    let expanded = can_expand && self.info_expanded;

                    if fits {
                        // One panel, bottom-anchored to `anchor` (the picture itself in
                        // `SideBySide`, this slot's half in `Split`) so it never spills
                        // past it; it grows upward to fit a second line when expanded,
                        // with no gap beyond ordinary line spacing between the rows.
                        let rows = if expanded { 2.0 } else { 1.0 };
                        let block = egui::Rect::from_min_max(
                            egui::pos2(anchor.left(), anchor.bottom() - v_pad - line_h * rows),
                            anchor.right_bottom(),
                        );
                        ui.painter()
                            .rect_filled(block, 0.0, egui::Color32::from_black_alpha(160));

                        let primary_row = egui::Rect::from_min_max(
                            egui::pos2(block.left(), block.top() + v_pad / 2.0),
                            egui::pos2(block.right(), block.top() + v_pad / 2.0 + line_h),
                        );

                        let text_area = if can_expand {
                            egui::Rect::from_min_max(
                                primary_row.left_top(),
                                egui::pos2(primary_row.right() - arrow_w, primary_row.bottom()),
                            )
                        } else {
                            primary_row
                        };
                        ui.painter().text(
                            text_area.center(),
                            egui::Align2::CENTER_CENTER,
                            display_text,
                            font.clone(),
                            egui::Color32::WHITE,
                        );

                        if can_expand {
                            let arrow_rect = egui::Rect::from_min_max(
                                egui::pos2(primary_row.right() - arrow_w, primary_row.top()),
                                primary_row.right_bottom(),
                            );
                            let arrow_id = ui.id().with(("info_expand_arrow", slot));
                            let resp = ui.interact(arrow_rect, arrow_id, egui::Sense::click());
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            // Drawn as a triangle rather than a "▼"/"▶" glyph: the bundled
                            // egui font doesn't cover the down-pointing triangle, so a text
                            // glyph would fall back to a tofu box in that state.
                            let c = arrow_rect.center();
                            let s = 4.5_f32;
                            let points = if expanded {
                                vec![
                                    c + egui::vec2(-s, -s * 0.6),
                                    c + egui::vec2(s, -s * 0.6),
                                    c + egui::vec2(0.0, s * 0.6),
                                ]
                            } else {
                                vec![
                                    c + egui::vec2(-s * 0.6, -s),
                                    c + egui::vec2(-s * 0.6, s),
                                    c + egui::vec2(s * 0.6, 0.0),
                                ]
                            };
                            ui.painter().add(egui::Shape::convex_polygon(
                                points,
                                egui::Color32::from_gray(220),
                                egui::Stroke::NONE,
                            ));
                            if resp.clicked() {
                                toggle_expanded = true;
                            }
                        }

                        if expanded {
                            if let Some(detail_text) = &detail_text {
                                let detail_row = egui::Rect::from_min_max(
                                    egui::pos2(block.left(), primary_row.bottom()),
                                    egui::pos2(block.right(), block.bottom() - v_pad / 2.0),
                                );
                                ui.painter().text(
                                    detail_row.center(),
                                    egui::Align2::CENTER_CENTER,
                                    detail_text,
                                    font,
                                    egui::Color32::from_gray(215),
                                );
                            }
                        }
                    }
                }
                if replace_clicked {
                    self.open_file(slot);
                }
                if toggle_expanded {
                    self.info_expanded ^= true;
                }
                if toggle_settings {
                    self.settings_open[slot] ^= true;
                }
                if toggle_audio {
                    // Solo this pane, or mute all if it was already the active one.
                    self.audio_active_slot = if self.audio_active_slot == Some(slot) {
                        None
                    } else {
                        Some(slot)
                    };
                }
                if let Some(v) = pending_volume_db {
                    self.sources[slot].as_mut().unwrap().volume_db = v;
                }
                if let Some(a) = pending_vol_active {
                    self.vol_active[slot] = a;
                }
                if let Some(new_edit) = pending_offset_edit {
                    self.sources[slot].as_mut().unwrap().offset_edit = new_edit;
                }
                if pending_offset_commit {
                    let changed = {
                        let s = self.sources[slot].as_mut().unwrap();
                        let dirty = s.offset_edit != s.offset;
                        if dirty {
                            s.offset = s.offset_edit;
                        }
                        dirty
                    };
                    if changed {
                        self.recompute_duration();
                    }
                }
            }

            // The divider line itself, painted last (after the per-slot loop)
            // so it's never occluded by a video frame or the info bar. The
            // drag interaction that positions it already ran above, before the
            // loop — see `dragging_divider`.
            if view_mode == ViewMode::Split {
                let x = split_x;
                let (top, bottom) = (egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom()));
                // Two-pass line — dark outline plus a light center — so it stays
                // visible against arbitrary bright or dark video content.
                ui.painter()
                    .line_segment([top, bottom], egui::Stroke::new(3.0, egui::Color32::from_black_alpha(180)));
                ui.painter()
                    .line_segment([top, bottom], egui::Stroke::new(1.0, egui::Color32::from_gray(230)));

                // A drag-handle hint that rides the line at the pointer's height
                // whenever it's anywhere over the canvas — not just the divider's
                // own narrow hit-strip — so the divider reads as draggable before
                // the user has stumbled onto its exact pixel line. Suppressed while
                // the loupe drives the divider: advertising a drag that is disabled
                // (and would fight the cursor anyway) is worse than no hint.
                if let Some(pointer) = ui.input(|i| i.pointer.hover_pos()) {
                    if rect.contains(pointer) && !self.loupe.enabled {
                        let handle_w = 16.0;
                        let handle_h = 26.0;
                        let handle_y = pointer.y.clamp(rect.top() + handle_h / 2.0, rect.bottom() - handle_h / 2.0);
                        let center = egui::pos2(x, handle_y);
                        let handle = egui::Rect::from_center_size(center, egui::vec2(handle_w, handle_h));
                        ui.painter()
                            .rect_filled(handle, handle_w / 2.0, egui::Color32::from_black_alpha(190));
                        ui.painter().rect_stroke(
                            handle,
                            handle_w / 2.0,
                            egui::Stroke::new(1.0, egui::Color32::from_gray(230)),
                            egui::StrokeKind::Inside,
                        );
                        // Two triangles pointing outward, rather than a "↔" glyph:
                        // same reasoning as the info bar's expand arrow — no glyph
                        // coverage guarantee in the bundled font.
                        let s = 3.5_f32;
                        let left_tip = center + egui::vec2(-handle_w * 0.22, 0.0);
                        let right_tip = center + egui::vec2(handle_w * 0.22, 0.0);
                        let arrow_color = egui::Color32::from_gray(230);
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![
                                left_tip + egui::vec2(s * 0.5, -s),
                                left_tip + egui::vec2(s * 0.5, s),
                                left_tip + egui::vec2(-s * 0.7, 0.0),
                            ],
                            arrow_color,
                            egui::Stroke::NONE,
                        ));
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![
                                right_tip + egui::vec2(-s * 0.5, -s),
                                right_tip + egui::vec2(-s * 0.5, s),
                                right_tip + egui::vec2(s * 0.7, 0.0),
                            ],
                            arrow_color,
                            egui::Stroke::NONE,
                        ));
                    }
                }
            }
        });

        // The full-screen toolbar: the very same widgets as the panel above, floated
        // over the video on a foreground layer instead of taking a slice of the
        // layout. Its rect is remembered so hovering it counts as keeping it awake.
        if fullscreen && toolbar_visible {
            let ctx = root.ctx().clone();
            // `content_rect`, not the raw viewport: on a notched display in full
            // screen this is what keeps the toolbar clear of the camera housing.
            let screen = ctx.content_rect();
            let overlay = egui::Area::new(egui::Id::new("toolbar_overlay"))
                .order(egui::Order::Foreground)
                .fixed_pos(screen.left_top())
                .show(&ctx, |ui| {
                    ui.set_width(screen.width());
                    // Fades the whole overlay — frame, widgets and hand-painted icons
                    // alike — since every painter below inherits this.
                    ui.set_opacity(toolbar_alpha);
                    egui::Frame::side_top_panel(ui.style())
                        // Translucent rather than opaque: it should read as floating
                        // over the picture, not as a band cut out of it.
                        .fill(egui::Color32::from_black_alpha(215))
                        .show(ui, |ui| self.show_toolbar(ui));
                });
            self.toolbar_overlay_rect = overlay.response.rect;
        } else {
            self.toolbar_overlay_rect = egui::Rect::NOTHING;
        }

        // Drawn last so it overlays the rest. `ctx` is an Arc handle, cheap to
        // clone, and sidesteps borrowing `root` while this takes `&mut self`.
        let ctx = root.ctx().clone();
        self.show_toast(&ctx);

        // Keep animating while playing.
        if self.clock.is_playing() {
            root.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_goes_beneath_the_picture_or_inside_it_when_there_is_no_room() {
        // Letterboxed: in the black band under the picture.
        assert_eq!(notice_top(600.0, 800.0, 30.0), 608.0);
        // Picture filling the pane's height: inside, clear of the info bar.
        let top = notice_top(800.0, 800.0, 30.0);
        assert!(top + 30.0 < 800.0 - 40.0, "{top}");
    }
}
