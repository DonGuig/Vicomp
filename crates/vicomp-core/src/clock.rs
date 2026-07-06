//! The master playback clock — the single source of truth for synchronization.
//!
//! Vicomp deliberately uses a **wall-clock-driven presentation time** as the sync
//! backbone rather than slaving to any one video or audio stream. Every source
//! derives which frame to display from this one clock plus its own offset, which
//! keeps N sources with arbitrary time offsets trivially consistent.

use std::time::Instant;

/// A position or duration on the media timeline, in seconds.
pub type Seconds = f64;

/// Wall-clock-driven master presentation clock.
///
/// While playing, the presentation time advances as `anchor_pts + elapsed * rate`.
/// While paused it holds `anchor_pts`. Any state change (play/pause/seek/rate) simply
/// re-anchors, so `now()` is always continuous.
#[derive(Debug, Clone)]
pub struct PlaybackClock {
    /// Presentation time (seconds) captured at `anchor_instant`.
    anchor_pts: Seconds,
    /// Wall-clock instant that `anchor_pts` was captured at. `None` while paused.
    anchor_instant: Option<Instant>,
    /// Playback speed multiplier (1.0 = realtime, 0.5 = half speed, 2.0 = double).
    rate: f64,
    /// Total timeline length; `now()` is clamped to `[0, duration]`.
    duration: Seconds,
}

impl PlaybackClock {
    /// Create a paused clock parked at time 0 with the given timeline duration.
    pub fn new(duration: Seconds) -> Self {
        Self {
            anchor_pts: 0.0,
            anchor_instant: None,
            rate: 1.0,
            duration: duration.max(0.0),
        }
    }

    /// Presentation time right now, using the real wall clock.
    pub fn now(&self) -> Seconds {
        self.now_at(Instant::now())
    }

    /// Presentation time as of an explicit wall-clock instant.
    ///
    /// Separated out so the time math is unit-testable without a real clock.
    /// `wall` must be `>=` the anchor instant (it always is for a monotonic clock).
    pub fn now_at(&self, wall: Instant) -> Seconds {
        let pts = match self.anchor_instant {
            Some(anchor) => {
                let elapsed = wall.saturating_duration_since(anchor).as_secs_f64();
                self.anchor_pts + elapsed * self.rate
            }
            None => self.anchor_pts,
        };
        pts.clamp(0.0, self.duration)
    }

    /// Whether the clock is currently advancing.
    pub fn is_playing(&self) -> bool {
        self.anchor_instant.is_some()
    }

    /// Start playback from the current position.
    pub fn play(&mut self) {
        self.play_at(Instant::now());
    }

    /// Start playback, re-anchoring to an explicit instant (testable form).
    pub fn play_at(&mut self, wall: Instant) {
        if self.anchor_instant.is_none() {
            // Re-anchor at the current position so no time jump occurs.
            self.anchor_pts = self.now_at(wall);
            self.anchor_instant = Some(wall);
        }
    }

    /// Pause, freezing the presentation time at its current value.
    pub fn pause(&mut self) {
        self.pause_at(Instant::now());
    }

    /// Pause as of an explicit instant (testable form).
    pub fn pause_at(&mut self, wall: Instant) {
        if self.anchor_instant.is_some() {
            self.anchor_pts = self.now_at(wall);
            self.anchor_instant = None;
        }
    }

    /// Toggle play/pause.
    pub fn toggle(&mut self) {
        if self.is_playing() {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Jump to an absolute presentation time (clamped to the timeline).
    pub fn seek(&mut self, pts: Seconds) {
        self.seek_at(pts, Instant::now());
    }

    /// Seek as of an explicit instant (testable form). Preserves play/pause state.
    pub fn seek_at(&mut self, pts: Seconds, wall: Instant) {
        self.anchor_pts = pts.clamp(0.0, self.duration);
        if self.anchor_instant.is_some() {
            self.anchor_instant = Some(wall);
        }
    }

    /// Current playback rate.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Set the playback rate, re-anchoring so the position is continuous.
    pub fn set_rate(&mut self, rate: f64) {
        self.set_rate_at(rate, Instant::now());
    }

    /// Set rate as of an explicit instant (testable form).
    pub fn set_rate_at(&mut self, rate: f64, wall: Instant) {
        if self.is_playing() {
            self.anchor_pts = self.now_at(wall);
            self.anchor_instant = Some(wall);
        }
        self.rate = rate;
    }

    /// Timeline length.
    pub fn duration(&self) -> Seconds {
        self.duration
    }

    /// Update the timeline length (e.g. once media durations are known).
    pub fn set_duration(&mut self, duration: Seconds) {
        self.duration = duration.max(0.0);
        // Re-clamp the anchor in case the timeline shrank below it.
        self.anchor_pts = self.anchor_pts.clamp(0.0, self.duration);
    }

    /// Presentation time to display for a source, given its alignment offset.
    ///
    /// `offset` is added to master time to get the source's own timeline position:
    /// a positive offset shows a *later* part of that source at the same master
    /// time (i.e. the source is nudged earlier onto the master timeline). This is
    /// the per-source knob used to line up two clips that don't start together.
    pub fn source_pts(&self, offset: Seconds) -> Seconds {
        self.now() + offset
    }

    /// Pause and step by `n` frames of a reference stream running at `fps`.
    /// Negative `n` steps backward. No-op if `fps` is not positive.
    pub fn step_frames(&mut self, n: i64, fps: f64) {
        if fps <= 0.0 {
            return;
        }
        self.pause();
        let target = self.anchor_pts + (n as f64) / fps;
        self.seek(target);
    }
}

/// Frame index (0-based) whose display interval contains `pts`, for a stream at
/// `fps`. Uses a small epsilon so a `pts` landing exactly on a frame boundary
/// (the common case when stepping) selects that frame rather than the previous one.
pub fn frame_index_at(pts: Seconds, fps: f64) -> i64 {
    if fps <= 0.0 {
        return 0;
    }
    let idx = (pts * fps + 1e-6).floor();
    idx.max(0.0) as i64
}

/// Presentation time at the start of frame `index` for a stream at `fps`.
pub fn frame_start_pts(index: i64, fps: f64) -> Seconds {
    if fps <= 0.0 {
        return 0.0;
    }
    index as f64 / fps
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
    }

    #[test]
    fn paused_clock_holds_position() {
        let clk = PlaybackClock::new(10.0);
        let t0 = Instant::now();
        approx(clk.now_at(t0), 0.0);
        approx(clk.now_at(t0 + Duration::from_secs(5)), 0.0);
    }

    #[test]
    fn playing_advances_at_rate() {
        let mut clk = PlaybackClock::new(100.0);
        let t0 = Instant::now();
        clk.play_at(t0);
        approx(clk.now_at(t0 + Duration::from_secs(2)), 2.0);
        clk.set_rate_at(2.0, t0 + Duration::from_secs(2));
        // After another 3s at 2x we should be at 2 + 6 = 8.
        approx(clk.now_at(t0 + Duration::from_secs(5)), 8.0);
    }

    #[test]
    fn pause_freezes_and_resume_is_continuous() {
        let mut clk = PlaybackClock::new(100.0);
        let t0 = Instant::now();
        clk.play_at(t0);
        clk.pause_at(t0 + Duration::from_secs(3));
        approx(clk.now_at(t0 + Duration::from_secs(9)), 3.0);
        clk.play_at(t0 + Duration::from_secs(9));
        approx(clk.now_at(t0 + Duration::from_secs(10)), 4.0);
    }

    #[test]
    fn now_is_clamped_to_timeline() {
        let mut clk = PlaybackClock::new(5.0);
        let t0 = Instant::now();
        clk.play_at(t0);
        approx(clk.now_at(t0 + Duration::from_secs(999)), 5.0);
    }

    #[test]
    fn seek_preserves_play_state() {
        let mut clk = PlaybackClock::new(100.0);
        let t0 = Instant::now();
        clk.play_at(t0);
        clk.seek_at(50.0, t0 + Duration::from_secs(1));
        assert!(clk.is_playing());
        approx(clk.now_at(t0 + Duration::from_secs(3)), 52.0);
    }

    #[test]
    fn source_offset_shifts_position() {
        let mut clk = PlaybackClock::new(100.0);
        clk.seek(10.0);
        // Master at 10; a source offset by +2 shows its 12s frame.
        approx(clk.source_pts(2.0), 12.0);
        approx(clk.source_pts(-3.0), 7.0);
    }

    #[test]
    fn frame_index_rounding() {
        // 24 fps: frame 0 spans [0, 1/24). Boundary lands on the new frame.
        assert_eq!(frame_index_at(0.0, 24.0), 0);
        assert_eq!(frame_index_at(0.5 / 24.0, 24.0), 0);
        assert_eq!(frame_index_at(1.0 / 24.0, 24.0), 1);
        assert_eq!(frame_index_at(23.0 / 24.0, 24.0), 23);
        // Exact boundary that would otherwise floor to 47 due to fp error.
        assert_eq!(frame_index_at(48.0 / 24.0, 24.0), 48);
    }

    #[test]
    fn frame_step_lands_on_frame_boundaries() {
        let mut clk = PlaybackClock::new(100.0);
        clk.seek(0.0);
        clk.step_frames(1, 25.0);
        approx(clk.now(), 1.0 / 25.0);
        assert!(!clk.is_playing());
        clk.step_frames(-1, 25.0);
        approx(clk.now(), 0.0);
    }
}
