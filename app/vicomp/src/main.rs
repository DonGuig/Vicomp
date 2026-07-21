//! Vicomp — side-by-side video comparison. Phase 1 (first slice): open up to two
//! videos (via a user-supplied ffmpeg) and play them side by side, synchronized
//! by the master clock with a per-source time offset.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use eframe::egui;
use vicomp_core::{PlaybackClock, Seconds, VideoInfo, ViewMode};
use vicomp_decode::ffmpeg_cli::{FfmpegCliDecoder, FfmpegTools};
use vicomp_decode::{default_prober, Decoder, Frame, Prober};
use vicomp_render::{fit_quad_scale, CompositorResources, VideoCallback};

const SLOT_NAMES: [&str; 2] = ["A", "B"];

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

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("Vicomp")
            .with_inner_size([1400.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native("Vicomp", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

/// One loaded video: its decoder, the frame currently on screen, and its
/// alignment offset on the master timeline (see `PlaybackClock::source_pts`).
struct Source {
    decoder: Box<dyn Decoder>,
    /// Rich metadata from the prober (MediaInfo), for the info overlay. Distinct
    /// from `decoder.info()`, which carries only the decode-critical geometry.
    info: VideoInfo,
    /// Display name for the hover overlay (the opened file's name).
    name: String,
    current: Option<Arc<Frame>>,
    offset: Seconds,
    /// Value shown in the offset drag control. Applied to `offset` only when the
    /// drag ends — retargeting the decoder at every intermediate value would
    /// force a re-seek per mouse move and make playback stagger.
    offset_edit: Seconds,
}

struct App {
    clock: PlaybackClock,
    /// Index = compositor slot: 0 = A (left), 1 = B (right).
    sources: [Option<Source>; 2],
    /// Subtracted from the clock's position before adding a source's own offset,
    /// so the earliest-starting source (the one with the largest offset) is pinned
    /// to timeline position 0. Keeps a positive offset from cropping that source's
    /// lead-in instead of stretching the timeline. See `recompute_duration`.
    master_shift: Seconds,
    tools: Option<FfmpegTools>,
    /// Metadata prober (MediaInfo, else ffmpeg fallback), resolved once at startup.
    prober: Option<Box<dyn Prober>>,
    status: String,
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
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // Reuse eframe's wgpu device to build the compositor's GPU resources, and
        // stash them where the paint callbacks can reach them.
        let render_state = cc
            .wgpu_render_state
            .as_ref()
            .expect("Vicomp requires the wgpu backend");
        let resources = CompositorResources::new(&render_state.device, render_state.target_format);
        render_state
            .renderer
            .write()
            .callback_resources
            .insert(resources);

        let tools = FfmpegTools::locate();
        let prober = default_prober();
        let status = match &tools {
            Some(t) => format!("ffmpeg: {}", t.ffmpeg.display()),
            None => "ffmpeg not found on PATH — cannot open videos".to_string(),
        };

        Self {
            clock: PlaybackClock::new(0.0),
            sources: [None, None],
            master_shift: 0.0,
            tools,
            prober,
            status,
            time_edit: String::new(),
            info_expanded: false,
            settings_open: [false, false],
            offset_unit: [OffsetUnit::Seconds, OffsetUnit::Seconds],
            view_mode: ViewMode::default(),
            split: 0.5,
            view_mode_menu_open: false,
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
        let Some(tools) = self.tools.clone() else {
            self.status = "Cannot open: ffmpeg not found on PATH".to_string();
            return;
        };
        match FfmpegCliDecoder::open(tools, &path) {
            Ok(dec) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("?")
                    .to_string();
                // Metadata comes from the prober (MediaInfo); fall back to the
                // decoder's own decode-geometry info when no prober is available or
                // the probe fails, so the info bar always has valid numbers.
                let info = self
                    .prober
                    .as_ref()
                    .and_then(|p| p.probe(&path).ok())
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
                self.set_source(slot, Box::new(dec), info, name);
            }
            Err(e) => self.status = format!("Open {} failed: {e}", SLOT_NAMES[slot]),
        }
    }

    /// Install a decoder into `slot`. Keeps the clock position, so loading B
    /// doesn't restart A. Starts playback, so opening a video immediately plays it.
    fn set_source(&mut self, slot: usize, decoder: Box<dyn Decoder>, info: VideoInfo, name: String) {
        self.sources[slot] =
            Some(Source { decoder, info, name, current: None, offset: 0.0, offset_edit: 0.0 });
        self.recompute_duration();
        self.clock.play();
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
            .map(|s| s.decoder.info().duration - s.offset)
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
            .map(|s| s.decoder.info().fps)
            .fold(0.0_f64, f64::max);
        if max_fps > 0.0 {
            max_fps
        } else {
            25.0
        }
    }

    /// Pull, for every source, the frame that should be on screen at the current
    /// master time plus that source's offset.
    fn update_frames(&mut self) {
        let master = self.clock.now() - self.master_shift;
        for (slot, src) in self.sources.iter_mut().enumerate() {
            let Some(src) = src else { continue };
            let target = master + src.offset;
            let duration = src.decoder.info().duration;
            if target < 0.0 || target > duration {
                // Outside this source's own timeline — before its start (delayed by
                // a negative offset) or past its end (it's shorter than others) —
                // show black instead of freezing on the first/last frame.
                src.current = None;
                continue;
            }
            match src.decoder.frame_at(target) {
                Ok(Some(frame)) => src.current = Some(Arc::new(frame)),
                Ok(None) => {} // end of stream: keep last frame
                Err(e) => self.status = format!("{} decode error: {e}", SLOT_NAMES[slot]),
            }
        }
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
            });
        }

        self.update_frames();

        egui::Panel::top("toolbar").show(root, |ui| {
            const VIEW_BTN_WIDTH: f32 = 40.0;
            let row_h = ui.spacing().interact_size.y;
            let total_h = row_h * 2.0 + ui.spacing().item_spacing.y;

            ui.horizontal(|ui| {
                // View-mode button: left column, spanning the full height of the
                // two rows to its right (both the transport row and the seek row).
                let btn_resp = ui.add_sized(
                    [VIEW_BTN_WIDTH, total_h],
                    egui::Button::new("")
                        .fill(egui::Color32::from_black_alpha(130))
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(4.0),
                );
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

                ui.vertical(|ui| {
                    // Same manual-centering technique as the seek row below: a nested
                    // `ui.horizontal` always starts flush against the left edge, so the
                    // only way to center it is to precompute its total width up front
                    // and prepend a leading `add_space`. Centering now resolves against
                    // this `ui.vertical`'s width (panel width minus the view-mode
                    // button's column), not the whole panel.
                    const SPEED_SLIDER_WIDTH: f32 = 120.0;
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
                    // fixed_decimals(2) over the 0.1..=4.0 range keeps the value text a
                    // constant width, so this estimate doesn't jitter as speed changes.
                    let body_font = egui::TextStyle::Body.resolve(ui.style());
                    let body_w = |s: &str| {
                        ui.ctx().fonts_mut(|f| {
                            f.layout_no_wrap(s.to_string(), body_font.clone(), egui::Color32::WHITE).size().x
                        })
                    };
                    let value_w = body_w("0.00");
                    let label_w = body_w("speed");
                    const SEPARATOR_WIDTH: f32 = 6.0;
                    let spacing = ui.spacing().item_spacing.x;
                    let content_width = play_w
                        + restart_w
                        + back_w
                        + fwd_w
                        + SEPARATOR_WIDTH
                        + SPEED_SLIDER_WIDTH
                        + value_w
                        + label_w
                        + spacing * 7.0;
                    let pad = ((ui.available_width() - content_width) / 2.0).max(0.0);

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
                        ui.spacing_mut().slider_width = SPEED_SLIDER_WIDTH;
                        let mut rate = self.clock.rate();
                        if ui
                            .add(egui::Slider::new(&mut rate, 0.1..=4.0).text("speed").fixed_decimals(2))
                            .changed()
                        {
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
                    const SLIDER_WIDTH: f32 = 400.0;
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
                    let pad = ((ui.available_width() - content_width) / 2.0).max(0.0);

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
            });
        });

        egui::Panel::bottom("transport").show(root, |ui| {
            ui.horizontal(|ui| {
                ui.label(&self.status);
            });
        });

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
            let split_x = rect.left() + rect.width() * self.split;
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
                let info = src.decoder.info();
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
            let dragging_divider = view_mode == ViewMode::Split && {
                let x = rect.left() + rect.width() * self.split;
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

            for slot in 0..self.sources.len() {
                let pane = pane_at(slot);
                ui.painter().rect_filled(pane, 0.0, egui::Color32::from_gray(15));
                let drop_hover = dragging_files && drop_target == Some(slot);
                if self.sources[slot].is_none() {
                    // Hidden while the split divider is being dragged, along with
                    // the replace/gear/info overlays below, so nothing competes
                    // with the video for attention mid-drag.
                    if !dragging_divider {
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
                let info = src.decoder.info();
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
                                VideoCallback::new(slot, Some(frame), scale),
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
                                VideoCallback::new(slot, Some(frame), scale),
                            ));
                        }
                    }
                } else {
                    // The current timeline position falls outside this source.
                    ui.painter().text(
                        pane.center(),
                        egui::Align2::CENTER_CENTER,
                        "Video out of bounds",
                        egui::TextStyle::Body.resolve(ui.style()),
                        egui::Color32::from_gray(150),
                    );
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
                if ui.rect_contains_pointer(anchor) && !dragging_divider && has_room_for_replace {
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
                if !dragging_divider && has_room_for_gear && (ui.rect_contains_pointer(anchor) || self.settings_open[slot]) {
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
                        let panel_rect = egui::Rect::from_min_size(
                            egui::pos2(gear_rect.right() - 172.0, gear_rect.bottom() + 4.0),
                            egui::vec2(172.0, 52.0),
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
                if drop_hover {
                    ui.painter().rect_filled(
                        pane,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(70, 130, 180, 100),
                    );
                }

                if show_info && !dragging_divider {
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
                let x = rect.left() + rect.width() * self.split;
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
                // the user has stumbled onto its exact pixel line.
                if let Some(pointer) = ui.input(|i| i.pointer.hover_pos()) {
                    if rect.contains(pointer) {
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

        // Keep animating while playing.
        if self.clock.is_playing() {
            root.ctx().request_repaint();
        }
    }
}
