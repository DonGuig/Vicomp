//! Vicomp — side-by-side video comparison. Phase 0 vertical slice: open one video
//! (via a user-supplied ffmpeg) or a synthetic test pattern, and play it back
//! through the wgpu YUV compositor, driven by the master clock.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use eframe::egui;
use vicomp_core::{PlaybackClock, Seconds};
use vicomp_decode::ffmpeg_cli::{FfmpegCliDecoder, FfmpegTools};
use vicomp_decode::{Decoder, Frame, SyntheticDecoder};
use vicomp_render::{fit_quad_scale, CompositorResources, VideoCallback};

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("Vicomp")
            .with_inner_size([1100.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native("Vicomp", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

struct App {
    clock: PlaybackClock,
    decoder: Option<Box<dyn Decoder>>,
    fps: f64,
    current: Option<Arc<Frame>>,
    tools: Option<FfmpegTools>,
    status: String,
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
        let status = match &tools {
            Some(t) => format!(
                "ffmpeg: {}{}",
                t.ffmpeg.display(),
                if t.ffprobe.is_none() { "  (ffprobe not found — using ffmpeg probe)" } else { "" }
            ),
            None => "ffmpeg not found on PATH — only the test pattern is available".to_string(),
        };

        Self {
            clock: PlaybackClock::new(0.0),
            decoder: None,
            fps: 25.0,
            current: None,
            tools,
            status,
        }
    }

    fn load_synthetic(&mut self) {
        let dec = SyntheticDecoder::new(1280, 720, 25.0, 60.0);
        self.set_decoder(Box::new(dec));
        self.status = "Loaded synthetic test pattern (1280×720 @ 25fps)".to_string();
    }

    fn open_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Video", &["mp4", "mov", "mkv", "m4v", "avi", "webm", "mxf"])
            .pick_file()
        else {
            return;
        };
        let Some(tools) = self.tools.clone() else {
            self.status = "Cannot open: ffmpeg not found on PATH".to_string();
            return;
        };
        match FfmpegCliDecoder::open(tools, &path) {
            Ok(dec) => {
                let info = dec.info().clone();
                self.status = format!(
                    "{}  —  {}×{} @ {:.3}fps  {}  {:.1}s",
                    path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                    info.width, info.height, info.fps, info.codec, info.duration
                );
                self.set_decoder(Box::new(dec));
            }
            Err(e) => self.status = format!("Open failed: {e}"),
        }
    }

    fn set_decoder(&mut self, dec: Box<dyn Decoder>) {
        let info = dec.info();
        self.fps = info.fps;
        self.clock = PlaybackClock::new(info.duration.max(1.0 / info.fps));
        self.decoder = Some(dec);
        self.current = None;
    }

    /// Pull the frame that should be on screen for the current clock position.
    fn update_frame(&mut self) {
        let Some(dec) = self.decoder.as_mut() else { return };
        let target: Seconds = self.clock.now();
        match dec.frame_at(target) {
            Ok(Some(frame)) => self.current = Some(Arc::new(frame)),
            Ok(None) => {} // end of stream: keep last frame
            Err(e) => self.status = format!("Decode error: {e}"),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.update_frame();

        egui::Panel::top("toolbar").show(root, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Open…").clicked() {
                    self.open_file();
                }
                if ui.button("Test pattern").clicked() {
                    self.load_synthetic();
                }
                ui.separator();

                let playing = self.clock.is_playing();
                if ui.button(if playing { "⏸" } else { "▶" }).clicked() {
                    self.clock.toggle();
                }
                if ui.button("⏮").clicked() {
                    self.clock.seek(0.0);
                }
                if ui.button("−1f").clicked() {
                    self.clock.step_frames(-1, self.fps);
                }
                if ui.button("+1f").clicked() {
                    self.clock.step_frames(1, self.fps);
                }

                ui.separator();
                let mut rate = self.clock.rate();
                if ui
                    .add(egui::Slider::new(&mut rate, 0.1..=4.0).text("speed").fixed_decimals(2))
                    .changed()
                {
                    self.clock.set_rate(rate);
                }
            });
        });

        egui::Panel::bottom("transport").show(root, |ui| {
            let dur = self.clock.duration().max(1e-6);
            let mut pos = self.clock.now();
            let resp = ui.add(
                egui::Slider::new(&mut pos, 0.0..=dur)
                    .show_value(false)
                    .text(format!("{:>7.2}s / {:.2}s", self.clock.now(), dur)),
            );
            if resp.changed() {
                self.clock.seek(pos);
            }
            ui.label(&self.status);
        });

        egui::CentralPanel::default().show(root, |ui| {
            let rect = ui.available_rect_before_wrap();
            ui.painter().rect_filled(rect, 0.0, egui::Color32::from_gray(18));
            if let Some(frame) = &self.current {
                let rect_aspect = rect.width() / rect.height().max(1.0);
                let video_aspect = frame.width as f32 / frame.height.max(1) as f32;
                let scale = fit_quad_scale(rect_aspect, video_aspect);
                // Always hand the frame over; the compositor skips re-uploading an
                // already-resident pts, so this is cheap on repeated repaints.
                ui.painter().add(eframe::egui_wgpu::Callback::new_paint_callback(
                    rect,
                    VideoCallback::new(0, Some(frame.clone()), scale),
                ));
            } else {
                ui.centered_and_justified(|ui| {
                    ui.label("Open a video or load the test pattern to begin.");
                });
            }
        });

        // Keep animating while playing.
        if self.clock.is_playing() {
            root.ctx().request_repaint();
        }
    }
}
