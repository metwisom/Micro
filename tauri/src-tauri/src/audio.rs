//! The main device mixes phone audio with decoded tracks. Headphones play either the
//! direct music signal or the selected recording endpoint. No file I/O or waiting in callbacks.

use crate::events::Vu;
use crate::player::{Playback, Track};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter};

use crate::state::LockExt; // poison-proof `.lock_safe()` (see state.rs)

const FRAME: usize = 480;
const SRC_RATE: f32 = 48000.0;
const RING_CAP: usize = 96000; // ~2 s of mono 48 kHz
/// After a failed device open, wait this long before trying again (instead of re-enumerating the
/// host and allocating rings every loop tick while no output device exists).
const REBUILD_BACKOFF: Duration = Duration::from_secs(1);
/// A ring that stays empty longer than this after an underrun was a *pause* (mute, phone silent,
/// session lost), not network jitter: the latency setpoint is not raised for it.
const PAUSE_GAP: Duration = Duration::from_millis(200);
/// With no underrun for this long, walk the latency setpoint one frame back toward its floor.
const TARGET_DECAY: Duration = Duration::from_secs(30);

/// Soft-knee limiter. Linear (untouched) below ±THRESH, then a smooth tanh knee that asymptotes to
/// ±1 — so a boosted signal (default gain 1.5) rounds its peaks instead of hard-clipping into
/// audible distortion. C1-continuous at the knee (tanh'(0) = 1 matches the unity slope below it).
#[inline]
fn soft_limit(x: f32) -> f32 {
    const THRESH: f32 = 0.8;
    let a = x.abs();
    if a <= THRESH {
        x
    } else {
        let head = 1.0 - THRESH;
        x.signum() * (THRESH + head * ((a - THRESH) / head).tanh())
    }
}

struct Prod {
    samples: HeapProd<f32>,
    discard_until: Arc<AtomicUsize>,
    reset_capture: bool,
    last_capture: Option<Instant>,
}

impl Prod {
    fn reset_voice(&mut self) {
        // Publish the exact boundary between sessions for this device's own clock.
        // The callback can then keep any fresh samples queued before its next pass.
        self.discard_until.store(self.samples.write_index() + 1, Ordering::Release);
        self.reset_capture = true;
        self.last_capture = None;
    }

    // A recorder can stall during prefill without reporting a device error.
    // Mark the boundary before the first fresh samples, so a nearly full
    // ring cannot play a fragment that predates the stall.
    fn begin_capture(&mut self, now: Instant) -> bool {
        if self.last_capture.is_some_and(|last| now.duration_since(last) >= PAUSE_GAP) {
            self.reset_voice();
        }
        self.last_capture = Some(now);
        std::mem::take(&mut self.reset_capture)
    }
}

type ProdSlot = Arc<Mutex<Option<Prod>>>;

fn reset_voice_buffers(main: &ProdSlot, monitor: &ProdSlot) {
    for slot in [main, monitor] {
        if let Some(producer) = slot.lock_safe().as_mut() {
            producer.reset_voice();
        }
    }
}

/// Consumer side — lives entirely inside the cpal callback (single owner → lock-free).
/// Adaptive jitter (one bump per underrun event) + 4-point Catmull-Rom resampler to the device
/// rate. Cubic interpolation rolls off the imaging/aliasing that plain linear leaves on the high
/// end when the device isn't 48 kHz, for noticeably cleaner highs at near-zero extra cost.
struct Player {
    cons: HeapCons<f32>,
    discard_until: Arc<AtomicUsize>,
    target: usize, // source (48 kHz) samples
    min: usize,
    max: usize,
    started: bool,
    monitor_tail: f32,
    last_render: Instant,
    return_gain: f32,
    streak: u32,
    ratio: f32, // source samples per output sample (48000 / device_rate)
    phase: f32,
    // 4-point window: sm1, s0, s1, s2 — output is interpolated between s0 and s1.
    sm1: f32,
    s0: f32,
    s1: f32,
    s2: f32,
    fade: f32,      // 0→1 gain ramp applied on (re)start to avoid a silence→signal click
    fade_step: f32, // per-output-sample ramp increment (~5 ms)
    underrun_at: Option<Instant>, // when the ring last ran dry (None once the setpoint was judged)
    last_underrun: Instant, // for the slow decay of `target`
    last_decay: Instant,
}

impl Player {
    fn channel(prefill_frames: usize, device_rate: u32) -> (Prod, Self) {
        let (samples, cons) = HeapRb::<f32>::new(RING_CAP).split();
        let discard_until = Arc::new(AtomicUsize::new(0));
        let producer =
            Prod { samples, discard_until: discard_until.clone(), reset_capture: false, last_capture: None };
        // Clamp against the ring itself: a prefill target the ring cannot physically hold would
        // never be reached, and the player would stay silent forever. Half of RING_CAP leaves
        // room for the producer to keep writing while we wait.
        let min = prefill_frames.clamp(1, RING_CAP / FRAME / 2) * FRAME;
        let player = Player {
            discard_until,
            cons,
            target: min,
            min,
            max: min + 8 * FRAME,
            started: false,
            monitor_tail: 0.0,
            last_render: Instant::now(),
            return_gain: 0.0,
            streak: 0,
            ratio: SRC_RATE / device_rate as f32,
            phase: 0.0,
            sm1: 0.0,
            s0: 0.0,
            s1: 0.0,
            s2: 0.0,
            fade: 0.0,
            fade_step: 1.0 / (device_rate as f32 * 0.005).max(1.0), // ramp to full over ~5 ms
            underrun_at: None,
            last_underrun: Instant::now(),
            last_decay: Instant::now(),
        };
        (producer, player)
    }

    fn reset_history(&mut self) {
        self.started = false;
        self.return_gain = 0.0;
        self.streak = 0;
        self.target = self.min;
        self.underrun_at = None;
        // fill() primes all four interpolation samples, phase and fade on the next start.
    }

    fn discard_previous_voice(&mut self, muted: bool) {
        let boundary = self.discard_until.swap(0, Ordering::Acquire);
        if muted {
            self.cons.clear();
        } else if boundary != 0 {
            // ringbuf's cursors wrap at twice the capacity. If the callback had already
            // passed this boundary when the reset landed, the distance exceeds capacity.
            let capacity = self.cons.capacity().get();
            let stale = (boundary - 1 + 2 * capacity - self.cons.read_index()) % (2 * capacity);
            if stale <= capacity {
                self.cons.skip(stale);
            }
        } else {
            return;
        }
        self.reset_history();
    }

    fn render_output(&mut self, out: &mut [f32], ch: usize, rate: u32, mix: Mix<'_>) -> f32 {
        // A driver may resume without ever reporting an error. Neither a
        // recording output nor headphones may replay speech from before that gap.
        // Clear only the voice ring. The music cursor follows the output device.
        let now = Instant::now();
        let stalled = now.duration_since(self.last_render) >= PAUSE_GAP;
        self.last_render = now;
        self.discard_previous_voice(mix.muted || stalled);
        if !mix.main {
            self.headphones(out, ch, rate, mix);
            return 0.0;
        }
        if mix.muted {
            out.fill(0.0);
        } else {
            self.fill(out, ch, false);
            for sample in out.iter_mut() {
                *sample *= mix.voice_gain;
            }
        }
        if let Some(track) = mix.track {
            track.mix(out, ch, rate, true, mix.volume);
        }
        if mix.muted {
            out.fill(0.0);
            return 0.0;
        }
        let mut peak = 0.0_f32;
        for sample in out {
            *sample = soft_limit(*sample);
            peak = peak.max(sample.abs());
        }
        peak
    }

    fn headphones(&mut self, out: &mut [f32], ch: usize, rate: u32, mix: Mix<'_>) {
        // Keep the direct playhead warm even during monitoring. The capture ramp
        // replaces this signal in place, so only one copy reaches the headphones.
        out.fill(0.0);
        if let Some(track) = mix.track {
            track.mix(out, ch, rate, false, mix.volume);
            for sample in out.iter_mut() {
                *sample = soft_limit(*sample);
            }
        }
        if mix.muted {
            out.fill(0.0);
            self.return_gain = 0.0;
            return;
        }

        // A silent input is a valid signal. Switch on buffered frames, never on
        // signal level. Include Catmull-Rom lookahead even at one-frame prefill.
        let need = ((out.len() / ch) as f32 * self.ratio).ceil() as usize;
        let need = if self.started { need } else { (need + 3).max(self.target) };
        if mix.monitoring && self.cons.occupied_len() >= need {
            self.fill(out, ch, true);
            self.monitor_tail = out.last().copied().unwrap_or(0.0);
            self.return_gain = 1.0;
        } else {
            if self.started {
                self.started = false;
                if mix.monitoring {
                    self.underrun_at = Some(Instant::now());
                    self.last_underrun = Instant::now();
                }
            }
            // On exit, release the last output value over 2 ms. Never read more
            // speech from a disabled, stalled or replaced recording endpoint.
            if self.return_gain > 0.0 {
                let step = 1.0 / (rate as f32 * 0.002).max(1.0);
                for frame in out.chunks_exact_mut(ch) {
                    self.return_gain = (self.return_gain - step).max(0.0);
                    if self.return_gain == 0.0 {
                        break;
                    }
                    for sample in frame {
                        *sample += self.return_gain * (self.monitor_tail - *sample);
                    }
                }
            }
        }
    }

    fn fill(&mut self, out: &mut [f32], ch: usize, replace_direct: bool) {
        let ch = ch.max(1);
        let frames = out.len() / ch;
        if !self.started {
            if self.cons.occupied_len() < self.target {
                out.iter_mut().for_each(|v| *v = 0.0);
                return;
            }
            // Judge the last underrun now that data is back: a quick refill means the network
            // starved us (raise the setpoint, one bump per event); a long gap was a deliberate pause.
            if let Some(t) = self.underrun_at.take() {
                if t.elapsed() < PAUSE_GAP && self.target < self.max {
                    self.target += FRAME;
                }
            }
            self.started = true;
            self.sm1 = 0.0;
            self.s0 = self.cons.try_pop().unwrap_or(0.0);
            self.s1 = self.cons.try_pop().unwrap_or(0.0);
            self.s2 = self.cons.try_pop().unwrap_or(0.0);
            self.phase = 0.0;
            self.fade = 0.0; // fade in from silence on every (re)start to suppress the click
        }

        let mut underran = false;
        for f in 0..frames {
            // Catmull-Rom cubic over (sm1, s0, s1, s2) at fractional position `phase` in [s0, s1).
            let t = self.phase;
            let (a, b, c0, d) = (self.sm1, self.s0, self.s1, self.s2);
            let interp = b + 0.5
                * t
                * (c0 - a + t * (2.0 * a - 5.0 * b + 4.0 * c0 - d + t * (3.0 * (b - c0) + d - a)));
            // Complementary gains keep identical signals at unity during handoff.
            let v = interp * self.fade;
            let base = f * ch;
            for sample in &mut out[base..base + ch] {
                *sample = if replace_direct && self.fade < 1.0 { v + *sample * (1.0 - self.fade) } else { v };
            }
            self.fade = (self.fade + self.fade_step).min(1.0);
            self.phase += self.ratio;
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.sm1 = self.s0;
                self.s0 = self.s1;
                self.s1 = self.s2;
                match self.cons.try_pop() {
                    Some(x) => self.s2 = x,
                    None => {
                        self.s2 = 0.0;
                        underran = true;
                    }
                }
            }
        }

        if underran {
            self.started = false;
            self.underrun_at = Some(Instant::now());
            self.last_underrun = Instant::now();
            self.streak = 0;
        } else if self.target > self.min
            && self.last_underrun.elapsed() > TARGET_DECAY
            && self.last_decay.elapsed() > TARGET_DECAY
        {
            // Long clean run: give back one frame of latency at a time.
            self.target -= FRAME;
            self.last_decay = Instant::now();
        } else if self.cons.occupied_len() > self.target + 2 * FRAME {
            self.streak += 1;
            // Sustained overfill ⇒ the sender's clock runs a hair faster than ours. Trim a tiny
            // (~1.3 ms) slice rather than a whole 10 ms frame, so the correction is inaudible instead
            // of an audible click; the lower streak threshold keeps the long-run drift-rejection rate.
            if self.streak > 5 {
                const TRIM: usize = FRAME / 8; // 60 samples ≈ 1.3 ms @ 48 kHz
                for _ in 0..TRIM {
                    let _ = self.cons.try_pop();
                }
                // Only walk the latency setpoint down when we're *well* above it even after trimming,
                // so normal jitter doesn't drag the buffer toward the underrun floor.
                if self.target > self.min && self.cons.occupied_len() > self.target + 4 * FRAME {
                    self.target -= FRAME;
                }
                self.streak = 0;
            }
        } else {
            self.streak = 0;
        }
    }
}

struct Mix<'a> {
    main: bool,
    monitoring: bool,
    muted: bool,
    track: Option<&'a Track>,
    volume: f32,
    voice_gain: f32,
}

#[derive(Clone, Default)]
struct MonitorRoute {
    revision: usize,
    enabled: bool,
    device: Option<String>,
    input: Option<String>,
}

// Configuration lives on the command/control threads. Callbacks see just
// the capture generation that is allowed to write/read the headphone ring.
// Zero is always disarmed. A rapid off/on still invalidates the first input.
#[derive(Default)]
struct MonitorControl {
    route: Mutex<MonitorRoute>,
    armed: AtomicUsize,
    active: AtomicUsize,
    rendered: AtomicBool,
}

impl MonitorControl {
    fn set(&self, enabled: bool, device: Option<String>, input: Option<String>) {
        let mut route = self.route.lock_safe();
        if route.enabled == enabled && route.device == device && route.input == input {
            return;
        }
        self.disarm();
        *route = MonitorRoute { revision: route.revision.wrapping_add(1).max(1), enabled, device, input };
    }

    fn arm(&self, revision: usize) -> bool {
        let route = self.route.lock_safe();
        if route.revision != revision || !route.enabled {
            return false;
        }
        self.armed.store(revision, Ordering::Release);
        true
    }

    fn disarm(&self) {
        self.armed.store(0, Ordering::Release);
        self.active.store(0, Ordering::Release);
    }

    fn is_active(&self, revision: usize) -> bool {
        revision != 0
            && self.armed.load(Ordering::Acquire) == revision
            && self.active.load(Ordering::Acquire) == revision
    }

    fn is_live(&self, revision: usize, output_status: Option<bool>) -> bool {
        output_status == Some(true) && self.is_active(revision)
    }
}

/// Distinguish an open CPAL handle from a driver that actually consumes PCM.
/// The audio callback only sets an atomic. The control thread owns all timers.
struct OutputWatch {
    last_block: Instant,
    started: bool,
}

impl OutputWatch {
    const REOPEN: Duration = Duration::from_secs(3);

    fn new(now: Instant) -> Self {
        Self { last_block: now, started: false }
    }

    fn observe(&mut self, now: Instant, rendered: bool) {
        if rendered {
            self.last_block = now;
            self.started = true;
        }
    }

    // Give a newly opened driver one startup window, without reporting
    // either a failure or a successful delivery before its first callback.
    fn status(&self, now: Instant, opened: bool) -> Option<bool> {
        if !opened || now.duration_since(self.last_block) >= PAUSE_GAP {
            Some(false)
        } else {
            self.started.then_some(true)
        }
    }

    fn needs_reopen(&self, now: Instant) -> bool {
        now.duration_since(self.last_block) >= Self::REOPEN
    }
}

// Incoming phone activity and the peak sent to the call are independent
// of the optional local playback and recording devices.
fn read_meter(peak: &AtomicU32, phone_active: &AtomicBool) -> Vu {
    Vu {
        peak: f32::from_bits(peak.swap(0, Ordering::Relaxed)),
        active: phone_active.swap(false, Ordering::Relaxed),
    }
}

struct Ctrl {
    music: Playback,
    peak: AtomicU32,
    phone_active: AtomicBool,
    main_rendered: AtomicBool,
    main_revision: AtomicUsize,
    shared: Arc<crate::state::Shared>,
    stop: AtomicBool,
    rebuild: AtomicBool,     // main device changed / errored
    rebuild_mon: AtomicBool, // monitor stream errored
    monitor: MonitorControl,
    main_device: Mutex<Option<String>>, // None = no confirmed route
    gain: AtomicU32,                    // f32 bits
}

/// Cheap clonable handle the net thread uses to push samples. The producer half sits behind a mutex
/// that's only ever contended when the audio thread swaps streams (device rebuild); the realtime
/// cpal callback (the consumer) stays fully lock-free.
#[derive(Clone)]
pub struct Sink {
    main: ProdSlot,
    monitor: ProdSlot,
    ctrl: Arc<Ctrl>,
}

impl Sink {
    pub fn reset_voice(&self) {
        reset_voice_buffers(&self.main, &self.monitor);
        self.ctrl.phone_active.store(false, Ordering::Relaxed);
    }

    pub fn mark_phone_active(&self) {
        self.ctrl.phone_active.store(true, Ordering::Relaxed);
    }

    pub fn push(&self, s: &[f32]) {
        if let Some(p) = self.main.lock_safe().as_mut() {
            // A local mute can arrive between the network thread's check and decoding.
            if self.ctrl.shared.muted.load(Ordering::Acquire) {
                return;
            }
            let n = p.samples.push_slice(s);
            // Ring full → the cpal callback has stalled (device hiccup / lost stream). The Player
            // drains toward `target` long before the 2 s cap fills, so this is essentially
            // unreachable in normal jitter; log it rather than silently discarding freshest audio.
            if n < s.len() {
                log::debug!("output ring full — dropped {} samples", s.len() - n);
            }
        }
    }
}

pub struct Output {
    sink: Sink,
    handle: Option<JoinHandle<()>>,
}

impl Output {
    pub fn start(
        app: AppHandle,
        prefill_frames: usize,
        device: Option<String>,
        monitor_device: Option<String>,
        gain: f32,
        shared: Arc<crate::state::Shared>,
    ) -> Output {
        let ctrl = Arc::new(Ctrl {
            music: Playback::new(),
            peak: AtomicU32::new(0),
            phone_active: AtomicBool::new(false),
            main_rendered: AtomicBool::new(false),
            main_revision: AtomicUsize::new(0),
            shared,
            stop: AtomicBool::new(false),
            rebuild: AtomicBool::new(false),
            rebuild_mon: AtomicBool::new(false),
            monitor: MonitorControl {
                route: Mutex::new(MonitorRoute { device: monitor_device, ..Default::default() }),
                ..Default::default()
            },
            main_device: Mutex::new(device),
            gain: AtomicU32::new(gain.to_bits()),
        });
        let main: ProdSlot = Arc::new(Mutex::new(None));
        let monitor: ProdSlot = Arc::new(Mutex::new(None));
        let sink = Sink { main: main.clone(), monitor: monitor.clone(), ctrl: ctrl.clone() };
        let handle = std::thread::spawn(move || audio_thread(app, main, monitor, ctrl, prefill_frames));
        Output { sink, handle: Some(handle) }
    }

    pub fn sink(&self) -> Sink {
        self.sink.clone()
    }
    pub fn music(&self) -> &Playback {
        &self.sink.ctrl.music
    }
    pub fn set_gain(&self, g: f32) {
        self.sink.ctrl.gain.store(g.to_bits(), Ordering::Relaxed);
    }
    pub fn set_device(&self, name: Option<String>) {
        let mut current = self.sink.ctrl.main_device.lock_safe();
        if *current != name {
            *current = name;
            self.sink.ctrl.main_revision.fetch_add(1, Ordering::Release);
        }
    }
    pub fn set_monitor(&self, on: bool, device: Option<String>, input: Option<String>) {
        self.sink.ctrl.monitor.set(on, device, input);
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.music().stop();
        self.sink.ctrl.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn default_output() -> Option<String> {
    cpal::default_host().default_output_device()?.name().ok()
}

pub fn list_outputs() -> Vec<String> {
    let host = cpal::default_host();
    let mut names = Vec::new();
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(n) = d.name() {
                names.push(n);
            }
        }
    }
    #[cfg(target_os = "linux")]
    names.retain(|name| name != "Micro" || crate::platform::virtual_mic_ready());
    names
}

fn find_device(host: &cpal::Host, name: &Option<String>) -> Option<cpal::Device> {
    // Both routes are resolved to a concrete device before opening. In particular,
    // an unselected main route must never default to speakers.
    let name = name.as_ref()?;
    #[cfg(target_os = "linux")]
    if name == "Micro" && !crate::platform::virtual_mic_ready() {
        return None;
    }
    host.output_devices().ok()?.find(|d| d.name().ok().as_ref() == Some(name))
}

/// Build a cpal output stream, install its producer into `slot`, run a `Player` in the callback.
/// Tries a small fixed buffer first (lower latency) where the backend honours it, then the default.
fn build_stream(
    host: &cpal::Host,
    name: &Option<String>,
    slot: &ProdSlot,
    ctrl: &Arc<Ctrl>,
    main_revision: Option<usize>,
    prefill: usize,
) -> Option<cpal::Stream> {
    let dev = find_device(host, name)?;
    let supported = dev.default_output_config().ok()?;
    let rate = supported.sample_rate().0;
    let ch = supported.channels() as usize;
    let fmt = supported.sample_format();

    let base: cpal::StreamConfig = supported.config();
    // WASAPI (shared mode) does not accept a fixed buffer size; skip the attempt there rather than
    // building and discarding a ring for a call that always fails.
    if !cfg!(windows) {
        let mut low = base.clone();
        low.buffer_size = cpal::BufferSize::Fixed(256);
        if let Some(s) = try_build(&dev, &low, fmt, ch, rate, slot, ctrl, main_revision, prefill) {
            return Some(s);
        }
    }
    try_build(&dev, &base, fmt, ch, rate, slot, ctrl, main_revision, prefill)
}

#[allow(clippy::too_many_arguments)]
fn try_build(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    fmt: cpal::SampleFormat,
    ch: usize,
    rate: u32,
    slot: &ProdSlot,
    ctrl: &Arc<Ctrl>,
    main_revision: Option<usize>,
    prefill: usize,
) -> Option<cpal::Stream> {
    let is_main = main_revision.is_some();
    // Fresh ring per attempt; the Player (sole consumer) lives inside the callback → lock-free.
    let (prod, mut player) = Player::channel(prefill, rate);

    let ectrl = ctrl.clone();
    let err = move |e| {
        log::warn!("audio stream error: {e}");
        if is_main {
            ectrl.rebuild.store(true, Ordering::Relaxed);
        } else {
            ectrl.rebuild_mon.store(true, Ordering::Relaxed);
        }
    };
    let controls = ctrl.clone();
    let mut render = move |out: &mut [f32]| {
        if controls.stop.load(Ordering::Acquire)
            || main_revision.is_some_and(|id| controls.main_revision.load(Ordering::Acquire) != id)
        {
            out.fill(0.0);
            return;
        }
        controls.music.render(|track| {
            let capture = if is_main { 0 } else { controls.monitor.armed.load(Ordering::Acquire) };
            let mix = Mix {
                main: is_main,
                monitoring: capture != 0,
                muted: controls.shared.muted.load(Ordering::Acquire),
                track,
                volume: controls.shared.clip_volume.load(Ordering::Relaxed) as f32 / 100.0,
                voice_gain: f32::from_bits(controls.gain.load(Ordering::Relaxed)),
            };
            let peak = player.render_output(out, ch, rate, mix);
            if is_main {
                // Non-negative, finite f32 values have the same ordering as their bit patterns.
                controls.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
                controls.main_rendered.store(true, Ordering::Release);
            } else {
                let active = if player.started { capture } else { 0 };
                controls.monitor.active.store(active, Ordering::Release);
                controls.monitor.rendered.store(true, Ordering::Release);
            }
        });
    };

    // Pre-size the i16/u16 conversion scratch so the realtime callback never allocates in steady
    // state (RT-audio hygiene). The in-callback resize stays only as a safety net for an unexpectedly
    // large buffer; with a fixed device buffer it never fires.
    let init_scratch = match config.buffer_size {
        cpal::BufferSize::Fixed(n) => (n as usize) * ch.max(1),
        _ => 8192,
    };

    let stream = match fmt {
        cpal::SampleFormat::F32 => dev
            .build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    render(data);
                },
                err,
                None,
            )
            .ok()?,
        cpal::SampleFormat::I16 => {
            let mut scratch: Vec<f32> = vec![0.0; init_scratch];
            dev.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    if scratch.len() < data.len() {
                        scratch.resize(data.len(), 0.0);
                    }
                    let buf = &mut scratch[..data.len()];
                    render(buf);
                    for (o, s) in data.iter_mut().zip(buf.iter()) {
                        *o = (*s * 32767.0).round() as i16; // saturating cast; soft_limit keeps |s| ≤ 1
                    }
                },
                err,
                None,
            )
            .ok()?
        }
        cpal::SampleFormat::U16 => {
            let mut scratch: Vec<f32> = vec![0.0; init_scratch];
            dev.build_output_stream(
                config,
                move |data: &mut [u16], _| {
                    if scratch.len() < data.len() {
                        scratch.resize(data.len(), 0.0);
                    }
                    let buf = &mut scratch[..data.len()];
                    render(buf);
                    for (o, s) in data.iter_mut().zip(buf.iter()) {
                        *o = (((*s * 0.5) + 0.5) * 65535.0).round() as u16;
                    }
                },
                err,
                None,
            )
            .ok()?
        }
        _ => return None,
    };

    stream.play().ok()?;
    *slot.lock_safe() = Some(prod); // only expose the producer once the stream runs
    Some(stream)
}

pub fn list_inputs() -> Vec<String> {
    cpal::default_host().input_devices().into_iter().flatten().filter_map(|dev| dev.name().ok()).collect()
}

fn capture_monitor(
    host: &cpal::Host,
    name: &str,
    slot: ProdSlot,
    ctrl: Arc<Ctrl>,
    revision: usize,
) -> Option<cpal::Stream> {
    #[cfg(target_os = "linux")]
    if name == "MicroMic" && !crate::platform::virtual_mic_ready() {
        return None;
    }
    let dev = host.input_devices().ok()?.find(|dev| dev.name().ok().as_deref() == Some(name))?;
    let supported = dev.default_input_config().ok()?;
    let config = supported.config();
    fn stream<T>(
        dev: &cpal::Device,
        config: &cpal::StreamConfig,
        slot: ProdSlot,
        ctrl: Arc<Ctrl>,
        revision: usize,
    ) -> Option<cpal::Stream>
    where
        T: cpal::SizedSample,
        f32: cpal::FromSample<T>,
    {
        let channels = config.channels as usize;
        let rate = config.sample_rate.0 as f64;
        let step = rate / SRC_RATE as f64;
        let mut phase = 0.0;
        let mut previous = 0.0;
        let recorder = ctrl.clone();
        dev.build_input_stream(
            config,
            move |data: &[T], _| {
                let Ok(mut guard) = slot.try_lock() else { return };
                let Some(producer) = guard.as_mut() else { return };
                if recorder.monitor.armed.load(Ordering::Acquire) != revision {
                    return;
                }
                if recorder.shared.muted.load(Ordering::Acquire) {
                    producer.reset_voice();
                    return;
                }
                if producer.begin_capture(Instant::now()) {
                    phase = 0.0;
                    previous = 0.0;
                }
                for frame in data.chunks_exact(channels) {
                    let current =
                        frame.iter().map(|sample| sample.to_sample::<f32>()).sum::<f32>() / channels as f32;
                    while phase < 1.0 {
                        let _ = producer.samples.try_push(previous + (current - previous) * phase as f32);
                        phase += step;
                    }
                    phase -= 1.0;
                    previous = current;
                }
            },
            move |err| {
                log::warn!("monitor recording error: {err}");
                // An input failure must not tear down the headphone output.
                let _ = ctrl.monitor.armed.compare_exchange(revision, 0, Ordering::AcqRel, Ordering::Acquire);
            },
            None,
        )
        .ok()
    }
    let input = match supported.sample_format() {
        cpal::SampleFormat::F32 => stream::<f32>(&dev, &config, slot, ctrl, revision),
        cpal::SampleFormat::I16 => stream::<i16>(&dev, &config, slot, ctrl, revision),
        cpal::SampleFormat::I32 => stream::<i32>(&dev, &config, slot, ctrl, revision),
        cpal::SampleFormat::U16 => stream::<u16>(&dev, &config, slot, ctrl, revision),
        _ => None,
    }?;
    input.play().ok()?;
    Some(input)
}

// The standard and 16-channel playback endpoints can feed the same
// recording endpoint. Preserve the letter on separate virtual cables.
fn cable_id(name: &str, playback: bool) -> Option<&str> {
    let suffix = name.split_once("cable")?.1;
    let (letter, endpoint) = suffix.split_once(char::is_whitespace)?;
    let (letter, endpoint) = if letter.is_empty() {
        let endpoint = endpoint.trim_start();
        match endpoint.split_once(char::is_whitespace) {
            Some((letter, rest)) if letter.len() == 1 => (letter, rest.trim_start()),
            _ => ("", endpoint),
        }
    } else {
        (letter.strip_prefix('-')?, endpoint.trim_start())
    };
    if !letter.is_empty() && (letter.len() != 1 || !letter.as_bytes()[0].is_ascii_alphabetic()) {
        return None;
    }
    let endpoint = endpoint.split_once('(').map_or(endpoint, |(part, _)| part).trim();
    let matches = if playback { matches!(endpoint, "input" | "in 16ch") } else { endpoint == "output" };
    matches.then_some(letter)
}

fn same_output(a: &str, b: &str) -> bool {
    if a.trim().eq_ignore_ascii_case(b.trim()) {
        return true;
    }
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    cable_id(&a, true).is_some_and(|id| cable_id(&b, true) == Some(id))
}

fn feeds_back(output: &str, input: &str) -> bool {
    let output = output.trim().to_ascii_lowercase();
    let input = input.trim().to_ascii_lowercase();
    if output == "micro" {
        return matches!(input.as_str(), "micro" | "micromic" | "micro.monitor");
    }
    if output.contains("blackhole") {
        return output == input;
    }
    cable_id(&output, true).is_some_and(|id| cable_id(&input, false) == Some(id))
}

fn audio_thread(app: AppHandle, main: ProdSlot, monitor: ProdSlot, ctrl: Arc<Ctrl>, prefill: usize) {
    let host = cpal::default_host();
    let mut main_stream: Option<cpal::Stream> = None;
    let mut mon_stream: Option<cpal::Stream> = None;
    let mut main_revision = None;
    let mut main_watch = OutputWatch::new(Instant::now());
    let mut capture = None;
    let mut revision = 0;
    let mut last_active = None;
    let mut last_capture_block = Instant::now();
    let mut monitor_watch = OutputWatch::new(Instant::now());
    let mut next_capture_try = Instant::now();
    let mut capture_ok = None;
    let mut local_ok = None;
    let mut mon_active = false;
    let mut mon_dev: Option<String> = Some("<init>".into());
    let mut last_ok = None;
    let mut next_main_try = Instant::now();
    let mut next_mon_try = Instant::now();

    let mut default_name = None;
    let mut next_default_check = Instant::now();
    let mut next_progress = Instant::now();
    let mut last_progress = None;
    while !ctrl.stop.load(Ordering::Relaxed) {
        if Instant::now() >= next_default_check {
            let current = host.default_output_device().and_then(|device| device.name().ok());
            if current != default_name {
                default_name = current;
                let _ = app.emit("default-output", &default_name);
            }
            next_default_check = Instant::now() + REBUILD_BACKOFF;
        }
        let route = ctrl.monitor.route.lock_safe().clone();
        let (want_main, requested_revision) = {
            let device = ctrl.main_device.lock_safe();
            (device.clone(), ctrl.main_revision.load(Ordering::Acquire))
        };
        let want_mon_dev = route.device.clone().or_else(|| default_name.clone());
        let want_mon = want_mon_dev
            .as_deref()
            .is_some_and(|local| !want_main.as_deref().is_some_and(|main| same_output(main, local)));
        let mut selected = if route.enabled && want_mon { route.input.as_deref() } else { None };
        if let (Some(local), Some(input)) = (&want_mon_dev, selected) {
            if feeds_back(local, input) {
                selected = None;
            }
        }

        // Releasing the output for a mere change of source can take hundreds
        // of ms on Bluetooth. Rebuild only a failed or changed output. Stop
        // it before opening the main device if the two are about to coincide.
        // A stopped output may never report an error or clear its last active flag.
        let now = Instant::now();
        monitor_watch.observe(now, ctrl.monitor.rendered.swap(false, Ordering::AcqRel));
        let output_changed = ctrl.rebuild_mon.swap(false, Ordering::AcqRel)
            || (mon_stream.is_some() && monitor_watch.needs_reopen(now))
            || want_mon_dev != mon_dev
            || want_mon != mon_active;
        let request_changed = route.revision != revision;
        // Some drivers return a stream but never deliver a callback. Allow
        // enough time for the largest prefill, then retry only that recorder.
        if capture.is_none() || ctrl.monitor.is_active(revision) || ctrl.shared.muted.load(Ordering::Acquire)
        {
            last_capture_block = Instant::now();
        }
        let input_failed = capture.is_some()
            && (ctrl.monitor.armed.load(Ordering::Acquire) != route.revision
                || last_capture_block.elapsed() >= Duration::from_secs(3));
        if output_changed || request_changed || input_failed {
            ctrl.monitor.disarm();
            drop(capture.take());
            if output_changed {
                drop(mon_stream.take());
                ctrl.monitor.rendered.store(false, Ordering::Release);
                *monitor.lock_safe() = None;
                next_mon_try = Instant::now();
                mon_dev = want_mon_dev;
                mon_active = want_mon;
            }
            revision = route.revision;
            if request_changed || output_changed {
                next_capture_try = Instant::now();
            } else {
                next_capture_try = Instant::now() + REBUILD_BACKOFF;
            }
        }

        let now = Instant::now();
        main_watch.observe(now, ctrl.main_rendered.swap(false, Ordering::AcqRel));
        let changed = main_revision != Some(requested_revision);
        let failed = ctrl.rebuild.swap(false, Ordering::AcqRel)
            || (main_stream.is_some() && main_watch.needs_reopen(now));
        if changed || failed || (main_stream.is_none() && now >= next_main_try) {
            drop(main_stream.take());
            *main.lock_safe() = None;
            ctrl.main_rendered.store(false, Ordering::Release);
            ctrl.peak.store(0, Ordering::Relaxed);
            main_revision = Some(requested_revision);
            main_stream = build_stream(&host, &want_main, &main, &ctrl, main_revision, prefill);
            main_watch = OutputWatch::new(Instant::now());
            next_main_try = Instant::now() + REBUILD_BACKOFF;
        }
        let main_status =
            if failed { Some(false) } else { main_watch.status(Instant::now(), main_stream.is_some()) };
        if let Some(main_ok) = main_status.filter(|&value| last_ok != Some(value)) {
            let _ = app.emit("audio-output", main_ok);
            last_ok = Some(main_ok);
        }

        if want_mon && mon_stream.is_none() && Instant::now() >= next_mon_try {
            mon_stream = build_stream(&host, &mon_dev, &monitor, &ctrl, None, prefill);
            monitor_watch = OutputWatch::new(Instant::now());
            next_mon_try = Instant::now() + REBUILD_BACKOFF;
        }
        let opened = mon_stream.is_some();
        if opened && capture.is_none() && Instant::now() >= next_capture_try {
            if let Some(name) = selected {
                // Clear the previous input at the producer boundary before arming.
                // Disabling alone never consumes stale PCM from this ring.
                if let Some(producer) = monitor.lock_safe().as_mut() {
                    producer.reset_voice();
                }
                if ctrl.monitor.arm(revision) {
                    capture = capture_monitor(&host, name, monitor.clone(), ctrl.clone(), revision);
                    last_capture_block = Instant::now();
                    if capture.is_none() {
                        ctrl.monitor.disarm();
                    }
                    next_capture_try = Instant::now() + REBUILD_BACKOFF;
                }
            }
        }
        // Opening a Bluetooth device may block. Account for any callbacks
        // delivered during that time before reporting the state to the UI.
        let now = Instant::now();
        monitor_watch.observe(now, ctrl.monitor.rendered.swap(false, Ordering::AcqRel));
        let monitor_status = monitor_watch.status(now, opened);
        let active = ctrl.monitor.is_live(revision, monitor_status);
        let input_ok =
            !route.enabled || (capture.is_some() && ctrl.monitor.armed.load(Ordering::Acquire) == revision);
        // Device open/close can block while a newer request arrives. Avoid
        // publishing status for the superseded input.
        if ctrl.monitor.route.lock_safe().revision == revision {
            if let Some(available) = monitor_status.filter(|&value| local_ok != Some(value)) {
                let _ = app.emit("monitor-output-ok", available);
                local_ok = Some(available);
            }
            if request_changed || capture_ok != Some(input_ok) {
                let _ = app.emit("monitor-input-ok", input_ok);
                capture_ok = Some(input_ok);
            }
            if request_changed || last_active != Some(active) {
                let _ = app.emit("monitor-active", active);
                last_active = Some(active);
            }
        }
        // Let very short tracks finish on headphones that are still starting.
        // A stalled output cannot hold up advancement of the queue.
        ctrl.music.poll(monitor_status != Some(false) && !active, |event, payload| {
            let _ = app.emit(event, payload);
        });
        if Instant::now() >= next_progress {
            let progress = ctrl.music.progress();
            if progress != last_progress {
                if let Some(payload) = progress {
                    let _ = app.emit_to("main", "clip-progress", payload);
                }
                last_progress = progress;
            }
            next_progress = Instant::now() + Duration::from_millis(180);
        }
        let meter = read_meter(&ctrl.peak, &ctrl.phone_active);
        let _ = app.emit("vu", meter);
        std::thread::sleep(Duration::from_millis(33));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_output_must_not_feed_its_own_recording_endpoint() {
        assert!(feeds_back("CABLE Input (VB-Audio)", "CABLE Output (VB-Audio)"));
        assert!(feeds_back("CABLE-A Input", "CABLE-A Output"));
        assert!(!feeds_back("CABLE-A Input", "CABLE-B Output"));
        assert!(feeds_back("BlackHole 2ch", "BlackHole 2ch"));
        assert!(feeds_back("Micro", "MicroMic"));
        assert!(!feeds_back("Headphones", "CABLE Output"));
    }

    #[test]
    fn both_cable_endpoints_are_one_route_but_letters_remain_distinct() {
        let multi = "CABLE In 16ch (VB-Audio Virtual Cable)";
        assert!(same_output("CABLE Input", multi));
        assert!(feeds_back(multi, "CABLE Output (VB-Audio Virtual Cable)"));
        assert!(feeds_back("CABLE-A In 16ch", "Cable A Output"));
        assert!(!same_output("CABLE-A Input", multi));
        assert!(!same_output("CABLE-A Input", "CABLE-B In 16ch"));
        assert!(!feeds_back("CABLE-A In 16ch", "Cable Output"));
    }

    #[test]
    fn rapid_switches_invalidate_only_the_replaced_recorder() {
        let control = MonitorControl::default();
        let select = |on, name: &str| {
            control.set(on, None, Some(name.into()));
            control.route.lock_safe().revision
        };
        let a = select(true, "A");
        assert!(control.arm(a));
        assert!(!control.is_active(a));
        control.active.store(a, Ordering::Release);
        assert!(control.is_active(a));
        assert_eq!(a, select(true, "A"));
        assert!(control.is_active(a));
        let off = select(false, "A");
        assert!(!control.is_active(a));
        assert!(!control.arm(off));
        let b = select(true, "A");
        assert!(!control.arm(a));
        assert!(control.arm(b));
        control.active.store(a, Ordering::Release); // delayed callback from the previous stream
        assert!(!control.is_active(b));
        let c = select(true, "B");
        assert!(!control.arm(b));
        assert!(control.arm(c));
    }

    fn listen(track: &Track, headphones: &mut Player, monitoring: bool, muted: bool) -> [f32; FRAME] {
        let mix = Mix { main: false, monitoring, muted, track: Some(track), volume: 1.0, voice_gain: 1.0 };
        let mut block = [0.0; FRAME];
        track.mix(&mut block, 1, 48000, true, 1.0);
        headphones.render_output(&mut block, 1, 48000, mix);
        block
    }

    #[test]
    fn direct_music_covers_startup_and_replaces_stalled_capture_without_a_gap_or_double_mix() {
        for prefill in [1, 3, 40] {
            let (mut prod, mut headphones) = Player::channel(prefill, 48000);
            let track = Track::for_test(&vec![0.25; FRAME * 88]);
            // The input can take hundreds of ms to open on Bluetooth.
            for _ in 0..30 {
                assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
                assert!(!headphones.started);
            }
            for _ in 0..prefill.max(2) - 1 {
                prod.samples.push_slice(&[0.25; FRAME]);
                assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
                assert!(!headphones.started);
            }
            prod.samples.push_slice(&[0.25; FRAME]);
            let entry = listen(&track, &mut headphones, true, false);
            assert!(headphones.started);
            assert!(entry.iter().all(|&x| (x - 0.25).abs() < 1e-6));
            prod.reset_voice();
            assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
            assert!(!headphones.started);
        }
    }

    #[test]
    fn capture_blends_in_and_silent_input_does_not_leak_the_direct_track() {
        let (mut prod, mut headphones) = Player::channel(1, 48000);
        let track = Track::for_test(&[0.25; FRAME * 9]);
        prod.samples.push_slice(&[0.5; FRAME * 3]);
        let entry = listen(&track, &mut headphones, true, false);
        assert_eq!(entry[0], 0.25);
        assert!(entry.windows(2).all(|pair| (pair[0] - pair[1]).abs() < 0.002));
        assert_eq!(entry[FRAME - 1], 0.5);
        let exit = listen(&track, &mut headphones, false, false);
        assert!((exit[0] - 0.5).abs() < 0.003);
        assert_eq!(exit[FRAME - 1], 0.25);
        prod.reset_voice();
        prod.samples.push_slice(&[0.0; FRAME * 3]);
        let silence = listen(&track, &mut headphones, true, false);
        assert!(headphones.started);
        assert_eq!(silence[FRAME - 1], 0.0);
        assert_eq!(listen(&track, &mut headphones, true, false), [0.0; FRAME]);
        assert_eq!(listen(&track, &mut headphones, true, true), [0.0; FRAME]);
        assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
    }

    #[test]
    fn stalled_main_rejects_all_old_speech_and_resumes_with_fresh_samples() {
        for prefill in [1, 4, 40] {
            let (mut prod, mut main) = Player::channel(prefill, 48000);
            let mut out = [0.0; FRAME];
            let mix = || Mix {
                main: true,
                monitoring: false,
                muted: false,
                track: None,
                volume: 1.0,
                voice_gain: 1.0,
            };
            prod.samples.push_slice(&vec![0.4; FRAME * (prefill + 1)]);
            main.render_output(&mut out, 1, 48000, mix());
            assert!(out[FRAME - 1] > 0.0);
            prod.samples.push_slice(&vec![0.5; RING_CAP]);
            main.last_render = Instant::now() - PAUSE_GAP;
            main.render_output(&mut out, 1, 48000, mix());
            assert_eq!(out, [0.0; FRAME]);
            assert!(main.cons.is_empty());
            assert!(!main.started);
            prod.samples.push_slice(&vec![-0.4; FRAME * (prefill + 1)]);
            main.render_output(&mut out, 1, 48000, mix());
            assert!(out.iter().all(|v| *v <= 0.0));
            assert!(out[FRAME - 1] < 0.0);
        }
    }

    #[test]
    fn output_watch_requires_actual_delivery_and_reopens_a_silent_driver() {
        let start = Instant::now();
        let mut watch = OutputWatch::new(start);
        watch.observe(start, false);
        assert_eq!(watch.status(start, false), Some(false));
        assert_eq!(watch.status(start, true), None);
        assert_eq!(watch.status(start + PAUSE_GAP, true), Some(false));
        assert!(watch.needs_reopen(start + OutputWatch::REOPEN));
        watch.observe(start, true);
        assert_eq!(watch.status(start, true), Some(true));
        assert_eq!(watch.status(start + Duration::from_millis(100), true), Some(true));
        assert_eq!(watch.status(start + PAUSE_GAP, true), Some(false));
        assert!(!watch.needs_reopen(start + PAUSE_GAP));
        watch.observe(start + PAUSE_GAP, true);
        assert_eq!(watch.status(start + PAUSE_GAP, true), Some(true));
        assert!(!watch.needs_reopen(start + OutputWatch::REOPEN));
        assert!(watch.needs_reopen(start + PAUSE_GAP + OutputWatch::REOPEN));
    }

    #[test]
    fn stalled_headphones_cannot_report_live_from_the_last_capture_callback() {
        let control = MonitorControl::default();
        control.set(true, None, Some("CABLE Output".into()));
        let revision = control.route.lock_safe().revision;
        assert!(control.arm(revision));
        let now = Instant::now();
        let mut output = OutputWatch::new(now);
        control.active.store(revision, Ordering::Release);
        output.observe(now, true);
        assert!(control.is_live(revision, output.status(now, true)));
        let stalled = now + PAUSE_GAP;
        output.observe(stalled, false);
        assert!(!output.needs_reopen(stalled));
        assert!(!control.is_live(revision, output.status(stalled, true)));
        output.observe(stalled, true);
        assert!(control.is_live(revision, output.status(stalled, true)));
        let reopened = OutputWatch::new(stalled);
        assert!(!control.is_live(revision, reopened.status(stalled, true)));
    }

    #[test]
    fn meter_reports_phone_packets_even_with_a_silent_mix_and_no_monitor() {
        let peak = AtomicU32::new(0);
        let phone = AtomicBool::new(true);
        let incoming = read_meter(&peak, &phone);
        assert!(incoming.active);
        assert_eq!(incoming.peak, 0.0);
        peak.store(0.5_f32.to_bits(), Ordering::Relaxed);
        let music_only = read_meter(&peak, &phone);
        assert!(!music_only.active);
        assert_eq!(music_only.peak, 0.5);
        assert_eq!(read_meter(&peak, &phone).peak, 0.0);
    }

    #[test]
    fn stalled_headphones_resume_on_the_direct_track_without_replaying_buffered_voice() {
        let (mut prod, mut headphones) = Player::channel(1, 48000);
        let track = Track::for_test(&[0.25; FRAME * 4]);
        prod.samples.push_slice(&[-0.5; FRAME * 4]);
        assert_eq!(listen(&track, &mut headphones, true, false)[FRAME - 1], -0.5);
        headphones.last_render = Instant::now() - PAUSE_GAP;
        assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
        assert!(!headphones.started);
        assert!(headphones.cons.is_empty());
    }

    #[test]
    fn stalled_input_discards_partial_prefill_before_accepting_fresh_audio() {
        let (mut prod, mut headphones) = Player::channel(40, 48000);
        let track = Track::for_test(&[0.25; FRAME * 4]);
        let now = Instant::now();
        assert!(!prod.begin_capture(now));
        prod.samples.push_slice(&[0.75; 39 * FRAME]);
        assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
        assert!(prod.begin_capture(now + Duration::from_secs(2)));
        prod.samples.push_slice(&[-0.5; FRAME]);
        assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
        assert!(!headphones.started);
        assert!(!prod.begin_capture(now + Duration::from_millis(2010)));
        prod.samples.push_slice(&[-0.5; 39 * FRAME]);
        let fresh = listen(&track, &mut headphones, true, false);
        assert!(fresh.iter().all(|&sample| sample <= 0.25));
        assert_eq!(fresh[FRAME - 1], -0.5);
    }

    #[test]
    fn monitor_underrun_and_mute_cannot_replay_old_speech() {
        let (mut prod, mut headphones) = Player::channel(1, 48000);
        let track = Track::for_test(&[0.25; FRAME * 6]);
        prod.samples.push_slice(&[-0.5; FRAME + 3]);
        assert_eq!(listen(&track, &mut headphones, true, false)[FRAME - 1], -0.5);
        assert_eq!(listen(&track, &mut headphones, true, false)[FRAME - 1], 0.25);
        assert!(!headphones.started);
        prod.samples.push_slice(&[-0.5; 3 * FRAME]);
        assert_eq!(listen(&track, &mut headphones, true, true), [0.0; FRAME]);
        assert_eq!(listen(&track, &mut headphones, true, false), [0.25; FRAME]);
    }

    #[test]
    fn soft_limit_is_transparent_below_the_knee_and_bounded_above() {
        for x in [-0.8f32, -0.3, 0.0, 0.25, 0.8] {
            assert_eq!(soft_limit(x), x);
        }
        let mut prev = soft_limit(0.8);
        for i in 1..200 {
            let x = 0.8 + i as f32 * 0.05;
            let y = soft_limit(x);
            // Non-decreasing and never above full scale (tanh saturates to exactly 1.0 in f32).
            assert!(y >= prev && y <= 1.0, "monotonic and ≤ 1: {x} → {y}");
            assert_eq!(soft_limit(-x), -y);
            prev = y;
        }
        assert!(soft_limit(1.0) > 0.9, "gentle knee: 1.0 → {}", soft_limit(1.0));
    }

    fn player(prefill_frames: usize, rate: u32) -> (HeapProd<f32>, Player) {
        let (prod, player) = Player::channel(prefill_frames, rate);
        (prod.samples, player)
    }

    #[test]
    fn mute_discards_incomplete_voice_prefill_without_rewinding_music() {
        let (mut prod, mut player) = Player::channel(40, 48000);
        prod.samples.push_slice(&[0.5; FRAME * 30]);
        let track = Track::for_test(&[0.125; FRAME * 2]);
        let mix = |muted| Mix {
            main: true,
            monitoring: false,
            muted,
            track: Some(&track),
            volume: 1.0,
            voice_gain: 1.0,
        };
        let mut out = [0.0; FRAME];
        player.render_output(&mut out, 1, 48000, mix(true));
        assert_eq!(out, [0.0; FRAME]);
        assert!(player.cons.is_empty());
        prod.samples.push_slice(&[-0.5; FRAME * 10]);
        player.render_output(&mut out, 1, 48000, mix(false));
        assert_eq!(out, [0.125; FRAME]); // Only the second block of music is left.
        prod.samples.push_slice(&[-0.5; FRAME * 30]);
        player.render_output(&mut out, 1, 48000, mix(false));
        assert_eq!(out[FRAME - 1], -0.5);
    }

    #[test]
    fn reconnect_clears_both_voice_paths_with_different_prefill_and_rates() {
        let (mut main, mut call) = Player::channel(2, 48000);
        let (mut monitor, mut headphones) = Player::channel(4, 44100);
        main.samples.push_slice(&[0.5; FRAME]);
        monitor.samples.push_slice(&[0.75; FRAME * 3]);
        let main = Arc::new(Mutex::new(Some(main)));
        let monitor = Arc::new(Mutex::new(Some(monitor)));
        reset_voice_buffers(&main, &monitor);
        assert!(monitor.lock_safe().as_ref().unwrap().reset_capture);
        for (slot, player, is_main, rate) in
            [(&main, &mut call, true, 48000), (&monitor, &mut headphones, false, 44100)]
        {
            slot.lock_safe().as_mut().unwrap().samples.push_slice(&[-0.5; FRAME * 5]);
            let mix = Mix {
                main: is_main,
                monitoring: true,
                muted: false,
                track: None,
                volume: 1.0,
                voice_gain: 1.0,
            };
            let mut out = [0.0; FRAME];
            player.render_output(&mut out, 1, rate, mix);
            assert!(out.iter().all(|&sample| sample <= 0.0));
            assert_eq!(out[FRAME - 1], -0.5);
        }
    }

    #[test]
    fn session_boundary_drops_only_old_audio_even_across_ring_wraparound() {
        let (mut prod, mut player) = Player::channel(1, 48000);
        let samples = vec![0.4; RING_CAP - FRAME];
        for _ in 0..2 {
            assert_eq!(prod.samples.push_slice(&samples), samples.len());
            player.cons.clear();
        }
        let mix =
            || Mix { main: true, monitoring: false, muted: false, track: None, volume: 1.0, voice_gain: 1.0 };
        let mut out = [0.0; FRAME];
        prod.samples.push_slice(&[0.5; FRAME * 4]);
        player.render_output(&mut out, 1, 48000, mix());
        assert_eq!(out[FRAME - 1], 0.5);
        prod.reset_voice();
        prod.samples.push_slice(&[-0.5; FRAME * 2]); // New speech before the next callback.
        player.render_output(&mut out, 1, 48000, mix());
        assert!(out.iter().all(|&sample| sample <= 0.0));
        assert_eq!(out[FRAME - 1], -0.5);
    }

    #[test]
    fn separate_gains_preview_and_final_meter() {
        for (main, monitoring, muted, voice, volume, expected) in [
            (true, false, false, 0.5, 1.0, 0.5),
            (true, true, false, 0.0, 1.0, 0.25),
            (true, false, false, 1.0, 0.0, 0.5),
            (true, false, false, 3.0, 1.0, soft_limit(1.75)),
            (false, false, false, 2.0, 0.5, 0.125),
            (false, true, false, 1.5, 1.0, 0.5),
            (true, false, true, 1.0, 1.0, 0.0),
            (false, false, true, 1.0, 1.0, 0.0),
        ] {
            let (mut prod, mut player) = player(1, 48000);
            prod.push_slice(&[0.5; FRAME * 2]);
            let track = Track::for_test(&[0.25; FRAME]);
            let mut out = [0.0; FRAME];
            if !main {
                track.mix(&mut out, 1, 48000, true, 1.0);
            }
            let mix = Mix { main, monitoring, muted, track: Some(&track), volume, voice_gain: voice };
            let peak = player.render_output(&mut out, 1, 48000, mix);
            assert!((out[FRAME - 1] - expected).abs() < 0.0001);
            if main {
                assert!((peak - expected).abs() < 0.0001);
            }
        }
    }

    #[test]
    fn player_waits_for_prefill_then_passes_audio_through_at_unity_ratio() {
        let (mut prod, mut p) = player(2, 48000);
        let mut out = vec![1.0f32; 2 * 480]; // stereo, 480 frames
        prod.push_slice(&[0.5; 480]); // one frame < target of two
        p.fill(&mut out, 2, false);
        assert!(out.iter().all(|&v| v == 0.0), "silence while below prefill");
        assert!(!p.started);
        prod.push_slice(&[0.5; 480 * 4]);
        p.fill(&mut out, 2, false);
        assert!(p.started);
        // After the ~5 ms fade-in the constant input comes out unchanged, interleaved to both channels.
        let tail = &out[out.len() - 100..];
        assert!(tail.iter().all(|&v| (v - 0.5).abs() < 1e-4), "tail: {:?}", &tail[..4]);
        // Gain is applied and limited: 0.5 * 3.0 = 1.5 → limited below 1.0.
        p.fill(&mut out, 2, false);
        let v = soft_limit(out[out.len() - 1] * 3.0);
        assert!(v > 0.9 && v < 1.0, "limited: {v}");
    }

    #[test]
    fn player_underrun_restarts_prefill_and_raises_the_target_only_for_jitter() {
        let (mut prod, mut p) = player(1, 48000);
        let mut out = vec![0.0f32; 480];
        prod.push_slice(&[0.2; 600]);
        p.fill(&mut out, 1, false); // starts (600 ≥ 480 target), consumes 480 (+3 lookahead)
        assert!(p.started);
        let target_before = p.target;
        p.fill(&mut out, 1, false); // only ~117 left → underrun
        assert!(!p.started, "underrun → wait for prefill again");
        assert_eq!(p.target, target_before, "the setpoint is judged when data returns, not at the underrun");
        // Data back immediately → network starvation → one bump.
        prod.push_slice(&[0.2; 1000]);
        p.fill(&mut out, 1, false);
        assert_eq!(p.target, target_before + FRAME, "one bump per underrun event");
        assert!(p.target <= p.max);
        // A deliberate pause (mute / silence) longer than PAUSE_GAP does not raise the setpoint.
        while p.started {
            p.fill(&mut out, 1, false); // keep pulling until the ring runs dry again
        }
        p.underrun_at = Some(Instant::now() - PAUSE_GAP - Duration::from_millis(1));
        let t = p.target;
        prod.push_slice(&[0.2; 1000]);
        p.fill(&mut out, 1, false);
        assert_eq!(p.target, t, "a pause is not jitter");
        // A long clean run walks the setpoint back down.
        p.last_underrun = Instant::now() - TARGET_DECAY - Duration::from_secs(1);
        p.last_decay = p.last_underrun;
        prod.push_slice(&[0.2; 480]);
        p.fill(&mut out, 1, false);
        assert_eq!(p.target, t - FRAME, "decays one frame toward the floor");
        assert!(p.target >= p.min);
    }

    #[test]
    fn player_resamples_to_the_device_rate() {
        // 48 kHz source → 96 kHz device: each source sample yields two output samples.
        let (mut prod, mut p) = player(1, 96000);
        prod.push_slice(&[0.3; 480 * 4]);
        let mut out = vec![0.0f32; 960];
        p.fill(&mut out, 1, false);
        let consumed = 480 * 4 - prod.occupied_len();
        assert!((consumed as i64 - (480 + 3)).abs() <= 2, "consumed ≈ half the output: {consumed}");
    }
}
