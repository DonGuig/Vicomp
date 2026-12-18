//! A background decode thread per source, so blocking [`Decoder::frame_at`] calls
//! (subprocess reseeks, heavy 4K decodes) never block the caller. This fulfills the
//! promise in [`Decoder`]'s own doc comment ("the app runs each decoder on its own
//! worker thread"), which previously had no implementation anywhere.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use vicomp_core::Seconds;

use crate::{Decoder, Frame};

#[derive(Default)]
struct WorkerState {
    frame: Option<Arc<Frame>>,
    /// Whether `frame` has been picked up since it landed.
    seen: bool,
    error: Option<String>,
    dropped: u32,
}

/// Runs a [`Decoder`] on its own thread, decoupling blocking `frame_at` calls from
/// whatever thread requests frames. [`request`](Self::request) is non-blocking and
/// coalesces: a burst of requests (e.g. the wall clock racing ahead while a seek is
/// mid-flight) collapses to just the newest target, so the worker never wastes time
/// decoding frames the caller has already moved past — this is what fixes a seek
/// during playback turning into a multi-second catch-up stutter.
pub struct FrameWorker {
    /// `Some` for the worker's entire life; `Drop` takes it to close the channel
    /// (ending the worker's `recv` loop) before joining the thread.
    tx: Option<Sender<Seconds>>,
    shared: Arc<Mutex<WorkerState>>,
    handle: Option<JoinHandle<()>>,
}

impl FrameWorker {
    /// Spawns the worker thread, taking ownership of `decoder`. `wake` is called (from
    /// the worker thread) after each decoded frame or error, so the caller can e.g.
    /// request a UI repaint — it must be cheap and non-blocking.
    pub fn spawn(mut decoder: Box<dyn Decoder>, wake: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<Seconds>();
        let shared = Arc::new(Mutex::new(WorkerState::default()));
        let shared_worker = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("vicomp-decode".into())
            .spawn(move || {
                let mut last_pts = None;
                // Blocks here when idle (no busy-spin); ends when `tx` is dropped.
                while let Ok(first) = rx.recv() {
                    let (target, superseded) = coalesce_latest(first, &rx);
                    match decoder.frame_at(target) {
                        Ok(Some(frame)) => {
                            let mut state = shared_worker.lock().unwrap();
                            // The same frame again means the stream has ended, where
                            // unserved requests had nothing to show anyway.
                            if last_pts.replace(frame.pts) != Some(frame.pts) {
                                let overwritten = u32::from(state.frame.is_some() && !state.seen);
                                state.dropped += superseded + overwritten;
                                state.seen = false;
                            }
                            state.frame = Some(Arc::new(frame));
                            state.error = None;
                            drop(state);
                            wake();
                        }
                        // EOS: leave whatever frame is already resident on screen.
                        Ok(None) => {}
                        Err(e) => {
                            let mut state = shared_worker.lock().unwrap();
                            // Withdraw the frame, or it would stay up as if paused.
                            state.frame = None;
                            state.error = Some(e.to_string());
                            drop(state);
                            wake();
                        }
                    }
                }
            })
            .expect("failed to spawn decode thread");
        Self { tx: Some(tx), shared, handle: Some(handle) }
    }

    /// Requests the frame at `target`. Non-blocking — safe to call every UI pass, even
    /// redundantly; the worker only ever decodes whichever request is newest by the
    /// time it's free to pick one up (see [`coalesce_latest`]).
    pub fn request(&self, target: Seconds) {
        // `tx` is `Some` for the entire life of `self` (only `Drop` clears it, and no
        // method can run after that), so a failed send here would mean the worker
        // thread panicked — nothing this caller can usefully do about that.
        let _ = self.tx.as_ref().expect("tx is only cleared in Drop").send(target);
    }

    /// The most recently decoded frame, if the worker has produced one yet. Returns
    /// the same `Arc` on repeated calls until a new frame lands — cheap to call every
    /// UI pass regardless (just a refcount bump), since callers compare pts/identity
    /// against what they're already displaying.
    pub fn take_frame(&self) -> Option<Arc<Frame>> {
        let mut state = self.shared.lock().unwrap();
        state.seen = true;
        state.frame.clone()
    }

    /// Frames requested but never shown since the last call, because a newer request
    /// or frame overtook them. Only a sign of trouble during steady playback: a seek
    /// overtakes requests by design (see [`vicomp_core::DropMeter`]).
    pub fn take_dropped(&self) -> u32 {
        std::mem::take(&mut self.shared.lock().unwrap().dropped)
    }

    /// Drains any pending decode error — each one is returned exactly once.
    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().unwrap().error.take()
    }
}

impl Drop for FrameWorker {
    fn drop(&mut self) {
        // Dropping the sender makes the worker's `rx.recv()` return `Err`, ending its
        // loop and dropping `decoder` (which kills its ffmpeg child, if any, via
        // `FfmpegCliDecoder`'s own `Drop`) before we join.
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Drains `rx` down to whichever value is newest, starting from `first` (the value
/// that woke the receiver), and counts how many were passed over. A free function, not a method, so the actual fix for
/// "seeking mid-playback stutters" is unit-testable without spinning up a thread.
fn coalesce_latest(first: Seconds, rx: &Receiver<Seconds>) -> (Seconds, u32) {
    let (mut latest, mut superseded) = (first, 0);
    while let Ok(next) = rx.try_recv() {
        latest = next;
        superseded += 1;
    }
    (latest, superseded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn coalesce_latest_drains_to_newest_queued_value() {
        let (tx, rx) = mpsc::channel();
        tx.send(2.0).unwrap();
        tx.send(3.0).unwrap();
        assert_eq!(coalesce_latest(1.0, &rx), (3.0, 2));
    }

    #[test]
    fn coalesce_latest_returns_first_when_queue_is_empty() {
        let (_tx, rx) = mpsc::channel();
        assert_eq!(coalesce_latest(5.0, &rx), (5.0, 0));
    }

    /// End-to-end: a real background thread decoding a `SyntheticDecoder`, proving
    /// requests are served asynchronously, `wake` fires, and a later request
    /// supersedes an earlier one without the caller ever blocking.
    #[test]
    fn worker_decodes_asynchronously_and_wakes() {
        let dec = crate::SyntheticDecoder::new(64, 48, 25.0, 10.0);
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);
        let worker = FrameWorker::spawn(Box::new(dec), move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        });

        worker.request(1.0);
        let frame = poll_until_some(|| worker.take_frame());
        assert!((frame.pts - 1.0).abs() < 1e-6);
        assert!(wakes.load(Ordering::SeqCst) >= 1);

        worker.request(2.0);
        let frame2 = poll_until_some(|| worker.take_frame().filter(|f| (f.pts - 2.0).abs() < 1e-6));
        assert!((frame2.pts - 2.0).abs() < 1e-6);

        drop(worker); // must not panic or hang
    }

    /// Polls `f` until it returns `Some`, for asserting on the async worker's output
    /// without a fixed sleep (which would be either flaky or needlessly slow).
    fn poll_until_some<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for worker");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
