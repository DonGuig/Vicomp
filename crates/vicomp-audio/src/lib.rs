//! Audio output for Vicomp.
//!
//! Plays one selectable source's audio, slaved to the master [`PlaybackClock`].
//! The clock is the wall-clock master (see `vicomp-core`); audio never becomes the
//! master — it follows.
//!
//! Pipeline: a **dedicated** `ffmpeg` subprocess (separate from the video decoders,
//! which run `-an`) decodes the active source to raw interleaved `f32le` PCM,
//! downmixed/upmixed to the device layout and resampled to the device rate by
//! ffmpeg itself (`-ac`/`-ar`) — so mono fans out and multichannel downmixes with
//! no channel-layout logic on our side. Only one ffmpeg runs at a time (the audible
//! source). A producer thread keeps a small ring buffer full; the cpal output
//! callback drains it at the device rate.
//!
//! ## Staying in sync
//! `PlaybackClock` and the audio device both advance at real wall-clock time, so
//! once aligned at a playback start / seek they stay aligned for the crystal's
//! lifetime (ppm drift, inaudible). We therefore hard-resync only on *discontinuities*
//! — a source switch, or the measured position drifting past a generous threshold
//! (which catches user seeks) — never per sample. `base_pts + consumed/sample_rate`
//! is the audio's own notion of "where it is"; the UI thread compares that to the
//! master-derived `expected_pts` each frame and reseeks ffmpeg when they part.
//!
//! Audio is produced **only at 1× speed and while playing**: the app passes
//! `playing = is_playing() && rate == 1.0`, and at any other rate the stream is
//! silenced with its position frozen, so returning to 1× resumes cleanly.

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};

/// Seconds of PCM the producer keeps buffered ahead of the callback. This is a
/// decode-ahead cushion against underruns only — it does **not** add sync latency,
/// since the play position is measured by frames actually drained, not by how far
/// ahead we've decoded.
const BUFFER_SECONDS: f64 = 0.5;

/// Feed-forward compensation for ffmpeg's spawn-to-first-sample latency: we seek
/// this far *ahead* of the master position so that by the time the first decoded
/// samples reach the speakers they line up with the picture. Approximate and
/// tunable; being off by a little just leaves a small constant offset, well inside
/// [`DRIFT_THRESHOLD`], so it never induces reseek oscillation.
const SEEK_LATENCY_COMP: f64 = 0.12;

/// How far the audio position may drift from the master before we hard-resync.
/// Generous on purpose: it must catch genuine seeks without firing on the normal
/// post-seek spawn latency (≈ [`SEEK_LATENCY_COMP`]).
const DRIFT_THRESHOLD: f64 = 0.20;

/// After commanding a reseek, suppress further drift-triggered reseeks for this
/// long, giving the producer time to kill/respawn ffmpeg and prime the buffer.
/// Prevents a burst of duplicate seeks while the position reads stale.
const SETTLE: Duration = Duration::from_millis(600);

/// Convert a gain in decibels to a linear multiplier. `db <= MIN_DB` (the slider's
/// bottom, shown as −∞) maps to exactly 0.0 so the source is truly silent.
pub const MIN_DB: f32 = -60.0;

/// Linear gain for a decibel value; `<= MIN_DB` is hard mute (0.0).
pub fn db_to_gain(db: f32) -> f32 {
    if db <= MIN_DB {
        0.0
    } else {
        10f32.powf(db / 20.0)
    }
}

/// The source whose audio should currently play, plus what's needed to decode it.
#[derive(Clone)]
pub struct ActiveSource {
    /// Compositor slot (0 = A, 1 = B) — part of the identity so switching panes
    /// that happen to point at the same file still forces a reseek.
    pub slot: usize,
    /// The media file to decode audio from.
    pub media: PathBuf,
    /// The ffmpeg binary to decode with (the app's resolved ffmpeg).
    pub ffmpeg: PathBuf,
}

/// Command from the UI thread to the producer thread.
enum Cmd {
    /// (Re)spawn ffmpeg for `media` seeking to `pts`; the buffer is reset to start
    /// there. Sent on a source switch or a resync.
    Seek { ffmpeg: PathBuf, media: PathBuf, pts: f64 },
    /// Stop decoding and go silent (no active source).
    Stop,
}

/// Interleaved PCM ready to play, plus the play-position bookkeeping. Guarded by a
/// single mutex shared between the producer (fills / resets it) and the audio
/// callback (drains it). The UI thread only reads `base_pts`/`consumed`.
struct Pcm {
    /// Interleaved samples at the stream's channel count and the device sample rate.
    buf: VecDeque<f32>,
    /// Source-timeline pts of the sample-frame at `consumed == 0` (the last seek target).
    base_pts: f64,
    /// Sample-frames drained by the callback since the last seek. `base_pts +
    /// consumed / sample_rate` is the audio's current position on the source timeline.
    consumed: u64,
}

struct Shared {
    pcm: Mutex<Pcm>,
    /// Output gate: when false the callback emits silence and does not drain (so the
    /// position freezes across a pause or a non-1× stretch).
    playing: AtomicBool,
    /// Linear gain for the active source, as `f32` bits.
    gain_bits: AtomicU32,
}

/// Audio output engine: owns the device stream and the decode producer, and keeps
/// the played position locked to the master clock. Created once and driven with
/// [`AudioEngine::update`] every frame. Lives on the UI thread (the cpal `Stream`
/// is not `Send`).
pub struct AudioEngine {
    // Dropped last-ish; kept alive so the device keeps calling back.
    _stream: cpal::Stream,
    shared: Arc<Shared>,
    tx: Option<Sender<Cmd>>,
    producer: Option<JoinHandle<()>>,
    sample_rate: f64,
    // --- UI-thread sync bookkeeping ---
    /// Identity of the source we last commanded (slot + path), for switch detection.
    active: Option<(usize, PathBuf)>,
    /// Reseek debounce deadline (see [`SETTLE`]).
    settle_until: Option<Instant>,
}

impl AudioEngine {
    /// Open the default output device and start the (idle) producer. Returns `None`
    /// if there's no usable output device — the app then simply runs without sound.
    pub fn new() -> Option<Self> {
        let host = cpal::default_host();
        let device = host.default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let sample_format = supported.sample_format();
        let config = supported.config();
        let sample_rate = config.sample_rate as f64;
        let device_channels = config.channels as usize;
        // We only ever produce stereo (or mono on a mono device); extra device
        // channels are left silent. `stream_channels` is what ffmpeg emits.
        let stream_channels = device_channels.clamp(1, 2);

        let shared = Arc::new(Shared {
            pcm: Mutex::new(Pcm {
                buf: VecDeque::new(),
                base_pts: 0.0,
                consumed: 0,
            }),
            playing: AtomicBool::new(false),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
        });

        let stream = build_stream(
            &device,
            &config,
            sample_format,
            Arc::clone(&shared),
            device_channels,
            stream_channels,
        )?;
        stream.play().ok()?;

        let (tx, rx) = mpsc::channel::<Cmd>();
        let target_samples = (BUFFER_SECONDS * sample_rate * stream_channels as f64) as usize;
        let prod_shared = Arc::clone(&shared);
        let sr = config.sample_rate;
        let producer = std::thread::Builder::new()
            .name("vicomp-audio".into())
            .spawn(move || producer_loop(rx, prod_shared, sr, stream_channels, target_samples))
            .ok()?;

        Some(Self {
            _stream: stream,
            shared,
            tx: Some(tx),
            producer: Some(producer),
            sample_rate,
            active: None,
            settle_until: None,
        })
    }

    /// Drive the engine for one frame. `active` is the source to play (or `None` to
    /// go silent), `expected_pts` its master-derived position, `playing` whether to
    /// emit sound (the app passes `is_playing() && rate == 1.0`), and `gain` the
    /// linear volume of the active source.
    pub fn update(&mut self, active: Option<ActiveSource>, expected_pts: f64, playing: bool, gain: f32) {
        self.shared.gain_bits.store(gain.to_bits(), Ordering::Relaxed);
        let want_play = playing && active.is_some();
        self.shared.playing.store(want_play, Ordering::Relaxed);

        let Some(a) = active else {
            if self.active.is_some() {
                let _ = self.send(Cmd::Stop);
                self.active = None;
                self.settle_until = None;
            }
            return;
        };

        // Muted (paused, or rate ≠ 1×): hold position and defer any resync until we
        // resume, so a pause/step doesn't tear down and respawn ffmpeg. On resume the
        // drift check below re-locks if the clock moved meanwhile.
        if !want_play {
            return;
        }

        let switch = self.active.as_ref().map(|(s, p)| *s != a.slot || p != &a.media).unwrap_or(true);
        let now = Instant::now();
        let settling = self.settle_until.is_some_and(|t| now < t);
        let actual = {
            let p = self.shared.pcm.lock().unwrap();
            p.base_pts + p.consumed as f64 / self.sample_rate
        };
        if resync_needed(switch, settling, expected_pts, actual, DRIFT_THRESHOLD) {
            let seek = (expected_pts + SEEK_LATENCY_COMP).max(0.0);
            let _ = self.send(Cmd::Seek {
                ffmpeg: a.ffmpeg.clone(),
                media: a.media.clone(),
                pts: seek,
            });
            self.active = Some((a.slot, a.media));
            self.settle_until = Some(now + SETTLE);
        }
    }

    fn send(&self, cmd: Cmd) -> Result<(), ()> {
        self.tx.as_ref().ok_or(())?.send(cmd).map_err(|_| ())
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        // Drop the sender first so the producer's recv unblocks and it kills ffmpeg,
        // then join it so the subprocess is gone before we return.
        self.tx = None;
        if let Some(h) = self.producer.take() {
            let _ = h.join();
        }
    }
}

/// Pure resync decision, factored out for testing. `playing` is handled by the
/// caller (we never reach here while muted). A source switch always resyncs; during
/// the settle window drift is ignored; otherwise resync when drift exceeds `threshold`.
fn resync_needed(switch: bool, settling: bool, expected: f64, actual: f64, threshold: f64) -> bool {
    if switch {
        return true;
    }
    if settling {
        return false;
    }
    (expected - actual).abs() > threshold
}

/// Build the output stream for the device's sample format, dispatching to a
/// monomorphized callback. Returns `None` if the format is unsupported here.
fn build_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: SampleFormat,
    shared: Arc<Shared>,
    device_channels: usize,
    stream_channels: usize,
) -> Option<cpal::Stream> {
    match format {
        SampleFormat::F32 => output_stream::<f32>(device, config, shared, device_channels, stream_channels),
        SampleFormat::I16 => output_stream::<i16>(device, config, shared, device_channels, stream_channels),
        SampleFormat::U16 => output_stream::<u16>(device, config, shared, device_channels, stream_channels),
        // Fall back to trying f32 for any other format; on the target platforms the
        // default output config is virtually always one of the above.
        _ => output_stream::<f32>(device, config, shared, device_channels, stream_channels),
    }
}

fn output_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    shared: Arc<Shared>,
    device_channels: usize,
    stream_channels: usize,
) -> Option<cpal::Stream>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let silence = T::from_sample(0.0f32);
    device
        .build_output_stream(
            *config,
            move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
                let playing = shared.playing.load(Ordering::Relaxed);
                if !playing {
                    for s in out.iter_mut() {
                        *s = silence;
                    }
                    return;
                }
                let gain = f32::from_bits(shared.gain_bits.load(Ordering::Relaxed));
                let mut p = shared.pcm.lock().unwrap();
                for frame in out.chunks_mut(device_channels) {
                    if p.buf.len() >= stream_channels {
                        for (ch, slot) in frame.iter_mut().enumerate() {
                            let v = if ch < stream_channels {
                                p.buf.pop_front().unwrap_or(0.0) * gain
                            } else {
                                0.0
                            };
                            *slot = T::from_sample(v);
                        }
                        // Count only real frames played, so the position tracks
                        // content even across a brief underrun.
                        p.consumed += 1;
                    } else {
                        // Underrun: silence, don't advance the position.
                        for slot in frame.iter_mut() {
                            *slot = silence;
                        }
                    }
                }
            },
            |err| eprintln!("vicomp-audio stream error: {err}"),
            None,
        )
        .ok()
}

/// Decode loop: owns at most one ffmpeg child, keeps `shared.pcm.buf` topped up, and
/// reacts to [`Cmd`]s. Blocks on the command channel while idle (no child), so it
/// costs nothing until audio is asked for.
fn producer_loop(rx: Receiver<Cmd>, shared: Arc<Shared>, sample_rate: u32, stream_channels: usize, target_samples: usize) {
    let mut child: Option<Child> = None;
    let mut reader: Option<std::process::ChildStdout> = None;
    // Bytes left over from a read that didn't land on an f32 boundary.
    let mut carry: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];

    loop {
        // When there's nothing to read, block for the next command. Otherwise poll.
        let cmd = if reader.is_none() {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break, // sender dropped → shut down
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        };

        if let Some(cmd) = cmd {
            let cmd = latest(cmd, &rx);
            match cmd {
                Cmd::Stop => {
                    kill(&mut child);
                    reader = None;
                    carry.clear();
                    let mut p = shared.pcm.lock().unwrap();
                    p.buf.clear();
                    p.base_pts = 0.0;
                    p.consumed = 0;
                }
                Cmd::Seek { ffmpeg, media, pts } => {
                    kill(&mut child);
                    carry.clear();
                    {
                        let mut p = shared.pcm.lock().unwrap();
                        p.buf.clear();
                        p.base_pts = pts;
                        p.consumed = 0;
                    }
                    match spawn_ffmpeg(&ffmpeg, &media, pts, sample_rate, stream_channels) {
                        Ok((c, r)) => {
                            child = Some(c);
                            reader = Some(r);
                        }
                        Err(_) => {
                            child = None;
                            reader = None; // couldn't decode → silence
                        }
                    }
                }
            }
            continue;
        }

        // No command pending and we have a reader: fill the buffer.
        let len = shared.pcm.lock().unwrap().buf.len();
        if len >= target_samples {
            std::thread::sleep(Duration::from_millis(4));
            continue;
        }
        let r = reader.as_mut().unwrap();
        match r.read(&mut tmp) {
            Ok(0) => {
                // End of this source's audio — stop reading, let the buffer drain out.
                kill(&mut child);
                reader = None;
            }
            Ok(n) => {
                carry.extend_from_slice(&tmp[..n]);
                let whole = carry.len() - (carry.len() % 4);
                if whole > 0 {
                    // Decode outside the lock, then extend once, so the audio
                    // callback's lock hold stays as short as possible.
                    let samples: Vec<f32> = carry[..whole]
                        .chunks_exact(4)
                        .map(|ch| f32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]))
                        .collect();
                    carry.drain(..whole);
                    shared.pcm.lock().unwrap().buf.extend(samples);
                }
            }
            Err(_) => {
                kill(&mut child);
                reader = None;
            }
        }
    }

    kill(&mut child);
}

/// Collapse a burst of queued commands to the most recent, so a flurry of resyncs
/// only respawns ffmpeg once.
fn latest(first: Cmd, rx: &Receiver<Cmd>) -> Cmd {
    let mut cmd = first;
    while let Ok(next) = rx.try_recv() {
        cmd = next;
    }
    cmd
}

fn kill(child: &mut Option<Child>) {
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Spawn a dedicated audio-only ffmpeg, seeking to `pts` and emitting interleaved
/// `f32le` at the device rate and `channels` (ffmpeg does the down/upmix). Returns
/// the child and its stdout for the read loop.
fn spawn_ffmpeg(
    ffmpeg: &PathBuf,
    media: &PathBuf,
    pts: f64,
    sample_rate: u32,
    channels: usize,
) -> std::io::Result<(Child, std::process::ChildStdout)> {
    let ss = pts.max(0.0);
    let mut cmd = Command::new(ffmpeg);
    // No terminal window per spawn in a packaged build; see `tool_command` in
    // vicomp-decode, which this crate deliberately doesn't depend on.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .args(["-nostdin", "-loglevel", "error"])
        // `-ss` before `-i`: fast, accurate seek in modern ffmpeg (same as video path).
        .args(["-ss", &format!("{ss:.6}")])
        .arg("-i")
        .arg(media)
        .args([
            "-vn",
            "-ac",
            &channels.to_string(),
            "-ar",
            &sample_rate.to_string(),
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("ffmpeg produced no stdout"))?;
    Ok((child, stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_to_gain_maps_reference_points() {
        assert!((db_to_gain(0.0) - 1.0).abs() < 1e-6); // unity
        assert!((db_to_gain(-6.0) - 0.501_187).abs() < 1e-4); // ≈ half amplitude
        assert!((db_to_gain(12.0) - 3.981_07).abs() < 1e-3); // +12 dB boost
        assert_eq!(db_to_gain(MIN_DB), 0.0); // −∞ → hard mute
        assert_eq!(db_to_gain(MIN_DB - 10.0), 0.0);
    }

    #[test]
    fn resync_on_switch_regardless_of_settle_or_drift() {
        assert!(resync_needed(true, true, 5.0, 5.0, 0.2));
    }

    #[test]
    fn no_resync_while_settling() {
        assert!(!resync_needed(false, true, 5.0, 10.0, 0.2));
    }

    #[test]
    fn resync_only_past_threshold() {
        assert!(!resync_needed(false, false, 5.0, 5.1, 0.2)); // within threshold
        assert!(resync_needed(false, false, 5.0, 5.3, 0.2)); // beyond threshold (a seek)
    }
}
