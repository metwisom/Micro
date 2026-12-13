//! One decoder feeds two device clocks. The virtual mic is the playback clock.
//! Keep one second ahead for decoding and one second behind for the local output.

use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock, RwLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

const RATE: usize = 48_000;
const CAPACITY: usize = 2 * RATE;
// Keep a reserve inside the one-second history while a late headphone driver starts.
const HEADPHONE_START_MS: u64 = 750;
const HEADPHONE_HISTORY: f64 = RATE as f64 * HEADPHONE_START_MS as f64 / 1000.0;
const HEADPHONE_STALL: f64 = RATE as f64 * 0.150;
// A slightly faster headphone clock can ask for its next block before the cable.
// Only decoded samples can be read ahead, and never before the first main block.
const HEADPHONE_AHEAD: f64 = RATE as f64 * 0.030;
const MAX_RATE_CORRECTION: f64 = 0.001; // ±0.1%, less than two musical cents.

/// Only tracks registered by the native library can be opened by the player.
#[derive(Default)]
pub(crate) struct Library {
    next: u64,
    pub paths: HashMap<u64, PathBuf>,
}

#[derive(Serialize)]
pub(crate) struct Selection {
    pub id: u64,
    pub name: String,
}

impl Library {
    pub fn add(&mut self, path: PathBuf) -> Selection {
        self.next += 1;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.paths.insert(self.next, path);
        Selection { id: self.next, name }
    }
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct ClipEvent {
    pub id: u64,
    pub generation: u64,
    pub failed: bool,
    pub missing: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClipProgress {
    id: u64,
    generation: u64,
    pub(crate) position_ms: u64,
    pub(crate) duration_ms: u64,
}

pub(crate) struct Track {
    id: u64,
    generation: u64,
    samples: Box<[AtomicU32]>,
    written: AtomicU64,
    // Fractional source positions survive a device rebuild or a sample-rate change.
    main: AtomicU64,
    local: AtomicU64,
    // Single writer: the headphone callback. No locks or wall-clock reads in the mixer.
    local_offset: AtomicU64,
    local_error: AtomicU64,
    offset_ms: AtomicU64,
    duration_ms: AtomicU64,
    paused: AtomicBool,
    cancelled: Arc<AtomicBool>,
    eof: AtomicBool,
    failed: AtomicBool,
    missing: AtomicBool,
    started: AtomicBool,
    main_finished: OnceLock<Instant>,
}

impl Track {
    fn new(id: u64, generation: u64) -> Self {
        Self {
            id,
            generation,
            samples: (0..CAPACITY).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicU64::new(0),
            main: AtomicU64::new(0),
            local: AtomicU64::new(0),
            local_offset: AtomicU64::new(0),
            local_error: AtomicU64::new(0),
            offset_ms: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            cancelled: Arc::new(AtomicBool::new(false)),
            eof: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            missing: AtomicBool::new(false),
            started: AtomicBool::new(false),
            main_finished: OnceLock::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(samples: &[f32]) -> Self {
        let track = Self::new(1, 1);
        assert!(track.write(samples));
        track.eof.store(true, Ordering::Release);
        track
    }

    fn played(&self) -> f64 {
        f64::from_bits(self.main.load(Ordering::Acquire))
    }

    fn progress(&self) -> ClipProgress {
        let duration_ms = self.duration_ms.load(Ordering::Acquire);
        let elapsed_ms = self.played() as u64 / (RATE / 1000) as u64;
        let position_ms = self.offset_ms.load(Ordering::Acquire).saturating_add(elapsed_ms);
        ClipProgress { id: self.id, generation: self.generation, position_ms, duration_ms }
    }

    // Only the decoder may wait. A missing output device pauses the playhead.
    fn write(&self, mut samples: &[f32]) -> bool {
        let mut written = self.written.load(Ordering::Relaxed);
        while !samples.is_empty() {
            if self.cancelled.load(Ordering::Acquire) {
                return false;
            }
            let free = (self.played() as u64 + RATE as u64).saturating_sub(written) as usize;
            if free == 0 {
                if self.paused.load(Ordering::Acquire) {
                    thread::park_timeout(Duration::from_secs(1));
                } else {
                    thread::sleep(Duration::from_millis(5));
                }
                continue;
            }
            let offset = written as usize % CAPACITY;
            let n = free.min(samples.len()).min(CAPACITY - offset);
            for (slot, &value) in self.samples[offset..].iter().zip(&samples[..n]) {
                slot.store(value.to_bits(), Ordering::Relaxed);
            }
            written += n as u64;
            self.written.store(written, Ordering::Release);
            samples = &samples[n..];
        }
        true
    }

    // Compare the end of this block to the main clock in source frames. Filter callback
    // jitter over two seconds, then gently recover the measured skew over twelve seconds.
    // A faster listener needs a smaller step. The cable always keeps its nominal rate.
    fn headphone_ratio(&self, error: f64, block: f64) -> f64 {
        let previous = f64::from_bits(self.local_error.load(Ordering::Relaxed));
        let weight = block / (2.0 * RATE as f64 + block);
        let filtered = previous + weight * (error.round() - previous);
        self.local_error.store(filtered.to_bits(), Ordering::Relaxed);
        1.0 + (filtered / (12.0 * RATE as f64)).clamp(-MAX_RATE_CORRECTION, MAX_RATE_CORRECTION)
    }

    pub(crate) fn mix(&self, out: &mut [f32], channels: usize, rate: u32, main: bool, volume: f32) {
        // Pause only the track. The caller still mixes the microphone and runs both device clocks.
        if self.paused.load(Ordering::Acquire) {
            return;
        }
        let cursor = if main { &self.main } else { &self.local };
        let mut pos = f64::from_bits(cursor.load(Ordering::Relaxed));
        let played = if main { pos } else { self.played() };
        let available = self.written.load(Ordering::Acquire);
        let mut end = available as f64;
        let mut step = RATE as f64 / rate as f64;
        if !main {
            if played == 0.0 {
                return;
            }
            end = end.min(played + HEADPHONE_AHEAD);
            if pos >= end {
                return;
            }
            let block = (out.len() / channels) as f64 * step;
            let delay = played - pos;
            // Preserve a late device's intro and its initial offset. A fresh track
            // resets both the alignment and the drift estimate.
            if pos == 0.0 {
                self.local_offset.store((delay - block).max(0.0).round() as u64, Ordering::Relaxed);
            }
            let offset = self.local_offset.load(Ordering::Relaxed) as f64;
            let error = delay - block - offset;
            if error > HEADPHONE_STALL || delay > HEADPHONE_HISTORY {
                // A stalled device must not read history the decoder has overwritten.
                pos = (played - block.min(HEADPHONE_HISTORY)).max(pos);
                self.local_offset.store(0, Ordering::Relaxed);
                self.local_error.store(0, Ordering::Relaxed);
            } else if played < end {
                step *= self.headphone_ratio(error, block);
            }
        }
        for frame in out.chunks_exact_mut(channels) {
            if pos >= end {
                break;
            }
            let index = pos as usize;
            let first = f32::from_bits(self.samples[index % CAPACITY].load(Ordering::Relaxed));
            let second = if index as u64 + 1 < available {
                f32::from_bits(self.samples[(index + 1) % CAPACITY].load(Ordering::Relaxed))
            } else {
                first
            };
            let value = (first + (second - first) * pos.fract() as f32) * volume;
            for sample in frame {
                *sample += value;
            }
            pos += step;
        }
        // A fractional step can overshoot the lookahead boundary by part of one frame.
        if !main && end < available as f64 {
            pos = pos.min(end);
        }
        cursor.store(pos.to_bits(), Ordering::Release);
    }

    fn drained(&self, direct: bool) -> bool {
        if !self.eof.load(Ordering::Acquire) {
            return false;
        }
        let end = self.written.load(Ordering::Acquire) as f64;
        if end > 0.0 && self.paused.load(Ordering::Acquire) {
            return false;
        }
        if self.played() < end {
            return false;
        }
        // Let headphones finish their last callback, without stalling on a disconnected device.
        !direct
            || f64::from_bits(self.local.load(Ordering::Acquire)) >= end
            || self.main_finished.get_or_init(Instant::now).elapsed()
                >= Duration::from_millis(HEADPHONE_START_MS)
    }
}

pub(crate) struct Playback {
    current: RwLock<Option<Arc<Track>>>,
    decoder: mpsc::Sender<(Weak<Track>, PathBuf)>,
    decoder_thread: thread::Thread,
}

impl Playback {
    pub fn new() -> Self {
        let (decoder, requests) = mpsc::channel::<(Weak<Track>, PathBuf)>();
        // Only one file is decoded at a time. Superseded jobs retain no sample buffers.
        let decoder_thread = thread::spawn(move || {
            for (request, path) in requests {
                let Some(track) = request.upgrade() else { continue };
                let result = crate::decoder::decode(
                    &path,
                    track.offset_ms.load(Ordering::Acquire),
                    track.cancelled.clone(),
                    |offset, duration| {
                        track.offset_ms.store(offset, Ordering::Release);
                        track.duration_ms.store(duration, Ordering::Release);
                    },
                    |samples| track.write(samples),
                );
                if track.cancelled.load(Ordering::Acquire) {
                    continue;
                }
                if let Err(error) = result {
                    log::warn!("audio decode failed: {error}");
                    // Opening a locked file can fail even if its metadata is readable.
                    let unavailable = error.is::<std::io::Error>() || !path.is_file();
                    track.missing.store(unavailable, Ordering::Relaxed);
                    track.failed.store(true, Ordering::Relaxed);
                } else {
                    // Correct estimates from VBR headers once the actual last sample is known.
                    let ms = track.written.load(Ordering::Acquire).div_ceil((RATE / 1000) as u64);
                    if ms > 0 {
                        let end = track.offset_ms.load(Ordering::Acquire).saturating_add(ms);
                        track.duration_ms.store(end, Ordering::Release);
                    }
                }
                track.eof.store(true, Ordering::Release);
            }
        });
        Self { current: RwLock::new(None), decoder, decoder_thread: decoder_thread.thread().clone() }
    }

    pub fn play(&self, id: u64, generation: u64, path: PathBuf) -> Result<(), String> {
        self.replace(Arc::new(Track::new(id, generation)), path, None)
    }

    pub fn seek(
        &self,
        id: u64,
        generation: u64,
        next_generation: u64,
        position_ms: u64,
        path: PathBuf,
        paused: bool,
    ) -> Result<(), String> {
        if next_generation <= generation {
            return Err("Seek requires a new generation".into());
        }
        let track = Arc::new(Track::new(id, next_generation));
        track.offset_ms.store(position_ms, Ordering::Release);
        track.paused.store(paused, Ordering::Release);
        self.replace(track, path, Some(generation))
    }

    pub fn set_paused(&self, id: u64, generation: u64, paused: bool) -> Result<(), String> {
        let current = self.current.read().unwrap_or_else(|e| e.into_inner());
        let track = current
            .as_ref()
            .filter(|t| t.id == id && t.generation == generation)
            .ok_or("Playback has changed")?;
        track.paused.store(paused, Ordering::Release);
        if !paused {
            self.decoder_thread.unpark();
        }
        Ok(())
    }

    pub fn progress(&self) -> Option<ClipProgress> {
        let current = self.current.read().unwrap_or_else(|e| e.into_inner());
        current.as_ref().map(|track| track.progress())
    }

    fn replace(&self, track: Arc<Track>, path: PathBuf, previous: Option<u64>) -> Result<(), String> {
        let mut current = self.current.write().unwrap_or_else(|e| e.into_inner());
        if let Some(generation) = previous {
            let old = current
                .as_ref()
                .filter(|t| t.id == track.id && t.generation == generation)
                .ok_or("Playback has changed")?;
            track.duration_ms.store(old.duration_ms.load(Ordering::Acquire), Ordering::Release);
        }
        self.decoder.send((Arc::downgrade(&track), path)).map_err(|_| "Decoder unavailable")?;
        if let Some(old) = current.replace(track) {
            old.cancelled.store(true, Ordering::Release);
            self.decoder_thread.unpark();
        }
        Ok(())
    }

    pub fn stop(&self) {
        if let Some(track) = self.current.write().unwrap_or_else(|e| e.into_inner()).take() {
            track.cancelled.store(true, Ordering::Release);
            self.decoder_thread.unpark();
        }
    }

    pub fn render(&self, f: impl FnOnce(Option<&Track>)) {
        let guard = self.current.try_read().ok();
        f(guard.as_ref().and_then(|current| current.as_deref()));
    }

    /// Called by the control thread, never the real-time callback. A short track
    /// may start and finish in the same polling interval.
    pub fn poll(&self, direct: bool, mut notify: impl FnMut(&str, ClipEvent)) {
        let Some(track) = self.current.read().unwrap_or_else(|e| e.into_inner()).clone() else { return };
        let mut event =
            ClipEvent { id: track.id, generation: track.generation, failed: false, missing: false };
        let drained = track.drained(direct);
        if track.played() > 0.0 && !track.started.swap(true, Ordering::Relaxed) {
            notify("clip-started", event);
        }
        if drained {
            let mut active = self.current.write().unwrap_or_else(|e| e.into_inner());
            if active.as_ref().is_some_and(|item| Arc::ptr_eq(item, &track)) && track.drained(direct) {
                *active = None;
                drop(active);
                event.failed =
                    track.failed.load(Ordering::Acquire) || track.written.load(Ordering::Acquire) == 0;
                event.missing = track.missing.load(Ordering::Acquire);
                notify("clip-ended", event);
            }
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_preserves_microphone_samples_and_both_playheads() {
        let player = Playback::new();
        let track = Arc::new(Track::for_test(&[0.125, 0.25, 0.5]));
        *player.current.write().unwrap() = Some(track.clone());
        for main in [true, false] {
            let mut first = [0.0];
            track.mix(&mut first, 1, 48000, main, 1.0);
            assert_eq!(first, [0.125]);
        }
        player.set_paused(1, 1, true).unwrap();
        for main in [true, false] {
            let mut voice = [0.25, -0.25];
            track.mix(&mut voice, 1, 48000, main, 1.0);
            assert_eq!(voice, [0.25, -0.25]);
        }
        assert!(!track.drained(false));
        player.set_paused(1, 1, false).unwrap();
        for main in [true, false] {
            let mut rest = [0.0; 2];
            track.mix(&mut rest, 1, 48000, main, 1.0);
            assert_eq!(rest, [0.25, 0.5]);
        }
        assert!(track.drained(true));
    }

    #[test]
    fn short_file_waits_for_main_then_local_and_signals_once() {
        let player = Playback::new();
        let track = Arc::new(Track::for_test(&[0.75, -0.5]));
        *player.current.write().unwrap() = Some(track.clone());
        let mut events = Vec::new();
        // The entire file is decoded before the virtual cable opens.
        let mut local = [0.0; 2];
        track.mix(&mut local, 1, 48000, false, 1.0);
        assert_eq!(local, [0.0; 2]);
        player.poll(true, |name, _| events.push(name.to_owned()));
        assert!(events.is_empty());
        let mut main = [0.0; 2];
        track.mix(&mut main, 1, 48000, true, 1.0);
        assert_eq!(main, [0.75, -0.5]);
        player.poll(true, |name, _| events.push(name.to_owned()));
        assert_eq!(events, ["clip-started"]);
        track.mix(&mut local, 1, 48000, false, 1.0);
        assert_eq!(local, main);
        for _ in 0..2 {
            player.poll(true, |name, event| {
                assert!(!event.failed);
                events.push(name.to_owned());
            });
        }
        assert_eq!(events, ["clip-started", "clip-ended"]);
    }

    #[test]
    fn late_headphone_start_preserves_every_sample_and_never_blocks_main() {
        let samples: Vec<_> = (0..RATE / 2).map(|i| (i + 1) as f32 / RATE as f32).collect();
        let track = Track::for_test(&samples);
        let lead = RATE / 5; // Headphones start 200 ms after the virtual mic.
        let mut main = vec![0.0; lead];
        track.mix(&mut main, 1, 48000, true, 1.0);
        assert_eq!(&main[..], &samples[..lead]);
        let mut headphones = vec![0.0; samples.len()];
        for block in headphones.chunks_mut(480) {
            track.mix(&mut [0.0; 480], 1, 48000, true, 1.0);
            track.mix(block, 1, 48000, false, 1.0);
        }
        assert_eq!(headphones, samples);
        assert!(track.drained(true));
    }

    #[test]
    fn headphone_stall_resyncs_to_live_audio_and_completion_is_bounded() {
        let track = Track::new(9, 2);
        let mut block = [0.0; 480];
        for level in [0.25, 0.5, 0.75] {
            assert!(track.write(&vec![level; RATE]));
            track.mix(&mut vec![0.0; RATE], 1, 48000, true, 1.0);
        }
        track.eof.store(true, Ordering::Release);
        assert!(track.drained(false));
        track.main_finished.set(Instant::now() - Duration::from_secs(1)).unwrap();
        assert!(track.drained(true));
        track.mix(&mut block, 1, 48000, false, 1.0);
        assert_eq!(block, [0.75; 480]);
    }

    #[test]
    fn headphones_wait_for_the_cable_and_stop_within_the_lookahead() {
        let track = Track::for_test(&vec![0.25; RATE / 2]);
        let position = || f64::from_bits(track.local.load(Ordering::Acquire));
        let mut local = [0.0; 441];
        track.mix(&mut local, 1, 44100, false, 1.0);
        assert_eq!(local, [0.0; 441]);
        assert_eq!(position(), 0.0);

        track.mix(&mut [0.0; 480], 1, 48000, true, 1.0);
        track.mix(&mut local, 1, 44100, false, 1.0);
        assert_eq!(local, [0.25; 441]);
        let before_pause = position();
        track.paused.store(true, Ordering::Release);
        track.mix(&mut local, 1, 44100, false, 1.0);
        assert_eq!(position(), before_pause);
        assert_eq!(local, [0.25; 441]);
        track.paused.store(false, Ordering::Release);

        // Decoded samples are still available but the virtual device stopped calling us.
        for _ in 0..10 {
            local.fill(0.0);
            track.mix(&mut local, 1, 44100, false, 1.0);
        }
        assert_eq!(local, [0.0; 441]);
        assert!(position() <= track.played() + HEADPHONE_AHEAD);
        assert_eq!(track.played(), 480.0);
        track.mix(&mut [0.0; 1920], 1, 48000, true, 1.0);
        track.mix(&mut local, 1, 44100, false, 1.0);
        assert_eq!(local, [0.25; 441]);
    }

    #[test]
    fn a_clock_slip_is_corrected_gradually_without_a_gap_or_jump() {
        // When the clocks cross, two headphone callbacks can fall between consecutive
        // cable callbacks, or none. Each callback must still deliver a complete block.
        const FRAME: usize = RATE / 100;
        const BLOCK: [f32; FRAME] = [0.25; FRAME];
        for callbacks in [0, 1, 2] {
            let track = Track::new(1, 1);
            let position = || f64::from_bits(track.local.load(Ordering::Acquire));
            for _ in 0..4 {
                assert!(track.write(&BLOCK));
            }
            for tick in 0..800 {
                assert!(track.write(&BLOCK));
                let mut main = [0.0; FRAME];
                track.mix(&mut main, 1, 48000, true, 1.0);
                assert_eq!(main, BLOCK);
                for _ in 0..if tick == 10 { callbacks } else { 1 } {
                    let before = position();
                    let mut local = [0.0; FRAME];
                    track.mix(&mut local, 1, 48000, false, 1.0);
                    assert_eq!(local, BLOCK);
                    let ratio = (position() - before) / FRAME as f64;
                    assert!((ratio - 1.0).abs() <= MAX_RATE_CORRECTION + 1e-8);
                }
            }
            let lag = track.played() - position();
            match callbacks {
                0 => assert!(lag > 0.0 && lag < FRAME as f64),
                1 => assert_eq!(lag, 0.0),
                _ => assert!(lag < 0.0 && lag > -(FRAME as f64)),
            }
        }
    }

    #[test]
    fn streaming_wraps_without_gaps_and_pauses_when_output_stalls() {
        let track = Track::new(10, 4);
        let source: Vec<_> = (0..RATE).map(|i| i as f32 / RATE as f32).collect();
        let mut out = vec![0.0; RATE];
        for _ in 0..5 {
            assert!(track.write(&source));
            out.fill(0.0);
            track.mix(&mut out, 1, 48000, true, 1.0);
            assert_eq!(out, source);
            let position = track.played();
            track.mix(&mut out, 1, 48000, true, 1.0);
            assert_eq!(track.played(), position);
            assert!(!track.drained(false));
        }
        track.eof.store(true, Ordering::Release);
        assert!(track.drained(false));
    }

    #[test]
    fn stop_releases_a_full_buffer_and_invalidates_completion() {
        let player = Playback::new();
        let track = Arc::new(Track::for_test(&vec![0.5; RATE]));
        *player.current.write().unwrap() = Some(track.clone());
        player.stop();
        assert!(!track.write(&[0.25]));
        player.poll(false, |_, _| panic!("cancelled playback must not advance the queue"));
    }

    #[test]
    fn changing_output_rate_preserves_source_position() {
        let track = Track::for_test(&[0.25, 0.5, 0.75]);
        let mut first = [0.0; 4];
        track.mix(&mut first, 2, 96000, true, 1.0);
        assert_eq!(first, [0.25, 0.25, 0.375, 0.375]);
        let mut rest = [0.0; 2];
        track.mix(&mut rest, 1, 48000, true, 1.0);
        assert_eq!(rest, [0.5, 0.75]);
        assert!(track.drained(false));
    }

    #[test]
    fn duplicate_paths_are_independent_queue_entries() {
        let mut library = Library::default();
        let first = library.add("music/demo.wav".into());
        let second = library.add("music/demo.wav".into());
        assert_ne!(first.id, second.id);
        assert_eq!(first.name, "demo.wav");
        library.paths.remove(&first.id);
        assert!(library.paths.contains_key(&second.id));
    }
}
