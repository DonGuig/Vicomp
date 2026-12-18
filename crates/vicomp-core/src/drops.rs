//! Deciding when playback is dropping frames.

use std::time::{Duration, Instant};

use crate::{frame_index_at, Seconds};

/// Counts the frames one source fails to show during steady playback.
///
/// Frames go missing in two places, and only the caller can see the first: the
/// decoder falls behind, so frames that were asked for are never shown (passed in as
/// `undisplayed`); or the UI itself is late, so frames are never even asked for
/// (worked out here, from how far the target moved between two passes).
///
/// Skips that aren't a performance problem are left out: a seek, a pause, the time a
/// decoder needs to get going afterwards, and frames a display can't show anyway
/// (60 fps at 2x on a 60 Hz screen).
#[derive(Debug, Clone, Default)]
pub struct DropMeter {
    last: Option<(Instant, Seconds)>,
    /// When the current uninterrupted stretch of playback began.
    steady_since: Option<Instant>,
    window_start: Option<Instant>,
    dropped: u32,
}

/// How long after a start or a seek to look away: the decoder is respawning and
/// catching up, and reporting that would flag every single seek.
const GRACE: Duration = Duration::from_secs(1);
/// How often drops are reported.
const WINDOW: Duration = Duration::from_secs(1);
/// A pass later than this is a stall. Between a 60 Hz frame (17 ms) and two of them.
const LATE_PASS: Duration = Duration::from_millis(25);
/// A gap this long isn't slowness: the window was hidden, or a file dialog was open.
const SUSPENDED: Duration = Duration::from_millis(500);
/// Slack when comparing the target with where steady playback should have put it.
const JUMP: Seconds = 0.05;

impl DropMeter {
    /// Forget the current stretch, e.g. because playback paused.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Call once per UI pass while the source is playing. Returns the number of
    /// frames dropped over the last second, when there were any, once a second.
    pub fn observe(&mut self, now: Instant, target: Seconds, rate: f64, fps: f64, undisplayed: u32) -> Option<u32> {
        let previous = self.last.replace((now, target));
        let steady = previous.is_some_and(|(then, from)| {
            let dt = now.saturating_duration_since(then);
            dt <= SUSPENDED && (target - (from + dt.as_secs_f64() * rate)).abs() <= JUMP
        });
        let (Some((then, from)), true) = (previous, steady) else {
            self.steady_since = Some(now);
            self.window_start = None;
            self.dropped = 0;
            return None;
        };
        if self.steady_since.is_some_and(|since| now.saturating_duration_since(since) < GRACE) {
            return None;
        }

        let window_start = *self.window_start.get_or_insert(now);
        self.dropped += undisplayed;
        if now.saturating_duration_since(then) > LATE_PASS {
            let skipped = frame_index_at(target, fps) - frame_index_at(from, fps) - 1;
            self.dropped += skipped.max(0) as u32;
        }
        if now.saturating_duration_since(window_start) < WINDOW {
            return None;
        }
        self.window_start = Some(now);
        Some(std::mem::take(&mut self.dropped)).filter(|&n| n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays `secs` of steady passes `pass_ms` apart and totals what is reported.
    fn play(meter: &mut DropMeter, start: Instant, secs: f64, pass_ms: f64, rate: f64, fps: f64, undisplayed: u32) -> u32 {
        let passes = (secs * 1000.0 / pass_ms) as u32;
        (0..=passes)
            .filter_map(|i| {
                let t = f64::from(i) * pass_ms / 1000.0;
                meter.observe(start + Duration::from_secs_f64(t), t * rate, rate, fps, undisplayed)
            })
            .sum()
    }

    #[test]
    fn smooth_playback_reports_nothing() {
        for (rate, fps) in [(1.0, 24.0), (1.0, 60.0), (2.0, 60.0), (0.5, 25.0)] {
            let n = play(&mut DropMeter::default(), Instant::now(), 5.0, 1000.0 / 60.0, rate, fps, 0);
            assert_eq!(n, 0, "rate {rate} fps {fps}");
        }
    }

    #[test]
    fn frames_the_decoder_never_delivered_are_reported() {
        // One lost per pass, 20 passes a second, two whole windows after the grace.
        let n = play(&mut DropMeter::default(), Instant::now(), 3.0, 50.0, 1.0, 20.0, 1);
        assert!((40..=42).contains(&n), "{n}");
    }

    #[test]
    fn a_slow_ui_is_reported_even_if_the_decoder_keeps_up() {
        // 10 passes a second showing a 50 fps source: 4 of every 5 frames are lost.
        let n = play(&mut DropMeter::default(), Instant::now(), 3.0, 100.0, 1.0, 50.0, 0);
        assert!((76..=88).contains(&n), "{n}");
    }

    #[test]
    fn a_seek_restarts_the_grace_period() {
        let (mut m, t0) = (DropMeter::default(), Instant::now());
        play(&mut m, t0, 3.0, 16.0, 1.0, 25.0, 0);
        // Jump ahead, then lose frames while the decoder respawns.
        for i in 0..50 {
            let dt = f64::from(i) * 0.016;
            let got = m.observe(t0 + Duration::from_secs_f64(3.016 + dt), 60.0 + dt, 1.0, 25.0, 3);
            assert_eq!(got, None);
        }
    }

    #[test]
    fn a_long_gap_is_a_suspension_not_a_drop() {
        let (mut m, t0) = (DropMeter::default(), Instant::now());
        play(&mut m, t0, 3.0, 16.0, 1.0, 25.0, 0);
        // The window was hidden for 5 s while the clock ran on.
        assert_eq!(m.observe(t0 + Duration::from_secs(8), 8.0, 1.0, 25.0, 0), None);
        assert_eq!(m.observe(t0 + Duration::from_millis(8016), 8.016, 1.0, 25.0, 0), None);
    }
}
